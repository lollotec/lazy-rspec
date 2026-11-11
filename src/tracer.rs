//! The supervisor loop: receive seccomp notifications, work out which path
//! each one names and which scope it belongs to, and snapshot path states
//! when a scope ends.
//!
//! A scope is a labelled set of processes, in practice one spec file. A
//! process opens a scope for itself and its descendants by probing the marker
//! path `/.lazy-rspec/mark/begin/<label>`, and any process closes it by
//! probing `/.lazy-rspec/mark/end/<label>`. The markers travel through the
//! same notification stream as real file accesses, so they are ordered with
//! respect to them. Everything outside a labelled scope belongs to the root
//! scope, whose label is empty. Probing `/.lazy-rspec/mark/prelude-end`
//! closes the root scope early; later root accesses are not recorded.

use crate::paths::{normalize, Policy};
use crate::seccomp::{self, Access as SyscallAccess, Notif, Traced};
use crate::state::{hex, set_hash, state_of, Access, State};
use crate::statcache::StatCache;
use std::collections::HashMap;
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub const MARK_PREFIX: &[u8] = b"/.lazy-rspec/mark/";

pub const F_PROBE: u8 = 1;
pub const F_READ: u8 = 2;
pub const F_WRITE: u8 = 4;
pub const F_EXEC: u8 = 8;
/// Opened with O_DIRECTORY: its entries may be read, its contents may not.
pub const F_LIST: u8 = 16;

const ROOT_SCOPE: u32 = 0;
const MAX_TASKS: usize = 4096;
const PATH_MAX: usize = 4096;

#[derive(Default)]
pub struct Stats {
    pub notifications: u64,
    pub recorded: u64,
    pub outside_root: u64,
    pub ignored: u64,
    /// Accesses by the root scope after it was closed by `prelude-end`.
    pub after_prelude: u64,
    /// Notifications whose path could not be read or resolved. Each one is a
    /// dependency the trace may be missing.
    pub unreadable: u64,
}

struct Task {
    /// `/proc/<tid>`, held open. Lookups through it fail once the task is
    /// gone, even if the tid is reused, which makes cached entries safe.
    procfd: OwnedFd,
    tgid: i32,
    scope: u32,
}

struct Scope {
    label: Vec<u8>,
    paths: HashMap<Vec<u8>, u8>,
}

pub struct Tracer<'a, W: Write> {
    listener: RawFd,
    policy: &'a Policy,
    cache: &'a mut StatCache,
    out: W,
    syscalls: HashMap<i64, Traced>,
    tasks: HashMap<i32, Task>,
    /// Process that opened each scope, by tgid.
    scope_roots: HashMap<i32, u32>,
    scopes: HashMap<u32, Scope>,
    /// Labelled scopes still open, oldest first.
    open: Vec<u32>,
    next_scope: u32,
    pub stats: Stats,
}

impl<'a, W: Write> Tracer<'a, W> {
    pub fn new(listener: RawFd, policy: &'a Policy, cache: &'a mut StatCache, out: W) -> Self {
        let mut scopes = HashMap::new();
        scopes.insert(ROOT_SCOPE, Scope { label: Vec::new(), paths: HashMap::new() });
        Tracer {
            listener,
            policy,
            cache,
            out,
            syscalls: seccomp::traced_syscalls().into_iter().map(|s| (s.nr as i64, s)).collect(),
            tasks: HashMap::new(),
            scope_roots: HashMap::new(),
            scopes,
            open: Vec::new(),
            next_scope: 1,
            stats: Stats::default(),
        }
    }

