use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct MruCache {
    counts: HashMap<String, usize>,
}

impl MruCache {
    fn file_path() -> PathBuf {
        dirs::cache_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
            .expect("Could not determine cache directory")
            .join("apicker")
            .join("mru.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::file_path()).unwrap_or_default()
    }

    /// Read the history. A missing file is an empty history; an unreadable or
    /// corrupt one is an error, so callers can avoid overwriting it.
    fn load_from(path: &Path) -> io::Result<Self> {
        match fs::read(path) {
            Ok(content) => Ok(serde_json::from_slice(&content)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Count one use of `key` in the history on disk.
    pub fn record(key: &str) -> io::Result<()> {
        Self::record_in(&Self::file_path(), key)
    }

    /// The lock keeps concurrent launches from dropping each other's update,
    /// and the rename keeps readers from ever seeing a half-written file.
    fn record_in(path: &Path, key: &str) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = File::create(path.with_extension("lock"))?;
        lock.lock()?;

        let mut cache = match Self::load_from(path) {
            Ok(cache) => cache,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(_) => {
                // Start over, but keep the damaged history for inspection.
                fs::rename(path, path.with_extension("json.corrupt"))?;
                Self::default()
            }
        };
        cache.increment(key);

        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, serde_json::to_vec(&cache)?)?;
        fs::rename(temporary, path)
    }

    pub fn increment(&mut self, key: &str) {
        *self.counts.entry(key.to_string()).or_insert(0) += 1;
    }

    pub fn get(&self, key: &str) -> usize {
        self.counts.get(key).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("apicker-mru-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("mru.json")
    }

    #[test]
    fn concurrent_records_are_all_counted() {
        let path = fixture("concurrent");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..10 {
                        MruCache::record_in(&path, "app").unwrap();
                    }
                });
            }
        });
        assert_eq!(MruCache::load_from(&path).unwrap().get("app"), 80);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn corrupt_history_is_set_aside() {
        let path = fixture("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\"counts\":{\"app\":").unwrap();

        MruCache::record_in(&path, "app").unwrap();
        assert_eq!(MruCache::load_from(&path).unwrap().get("app"), 1);
        assert!(path.with_extension("json.corrupt").exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
