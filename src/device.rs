use async_hid::{
    AsyncHidWrite, Device as HidDevice, DeviceId, DeviceInfo as HidDeviceInfo, DeviceReader,
    DeviceWriter, HidBackend,
};
use futures_lite::{Stream, StreamExt};
use image::DynamicImage;
use std::{
    collections::{HashMap, HashSet},
    convert::identity,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::Mutex;

use crate::{
    error::MirajazzError,
    images::convert_image_with_format,
    state::{DeviceState, DeviceStateReader},
    types::{DeviceInput, DeviceLifecycleEvent, ImageFormat},
};

/// Creates an instance of the async-hid backend
///
/// Can be used if you don't want to link async-hid crate into your project
pub fn new_hid_backend() -> HidBackend {
    HidBackend::default()
}

/// Struct for finding specific connected device
#[derive(Debug, Clone)]
pub struct DeviceQuery {
    usage_page: u16,
    usage_id: u16,
    vendor_id: u16,
    product_id: u16,
}

impl DeviceQuery {
    pub const fn new(usage_page: u16, usage_id: u16, vendor_id: u16, product_id: u16) -> Self {
        Self {
            usage_page,
            usage_id,
            vendor_id,
            product_id,
        }
    }
}

fn check_device(device: HidDevice, queries: &[DeviceQuery]) -> Option<HidDevice> {
    if !queries.iter().any(|query| {
        device.matches(
            query.usage_page,
            query.usage_id,
            query.vendor_id,
            query.product_id,
        )
    }) {
        return None;
    }

    Some(device)
}

/// Returns a list of devices as (Kind, Serial Number) that could be found using hid backend.
pub async fn list_devices(queries: &[DeviceQuery]) -> Result<HashSet<HidDevice>, MirajazzError> {
    let devices = HidBackend::default()
        .enumerate()
        .await?
        .filter_map(|d| check_device(d, queries))
        .collect::<HashSet<_>>()
        .await;

    Ok(devices)
}

pub struct DeviceWatcher {
    initialized: bool,
    id_map: Arc<Mutex<HashMap<DeviceId, HidDeviceInfo>>>,
    connected: Arc<Mutex<HashSet<HidDeviceInfo>>>,
}

impl DeviceWatcher {
    /// Builds new device watcher
    pub fn new() -> Self {
        Self {
            initialized: false,
            id_map: Arc::new(Mutex::new(HashMap::new())),
            connected: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Returns [Stream] of device connect/disconnect events
    ///
    /// **NOTE:** Only watches new events, to get already connected devices, use [list_devices]
    ///
    /// **NOTE:** Can only be called once per instance of [DeviceWatcher]
    pub async fn watch<'a>(
        &'a mut self,
        queries: &'a [DeviceQuery],
    ) -> Result<impl Stream<Item = DeviceLifecycleEvent> + Send + Unpin + use<'a>, MirajazzError>
    {
        let backend = HidBackend::default();

        if self.initialized {
            return Err(MirajazzError::WatcherAlreadyInitialized);
        }

        self.initialized = true;

        // We need to fill the devices list beforehand, because we need to track disconnected devices
        let already_connected = HidBackend::default()
            .enumerate()
            .await?
            .filter_map(|d| Some((d.id.clone(), check_device(d, queries)?)))
            .collect::<HashSet<_>>()
            .await;

        let mut map = self.id_map.lock().await;
        let mut connected = self.connected.lock().await;

        for (id, device) in already_connected.into_iter() {
            map.insert(id, device.clone());
            connected.insert(device.clone());
        }

        drop(map);
        drop(connected);

        let watcher = backend
            .watch()?
            .then(|e| async {
                match e {
                    async_hid::DeviceEvent::Connected(device_id) => {
                        let device = HidBackend::default()
                            .query_devices(&device_id)
                            .await
                            // A `Connected` event can race device initialization on the
                            // backend, making `query_devices` transiently fail (e.g.
                            // `NotConnected`), most often on a rapid disconnect/reconnect.
                            // Don't panic: skip this event so the watcher keeps running.
                            // The device is still discoverable via `list_devices` and will
                            // be reported again on the next transition.
                            .ok()?
                            .filter_map(|d| check_device(d, queries))
                            .last()?;

                        let info = device.clone();
                        drop(device);

                        self.id_map.lock().await.insert(device_id, info.clone());
                        let new = self.connected.lock().await.insert(info.clone());

                        if new {
                            Some(DeviceLifecycleEvent::Connected(info))
                        } else {
                            None
                        }
                    }
                    async_hid::DeviceEvent::Disconnected(device_id) => {
                        let info = self.id_map.lock().await.remove(&device_id)?;
                        let existed = self.connected.lock().await.remove(&info);

                        if existed {
                            Some(DeviceLifecycleEvent::Disconnected(info))
                        } else {
                            None
                        }
                    }
                }
            })
            .filter_map(identity);

        Ok(Box::pin(watcher))
    }
}

/// Image state tracked for a button
#[derive(Default)]
struct ButtonImageState {
    /// Image last sent to the device for this button
    displayed: Option<Vec<u8>>,
    /// Image queued for the next flush for this button
    pending: Option<Vec<u8>>,
}

/// Interface for a device
pub struct Device {
    /// Vendor ID of the device
    pub vid: u16,
    /// Product ID of the device
    pub pid: u16,
    /// Serial number
    pub serial_number: String,
    /// Firmware version
    pub firmware_version: Option<String>,
    /// Protocol version
    protocol_version: usize,
    /// Whether the device is capable of reporting ButtonUp
    supports_both_keypress_states: bool,
    /// Whether the device is capable of reporting EncoderUp
    supports_both_encoder_states: bool,
    /// Number of keys
    key_count: usize,
    /// Number of encoders
    encoder_count: usize,
    /// Packet size
    packet_size: usize,
    /// Device reader
    reader: Arc<Mutex<DeviceReader>>,
    /// Device writer
    writer: Arc<Mutex<DeviceWriter>>,
    /// Images currently displayed on and queued for each button
    image_cache: Mutex<HashMap<u8, ButtonImageState>>,
    /// Device needs to be initialized
    initialized: AtomicBool,
    /// Last used brightness value
    brightness: Arc<Mutex<u8>>,
}

/// Static functions of the struct
impl Device {
    /// Attempts to connect to the device
    pub async fn connect(
        dev: &HidDeviceInfo,
        protocol_version: usize,
        key_count: usize,
        encoder_count: usize,
    ) -> Result<Device, MirajazzError> {
        assert!(
            protocol_version != 0,
            "Use protocol_version 1 instead of 0. Protocol version 0 will be set automatically when needed"
        );

        assert!(
            protocol_version <= 3,
            "Maximum supported protocol version is 3"
        );

        let device = HidBackend::default().query_devices(&dev.id).await?.last();

        let device = match device {
            Some(device) => device,
            None => return Err(MirajazzError::DeviceNotFoundError),
        };

        let firmware_version = Device::read_firmware_version_from_raw_device(&device).await?;

        let serial_number = match (device.serial_number.clone(), protocol_version) {
            // There is pv 1 devices that don't have serial number *at all*
            //
            // Because 355499441494 is a hardcoded serial for pv 1 devices,
            // and Windows also fucks up the serial number for these devices,
            // just hardcode it on our side ¯\_(ツ)_/¯
            (_, 1) => "355499441494".to_string(),

            // Everything with pv 2 and greater should have serial
            (Some(serial), _) => serial,

            // If there is some pv 2+ device without serial number, return an error
            (None, _) => return Err(MirajazzError::InvalidDeviceError),
        };

        let (reader, writer) = device.open().await?;

        // If device is missing serial number, it's probably firmware `1.0.0.0`
        // In this case, set protocol version to 0
        //
        // This protocol version can only be set automatically
        let override_protocol_version = if device.serial_number.is_none() {
            0
        } else {
            protocol_version // Otherwise, keep provided protocol version
        };

        Ok(Device {
            vid: device.vendor_id,
            pid: device.product_id,
            serial_number,
            firmware_version,
            protocol_version: override_protocol_version,
            supports_both_keypress_states: override_protocol_version > 2,
            supports_both_encoder_states: override_protocol_version > 2,
            key_count,
            encoder_count,
            reader: Arc::new(Mutex::new(reader)),
            writer: Arc::new(Mutex::new(writer)),
            packet_size: if protocol_version >= 2 { 1024 } else { 512 },
            image_cache: Mutex::new(HashMap::new()),
            initialized: false.into(),
            brightness: Arc::new(Mutex::new(100)),
        })
    }

    pub async fn read_firmware_version(
        dev: &HidDeviceInfo,
    ) -> Result<Option<String>, MirajazzError> {
        let device = HidBackend::default().query_devices(&dev.id).await?.last();

        let device = match device {
            Some(device) => device,
            None => return Err(MirajazzError::DeviceNotFoundError),
        };

        Device::read_firmware_version_from_raw_device(&device).await
    }

    pub fn with_supports_both_keypress_states(mut self, supports: bool) -> Self {
        self.supports_both_keypress_states = supports;
        self
    }

    pub fn with_supports_both_encoder_states(mut self, supports: bool) -> Self {
        self.supports_both_encoder_states = supports;
        self
    }

    #[cfg(not(target_os = "windows"))]
    pub async fn read_firmware_version_from_raw_device(
        dev: &HidDevice,
    ) -> Result<Option<String>, MirajazzError> {
        let mut fw_buffer = [0u8; 20];
        fw_buffer[0] = 0x01;

        let firmware_version_size = dev.read_feature_report(&mut fw_buffer).await?;

        Ok(Some(
            String::from_utf8_lossy(&fw_buffer[..firmware_version_size]).to_string(),
        ))
    }

    // Cannot be implemented using async-hid for now, so implement manually
    #[cfg(target_os = "windows")]
    pub async fn read_firmware_version_from_raw_device(
        dev: &HidDevice,
    ) -> Result<Option<String>, MirajazzError> {
        use std::ffi::c_void;

        use async_hid::HidError;
        use windows::{
            core::PCWSTR,
            Win32::{
                Devices::HumanInterfaceDevice::{
                    HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetCaps, HIDP_CAPS,
                    HIDP_STATUS_SUCCESS, PHIDP_PREPARSED_DATA,
                },
                Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE},
                Storage::FileSystem::{
                    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
                },
                System::IO::DeviceIoControl,
            },
        };

        const IOCTL_HID_GET_INPUT_REPORT: u32 = 0x000B01A2;
        const INPUT_REPORT_BUFFER_SIZE: usize = 513;
        const REPORT_ID: u8 = 0x00;

        struct Handle(HANDLE);

        impl Drop for Handle {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }

        let DeviceId::UncPath(path) = &dev.id else {
            return Err(HidError::message("Unsupported device id").into());
        };
        let path = PCWSTR::from_raw(path.as_ptr());

        let open = |desired_access: u32| unsafe {
            CreateFileW(
                path,
                desired_access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
        };

        // Devices that are exclusively claimed by the system might only allow
        // a zero-access handle.
        let handle = open((GENERIC_READ | GENERIC_WRITE).0)
            .or_else(|_| open(0))
            .map_err(HidError::from)?;
        let handle = Handle(handle);

        let input_report_length = unsafe {
            let mut preparsed_data = PHIDP_PREPARSED_DATA::default();
            if !HidD_GetPreparsedData(handle.0, &mut preparsed_data) {
                return Err(HidError::from(windows::core::Error::from_win32()).into());
            }

            let mut caps = HIDP_CAPS::default();
            let status = HidP_GetCaps(preparsed_data, &mut caps);
            let _ = HidD_FreePreparsedData(preparsed_data);

            if status != HIDP_STATUS_SUCCESS {
                return Err(HidError::message("HidP_GetCaps failed").into());
            }

            caps.InputReportByteLength as usize
        };

        let buffer_size = if input_report_length > 0 {
            input_report_length
        } else {
            INPUT_REPORT_BUFFER_SIZE
        };
        let mut buffer = vec![0u8; buffer_size];
        buffer[0] = REPORT_ID;

        let mut bytes_returned = 0u32;
        unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_HID_GET_INPUT_REPORT,
                Some(buffer.as_ptr() as *const c_void),
                buffer.len() as u32,
                Some(buffer.as_mut_ptr() as *mut c_void),
                buffer.len() as u32,
                Some(&mut bytes_returned),
                None,
            )
            .map_err(HidError::from)?;
        }

        let bytes_returned = (bytes_returned as usize).min(buffer.len());
        let firmware_version = buffer[..bytes_returned]
            .split(|&byte| byte == 0)
            .find(|part| !part.is_empty() && part.iter().any(|byte| *byte >= 0x20))
            .unwrap_or_default();

        Ok(Some(
            String::from_utf8_lossy(firmware_version).to_string(),
        ))
    }
}