    /// Serve notifications until every traced process has exited. `on_idle`
    /// runs whenever the wait is interrupted by a signal; the caller uses it
    /// to reap the child.
    pub fn run(&mut self, mut on_idle: impl FnMut()) -> io::Result<()> {
        writeln!(self.out, "lazy-rspec-trace\t1")?;
        loop {
            let mut pfd = libc::pollfd { fd: self.listener, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, -1) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    on_idle();
                    continue;
                }
                return Err(e);
            }
            if pfd.revents & libc::POLLIN != 0 {
                match seccomp::recv(self.listener) {
                    Ok(n) => {
                        self.stats.notifications += 1;
                        self.handle(&n)?;
                        // ENOENT here means the task died meanwhile.
                        let _ = seccomp::send_continue(self.listener, n.id);
                    }
                    Err(e) => match e.raw_os_error() {
                        // Interrupted, or the notifying task was killed
                        // between poll and recv.
                        Some(libc::EINTR) => on_idle(),
                        Some(libc::ENOENT) => {}
                        _ => return Err(e),
                    },
                }
            } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
        }
        self.finish()
    }

    fn handle(&mut self, n: &Notif) -> io::Result<()> {
        let Some(spec) = self.syscalls.get(&(n.data.nr as i64)).copied() else {
            return Ok(());
        };
        let tid = n.pid as i32;
        let args = n.data.args;
        let Some(raw) = (if tid > 0 { read_cstr(tid, args[spec.path]) } else { None }) else {
            self.stats.unreadable += 1;
            return Ok(());
        };
        if raw.is_empty() {
            return Ok(()); // AT_EMPTY_PATH: the call names an fd, not a path
        }
        if let Some(mark) = raw.strip_prefix(MARK_PREFIX) {
            return self.handle_mark(n, mark);
        }
        let flag = match spec.access {
            SyscallAccess::Probe => F_PROBE,
            SyscallAccess::Exec => F_EXEC,
            SyscallAccess::Create => F_WRITE,
            SyscallAccess::OpenFlags(i) => match open_flag(args[i]) {
                Some(f) => f,
                None => return Ok(()),
            },
            SyscallAccess::OpenHow(i) => match read_u64(tid, args[i]).and_then(open_flag) {
                Some(f) => f,
                None => return Ok(()),
            },
        };
        let Some((procfd, scope)) = self.task(n) else {
            self.stats.unreadable += 1;
            return Ok(());
        };
        let abs = if raw[0] == b'/' {
            raw
        } else {
            let base = match spec.dirfd.map(|i| args[i] as i32) {
                None | Some(libc::AT_FDCWD) => readlink_at(procfd, "cwd"),
                Some(fd) => readlink_at(procfd, &format!("fd/{fd}")),
            };
            match base {
                Some(mut b) if b.first() == Some(&b'/') => {
                    b.push(b'/');
                    b.extend_from_slice(&raw);
                    b
                }
                _ => {
                    self.stats.unreadable += 1;
                    return Ok(());
                }
            }
        };
        let Some(rel) = self.policy.relativize(&normalize(&abs)) else {
            self.stats.outside_root += 1;
            return Ok(());
        };
        if self.policy.is_ignored(&rel) {
            self.stats.ignored += 1;
            return Ok(());
        }
        match self.scopes.get_mut(&scope) {
            Some(s) => {
                self.stats.recorded += 1;
                *s.paths.entry(rel).or_insert(0) |= flag;
            }
            None => self.stats.after_prelude += 1,
        }
        Ok(())
    }

    fn handle_mark(&mut self, n: &Notif, mark: &[u8]) -> io::Result<()> {
        if let Some(label) = mark.strip_prefix(b"begin/") {
            let Some(tgid) = self.task(n).map(|_| self.tasks[&(n.pid as i32)].tgid) else {
                self.stats.unreadable += 1;
                return Ok(());
            };
            let id = self.next_scope;
            self.next_scope += 1;
            self.scopes.insert(id, Scope { label: label.to_vec(), paths: HashMap::new() });
            self.scope_roots.insert(tgid, id);
            self.open.push(id);
            for t in self.tasks.values_mut().filter(|t| t.tgid == tgid) {
                t.scope = id;
            }
        } else if mark == b"prelude-end" {
            // Boot is over. What the root process reads from here on, such
            // as source lines for a failure message, is not an input to any
            // spec, so the root scope is snapshotted now and then dropped.
            self.close_scope(ROOT_SCOPE)?;
        } else if let Some(label) = mark.strip_prefix(b"end/") {
            let found = self.open.iter().rposition(|id| self.scopes[id].label == label);
            if let Some(pos) = found {
                let id = self.open.remove(pos);
                self.close_scope(id)?;
            }
        }
        Ok(())
    }

    /// Look up or create the entry for the notifying task, and confirm it is
    /// still the task blocked in this notification. Returns its /proc fd and
    /// scope.
    fn task(&mut self, n: &Notif) -> Option<(RawFd, u32)> {
        let tid = n.pid as i32;
        if let Some(t) = self.tasks.get(&tid) {
            if exists_at(t.procfd.as_raw_fd(), "stat") {
                return Some((t.procfd.as_raw_fd(), t.scope));
            }
            self.tasks.remove(&tid);
        }
        if self.tasks.len() >= MAX_TASKS {
            self.tasks.retain(|_, t| exists_at(t.procfd.as_raw_fd(), "stat"));
        }
        let procfd = open_path(&format!("/proc/{tid}"))?;
        // The task is still blocked in this notification, so the directory
        // just opened cannot belong to a later reuse of the tid.
        if !seccomp::id_valid(self.listener, n.id) {
            return None;
        }
        let (tgid, ppid) = read_ids_at(procfd.as_raw_fd())?;
        let scope = self.scope_for(tgid, ppid);
        let raw = procfd.as_raw_fd();
        self.tasks.insert(tid, Task { procfd, tgid, scope });
        Some((raw, scope))
    }

    /// Scope of a process seen for the first time: its own if it opened one,
    /// otherwise the nearest ancestor's.
    fn scope_for(&self, tgid: i32, ppid: i32) -> u32 {
        if let Some(&s) = self.scope_roots.get(&tgid) {
            return s;
        }
        if let Some(t) = self.tasks.get(&tgid) {
            return t.scope;
        }
        let mut pid = ppid;
        for _ in 0..64 {
            if pid <= 1 {
                break;
            }
            if let Some(&s) = self.scope_roots.get(&pid) {
                return s;
            }
            if let Some(t) = self.tasks.get(&pid) {
                return t.scope;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/status")).ok().and_then(|s| parse_ids(&s)) {
                Some((_, parent)) => pid = parent,
                None => break,
            }
        }
        // An orphan whose ancestry is gone. Runs are serial, so it most
        // likely belongs to the scope that is open right now.
        self.open.last().copied().unwrap_or(ROOT_SCOPE)
    }

    fn close_scope(&mut self, id: u32) -> io::Result<()> {
        let Some(scope) = self.scopes.remove(&id) else {
            return Ok(());
        };
        self.scope_roots.retain(|_, s| *s != id);
        self.tasks.retain(|_, t| t.scope != id);

        let mut paths: Vec<(Vec<u8>, u8)> = scope.paths.into_iter().collect();
        paths.sort();
        let mut inputs: Vec<(Vec<u8>, State)> = Vec::new();
        let mut flags: Vec<u8> = Vec::new();
        let mut outputs: Vec<Vec<u8>> = Vec::new();
        for (path, f) in paths {
            if f & F_WRITE != 0 {
                outputs.push(path);
                continue;
            }
            let access = Access {
                contents: f & (F_READ | F_EXEC) != 0,
                listing: f & (F_READ | F_LIST) != 0,
            };
            let state = state_of(self.policy, self.cache, &path, access);
            inputs.push((path, state));
            flags.push(f);
        }
        let out = &mut self.out;
        out.write_all(b"S\t")?;
        out.write_all(&escape(&scope.label))?;
        writeln!(out, "\t{}\t{}", hex(&set_hash(&inputs)), inputs.len())?;
        for ((path, state), f) in inputs.iter().zip(&flags) {
            write!(out, "P\t{}\t{}\t{}\t", state.kind.name(), hex(&state.digest), flag_letters(*f))?;
            out.write_all(&escape(path))?;
            out.write_all(b"\n")?;
        }
        for path in &outputs {
            out.write_all(b"O\t")?;
            out.write_all(&escape(path))?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        for id in std::mem::take(&mut self.open) {
            self.close_scope(id)?;
        }
        self.close_scope(ROOT_SCOPE)?;
        self.out.flush()
    }
}

