use std::{
    collections::BTreeMap,
    sync::{LazyLock, Mutex},
};

use rustc_hash::FxHashMap;

/// Maximum amount of converted image data kept in memory
const IMAGE_CONVERSION_CACHE_MAX_BYTES: usize = 10 * 1024 * 1024;

struct CachedImage {
    data: Vec<u8>,
    last_used: u64,
}

#[derive(Default)]
pub(crate) struct ImageConversionCache {
    entries: FxHashMap<u64, CachedImage>,
    /// Maps access sequence number to cache key, oldest first
    recency: BTreeMap<u64, u64>,
    next_access: u64,
    total_bytes: usize,
}

impl ImageConversionCache {
    pub(crate) fn get(&mut self, key: u64) -> Option<Vec<u8>> {
        let entry = self.entries.get_mut(&key)?;
        let old_access = entry.last_used;
        let new_access = self.next_access;
        let data = entry.data.clone();

        entry.last_used = new_access;
        self.next_access += 1;
        self.recency.remove(&old_access);
        self.recency.insert(new_access, key);

        Some(data)
    }

    pub(crate) fn insert(&mut self, key: u64, data: Vec<u8>) {
        let size = data.len();

        if size > IMAGE_CONVERSION_CACHE_MAX_BYTES {
            return;
        }

        self.remove(key);

        while self.total_bytes + size > IMAGE_CONVERSION_CACHE_MAX_BYTES {
            let Some((&oldest_access, &oldest_key)) = self.recency.first_key_value() else {
                break;
            };

            self.recency.remove(&oldest_access);
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes -= removed.data.len();
            }
        }

        let access = self.touch();
        self.total_bytes += size;
        self.entries.insert(
            key,
            CachedImage {
                data,
                last_used: access,
            },
        );
        self.recency.insert(access, key);
    }

    fn remove(&mut self, key: u64) {
        if let Some(removed) = self.entries.remove(&key) {
            self.recency.remove(&removed.last_used);
            self.total_bytes -= removed.data.len();
        }
    }

    fn touch(&mut self) -> u64 {
        let access = self.next_access;
        self.next_access += 1;
        access
    }
}

/// Cache of converted image bytes, keyed by a hash of the source image
/// contents, its dimensions/color type and the requested image format.
///
/// Keeps at most 10 MiB of converted images and evicts least recently used
/// entries when the limit is exceeded.
pub(crate) static IMAGE_CONVERSION_CACHE: LazyLock<Mutex<ImageConversionCache>> =
    LazyLock::new(|| Mutex::new(ImageConversionCache::default()));
