//! Path normalisation and the policy that decides which paths are tracked.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_IGNORES: &[&str] = &["tmp", "log", "coverage", ".lazy-rspec", ".git"];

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
}

impl Policy {
    pub fn new(root: &Path, ignores: Vec<Vec<u8>>) -> std::io::Result<Policy> {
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
        Ok(Policy { root: canonical, spellings, ignores })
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

    pub fn is_ignored(&self, rel: &[u8]) -> bool {
        self.ignores.iter().any(|ign| {
            rel == ign.as_slice()
                || (rel.len() > ign.len() && rel.starts_with(ign) && rel[ign.len()] == b'/')
        })
    }

    pub fn absolute(&self, rel: &[u8]) -> PathBuf {
        if rel == b"." {
            self.root.clone()
        } else {
            self.root.join(OsStr::from_bytes(rel))
        }
    }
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
        let p = Policy::new(&root, vec![b"tmp".to_vec()]).unwrap();
        let r = p.root.as_os_str().as_bytes().to_vec();
        assert_eq!(p.relativize(&r), Some(b".".to_vec()));
        assert_eq!(p.relativize(&[&r[..], b"/a/b"].concat()), Some(b"a/b".to_vec()));
        assert_eq!(p.relativize(&[&r[..], b"x"].concat()), None);
        assert!(p.is_ignored(b"tmp"));
        assert!(p.is_ignored(b"tmp/cache/x"));
        assert!(!p.is_ignored(b"tmpfile"));
    }
}