/// Classify open(2) flags. `None` means the call does not name a path worth
/// recording (an anonymous O_TMPFILE).
fn open_flag(flags: u64) -> Option<u8> {
    let flags = flags as i32;
    if flags & libc::O_TMPFILE == libc::O_TMPFILE {
        return None;
    }
    if flags & libc::O_ACCMODE != libc::O_RDONLY || flags & (libc::O_CREAT | libc::O_TRUNC) != 0 {
        return Some(F_WRITE);
    }
    if flags & libc::O_PATH != 0 {
        return Some(F_PROBE);
    }
    // Ruby's glob opens every entry with O_DIRECTORY to find out whether it
    // is a directory. On a regular file that fails and reveals nothing about
    // the contents.
    if flags & libc::O_DIRECTORY != 0 {
        return Some(F_LIST);
    }
    Some(F_READ)
}

fn flag_letters(f: u8) -> String {
    let mut s = String::new();
    for (bit, c) in [(F_READ, 'r'), (F_LIST, 'l'), (F_PROBE, 'p'), (F_EXEC, 'x')] {
        if f & bit != 0 {
            s.push(c);
        }
    }
    s
}

/// Escape a path or label for the tab-separated report.
pub fn escape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(b),
        }
    }
    out
}

fn read_remote(tid: i32, addr: u64, buf: &mut [u8]) -> Option<usize> {
    let local = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let remote = libc::iovec { iov_base: addr as *mut libc::c_void, iov_len: buf.len() };
    // SAFETY: `local` describes a live, writable buffer of the stated size.
    let n = unsafe { libc::process_vm_readv(tid, &local, 1, &remote, 1, 0) };
    if n <= 0 {
        None
    } else {
        Some(n as usize)
    }
}

