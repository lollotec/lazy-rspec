//! seccomp user-notify plumbing: the BPF filter, its installation in the
//! child, and the ioctls the supervisor uses to receive and answer
//! notifications.

use libc::{c_long, c_ulong, sock_filter, sock_fprog};
use std::io;
use std::os::fd::RawFd;

const SECCOMP_SET_MODE_FILTER: c_ulong = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: c_ulong = 1 << 3;
/// Linux 5.19. Once the supervisor has received a notification, only fatal
/// signals interrupt the tracee. Without it Ruby's timer signals would
/// restart the syscall and produce duplicate notifications.
const SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV: c_ulong = 1 << 5;

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const SECCOMP_USER_NOTIF_FLAG_CONTINUE: u32 = 1;

const SECCOMP_IOCTL_NOTIF_RECV: c_ulong = 0xC050_2100;
const SECCOMP_IOCTL_NOTIF_SEND: c_ulong = 0xC018_2101;
const SECCOMP_IOCTL_NOTIF_ID_VALID: c_ulong = 0x4008_2102;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

const AT_EMPTY_PATH: u32 = 0x1000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SeccompData {
    pub nr: i32,
    pub arch: u32,
    pub instruction_pointer: u64,
    pub args: [u64; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Notif {
    pub id: u64,
    pub pid: u32,
    pub flags: u32,
    pub data: SeccompData,
}

#[repr(C)]
struct NotifResp {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

/// How a traced syscall uses the path it names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Access {
    /// stat, access, readlink: only existence or metadata is consulted.
    Probe,
    Exec,
    /// creat(2): always a write.
    Create,
    /// open flags are in this argument.
    OpenFlags(usize),
    /// openat2: this argument points at a `struct open_how`.
    OpenHow(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct Traced {
    pub nr: c_long,
    pub dirfd: Option<usize>,
    pub path: usize,
    pub access: Access,
    /// Argument holding AT_* flags. Calls with AT_EMPTY_PATH operate on an
    /// fd, not a path, and are allowed in the filter without a notification.
    pub at_flags: Option<usize>,
}

const fn t(
    nr: c_long,
    dirfd: Option<usize>,
    path: usize,
    access: Access,
    at_flags: Option<usize>,
) -> Traced {
    Traced { nr, dirfd, path, access, at_flags }
}

/// Every syscall the filter traps.
pub fn traced_syscalls() -> Vec<Traced> {
    use Access::*;
    let mut v = vec![
        t(libc::SYS_openat, Some(0), 1, OpenFlags(2), None),
        t(libc::SYS_openat2, Some(0), 1, OpenHow(2), None),
        t(libc::SYS_newfstatat, Some(0), 1, Probe, Some(3)),
        t(libc::SYS_statx, Some(0), 1, Probe, Some(2)),
        t(libc::SYS_faccessat, Some(0), 1, Probe, None),
        t(libc::SYS_faccessat2, Some(0), 1, Probe, Some(3)),
        t(libc::SYS_readlinkat, Some(0), 1, Probe, None),
        t(libc::SYS_execve, None, 0, Exec, None),
        t(libc::SYS_execveat, Some(0), 1, Exec, Some(4)),
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([
        t(libc::SYS_open, None, 0, OpenFlags(1), None),
        t(libc::SYS_creat, None, 0, Create, None),
        t(libc::SYS_stat, None, 0, Probe, None),
        t(libc::SYS_lstat, None, 0, Probe, None),
        t(libc::SYS_access, None, 0, Probe, None),
        t(libc::SYS_readlink, None, 0, Probe, None),
    ]);
    v
}

fn stmt(code: u16, k: u32) -> sock_filter {
    sock_filter { code, jt: 0, jf: 0, k }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter { code, jt, jf, k }
}

/// Offset of the low 32 bits of `args[i]` in `struct seccomp_data`.
/// Both supported architectures are little-endian.
fn arg_lo(i: usize) -> u32 {
    16 + 8 * i as u32
}

pub fn build_filter(traced: &[Traced]) -> Vec<sock_filter> {
    let mut f = vec![
        stmt(BPF_LD_W_ABS, 4), // arch
        jump(BPF_JEQ_K, AUDIT_ARCH, 1, 0),
        // Foreign-ABI syscalls (32-bit compat) are not traced.
        stmt(BPF_RET_K, SECCOMP_RET_ALLOW),
        stmt(BPF_LD_W_ABS, 0), // syscall number
    ];
    for s in traced {
        match s.at_flags {
            None => {
                f.push(jump(BPF_JEQ_K, s.nr as u32, 0, 1));
                f.push(stmt(BPF_RET_K, SECCOMP_RET_USER_NOTIF));
            }
            Some(arg) => {
                // On a mismatch the accumulator still holds the syscall
                // number, because the load below is skipped.
                f.push(jump(BPF_JEQ_K, s.nr as u32, 0, 4));
                f.push(stmt(BPF_LD_W_ABS, arg_lo(arg)));
                f.push(jump(BPF_JSET_K, AT_EMPTY_PATH, 0, 1));
                f.push(stmt(BPF_RET_K, SECCOMP_RET_ALLOW));
                f.push(stmt(BPF_RET_K, SECCOMP_RET_USER_NOTIF));
            }
        }
    }
    f.push(stmt(BPF_RET_K, SECCOMP_RET_ALLOW));
    f
}

/// Install the filter on the calling thread and return the listener fd.
/// The filter is inherited by every thread and process created afterwards.
pub fn install(filter: &[sock_filter]) -> io::Result<RawFd> {
    let prog = sock_fprog { len: filter.len() as u16, filter: filter.as_ptr() as *mut _ };
    // SAFETY: plain syscalls; `prog` outlives the call.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            SECCOMP_FILTER_FLAG_NEW_LISTENER | SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV,
            &prog as *const sock_fprog,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fd as RawFd)
    }
}

const SECCOMP_IOCTL_NOTIF_SET_FLAGS: c_ulong = 0x4008_2104;
const SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP: u64 = 1;

/// Ask the kernel to hand the CPU straight to the supervisor when a tracee
/// raises a notification, and back again on the reply. This removes most of
/// the scheduling delay from each round trip. Linux 6.6; older kernels
/// reject the request and tracing works without it.
pub fn enable_sync_wakeup(listener: RawFd) -> bool {
    // SAFETY: the ioctl takes its flags by value.
    unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_SET_FLAGS, SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP) == 0 }
}

/// Block until a notification arrives.
pub fn recv(listener: RawFd) -> io::Result<Notif> {
    // The kernel rejects a struct that is not zeroed.
    let mut n = Notif::default();
    // SAFETY: `n` is a correctly sized, writable seccomp_notif.
    let r = unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_RECV, &mut n as *mut Notif) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n)
}

