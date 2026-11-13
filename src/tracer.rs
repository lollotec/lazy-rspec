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
use crate::statcache::StatCache;
use crate::state::{state_of, Access, Kind, State};
use std::collections::HashMap;
use std::ffi::CString;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub const MARK_PREFIX: &[u8] = b"/.lazy-rspec/mark/";

pub const F_PROBE: u8 = 1;
pub const F_READ: u8 = 2;
pub const F_WRITE: u8 = 4;
pub const F_EXEC: u8 = 8;
/// Opened with O_DIRECTORY: its entries may be read, its contents may not.
pub const F_LIST: u8 = 16;
/// The contents were read before the scope first wrote to the path, so the
/// scope depends on what was there beforehand.
pub const F_READ_FIRST: u8 = 32;

const ROOT_SCOPE: u32 = 0;
const MAX_TASKS: usize = 4096;
const PATH_MAX: usize = 4096;

#[derive(Default)]
pub struct Stats {
    pub notifications: u64,
    pub recorded: u64,
    pub outside_root: u64,
    pub ignored: u64,
    /// Root-scope accesses made while it was paused or after `prelude-end`.
    pub root_unrecorded: u64,
    /// Notifications whose path could not be read or resolved. Each one is a
    /// dependency the trace may be missing.
    pub unreadable: u64,
    /// Times the kernel signalled the end of tracing while the command was
    /// still running.
    pub false_hangups: u64,
    /// What poll reported the last time that happened.
    pub false_hangup_events: i16,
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
    /// Access flags and the time of first access, per path.
    paths: HashMap<Vec<u8>, (u8, i64)>,
}

impl Scope {
    fn new(label: Vec<u8>) -> Scope {
        Scope { label, paths: HashMap::new() }
    }
}

/// What the tracer and its sink need to hash paths.
pub struct Ctx<'a> {
    pub policy: &'a Policy,
    pub cache: &'a mut StatCache,
}

pub struct Input {
    pub path: Vec<u8>,
    pub state: State,
    pub flags: u8,
}

/// A closed scope: every path it consulted, with the state found at close.
pub struct ScopeReport {
    /// Empty for the root scope.
    pub label: Vec<u8>,
    /// Sorted by path.
    pub inputs: Vec<Input>,
    pub outputs: Vec<Vec<u8>>,
    /// Inputs that changed on disk after the scope first looked at them. The
    /// recorded state may then differ from what the scope actually saw, so
    /// such a report must not be used to justify skipping work.
    pub unstable: Vec<Vec<u8>>,
}

/// Receives closed scopes and any marker the tracer does not handle itself.
/// The traced process is blocked in its syscall while a callback runs, which
/// makes a marker a synchronous call into the supervisor.
pub trait Sink {
    fn scope_closed(&mut self, ctx: &mut Ctx, report: ScopeReport, stats: &Stats) -> io::Result<()>;
    fn mark(&mut self, _ctx: &mut Ctx, _name: &[u8], _stats: &Stats) -> io::Result<()> {
        Ok(())
    }
}

pub struct Tracer<'a, S: Sink> {
    listener: RawFd,
    policy: &'a Policy,
    cache: &'a mut StatCache,
    pub sink: S,
    root_paused: bool,
    syscalls: HashMap<i64, Traced>,
    tasks: HashMap<i32, Task>,
    /// Process that opened each scope, by tgid.
    scope_roots: HashMap<i32, u32>,
    scopes: HashMap<u32, Scope>,
    /// Labelled scopes still open, oldest first.
    open: Vec<u32>,
    next_scope: u32,
    pub stats: Stats,
    /// The first error a sink reported. Tracing carries on regardless: the
    /// traced processes are blocked on the supervisor and must be served.
    pub sink_error: Option<io::Error>,
}

impl<'a, S: Sink> Tracer<'a, S> {
    pub fn new(listener: RawFd, policy: &'a Policy, cache: &'a mut StatCache, sink: S) -> Self {
        let mut scopes = HashMap::new();
        scopes.insert(ROOT_SCOPE, Scope::new(Vec::new()));
        Tracer {
            listener,
            policy,
            cache,
            sink,
            root_paused: false,
            syscalls: seccomp::traced_syscalls().into_iter().map(|s| (s.nr, s)).collect(),
            tasks: HashMap::new(),
            scope_roots: HashMap::new(),
            scopes,
            open: Vec::new(),
            next_scope: 1,
            stats: Stats::default(),
            sink_error: None,
        }
    }

