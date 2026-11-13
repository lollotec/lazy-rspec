//! The result cache's storage interface and its filesystem backend.
//!
//! Records are immutable and addressed by content-derived keys. There is no
//! update and no delete in normal operation, so concurrent runs, or stores
//! copied together from several machines, merge by set union without locks.
//! Deletion happens only in pruning, and `touch` only records that a record
//! is still in use so pruning can tell.
//!
//! The operations map directly onto object stores (S3: conditional
//! PutObject, GetObject, ListObjectsV2 with a delimiter, DeleteObject, and a
//! lifecycle rule in place of touch and prune) and key-value stores
//! (DynamoDB: conditional PutItem, GetItem, Query, DeleteItem, and a TTL
//! attribute refreshed by touch).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

pub trait Store {
    /// Write `bytes` under `key` unless the key already exists. Returns
    /// whether this call wrote it.
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool>;

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>>;

    /// Keys directly under `prefix`, most recently written or touched first
    /// where the backend knows.
    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>>;

    /// Note that a record was just used. Best effort.
    fn touch(&self, key: &str) -> io::Result<()>;

    fn delete(&self, key: &str) -> io::Result<()>;

    /// Store a record copied from another store, keeping the time it was
    /// last used there where the backend can. Otherwise as `put_if_absent`.
    fn put_copy(&self, key: &str, bytes: &[u8], _used: Option<SystemTime>) -> io::Result<bool> {
        self.put_if_absent(key, bytes)
    }

    /// Called with prefixes whose records did not answer a lookup, so a
    /// store that mirrors a remote one can bring them up to date in one
    /// batch. Returns whether anything new arrived. Stores that are their
    /// own source of truth have nothing to do.
    fn prefetch(&self, _prefixes: &[String]) -> bool {
        false
    }
}

pub struct Listed {
    pub key: String,
    /// When the record was last written or touched, if the backend knows.
    pub used: Option<SystemTime>,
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
        self.put_copy(key, bytes, None)
    }

    fn put_copy(&self, key: &str, bytes: &[u8], used: Option<SystemTime>) -> io::Result<bool> {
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
        if let Some(used) = used {
            // Set before the record becomes visible under its key.
            let _ = f.set_modified(used);
        }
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

    fn touch(&self, key: &str) -> io::Result<()> {
        std::fs::File::options().append(true).open(self.dir.join(key))?.set_modified(SystemTime::now())
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let path = self.dir.join(key);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Tidy up a directory this emptied; it fails harmlessly otherwise.
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        Ok(())
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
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
        Ok(found.into_iter().map(|(used, key)| Listed { key, used }).collect())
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
        let mut keys: Vec<String> = store.list("traces/k").unwrap().into_iter().map(|l| l.key).collect();
        keys.sort();
        assert_eq!(keys, vec!["traces/k/a", "traces/k/b"]);

        // Touching moves a record to the front; deleting removes it.
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        for name in ["a", "b"] {
            std::fs::File::options()
                .append(true)
                .open(dir.join("traces/k").join(name))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        store.touch("traces/k/b").unwrap();
        assert_eq!(store.list("traces/k").unwrap()[0].key, "traces/k/b");
        store.delete("traces/k/b").unwrap();
        store.delete("traces/k/b").unwrap();
        assert_eq!(store.list("traces/k").unwrap().len(), 1);
        store.delete("traces/k/a").unwrap();
        assert!(!dir.join("traces/k").exists(), "an emptied directory is removed");

        // A copied record keeps the time it was last used elsewhere.
        assert!(store.put_copy("traces/k/copied", b"c", Some(old)).unwrap());
        assert_eq!(store.list("traces/k").unwrap()[0].used, Some(old));
        assert!(std::fs::read_dir(dir.join("tmp")).unwrap().next().is_none(), "no temp files left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