/// Let the tracee's syscall proceed in the kernel unchanged.
pub fn send_continue(listener: RawFd, id: u64) -> io::Result<()> {
    let resp = NotifResp { id, val: 0, error: 0, flags: SECCOMP_USER_NOTIF_FLAG_CONTINUE };
    // SAFETY: `resp` is a correctly sized seccomp_notif_resp.
    let r = unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_SEND, &resp as *const NotifResp) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// True while the task that raised notification `id` is still blocked in it.
pub fn id_valid(listener: RawFd, id: u64) -> bool {
    // SAFETY: the ioctl reads one u64.
    unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_ID_VALID, &id as *const u64) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel_abi() {
        assert_eq!(std::mem::size_of::<SeccompData>(), 64);
        assert_eq!(std::mem::size_of::<Notif>(), 80);
        assert_eq!(std::mem::size_of::<NotifResp>(), 24);
    }

    #[test]
    fn filter_jumps_stay_in_bounds() {
        let f = build_filter(&traced_syscalls());
        assert!(f.len() < 4096);
        for (i, ins) in f.iter().enumerate() {
            if ins.code == BPF_JEQ_K || ins.code == BPF_JSET_K {
                assert!(i + 1 + (ins.jt as usize) < f.len());
                assert!(i + 1 + (ins.jf as usize) < f.len());
            }
        }
        assert_eq!(f.last().unwrap().code, BPF_RET_K);
    }
}