/// Read a NUL-terminated string from the tracee, one page at a time so a
/// string that ends just before an unmapped page is still readable.
fn read_cstr(tid: i32, addr: u64) -> Option<Vec<u8>> {
    if addr == 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut addr = addr;
    let mut buf = [0u8; 4096];
    while out.len() < PATH_MAX {
        let chunk = (4096 - (addr % 4096) as usize).min(PATH_MAX - out.len());
        let n = read_remote(tid, addr, &mut buf[..chunk])?;
        if let Some(end) = buf[..n].iter().position(|&b| b == 0) {
            out.extend_from_slice(&buf[..end]);
            return Some(out);
        }
        out.extend_from_slice(&buf[..n]);
        addr += n as u64;
    }
    None
}

fn read_u64(tid: i32, addr: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    (read_remote(tid, addr, &mut buf)? == 8).then(|| u64::from_ne_bytes(buf))
}

fn open_path(path: &str) -> Option<OwnedFd> {
    let c = CString::new(path).ok()?;
    // SAFETY: valid C string; the returned fd is owned by the caller.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn exists_at(dirfd: RawFd, name: &str) -> bool {
    let Ok(c) = CString::new(name) else { return false };
    // SAFETY: valid fd and C string.
    unsafe { libc::faccessat(dirfd, c.as_ptr(), libc::F_OK, 0) == 0 }
}

fn readlink_at(dirfd: RawFd, name: &str) -> Option<Vec<u8>> {
    let c = CString::new(name).ok()?;
    let mut buf = vec![0u8; PATH_MAX];
    // SAFETY: `buf` is writable for its full length.
    let n = unsafe { libc::readlinkat(dirfd, c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 || n as usize >= buf.len() {
        return None;
    }
    buf.truncate(n as usize);
    Some(buf)
}

/// (tgid, ppid) of the task whose /proc directory is `procfd`.
fn read_ids_at(procfd: RawFd) -> Option<(i32, i32)> {
    let c = CString::new("status").ok()?;
    // SAFETY: valid fd and C string; the new fd is wrapped immediately.
    let fd = unsafe { libc::openat(procfd, c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    parse_ids(&s)
}

fn parse_ids(status: &str) -> Option<(i32, i32)> {
    let field = |name: &str| {
        status.lines().find_map(|l| l.strip_prefix(name)).and_then(|v| v.trim().parse::<i32>().ok())
    };
    Some((field("Tgid:")?, field("PPid:")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_open_flags() {
        assert_eq!(open_flag(libc::O_RDONLY as u64), Some(F_READ));
        assert_eq!(open_flag((libc::O_RDONLY | libc::O_DIRECTORY) as u64), Some(F_LIST));
        assert_eq!(open_flag(libc::O_WRONLY as u64), Some(F_WRITE));
        assert_eq!(open_flag((libc::O_RDONLY | libc::O_CREAT) as u64), Some(F_WRITE));
        assert_eq!(open_flag(libc::O_PATH as u64), Some(F_PROBE));
        assert_eq!(open_flag((libc::O_TMPFILE | libc::O_RDWR) as u64), None);
    }

    #[test]
    fn parses_proc_status() {
        let s = "Name:\truby\nTgid:\t42\nPid:\t43\nPPid:\t7\n";
        assert_eq!(parse_ids(s), Some((42, 7)));
    }

    #[test]
    fn reads_strings_from_a_process() {
        let s = CString::new("spec/models/user_spec.rb").unwrap();
        let got = read_cstr(std::process::id() as i32, s.as_ptr() as u64).unwrap();
        assert_eq!(got, s.as_bytes());
    }
}
