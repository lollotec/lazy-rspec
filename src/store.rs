//! The result cache's storage interface and its filesystem backend.
//!
//! Records are immutable and addressed by content-derived keys. There is no
//! update and no delete in normal operation, so concurrent runs, or stores
//! copied together from several machines, merge by set union without locks.
//! The three operations map directly onto object stores (S3: conditional
//! PutObject, GetObject, ListObjectsV2) and key-value stores (DynamoDB:
//! conditional PutItem, GetItem, Query).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub trait Store {
    /// Write `bytes` under `key` unless the key already exists. Returns
    /// whether this call wrote it.
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool>;

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>>;

    /// Keys directly under `prefix`, newest first where the backend knows.
    fn list(&self, prefix: &str) -> io::Result<Vec<String>>;
}

pub struct FsStore {
    dir: PathBuf,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl FsStore {
    pub fn new(dir: &Path) -> FsStore {
        FsStore { dir: dir.to_path_buf() }
    }
}

impl Store for FsStore {
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool> {
        let dest = self.dir.join(key);
        if dest.exists() {
            return Ok(false);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_dir = self.dir.join("tmp");
        std::fs::create_dir_all(&tmp_dir)?;
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = tmp_dir.join(format!("{}-{n}", std::process::id()));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        // link() fails if the destination exists, so a complete record
        // appears atomically and an existing one is never replaced.
        let linked = std::fs::hard_link(&tmp, &dest);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.dir.join(key)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(self.dir.join(prefix)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry?;
            let modified = entry.metadata().and_then(|m| m.modified()).ok();
            if let Some(name) = entry.file_name().to_str() {
                found.push((modified, format!("{prefix}/{name}")));
            }
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(found.into_iter().map(|(_, key)| key).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_once_gets_and_lists() {
        let dir = std::env::temp_dir().join(format!("lazy-rspec-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsStore::new(&dir);

        assert_eq!(store.get("traces/k/a").unwrap(), None);
        assert!(store.list("traces/k").unwrap().is_empty());
        assert!(store.put_if_absent("traces/k/a", b"first").unwrap());
        assert!(!store.put_if_absent("traces/k/a", b"second").unwrap(), "existing key wins");
        assert_eq!(store.get("traces/k/a").unwrap().as_deref(), Some(&b"first"[..]));

        assert!(store.put_if_absent("traces/k/b", b"other").unwrap());
        let mut keys = store.list("traces/k").unwrap();
        keys.sort();
        assert_eq!(keys, vec!["traces/k/a", "traces/k/b"]);
        assert!(std::fs::read_dir(dir.join("tmp")).unwrap().next().is_none(), "no temp files left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
