//! Local cache of file content hashes keyed on stat data, so unchanged files
//! are not re-read. It is an optimisation only: it is never shared between
//! machines and losing it costs nothing but time.

use std::collections::HashMap;
use std::fs::Metadata;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"LRSTAT1\n";

/// A file modified within this window of being hashed could be modified
/// again without its timestamp changing, so its entry is never trusted.
/// Two seconds covers the coarsest common timestamp granularity.
const RACY_WINDOW_NS: i64 = 2_000_000_000;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl Stamp {
    pub fn of(m: &Metadata) -> Stamp {
        Stamp {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
            ctime_ns: m.ctime().saturating_mul(1_000_000_000).saturating_add(m.ctime_nsec()),
        }
    }

    fn racy_at(&self, hashed_at_ns: i64) -> bool {
        self.mtime_ns.max(self.ctime_ns).saturating_add(RACY_WINDOW_NS) > hashed_at_ns
    }
}

pub fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

/// Stamp and content hash, by project-relative path.
type Entries = HashMap<Vec<u8>, (Stamp, [u8; 32])>;

#[derive(Default)]
pub struct StatCache {
    entries: Entries,
    dirty: bool,
    pub hits: u64,
    pub misses: u64,
}

impl StatCache {
    pub fn load(path: &Path) -> StatCache {
        let mut cache = StatCache::default();
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(entries) = parse(&bytes) {
                cache.entries = entries;
            }
        }
        cache
    }

    pub fn lookup(&mut self, key: &[u8], stamp: &Stamp) -> Option<[u8; 32]> {
        match self.entries.get(key) {
            Some((s, h)) if s == stamp => {
                self.hits += 1;
                Some(*h)
            }
            _ => {
                self.misses += 1;
                None
            }
        }
    }

    /// Remember `hash` for `key`. `hashed_at_ns` is the wall-clock time taken
    /// before the file was read.
    pub fn store(&mut self, key: &[u8], stamp: Stamp, hash: [u8; 32], hashed_at_ns: i64) {
        if stamp.racy_at(hashed_at_ns) {
            if self.entries.remove(key).is_some() {
                self.dirty = true;
            }
            return;
        }
        self.entries.insert(key.to_vec(), (stamp, hash));
        self.dirty = true;
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let mut out = Vec::with_capacity(64 * self.entries.len() + 8);
        out.extend_from_slice(MAGIC);
        for (key, (s, h)) in &self.entries {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
            for v in [s.dev, s.ino, s.size] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for v in [s.mtime_ns, s.ctime_ns] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(h);
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&out)?;
        drop(f);
        std::fs::rename(&tmp, path)
    }
}

fn parse(bytes: &[u8]) -> Option<Entries> {
    let mut r = bytes.strip_prefix(MAGIC.as_slice())?;
    let mut entries = HashMap::new();
    while !r.is_empty() {
        let len = u32::from_le_bytes(take(&mut r, 4)?.try_into().ok()?) as usize;
        let key = take(&mut r, len)?.to_vec();
        let mut u = [0u64; 3];
        for v in &mut u {
            *v = u64::from_le_bytes(take(&mut r, 8)?.try_into().ok()?);
        }
        let mut i = [0i64; 2];
        for v in &mut i {
            *v = i64::from_le_bytes(take(&mut r, 8)?.try_into().ok()?);
        }
        let hash: [u8; 32] = take(&mut r, 32)?.try_into().ok()?;
        let stamp = Stamp { dev: u[0], ino: u[1], size: u[2], mtime_ns: i[0], ctime_ns: i[1] };
        entries.insert(key, (stamp, hash));
    }
    Some(entries)
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n {
        return None;
    }
    let (head, tail) = r.split_at(n);
    *r = tail;
    Some(head)
}

/// BLAKE3 of a file's contents.
pub fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(mtime_ns: i64) -> Stamp {
        Stamp { dev: 1, ino: 2, size: 3, mtime_ns, ctime_ns: mtime_ns }
    }

    #[test]
    fn trusts_only_entries_hashed_well_after_modification() {
        let mut c = StatCache::default();
        let t = 10_000_000_000;
        c.store(b"old", stamp(t), [1; 32], t + RACY_WINDOW_NS);
        c.store(b"racy", stamp(t), [2; 32], t + RACY_WINDOW_NS - 1);
        assert_eq!(c.lookup(b"old", &stamp(t)), Some([1; 32]));
        assert_eq!(c.lookup(b"racy", &stamp(t)), None);
        assert_eq!(c.lookup(b"old", &stamp(t + 1)), None, "changed mtime invalidates");
    }

    #[test]
    fn round_trips_through_disk_and_rejects_garbage() {
        let dir = std::env::temp_dir().join(format!("lazy-rspec-sc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("statcache");
        let mut c = StatCache::default();
        c.store(b"a/b.rb", stamp(5), [7; 32], 5 + RACY_WINDOW_NS);
        c.save(&file).unwrap();
        let mut loaded = StatCache::load(&file);
        assert_eq!(loaded.lookup(b"a/b.rb", &stamp(5)), Some([7; 32]));

        let mut bytes = std::fs::read(&file).unwrap();
        bytes.truncate(bytes.len() - 3);
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(StatCache::load(&file).lookup(b"a/b.rb", &stamp(5)), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
