//! The system calls `libc` has no safe wrapper for.

use std::ffi::CString;
use std::io::{Error, Result};
use std::net::TcpListener;
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;

pub(super) fn check(result: libc::c_int) -> Result<libc::c_int> {
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(result)
}

fn check_long(result: libc::c_long) -> Result<libc::c_long> {
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(result)
}

fn c_path(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

/// `fork` into new namespaces: the child is PID 1 of its own. Only for a
/// process without threads.
pub(super) fn fork_into(namespaces: libc::c_int) -> Result<libc::pid_t> {
    let flags = libc::c_long::from(namespaces | libc::SIGCHLD);
    let pid = check_long(unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) })?;
    Ok(pid as libc::pid_t)
}

pub(super) fn die_with_parent() -> Result<()> {
    check(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) }).map(drop)
}

pub(super) fn mount(
    source: Option<&Path>,
    target: &Path,
    kind: Option<&str>,
    flags: libc::c_ulong,
    options: Option<&str>,
) -> Result<()> {
    let source = source.map(c_path).transpose()?;
    let target = c_path(target)?;
    let kind = kind.map(CString::new).transpose()?;
    let options = options.map(CString::new).transpose()?;
    let pointer = |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    check(unsafe {
        libc::mount(
            pointer(&source),
            target.as_ptr(),
            pointer(&kind),
            flags,
            pointer(&options).cast(),
        )
    })
    .map(drop)
}

pub(super) const RDONLY: u64 = 0x1;
pub(super) const NOSUID: u64 = 0x2;
pub(super) const NODEV: u64 = 0x4;

/// Add mount attributes to `target`, and to everything mounted below it.
pub(super) fn restrict(target: &Path, attributes: u64, below: bool) -> Result<()> {
    #[repr(C)]
    struct MountAttr {
        set: u64,
        clear: u64,
        propagation: u64,
        userns_fd: u64,
    }
    let attr = MountAttr {
        set: attributes,
        clear: 0,
        propagation: 0,
        userns_fd: 0,
    };
    let target = c_path(target)?;
    let flags = if below { libc::AT_RECURSIVE } else { 0 };
    check_long(unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            target.as_ptr(),
            flags,
            &attr,
            size_of::<MountAttr>(),
        )
    })
    .map(drop)
}

pub(super) fn pivot_root(new: &Path, old: &Path) -> Result<()> {
    let (new, old) = (c_path(new)?, c_path(old)?);
    check_long(unsafe { libc::syscall(libc::SYS_pivot_root, new.as_ptr(), old.as_ptr()) }).map(drop)
}

pub(super) fn detach(target: &Path) -> Result<()> {
    let target = c_path(target)?;
    check(unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) }).map(drop)
}

pub(super) fn close_from(first: RawFd) -> Result<()> {
    check_long(unsafe { libc::syscall(libc::SYS_close_range, first, libc::c_uint::MAX, 0) })
        .map(drop)
}

pub(super) fn redirect(from: RawFd, to: RawFd) -> Result<()> {
    check(unsafe { libc::dup2(from, to) }).map(drop)
}

fn set_capabilities(permitted: u64, inheritable: u64) -> Result<()> {
    const VERSION_3: u32 = 0x2008_0522;
    let header: [u32; 2] = [VERSION_3, 0];
    let word = |set: u64, high: bool| (if high { set >> 32 } else { set }) as u32;
    let mut data = [0u32; 6];
    for (at, high) in [(0, false), (3, true)] {
        data[at] = word(permitted, high);
        data[at + 1] = word(permitted, high);
        data[at + 2] = word(inheritable, high);
    }
    check_long(unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) }).map(drop)
}

/// Let the next program this process runs change its network namespace. A user
/// that is not root loses its capabilities on exec without this.
pub(super) fn pass_net_admin() -> Result<()> {
    const CAP_NET_ADMIN: libc::c_ulong = 12;
    set_capabilities(1 << CAP_NET_ADMIN, 1 << CAP_NET_ADMIN)?;
    let raise = libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong;
    check(unsafe { libc::prctl(libc::PR_CAP_AMBIENT, raise, CAP_NET_ADMIN, 0, 0) }).map(drop)
}

/// Give up every capability for good, for this process and all it starts.
pub(super) fn drop_privileges() -> Result<()> {
    let clear = libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong;
    check(unsafe { libc::prctl(libc::PR_CAP_AMBIENT, clear, 0, 0, 0) })?;
    let last: libc::c_ulong = std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse()
        .map_err(Error::other)?;
    for capability in 0..=last {
        check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) })?;
    }
    set_capabilities(0, 0)?;
    check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }).map(drop)
}

/// Keep other processes of this user out of this one's `/proc` entries. An exec
/// ends it.
pub(super) fn hide_process() -> Result<()> {
    check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }).map(drop)
}

/// Leave the login session's keyring for an empty one.
pub(super) fn new_keyring() -> Result<()> {
    const JOIN_SESSION_KEYRING: libc::c_int = 1;
    let anonymous = std::ptr::null::<libc::c_char>();
    check_long(unsafe { libc::syscall(libc::SYS_keyctl, JOIN_SESSION_KEYRING, anonymous) })
        .map(drop)
}

const MAX_LISTENERS: usize = 64;

#[repr(C, align(8))]
struct ControlBuffer([u8; 512]);

/// Send `listeners` over `channel` with one `tag` byte.
pub(super) fn send_listeners(
    channel: &UnixStream,
    tag: u8,
    listeners: &[TcpListener],
) -> Result<()> {
    if listeners.len() > MAX_LISTENERS {
        return Err(Error::other("too many router ports"));
    }
    let fds: Vec<RawFd> = listeners.iter().map(|l| l.as_raw_fd()).collect();
    let size = size_of_val(fds.as_slice()) as libc::c_uint;
    let mut control = ControlBuffer([0; 512]);
    let mut byte = libc::iovec {
        iov_base: std::ptr::from_ref(&tag).cast_mut().cast(),
        iov_len: 1,
    };
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut byte;
        message.msg_iovlen = 1;
        message.msg_control = control.0.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(size) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size) as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(header),
            size as usize,
        );
        if libc::sendmsg(channel.as_raw_fd(), &message, 0) < 0 {
            return Err(Error::last_os_error());
        }
    }
    Ok(())
}

/// The next byte on `channel` and any listeners sent with it. `None` at the end.
pub(super) fn receive_listeners(channel: &UnixStream) -> Result<Option<(u8, Vec<TcpListener>)>> {
    let mut tag = 0u8;
    let mut control = ControlBuffer([0; 512]);
    let mut byte = libc::iovec {
        iov_base: std::ptr::from_mut(&mut tag).cast(),
        iov_len: 1,
    };
    let mut listeners = Vec::new();
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut byte;
        message.msg_iovlen = 1;
        message.msg_control = control.0.as_mut_ptr().cast();
        message.msg_controllen = control.0.len() as _;
        let received = libc::recvmsg(channel.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC);
        match received {
            0 => return Ok(None),
            1 => {}
            _ => return Err(Error::last_os_error()),
        }
        let header = libc::CMSG_FIRSTHDR(&message);
        if !header.is_null() && (*header).cmsg_type == libc::SCM_RIGHTS {
            let size = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            let mut fds = vec![0 as RawFd; size / size_of::<RawFd>()];
            std::ptr::copy_nonoverlapping(
                libc::CMSG_DATA(header),
                fds.as_mut_ptr().cast::<u8>(),
                size,
            );
            listeners.extend(fds.into_iter().map(|fd| TcpListener::from_raw_fd(fd)));
        }
    }
    Ok(Some((tag, listeners)))
}
