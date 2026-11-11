//! Start the traced command: fork, install the seccomp filter in the child,
//! hand the listener fd back over a socket, then exec.

use crate::seccomp;
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;

pub struct Child {
    pub pid: libc::pid_t,
    pub listener: OwnedFd,
}

/// Must be called while the process is single-threaded.
pub fn spawn(cmd: &[OsString]) -> io::Result<Child> {
    let argv: Vec<CString> = cmd
        .iter()
        .map(|a| CString::new(a.clone().into_vec()))
        .collect::<Result<_, _>>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL"))?;
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let filter = seccomp::build_filter(&seccomp::traced_syscalls());

    let mut sv = [0 as RawFd; 2];
    // SAFETY: `sv` has room for two fds.
    if unsafe {
        libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr())
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair just returned these fds.
    let (parent_sock, child_sock) =
        unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };

    // SAFETY: the process is single-threaded, so the child may run ordinary
    // Rust code until it execs.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        drop(parent_sock);
        child_main(child_sock, &filter, &argv_ptrs, &cmd[0]);
    }
    drop(child_sock);
    let listener = recv_fd(parent_sock.as_raw_fd()).map_err(|e| {
        // SAFETY: reap the child we just forked.
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        e
    })?;
    Ok(Child { pid, listener })
}

fn child_main(
    sock: OwnedFd,
    filter: &[libc::sock_filter],
    argv: &[*const libc::c_char],
    name: &OsString,
) -> ! {
    // If the supervisor dies, traced syscalls would start failing with
    // ENOSYS. Dying with it is the safer outcome.
    // SAFETY: plain prctl.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };

    let listener = match seccomp::install(filter) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("lazy-rspec: cannot install seccomp user-notify filter: {e}");
            eprintln!("lazy-rspec: Linux 5.19 or newer is required, and the sandbox must allow seccomp()");
            // SAFETY: terminate the forked child without running destructors.
            unsafe { libc::_exit(126) }
        }
    };
    if let Err(e) = send_fd(sock.as_raw_fd(), listener) {
        eprintln!("lazy-rspec: cannot pass the seccomp listener to the supervisor: {e}");
        // SAFETY: as above.
        unsafe { libc::_exit(126) }
    }
    // SAFETY: the listener belongs to the supervisor now; argv is a valid
    // NULL-terminated array that outlives the call.
    unsafe {
        libc::close(listener);
        libc::execvp(argv[0], argv.as_ptr());
    }
    eprintln!("lazy-rspec: cannot run {}: {}", name.to_string_lossy(), io::Error::last_os_error());
    // SAFETY: as above.
    unsafe { libc::_exit(127) }
}

const CMSG_BUF: usize = 64;

fn send_fd(sock: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let mut buf = [0u64; CMSG_BUF / 8];
    // SAFETY: msghdr is built over live buffers large enough for one fd.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = buf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(4) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(4) as _;
        std::ptr::copy_nonoverlapping(&fd as *const RawFd as *const u8, libc::CMSG_DATA(c), 4);
        if libc::sendmsg(sock, &msg, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn recv_fd(sock: RawFd) -> io::Result<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let mut buf = [0u64; CMSG_BUF / 8];
    // SAFETY: msghdr is built over live buffers; the fd is read only from a
    // well-formed SCM_RIGHTS header.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = buf.as_mut_ptr().cast();
        msg.msg_controllen = CMSG_BUF as _;
        let n = loop {
            let n = libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break n;
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        if n == 0
            || c.is_null()
            || (*c).cmsg_level != libc::SOL_SOCKET
            || (*c).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "the traced command could not be started under seccomp",
            ));
        }
        let mut fd: RawFd = -1;
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(c), &mut fd as *mut RawFd as *mut u8, 4);
        Ok(OwnedFd::from_raw_fd(fd))
    }
}
