//! Path normalisation and the policy that decides which paths are tracked.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// `storage` holds SQLite databases and uploaded files in a Rails app. Like
/// any database, its contents are not a traced input.
pub const DEFAULT_IGNORES: &[&str] = &["tmp", "log", "coverage", "storage", ".lazy-rspec", ".git"];

/// Turn an absolute path into one with no `.`, `..` or repeated slashes.
///
/// `..` is resolved against the real directory when the prefix before it
/// passes through a symlink, which is what the kernel does. Other symlinks
/// are left in place: a path's state is hashed by following them.
pub fn normalize(abs: &[u8]) -> Vec<u8> {
    let mut stack: Vec<Vec<u8>> = Vec::new();
    for comp in abs.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                if stack.is_empty() {
                    continue;
                }
                let joined = join(&stack);
                if let Ok(real) = std::fs::canonicalize(OsStr::from_bytes(&joined)) {
                    if real.as_os_str().as_bytes() != joined.as_slice() {
                        stack = real
                            .as_os_str()
                            .as_bytes()
                            .split(|&b| b == b'/')
                            .filter(|c| !c.is_empty())
                            .map(|c| c.to_vec())
                            .collect();
                    }
                }
                stack.pop();
            }
            c => stack.push(c.to_vec()),
        }
    }
    join(&stack)
}

fn join(stack: &[Vec<u8>]) -> Vec<u8> {
    if stack.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::new();
    for c in stack {
        out.push(b'/');
        out.extend_from_slice(c);
    }
    out
}

pub struct Policy {
    /// Canonical project root.
    pub root: PathBuf,
    /// Every spelling of the root a traced process might use, for example a
    /// symlinked `$PWD` as well as its canonical form.
    spellings: Vec<Vec<u8>>,
    ignores: Vec<Vec<u8>>,
    /// Directories whose code is loaded on demand by constant name. See
    /// `is_autoload_dir`.
    autoload_dirs: Vec<Vec<u8>>,
}

impl Policy {
    pub fn new(
        root: &Path,
        ignores: Vec<Vec<u8>>,
        autoload_dirs: Vec<Vec<u8>>,
    ) -> std::io::Result<Policy> {
        let canonical = std::fs::canonicalize(root)?;
        let mut spellings = vec![canonical.as_os_str().as_bytes().to_vec()];
        let mut add = |p: &Path| {
            if p.is_absolute() && std::fs::canonicalize(p).ok().as_deref() == Some(&canonical) {
                let s = normalize_lexical(p.as_os_str().as_bytes());
                if !spellings.contains(&s) {
                    spellings.push(s);
                }
            }
        };
        add(root);
        if let Some(pwd) = std::env::var_os("PWD") {
            add(Path::new(&pwd));
        }
        Ok(Policy { root: canonical, spellings, ignores, autoload_dirs })
    }

    /// Project-relative form of a normalised absolute path. `None` when the
    /// path is outside the project. The root itself is `.`.
    pub fn relativize(&self, abs: &[u8]) -> Option<Vec<u8>> {
        for root in &self.spellings {
            if abs == root.as_slice() {
                return Some(b".".to_vec());
            }
            if abs.len() > root.len() && abs.starts_with(root) && abs[root.len()] == b'/' {
                return Some(abs[root.len() + 1..].to_vec());
            }
            if root.as_slice() == b"/" && abs.len() > 1 {
                return Some(abs[1..].to_vec());
            }
        }
        None
    }

    /// True if an absolute path, as written by the traced process, cannot
    /// refer into the project: it has no `..` to climb with and does not
    /// start with any spelling of the root.
    pub fn surely_outside(&self, raw: &[u8]) -> bool {
        if raw.windows(2).any(|w| w == b"..") {
            return false;
        }
        !self.spellings.iter().any(|root| {
            raw.starts_with(root) && (raw.len() == root.len() || raw[root.len()] == b'/' || root.as_slice() == b"/")
        })
    }

    pub fn is_ignored(&self, rel: &[u8]) -> bool {
        self.ignores.iter().any(|dir| at_or_under(rel, dir))
    }

    /// True for a directory an autoloader scans. Zeitwerk lists these while
    /// the app boots, to map file names to constants, so their listings
    /// would put "a file was added under app/" into every spec's inputs.
    /// Listings of these directories are therefore not tracked; each file a
    /// spec actually loads is still tracked on its own.
    pub fn is_autoload_dir(&self, rel: &[u8]) -> bool {
        self.autoload_dirs.iter().any(|dir| at_or_under(rel, dir))
    }

    pub fn absolute(&self, rel: &[u8]) -> PathBuf {
        if rel == b"." {
            self.root.clone()
        } else {
            self.root.join(OsStr::from_bytes(rel))
        }
    }
}

fn at_or_under(rel: &[u8], dir: &[u8]) -> bool {
    rel == dir || (rel.len() > dir.len() && rel.starts_with(dir) && rel[dir.len()] == b'/')
}

/// `normalize` without touching the filesystem.
fn normalize_lexical(abs: &[u8]) -> Vec<u8> {
    let mut stack: Vec<Vec<u8>> = Vec::new();
    for comp in abs.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                stack.pop();
            }
            c => stack.push(c.to_vec()),
        }
    }
    join(&stack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dots_and_slashes() {
        assert_eq!(normalize(b"/a//b/./c"), b"/a/b/c");
        assert_eq!(normalize(b"/nonexistent-xyz/b/../c"), b"/nonexistent-xyz/c");
        assert_eq!(normalize(b"/.."), b"/");
        assert_eq!(normalize(b"/"), b"/");
    }

    #[test]
    fn dotdot_follows_symlinked_directories() {
        let base = std::env::temp_dir().join(format!("lazy-rspec-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(base.join("real/inner"), base.join("link")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let input = format!("{}/link/../x", base.display());
        let expect = format!("{}/real/x", base.display());
        assert_eq!(normalize(input.as_bytes()), expect.as_bytes());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn relativizes_and_ignores() {
        let root = std::env::temp_dir();
        let p = Policy::new(&root, vec![b"tmp".to_vec()], vec![b"app".to_vec()]).unwrap();
        assert!(p.is_autoload_dir(b"app") && p.is_autoload_dir(b"app/models"));
        assert!(!p.is_autoload_dir(b"application") && !p.is_autoload_dir(b"config"));
        let r = p.root.as_os_str().as_bytes().to_vec();
        assert_eq!(p.relativize(&r), Some(b".".to_vec()));
        assert_eq!(p.relativize(&[&r[..], b"/a/b"].concat()), Some(b"a/b".to_vec()));
        assert_eq!(p.relativize(&[&r[..], b"x"].concat()), None);
        assert!(p.surely_outside(b"/usr/lib/ruby/3.3.0/set.rb"));
        assert!(!p.surely_outside(&[&r[..], b"/a/b"].concat()));
        assert!(!p.surely_outside(&r));
        assert!(!p.surely_outside(b"/usr/lib/../somewhere"), "`..` needs full resolution");
        assert!(p.surely_outside(&[&r[..], b"-sibling/a"].concat()));
        assert!(p.is_ignored(b"tmp"));
        assert!(p.is_ignored(b"tmp/cache/x"));
        assert!(!p.is_ignored(b"tmpfile"));
    }
}