    /// Serve notifications until every traced process has exited.
    ///
    /// `command_exited` reaps the traced command if it has finished and says
    /// whether it has. It is called whenever a wait is interrupted, which the
    /// caller's interval timer makes happen regularly, and before believing
    /// the kernel that tracing is over.
    pub fn run(&mut self, mut command_exited: impl FnMut() -> bool) -> io::Result<()> {
        // Normally the listener is polled, and the kernel raises POLLHUP on
        // it once no task uses the filter any more. Some kernels have been
        // seen to raise it, or POLLERR, while the command is still running. Believing
        // that leaves the command blocked on a supervisor that has gone, so
        // a hang-up only counts once the command itself has exited. After a
        // false one this loop is of no use, since poll would return at once
        // for ever, and `run_without_hangup` takes over.
        // Setting LAZY_RSPEC_DISTRUST_HANGUP starts in that mode, both to
        // test it and as a way out on a kernel where it is needed.
        let mut hangup_is_unreliable = std::env::var_os("LAZY_RSPEC_DISTRUST_HANGUP").is_some();
        loop {
            if hangup_is_unreliable {
                return self.run_without_hangup(&mut command_exited);
            }
            let mut pfd = libc::pollfd { fd: self.listener, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, -1) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    command_exited();
                    continue;
                }
                return Err(e);
            }
            if pfd.revents & libc::POLLIN != 0 {
                match self.receive_and_handle() {
                    Ok(_) => {}
                    Err(e) if e.raw_os_error() == Some(libc::EINTR) => drop(command_exited()),
                    Err(e) => return Err(e),
                }
            } else if pfd.revents & libc::POLLNVAL != 0 {
                return Err(io::Error::other("the seccomp listener was closed"));
            } else if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                // A real hang-up can arrive a moment before the command is
                // waitable, so give it a few milliseconds.
                let mut exited = command_exited();
                for _ in 0..20 {
                    if exited {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    exited = command_exited();
                }
                if exited {
                    break;
                }
                self.stats.false_hangups += 1;
                self.stats.false_hangup_events = pfd.revents;
                hangup_is_unreliable = true;
            }
        }
        self.finish()
    }

    /// The loop for a kernel whose hang-up cannot be trusted.
    ///
    /// In that state neither poll nor the receive call blocks: both answer
    /// at once that nothing is using the filter. Edge-triggered epoll does
    /// block, because it reports the hang-up once and from then on wakes
    /// only when a new notification is queued. Tracing ends when the command
    /// has exited and the listener has gone quiet.
    fn run_without_hangup(&mut self, command_exited: &mut impl FnMut() -> bool) -> io::Result<()> {
        // SAFETY: plain epoll calls on descriptors this function owns or
        // borrows for its duration.
        let epoll = unsafe { OwnedFd::from_raw_fd(libc::epoll_create1(libc::EPOLL_CLOEXEC)) };
        let mut event = libc::epoll_event { events: (libc::EPOLLIN | libc::EPOLLET) as u32, u64: 0 };
        if unsafe { libc::epoll_ctl(epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, self.listener, &mut event) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        loop {
            // Take everything that is pending before waiting again; an edge
            // is only reported once.
            loop {
                match self.receive_and_handle() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) if e.raw_os_error() == Some(libc::EINTR) => {}
                    Err(e) => return Err(e),
                }
            }
            if command_exited() {
                self.drain()?;
                break;
            }
            // The timeout is a safety net, as is the caller's interval timer.
            // SAFETY: one valid event slot.
            unsafe { libc::epoll_wait(epoll.as_raw_fd(), &mut event, 1, 100) };
        }
        self.finish()
    }

    /// Receive one notification, record it and let the syscall proceed.
    /// Returns false if there was none to receive: the notifying task was
    /// killed, or interrupted by a signal, before it could be received, or
    /// nothing is using the filter. An interrupted receive is an error, with
    /// EINTR, for the caller to act on.
    fn receive_and_handle(&mut self) -> io::Result<bool> {
        let n = match seccomp::recv(self.listener) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(false),
            Err(e) => return Err(e),
        };
        self.stats.notifications += 1;
        self.handle(&n)?;
        match seccomp::send_continue(self.listener, n.id) {
            // ENOENT means the task died meanwhile. Any other failure would
            // leave the task blocked for good, so it must not pass unnoticed.
            Err(e) if e.raw_os_error() != Some(libc::ENOENT) => Err(e),
            _ => Ok(true),
        }
    }

    /// Serve whatever is still arriving from processes the command left
    /// behind, until the listener has been quiet for a moment.
    fn drain(&mut self) -> io::Result<()> {
        loop {
            let mut pfd = libc::pollfd { fd: self.listener, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, 200) };
            if r > 0 && pfd.revents & libc::POLLIN != 0 {
                match self.receive_and_handle() {
                    Err(e) if e.raw_os_error() != Some(libc::EINTR) => return Err(e),
                    _ => continue,
                }
            }
            if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Ok(());
        }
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
        // Most accesses are to gems and the Ruby install. Recognise those
        // from the raw string and skip the per-task bookkeeping entirely.
        if raw[0] == b'/' && self.policy.surely_outside(&raw) {
            self.stats.outside_root += 1;
            return Ok(());
        }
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
            Some(s) if !(scope == ROOT_SCOPE && self.root_paused) => {
                self.stats.recorded += 1;
                let entry = s.paths.entry(rel).or_insert_with(|| (0, coarse_now_ns()));
                if flag & (F_READ | F_EXEC) != 0 && entry.0 & F_WRITE == 0 {
                    entry.0 |= F_READ_FIRST;
                }
                entry.0 |= flag;
            }
            _ => self.stats.root_unrecorded += 1,
        }
        Ok(())
    }

    fn handle_mark(&mut self, n: &Notif, mark: &[u8]) -> io::Result<()> {
        if let Some(label) = mark.strip_prefix(b"begin/") {
            let Some(tgid) = self.task(n).map(|_| self.tasks[&(n.pid as i32)].tgid) else {
                self.stats.unreadable += 1;
                return Ok(());
            };
            // A signal can interrupt the probe after it has been handled;
            // the process then repeats it. The scope is already open.
            let repeated = self
                .scope_roots
                .get(&tgid)
                .and_then(|id| self.scopes.get(id))
                .is_some_and(|scope| scope.label == label);
            if repeated {
                return Ok(());
            }
            let id = self.next_scope;
            self.next_scope += 1;
            self.scopes.insert(id, Scope::new(label.to_vec()));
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
        } else if mark == b"root-pause" {
            // The root process is about to do work that no spec's result
            // depends on, such as globbing for spec files.
            self.root_paused = true;
        } else if mark == b"root-resume" {
            self.root_paused = false;
        } else {
            let mut ctx = Ctx { policy: self.policy, cache: &mut *self.cache };
            if let Err(e) = self.sink.mark(&mut ctx, mark, &self.stats) {
                self.sink_error.get_or_insert(e);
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

        let mut paths: Vec<(Vec<u8>, (u8, i64))> = scope.paths.into_iter().collect();
        paths.sort();
        let mut report =
            ScopeReport { label: scope.label, inputs: Vec::new(), outputs: Vec::new(), unstable: Vec::new() };
        for (path, (flags, first_access)) in paths {
            if flags & F_WRITE != 0 && flags & F_READ_FIRST == 0 {
                report.outputs.push(path);
                continue;
            }
            let access = Access {
                contents: flags & (F_READ | F_EXEC) != 0,
                listing: flags & (F_READ | F_LIST) != 0 && !self.policy.is_autoload_dir(&path),
            };
            let state = state_of(self.policy, self.cache, &path, access);
            // A path the scope read and then wrote is an input it changed
            // itself; its state now is not the state the scope started from.
            // A path only checked for existence has no content to go stale.
            let has_content = matches!(state.kind, Kind::File | Kind::DirListing);
            if flags & F_WRITE != 0 || (has_content && changed_since(self.policy, &path, first_access)) {
                report.unstable.push(path.clone());
            }
            report.inputs.push(Input { path, state, flags });
        }
        let mut ctx = Ctx { policy: self.policy, cache: &mut *self.cache };
        if let Err(e) = self.sink.scope_closed(&mut ctx, report, &self.stats) {
            self.sink_error.get_or_insert(e);
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        for id in std::mem::take(&mut self.open) {
            self.close_scope(id)?;
        }
        self.close_scope(ROOT_SCOPE)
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

/// Coarse wall-clock time: the clock the kernel stamps files with, so the
/// two can be compared without a filesystem-granularity margin.
fn coarse_now_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// True if the path's inode changed at or after `since_ns`.
fn changed_since(policy: &Policy, rel: &[u8], since_ns: i64) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(policy.absolute(rel)) {
        Ok(m) => m.ctime() * 1_000_000_000 + m.ctime_nsec() >= since_ns,
        Err(_) => false,
    }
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