/// Instance methods of the struct
impl Device {
    /// Returns key count
    pub fn key_count(&self) -> usize {
        self.key_count
    }

    /// Returns encoder count
    pub fn encoder_count(&self) -> usize {
        self.encoder_count
    }

    /// Returns serial number of the device
    pub fn serial_number(&self) -> &String {
        &self.serial_number
    }

    pub fn supports_both_encoder_states(&self) -> bool {
        self.supports_both_encoder_states
    }

    /// Initializes the device
    async fn initialize(&self) -> Result<(), MirajazzError> {
        if self.initialized.load(Ordering::Acquire) {
            return Ok(());
        }

        self.initialized.store(true, Ordering::Release);

        let mut buf = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x44, 0x49, 0x53];
        self.write_extended_data(&mut buf).await?;

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x4c, 0x49, 0x47, 0x00, 0x00, 0x00, 0x00,
        ];
        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Resets the device
    pub async fn reset(&self) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let brightness_v = self.brightness.lock().await.clone();

        self.clear_all_button_images().await?;
        self.set_brightness(brightness_v).await?;
        self.flush().await?;

        Ok(())
    }

    /// Sets brightness of the device, value range is 0 - 100
    pub async fn set_brightness(&self, percent: u8) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let percent = percent.clamp(0, 100);
        let mut brightness_guard = self.brightness.lock().await;
        *brightness_guard = percent;

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x4c, 0x49, 0x47, 0x00, 0x00, percent,
        ];

        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Enables/disables vibration on N4 Pro-family devices via the QUCMD
    /// firmware config command. Byte layout matches what Mirabox's official
    /// app sends; see `streamdockN4Pro.h` in Mirabox's SDK.
    pub async fn set_vibration(&self, enabled: bool) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let vib = if enabled { 0x11 } else { 0xFF };
        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, // CRT header
            0x51, 0x55, 0x43, 0x4d, 0x44, // "QUCMD"
            0x1f, 0x11, 0x00, vib, 0x00, 0x11, // 6-byte N4Pro config array
        ];

        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Sets brightness of the knob LEDs, value range is 0 - 100
    pub async fn set_led_brightness(&self, percent: u8) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let percent = percent.clamp(0, 100);

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x4c, 0x42, 0x4c, 0x49, 0x47, percent,
        ];

        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Sets the color of each knob LED individually.
    /// `colors` must contain exactly one `[r, g, b]` entry per LED.
    pub async fn set_led_colors(&self, colors: &[[u8; 3]]) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x53, 0x45, 0x54, 0x4c, 0x42,
        ];

        for [r, g, b] in colors {
            buf.push(*r);
            buf.push(*g);
            buf.push(*b);
        }

        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Writes raw image data to the device, not to be used directly
    async fn send_image(&self, key: u8, image_data: &[u8]) -> Result<(), MirajazzError> {
        let mut buf = vec![
            0x00,
            0x43,
            0x52,
            0x54,
            0x00,
            0x00,
            0x42,
            0x41,
            0x54,
            0x00,
            0x00,
            (image_data.len() >> 8) as u8,
            image_data.len() as u8,
            key + 1,
        ];

        self.write_extended_data(&mut buf).await?;

        self.write_image_data_reports(image_data).await?;

        Ok(())
    }

    /// Writes image data to device, changes must be flushed with [Device::flush] before
    /// they will appear on the device!
    ///
    /// Images unchanged from what is already displayed or pending on the button are ignored.
    pub async fn write_image(&self, key: u8, image_data: &[u8]) -> Result<(), MirajazzError> {
        let mut images = self.image_cache.lock().await;
        let state = images.entry(key).or_default();

        if state.displayed.as_deref() == Some(image_data) {
            // Cancel any pending update: the button already shows this image
            state.pending = None;
        } else if state.pending.as_deref() != Some(image_data) {
            state.pending = Some(image_data.to_vec());
        }

        Ok(())
    }

    /// Sets button's image to blank, changes must be flushed with [Device::flush] before
    /// they will appear on the device!
    ///
    /// Buttons that are already blank are skipped, unless clearing all buttons (0xff).
    pub async fn clear_button_image(&self, key: u8) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let mut images = self.image_cache.lock().await;

        let needs_clear = key == 0xff
            || images
                .get(&key)
                .map_or(false, |state| state.displayed.is_some());

        // Pending images on an already-clear button are just abandoned
        if !needs_clear {
            images.remove(&key);
            return Ok(());
        }

        let mut buf = vec![
            0x00,
            0x43,
            0x52,
            0x54,
            0x00,
            0x00,
            0x43,
            0x4c,
            0x45,
            0x00,
            0x00,
            0x00,
            if key == 0xff { 0xff } else { key + 1 },
        ];

        self.write_extended_data(&mut buf).await?;

        if key == 0xff {
            images.clear();
        } else {
            images.remove(&key);
        }

        Ok(())
    }

    /// Sets blank images to every button, changes must be flushed with [Device::flush] before
    /// they will appear on the device!
    pub async fn clear_all_button_images(&self) -> Result<(), MirajazzError> {
        self.initialize().await?;

        self.clear_button_image(0xFF).await?;

        if self.protocol_version >= 2 {
            // Protocol v2/v3 requires STP to commit clearing the screen
            let mut buf = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x53, 0x54, 0x50];

            self.write_extended_data(&mut buf).await?;
        }

        Ok(())
    }

    /// Sets specified button's image, changes must be flushed with [Device::flush] before
    /// they will appear on the device!
    pub async fn set_button_image(
        &self,
        key: u8,
        image_format: ImageFormat,
        image: DynamicImage,
    ) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let image_data = convert_image_with_format(image_format, image).await?;

        self.write_image(key, &image_data).await?;

        Ok(())
    }

    /// Puts device to sleep
    pub async fn sleep(&self) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let mut buf = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x48, 0x41, 0x4e];
        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Make periodic events to the device, to keep it alive
    pub async fn keep_alive(&self) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x43, 0x4F, 0x4E, 0x4E, 0x45, 0x43, 0x54,
        ];

        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Shutdown the device
    pub async fn shutdown(&self) -> Result<(), MirajazzError> {
        self.initialize().await?;

        let mut buf = vec![
            0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x43, 0x4c, 0x45, 0x00, 0x00, 0x44, 0x43,
        ];
        self.write_extended_data(&mut buf).await?;

        let mut buf = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x48, 0x41, 0x4E];
        self.write_extended_data(&mut buf).await?;

        Ok(())
    }

    /// Flushes written images, updating displays
    pub async fn flush(&self) -> Result<(), MirajazzError> {
        let mut images = self.image_cache.lock().await;

        self.initialize().await?;

        let pending_images: Vec<(u8, Vec<u8>)> = images
            .iter_mut()
            .filter_map(|(key, state)| state.pending.take().map(|data| (*key, data)))
            .collect();

        if pending_images.is_empty() {
            return Ok(());
        }

        for (key, image_data) in &pending_images {
            self.send_image(*key, image_data).await?;
        }

        let mut buf = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x53, 0x54, 0x50];
        self.write_extended_data(&mut buf).await?;

        for (key, image_data) in pending_images {
            if let Some(state) = images.get_mut(&key) {
                state.displayed = Some(image_data);
            }
        }

        Ok(())
    }

    /// Returns button state reader for this device
    ///
    /// Accepts function pointer for a function that maps raw device inputs to [DeviceInput]
    pub fn get_reader(
        &self,
        process_input: fn(u8, u8) -> Result<DeviceInput, MirajazzError>,
    ) -> Arc<DeviceStateReader> {
        #[allow(clippy::arc_with_non_send_sync)]
        Arc::new(DeviceStateReader {
            protocol_version: self.protocol_version,
            supports_both_keypress_states: self.supports_both_keypress_states,
            supports_both_encoder_states: self.supports_both_encoder_states,
            reader: self.reader.clone(),
            states: Mutex::new(DeviceState {
                buttons: vec![false; self.key_count],
                encoders: vec![false; self.encoder_count],
            }),
            process_input,
        })
    }

    /// Splits image data into chunks and writes them separately, not to be used directly
    async fn write_image_data_reports(&self, image_data: &[u8]) -> Result<(), MirajazzError> {
        let image_report_length = self.packet_size + 1;
        let image_report_header_length = 1;
        let image_report_payload_length = image_report_length - image_report_header_length;

        let mut page_number = 0;
        let mut bytes_remaining = image_data.len();

        let mut buf: Vec<u8> = Vec::with_capacity(image_report_length);
        while bytes_remaining > 0 {
            let this_length = bytes_remaining.min(image_report_payload_length);
            let bytes_sent = page_number * image_report_payload_length;

            // Header
            buf.clear();
            buf.push(0x00);
            buf.extend(&image_data[bytes_sent..bytes_sent + this_length]);

            // Adding padding
            buf.resize(image_report_length, 0);

            self.write_data(&buf).await?;

            bytes_remaining -= this_length;
            page_number += 1;
        }

        Ok(())
    }

    /// Writes data to device
    pub async fn write_data(&self, payload: &[u8]) -> Result<(), MirajazzError> {
        Ok(self
            .writer
            .lock()
            .await
            .write_output_report(&payload)
            .await?)
    }

    /// Writes data to device extending payload to the required size
    pub async fn write_extended_data(&self, payload: &mut Vec<u8>) -> Result<(), MirajazzError> {
        payload.resize(1 + self.packet_size, 0);

        self.write_data(payload).await
    }

    /// Set the device mode, for some devices it's required to set the device to the correct mode before sending any other command
    pub async fn set_mode(&self, mode: u8) -> Result<(), MirajazzError> {
        let mut buf = vec![
            0x00,
            0x43,
            0x52,
            0x54,
            0x00,
            0x00,
            0x4D,
            0x4F,
            0x44,
            0x00,
            0x00,
            0x30 + mode,
        ];
        self.write_extended_data(&mut buf).await
    }
}
