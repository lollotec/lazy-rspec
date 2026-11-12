//! Reduce a path to a state hash: what a traced process would have observed
//! by consulting it.

use crate::paths::Policy;
use crate::statcache::{hash_file, now_ns, Stamp, StatCache};
use std::io;
use std::os::unix::ffi::OsStrExt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Absent = 0,
    File = 1,
    /// Regular file that was only checked for existence. Its contents were
    /// never read, so a change to them cannot affect the observer.
    FileExists = 2,
    /// Directory whose entries were read.
    DirListing = 3,
    /// Directory that was only checked for existence.
    DirExists = 4,
    /// Device, socket, FIFO: present, contents not hashed.
    Other = 5,
    /// Present but unreadable.
    Error = 6,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Absent => "absent",
            Kind::File => "file",
            Kind::FileExists => "file-exists",
            Kind::DirListing => "dir",
            Kind::DirExists => "dir-exists",
            Kind::Other => "other",
            Kind::Error => "error",
        }
    }

    /// Stable numeric form, used in hashes and stored records.
    pub fn tag(self) -> u8 {
        self as u8
    }

    pub fn from_tag(tag: u8) -> Option<Kind> {
        use Kind::*;
        [Absent, File, FileExists, DirListing, DirExists, Other, Error].into_iter().find(|k| k.tag() == tag)
    }

    /// The access that produces this kind of state, for re-checking a
    /// recorded path against the current tree.
    pub fn access(self) -> Access {
        Access { contents: self == Kind::File, listing: self == Kind::DirListing }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    pub kind: Kind,
    pub digest: [u8; 32],
}

impl State {
    fn bare(kind: Kind) -> State {
        State { kind, digest: [0; 32] }
    }
}

/// How much of a path a scope looked at, beyond its existence and type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Access {
    /// A regular file here may have had its contents read.
    pub contents: bool,
    /// A directory here may have had its entries read.
    pub listing: bool,
}

/// State of project-relative path `rel` as seen through `access`.
pub fn state_of(policy: &Policy, cache: &mut StatCache, rel: &[u8], access: Access) -> State {
    let abs = policy.absolute(rel);
    let lmeta = match std::fs::symlink_metadata(&abs) {
        Ok(m) => m,
        Err(e) => return State::bare(missing_or_error(&e)),
    };
    if !lmeta.file_type().is_symlink() {
        return state_of_target(policy, cache, rel, &lmeta, access);
    }
    // A symlink's state is its target string combined with the state of
    // whatever it resolves to.
    let target = std::fs::read_link(&abs).unwrap_or_default();
    let inner = match std::fs::metadata(&abs) {
        Ok(m) => state_of_target(policy, cache, rel, &m, access),
        Err(e) => State::bare(missing_or_error(&e)),
    };
    let mut h = blake3::Hasher::new();
    h.update(b"link\0");
    h.update(&(target.as_os_str().len() as u64).to_le_bytes());
    h.update(target.as_os_str().as_bytes());
    h.update(&[inner.kind.tag()]);
    h.update(&inner.digest);
    State { kind: inner.kind, digest: *h.finalize().as_bytes() }
}

fn missing_or_error(e: &io::Error) -> Kind {
    match e.raw_os_error() {
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => Kind::Absent,
        _ => Kind::Error,
    }
}

fn state_of_target(
    policy: &Policy,
    cache: &mut StatCache,
    rel: &[u8],
    meta: &std::fs::Metadata,
    access: Access,
) -> State {
    let abs = policy.absolute(rel);
    if meta.is_dir() {
        if !access.listing {
            return State::bare(Kind::DirExists);
        }
        return match hash_listing(policy, rel) {
            Ok(digest) => State { kind: Kind::DirListing, digest },
            Err(_) => State::bare(Kind::Error),
        };
    }
    if !meta.is_file() {
        return State::bare(Kind::Other);
    }
    if !access.contents {
        return State::bare(Kind::FileExists);
    }
    let stamp = Stamp::of(meta);
    if let Some(digest) = cache.lookup(rel, &stamp) {
        return State { kind: Kind::File, digest };
    }
    let started = now_ns();
    let digest = match hash_file(&abs) {
        Ok(d) => d,
        Err(_) => return State::bare(Kind::Error),
    };
    // Only cache when the file was not modified while it was being read.
    if let Ok(after) = std::fs::metadata(&abs) {
        if Stamp::of(&after) == stamp {
            cache.store(rel, stamp, digest, started);
        }
    }
    State { kind: Kind::File, digest }
}

/// Spec files are left out of directory listings. Which spec files exist is
/// not an input to any one of them, and each is tracked by its own contents.
/// Without this, anything that globs the spec directory while the suite
/// boots (rspec-rails does) would make adding a spec file re-run them all.
const SPEC_FILE_SUFFIX: &[u8] = b"_spec.rb";

/// Hash of a directory's sorted entry names, leaving out spec files and
/// ignored paths, so that, for example, creating `tmp/` does not change the
/// root's listing.
fn hash_listing(policy: &Policy, rel: &[u8]) -> io::Result<[u8; 32]> {
    let mut names: Vec<Vec<u8>> = Vec::new();
    for entry in std::fs::read_dir(policy.absolute(rel))? {
        let name = entry?.file_name().as_bytes().to_vec();
        let child = if rel == b"." { name.clone() } else { [rel, b"/", &name[..]].concat() };
        if !policy.is_ignored(&child) && !name.ends_with(SPEC_FILE_SUFFIX) {
            names.push(name);
        }
    }
    names.sort();
    let mut h = blake3::Hasher::new();
    for n in &names {
        h.update(&(n.len() as u64).to_le_bytes());
        h.update(n);
    }
    Ok(*h.finalize().as_bytes())
}

/// Hash of a set of (path, state) pairs. `entries` must be sorted by path.
pub fn set_hash(entries: &[(Vec<u8>, State)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    for (path, state) in entries {
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path);
        h.update(&[state.kind.tag()]);
        h.update(&state.digest);
    }
    *h.finalize().as_bytes()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
