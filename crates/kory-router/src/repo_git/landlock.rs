//! Keeps one git process to the folders it needs, with the kernel's Landlock.
//!
//! The kernel checks every open of the process and its children, so a link, a
//! `gitdir:` line or a folder swapped in while git runs leads nowhere else. It
//! does not check `stat` or `readlink`.

use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const TRUNCATE: u64 = 1 << 14;
/// The rights a rule about a file may name.
const OF_A_FILE: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE;
const READ: u64 = READ_FILE | READ_DIR;

/// What git and its libraries read outside any repository.
const FILES: [&str; 2] = ["/etc/ld.so.cache", "/dev/urandom"];

struct Rules {
    set: OwnedFd,
    /// Every right this kernel can refuse. The process has only those a rule grants.
    handled: u64,
}

fn descriptor(result: libc::c_long) -> Result<OwnedFd> {
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(result as libc::c_int) })
}

/// `path` itself. A link anywhere in it is refused: an agent may have put it there.
fn open_unlinked(path: &Path) -> Result<OwnedFd> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    let size = size_of::<libc::open_how>();
    descriptor(unsafe {
        libc::syscall(libc::SYS_openat2, libc::AT_FDCWD, name.as_ptr(), &how, size)
    })
}

impl Rules {
    fn new() -> Result<Self> {
        const VERSION: libc::c_uint = 1;
        let nothing = std::ptr::null::<u64>();
        let version =
            unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, nothing, 0usize, VERSION) };
        if version < 1 {
            return Err(Error::last_os_error());
        }
        // Version 1 has the rights 0 to 12. Versions 2 and 3 each added one.
        let handled = (1u64 << (12 + version.min(3))) - 1;
        let size = size_of::<u64>();
        let set = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &handled, size, 0u32) };
        Ok(Self {
            set: descriptor(set)?,
            handled,
        })
    }

    /// Grant `rights` on `path` and all below it. Nothing is granted on what does
    /// not exist.
    fn allow(&self, path: &Path, rights: u64) -> Result<()> {
        #[repr(C, packed)]
        struct Beneath {
            rights: u64,
            folder: libc::c_int,
        }
        const BENEATH: libc::c_uint = 1;
        let opened = match open_unlinked(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::new(e.kind(), format!("{}: {e}", path.display()))),
            Ok(opened) => std::fs::File::from(opened),
        };
        let folder = opened.metadata()?.is_dir();
        let possible = if folder { u64::MAX } else { OF_A_FILE };
        let rule = Beneath {
            rights: rights & self.handled & possible,
            folder: opened.as_raw_fd(),
        };
        let set = self.set.as_raw_fd();
        let added =
            unsafe { libc::syscall(libc::SYS_landlock_add_rule, set, BENEATH, &rule, 0u32) };
        if added < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// The same for a path of the host's own, where links are the host's.
    fn allow_host(&self, path: &Path, rights: u64) -> Result<()> {
        match path.canonicalize() {
            Ok(real) => self.allow(&real, rights),
            Err(_) => Ok(()),
        }
    }
}

/// Let `command` read `read` and the system's folders, and write `write`.
pub(super) fn confine(
    command: &mut Command,
    read: &[PathBuf],
    host: &[PathBuf],
    write: Option<&Path>,
) -> Result<()> {
    let rules = Rules::new()?;
    for folder in crate::ticket_sandbox::SYSTEM {
        rules.allow_host(Path::new(folder), READ | EXECUTE)?;
    }
    for file in FILES
        .iter()
        .map(Path::new)
        .chain(host.iter().map(PathBuf::as_path))
    {
        rules.allow_host(file, READ)?;
    }
    rules.allow_host(Path::new("/dev/null"), READ | WRITE_FILE | TRUNCATE)?;
    for folder in read {
        rules.allow(folder, READ)?;
    }
    if let Some(folder) = write {
        rules.allow(folder, !EXECUTE)?;
    }
    // Runs between fork and exec, in a copy of a process with threads: only system
    // calls, no allocation and no lock.
    let enter = move || {
        let set = rules.set.as_raw_fd();
        let done = unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::syscall(libc::SYS_landlock_restrict_self, set, 0u32) == 0
        };
        if done {
            Ok(())
        } else {
            Err(Error::last_os_error())
        }
    };
    unsafe { command.pre_exec(enter) };
    Ok(())
}
