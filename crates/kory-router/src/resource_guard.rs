//! Resource containment for explicitly wrapped worker commands only.
//! Sampling is native (no ps/sysctl/df subprocesses), and only verified descendants
//! may be signalled. The detached watcher survives loss of the terminal/router.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;
const HEADROOM: u64 = 8 * GIB;
const DISK_FLOOR: u64 = 10 * GIB;
const INTERVAL: Duration = Duration::from_millis(250);

// Only fixed call-site labels and OS classifications cross this diagnostic boundary.
// Never format an arbitrary I/O error: its message may contain a path or arguments.
fn observation_error(
    phase: &'static str,
    operation: &'static str,
    role: &'static str,
    error: io::Error,
) -> io::Error {
    let identity = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<IdentityReadFailure>());
    let errno = identity.map_or_else(|| error.raw_os_error(), |failure| failure.errno);
    let detail = identity.map_or_else(String::new, |failure| format!(" {failure}"));
    io::Error::new(
        error.kind(),
        format!(
            "phase={phase} operation={operation} role={role} category={:?} errno={errno:?}{detail}",
            error.kind(),
        ),
    )
}

// Numeric kernel evidence only. A follow-up short BSD read diagnoses a refusal;
// it never substitutes for the birth identity or authorizes retiring ownership.
#[derive(Debug)]
struct IdentityReadFailure {
    pid: i32,
    returned: i32,
    errno: Option<i32>,
    short_returned: i32,
    short_errno: Option<i32>,
    // status, flags, effective uid, real uid; no name, path or command arguments.
    short: Option<(u32, u32, u32, u32)>,
}

impl std::fmt::Display for IdentityReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pid={} identity_bytes={} short_bytes={} short_errno={:?} short_status_flags_uid_ruid={:?}",
            self.pid, self.returned, self.short_returned, self.short_errno, self.short
        )
    }
}

impl std::error::Error for IdentityReadFailure {}

type RequiredProcess = (i32, &'static str);

pub fn enabled() -> bool {
    std::env::var_os("AGENT_GUARD_RESOURCES").as_deref() != Some(std::ffi::OsStr::new("false"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    birth: u64,
}

#[derive(Default)]
struct Tree(BTreeMap<i32, Process>, BTreeMap<i32, u64>);

impl Tree {
    fn recursive_launch(&self) -> bool {
        self.0.values().any(|process| {
            let mut pid = process.pid;
            for _ in 0..32 {
                let Some(parent) = self.0.get(&pid) else {
                    return false;
                };
                pid = parent.parent;
            }
            true
        })
    }
    fn new(root: Process) -> Self {
        let groups = if root.pid == root.group {
            BTreeMap::from([(root.pid, root.birth)])
        } else {
            BTreeMap::new()
        };
        Self(BTreeMap::from([(root.pid, root)]), groups)
    }

    fn refresh(&mut self, rows: &BTreeMap<i32, Process>, excluded: i32) {
        // Retain birth identities across reparenting; a recycled PID never inherits ownership.
        self.0.retain(|pid, old| {
            if let Some(current) = rows.get(pid).filter(|p| p.birth == old.birth) {
                *old = current.clone();
                true
            } else {
                false
            }
        });
        for row in self.0.values().filter(|p| p.pid == p.group) {
            self.1.insert(row.pid, row.birth);
        }
        // A kernel process group outlives its leader while its descendants are alive.
        // Follow that group too, so a short shell exiting between samples cannot orphan work.
        // Never inherit the enclosing terminal's group or adopt a new/reused group leader.
        self.1.retain(|group, birth| {
            rows.values().any(|p| p.group == *group)
                && rows.get(group).is_none_or(|leader| leader.birth == *birth)
        });
        loop {
            let mut added = false;
            for row in rows.values() {
                if row.pid == excluded || self.0.contains_key(&row.pid) {
                    continue;
                }
                if self.0.contains_key(&row.parent) || self.1.contains_key(&row.group) {
                    self.0.insert(row.pid, row.clone());
                    if row.pid == row.group {
                        self.1.insert(row.pid, row.birth);
                    }
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
    }

    fn signal(&self, signal: i32) {
        for row in self.0.values() {
            // The emergency fallback runs in the owner when its watcher dies.
            // Stopping/killing ourselves first would strand the remaining children.
            if row.pid == std::process::id() as i32 {
                continue;
            }
            if native::process(row.pid).is_ok_and(|now| now.birth == row.birth) {
                // Never kill a whole inherited terminal group or signal a reused PID.
                unsafe {
                    libc::kill(row.pid, signal);
                }
            }
        }
    }

    fn stop(&mut self, excluded: i32) {
        // Freeze before killing so a live launcher cannot keep replacing children during cleanup.
        for _ in 0..3 {
            let required = self
                .0
                .keys()
                .chain(self.1.keys())
                .map(|pid| (*pid, "tracked"))
                .collect::<Vec<_>>();
            if let Ok(rows) = native::processes(&required) {
                self.refresh(&rows, excluded);
            }
            self.signal(libc::SIGSTOP);
            std::thread::sleep(Duration::from_millis(20));
        }
        self.signal(libc::SIGKILL);
        if self.0.contains_key(&(std::process::id() as i32)) {
            unsafe {
                libc::kill(std::process::id() as i32, libc::SIGKILL);
            }
        }
    }
}

#[derive(Debug)]
struct Resources {
    total: u64,
    available: u64,
    pressure: u32,
    swap: u64,
    disk: u64,
}

impl Resources {
    fn violation(&self, footprint: u64) -> Option<&'static str> {
        if self.disk < DISK_FLOOR {
            Some("disk floor")
        } else if self.pressure != 1 {
            Some("memory pressure")
        } else if self.available < HEADROOM {
            Some("host memory headroom")
        } else if self.swap > HEADROOM {
            Some("swap ceiling")
        } else if footprint > self.total.saturating_sub(HEADROOM) {
            Some("process tree footprint")
        } else {
            None
        }
    }
}

pub struct Guard {
    control: Option<ChildStdin>,
    complete: Arc<AtomicBool>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.complete.store(true, Ordering::SeqCst);
        self.control.take(); // EOF requests cleanup; the watcher reaps independently.
    }
}

/// Called only by router-resource-run before launching its explicit command.
pub fn start() -> io::Result<Option<Guard>> {
    if !enabled() {
        return Ok(None);
    } // No probes, helper, thread or timers when disabled.
    let owner = native::process(std::process::id() as i32).map_err(|e| {
        observation_error("startup-identity", native::IDENTITY_OPERATION, "runner", e)
    })?;
    let root = owner.clone();
    let parent = native::process(root.parent).map_err(|e| {
        observation_error(
            "startup-identity",
            native::IDENTITY_OPERATION,
            "launcher",
            e,
        )
    })?;
    let mut command = Command::new(std::env::current_exe()?);
    command.args([
        "__resource-watch",
        &owner.pid.to_string(),
        &owner.birth.to_string(),
        &root.pid.to_string(),
        &root.birth.to_string(),
        &parent.pid.to_string(),
        &parent.birth.to_string(),
    ]);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let mut ready = child.stdout.take().unwrap();
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: ready.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut receipt = [0];
    if unsafe { libc::poll(&mut poll, 1, 5000) } <= 0
        || ready.read_exact(&mut receipt).is_err()
        || receipt != *b"R"
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other(
            "resource watchdog could not establish safe telemetry",
        ));
    }
    let control = child.stdin.take();
    let complete = Arc::new(AtomicBool::new(false));
    let finished = complete.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        if !finished.load(Ordering::SeqCst) {
            let _ = writeln!(
                io::stderr(),
                "AGENT_RESOURCES_STOPPED: resource watchdog exited unexpectedly"
            );
            let mut tree = Tree::new(owner);
            tree.stop(-1);
            std::process::exit(75);
        }
    });
    Ok(Some(Guard { control, complete }))
}

/// Dispatch before constructing Tokio: the watchdog has no async runtime or config reads.
pub fn internal_entry(args: &[String]) -> Option<io::Result<()>> {
    if args.get(1).map(String::as_str) != Some("__resource-watch") {
        return None;
    }
    if !enabled() {
        return Some(Ok(()));
    }
    Some((|| {
        if args.len() != 8 {
            return Err(io::Error::other("invalid watchdog arguments"));
        }
        let number = |at: usize| {
            args[at]
                .parse::<u64>()
                .map_err(|_| io::Error::other("invalid process identity"))
        };
        watch(
            number(2)? as i32,
            number(3)?,
            number(4)? as i32,
            number(5)?,
            number(6)? as i32,
            number(7)?,
        )
    })())
}

pub fn run_subcommand(inherit_group: bool, command_args: &[String]) -> io::Result<()> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    if command_args.is_empty() {
        return Err(io::Error::other(
            "usage: kory resource-run [--inherit-group] -- <command> [arguments]",
        ));
    }
    let mut command = Command::new(&command_args[0]);
    command.args(&command_args[1..]);
    if !enabled() {
        return Err(command.exec());
    }
    // The runner is the durable group anchor, including when a very short command
    // leaves grandchildren before the watcher's first sample.
    if !inherit_group
        && unsafe { libc::getpgrp() } != std::process::id() as i32
        && unsafe { libc::setsid() } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let guard = start()?;
    let result = command.status()?;
    drop(guard);
    std::process::exit(
        result
            .code()
            .unwrap_or_else(|| 128 + result.signal().unwrap_or(1)),
    );
}

fn watch(
    owner_pid: i32,
    owner_birth: u64,
    root_pid: i32,
    root_birth: u64,
    parent_pid: i32,
    parent_birth: u64,
) -> io::Result<()> {
    let owner = native::process(owner_pid).map_err(|e| {
        observation_error("watcher-identity", native::IDENTITY_OPERATION, "owner", e)
    })?;
    let root = native::process(root_pid).map_err(|e| {
        observation_error("watcher-identity", native::IDENTITY_OPERATION, "root", e)
    })?;
    let parent = native::process(parent_pid).map_err(|e| {
        observation_error(
            "watcher-identity",
            native::IDENTITY_OPERATION,
            "launcher",
            e,
        )
    })?;
    if owner.birth != owner_birth || root.birth != root_birth || parent.birth != parent_birth {
        return Err(io::Error::other("watchdog owner changed"));
    }
    let cwd = std::env::current_dir()?;
    // Both startup/swap and working filesystems must retain space, even with work on another volume.
    let disks = [cwd, PathBuf::from("/"), std::env::temp_dir()];
    watch_with(
        owner,
        root,
        (parent_pid, parent_birth),
        std::process::id() as i32,
        &mut NativeWatch { disks },
    )
}

// Keep OS sampling and effects at one boundary. Tests supply readings directly;
// installed runners have no environment variable or command for fake telemetry.
trait WatchIo {
    fn resources(&mut self) -> io::Result<Resources>;
    fn processes(&mut self, required: &[RequiredProcess]) -> io::Result<BTreeMap<i32, Process>>;
    fn footprint(&mut self, process: &Process, role: &'static str) -> io::Result<u64>;
    fn control_closed(&mut self) -> io::Result<bool>;
    fn ready(&mut self) -> io::Result<()>;
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
    fn after_sample(&mut self) {
        self.pause(INTERVAL);
    }
    fn stop(&mut self, tree: &mut Tree, excluded: i32);
}

struct NativeWatch {
    disks: [PathBuf; 3],
}

impl WatchIo for NativeWatch {
    fn resources(&mut self) -> io::Result<Resources> {
        native::resources(&self.disks)
    }
    fn processes(&mut self, required: &[RequiredProcess]) -> io::Result<BTreeMap<i32, Process>> {
        native::processes(required)
    }
    fn footprint(&mut self, process: &Process, role: &'static str) -> io::Result<u64> {
        native::footprint(process, role)
    }
    fn control_closed(&mut self) -> io::Result<bool> {
        let mut control = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut control, 1, 0) } < 0 {
            return Err(observation_error(
                "sample-control",
                "poll",
                "watchdog-control",
                io::Error::last_os_error(),
            ));
        }
        Ok(control.revents != 0)
    }
    fn ready(&mut self) -> io::Result<()> {
        io::stdout().write_all(b"R")?;
        io::stdout().flush()
    }
    fn stop(&mut self, tree: &mut Tree, excluded: i32) {
        tree.stop(excluded);
    }
}

fn watch_with(
    owner: Process,
    root: Process,
    parent: (i32, u64),
    me: i32,
    host: &mut impl WatchIo,
) -> io::Result<()> {
    let owner_pid = owner.pid;
    let owner_birth = owner.birth;
    let root_pid = root.pid;
    let root_birth = root.birth;
    let (parent_pid, parent_birth) = parent;
    let initial = host.resources()?;
    if initial.violation(0).is_some() {
        let _ = writeln!(io::stderr(), "AGENT_RESOURCES_BLOCKED: {initial:?}");
        return Err(io::Error::other("resource floor already exceeded"));
    }
    let mut entire = Tree::new(root);
    let mut owned = Tree::new(owner);
    host.ready()?;
    let mut retry_deadline = None;
    loop {
        let sample = (|| -> io::Result<_> {
            // An unavailable tracked identity must not erase ownership or look like exit.
            // Include retained group leaders even after their original process exits.
            // Specific identity roles precede generic membership when a PID has both.
            let required = [
                (parent_pid, "launcher"),
                (
                    owner_pid,
                    if owner_pid == root_pid {
                        "owner-root"
                    } else {
                        "owner"
                    },
                ),
                (root_pid, "root"),
            ]
            .into_iter()
            .chain(
                entire
                    .0
                    .keys()
                    .chain(owned.0.keys())
                    .map(|pid| (*pid, "tracked")),
            )
            .chain(
                entire
                    .1
                    .keys()
                    .chain(owned.1.keys())
                    .map(|pid| (*pid, "group-leader")),
            )
            .collect::<Vec<_>>();
            let rows = host.processes(&required)?;
            entire.refresh(&rows, me);
            owned.refresh(&rows, me);
            if entire.recursive_launch() {
                let _ = writeln!(
                    io::stderr(),
                    "AGENT_RESOURCES_STOPPED: recursive launch exceeded 32 ancestor processes"
                );
                return Ok(Some((true, "recursive process launch")));
            }
            let owner_alive = rows.get(&owner_pid).is_some_and(|p| p.birth == owner_birth);
            let root_alive = rows.get(&root_pid).is_some_and(|p| p.birth == root_birth);
            let parent_alive = rows
                .get(&parent_pid)
                .is_some_and(|p| p.birth == parent_birth);
            let control_closed = host.control_closed()?;
            if !root_alive || !parent_alive {
                return Ok(Some((true, "root exited")));
            }
            if !owner_alive || control_closed {
                return Ok(Some((false, "router exited")));
            }
            let resources = host.resources()?;
            let footprint = entire.0.values().try_fold(0u64, |used, p| {
                let role = required
                    .iter()
                    .find(|(pid, _)| *pid == p.pid)
                    .map_or("tracked", |(_, role)| *role);
                host.footprint(p, role).map(|n| used.saturating_add(n))
            })?;
            if let Some(reason) = resources.violation(footprint) {
                let _ = writeln!(
                    io::stderr(),
                    "AGENT_RESOURCES_STOPPED: {reason}; footprint={footprint}; {resources:?}"
                );
                return Ok(Some((true, reason)));
            }
            Ok(None)
        })();
        let now = host.now();
        match sample {
            Ok(None) => {
                retry_deadline = None;
                host.after_sample();
            }
            Ok(Some((all, _))) => {
                if all {
                    host.stop(&mut entire, me);
                } else {
                    owned.0.remove(&owner_pid);
                    host.stop(&mut owned, owner_pid);
                }
                return Ok(());
            }
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && retry_deadline.is_none_or(|deadline| now < deadline) =>
            {
                // A periodic setuid helper can overlap consecutive ordinary ticks.
                // Try a complete off-cycle sample, charging its cost to the original
                // interval. Only complete telemetry resets the deadline, never a
                // different denied PID or a short BSD record.
                let next = match retry_deadline {
                    Some(deadline) => deadline,
                    None => {
                        retry_deadline = Some(now + INTERVAL);
                        now + INTERVAL / 4
                    }
                };
                let _ = writeln!(
                    io::stderr(),
                    "AGENT_RESOURCES_RECHECK: resource telemetry denied: {error}"
                );
                host.pause(next.saturating_duration_since(host.now()));
            }
            Err(error) => {
                let _ = writeln!(
                    io::stderr(),
                    "AGENT_RESOURCES_STOPPED: resource telemetry unavailable: {error}"
                );
                host.stop(&mut entire, me);
                return Err(error);
            }
        }
    }
}

/// The kernel's start identity of `pid`, or `None` once it has exited or
/// cannot be read. Together with the PID it names one process: a recycled PID
/// has a different birth.
// The standalone `router-resource-run` binary compiles this module without it.
#[allow(dead_code)]
pub fn process_birth(pid: u32) -> Option<u64> {
    native::process(i32::try_from(pid).ok()?)
        .ok()
        .map(|process| process.birth)
}

/// The `(pid, birth)` identities of every live descendant of `root`, or
/// `None` when the process table cannot be read.
// The standalone `router-resource-run` binary compiles this module without it.
#[allow(dead_code)]
pub fn descendant_identities(root: u32) -> Option<std::collections::BTreeSet<(i32, u64)>> {
    let root = i32::try_from(root).ok()?;
    let rows = native::processes(&[]).ok()?;
    Some(descendants_of(&rows, root))
}

/// The CPU time `pid` has used since it started, in units that only compare
/// with another reading of the same process, or `None` when it cannot be read.
#[allow(dead_code)]
pub fn cpu_time(pid: i32) -> Option<u64> {
    native::cpu_time(pid)
}

/// Whether nothing in one command can go on until input arrives: every process
/// waits for a child or reads its own terminal or pipe, and at least one reads.
/// An unreadable process, any other wait (a timer, lock or socket), or a pipe
/// that a process outside the command can still write to, is `false`.
#[allow(dead_code)]
pub fn waiting_for_input(command: &std::collections::BTreeSet<i32>) -> bool {
    let mut reads = false;
    let mut pipes = std::collections::BTreeSet::new();
    for pid in command {
        match native::command_wait(*pid) {
            Some(CommandWait::Terminal) => reads = true,
            Some(CommandWait::Pipe(pipe)) => {
                reads = true;
                pipes.insert(pipe);
            }
            Some(CommandWait::Child) => {}
            None => return false,
        }
    }
    reads && (pipes.is_empty() || !native::written_from_outside(&pipes, command))
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandWait {
    Terminal,
    /// The `/proc` name of an anonymous pipe, such as `pipe:[123]`.
    Pipe(String),
    Child,
}

/// What a read of `stdin` waits for. A named pipe shows its path, and any
/// process may open it later, so it is not known to be blocked.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn input_wait(stdin: &str) -> Option<CommandWait> {
    if stdin.starts_with("/dev/pts/") || stdin.starts_with("/dev/tty") {
        Some(CommandWait::Terminal)
    } else if stdin.starts_with("pipe:[") {
        Some(CommandWait::Pipe(stdin.to_owned()))
    } else {
        None
    }
}

/// Total run time in the `schedstat` text of each thread. The kernel prints
/// zeros when it keeps no run time, so a zero total is unknown.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn schedstat_total(threads: impl IntoIterator<Item = String>) -> Option<u64> {
    let mut total = 0u64;
    for text in threads {
        total = total.saturating_add(text.split_whitespace().next()?.parse().ok()?);
    }
    (total != 0).then_some(total)
}

/// The descendants of `root` in one process-table sample, by parent links.
#[allow(dead_code)]
fn descendants_of(
    rows: &BTreeMap<i32, Process>,
    root: i32,
) -> std::collections::BTreeSet<(i32, u64)> {
    let mut found = BTreeMap::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for row in rows.values() {
            if row.parent == parent && row.pid != root && !found.contains_key(&row.pid) {
                found.insert(row.pid, row.birth);
                frontier.push(row.pid);
            }
        }
    }
    found.into_iter().collect()
}

mod native {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[cfg(target_os = "macos")]
    pub(super) const IDENTITY_OPERATION: &str = "proc_pidinfo(PROC_PIDTBSDINFO)";
    #[cfg(target_os = "linux")]
    pub(super) const IDENTITY_OPERATION: &str = "proc-stat";
    #[cfg(target_os = "macos")]
    const FOOTPRINT_OPERATION: &str = "proc_pid_rusage";
    #[cfg(target_os = "linux")]
    const FOOTPRINT_OPERATION: &str = "proc-status";

    fn disappeared(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    // The list is not an identity read. Recheck tracked PIDs even if omitted by
    // enumeration; only a confirmed exit or birth change can retire ownership.
    pub(super) fn sample_processes(
        pids: impl IntoIterator<Item = i32>,
        required: &[RequiredProcess],
        mut read: impl FnMut(i32) -> io::Result<Process>,
    ) -> io::Result<BTreeMap<i32, Process>> {
        let pids = pids
            .into_iter()
            .chain(required.iter().map(|(pid, _)| *pid))
            .collect::<std::collections::BTreeSet<_>>();
        let mut rows = BTreeMap::new();
        for pid in pids {
            match read(pid) {
                Ok(row) => {
                    rows.insert(pid, row);
                }
                Err(error) => {
                    if let Some((_, role)) = required.iter().find(|(required, _)| *required == pid)
                        && !disappeared(&error)
                    {
                        return Err(observation_error(
                            "sample-identity",
                            IDENTITY_OPERATION,
                            role,
                            error,
                        ));
                    }
                    // Unreadable unrelated processes cannot establish ownership.
                }
            }
        }
        Ok(rows)
    }

    fn verified_footprint(
        expected: &Process,
        role: &'static str,
        sample: io::Result<u64>,
        identity: io::Result<Process>,
    ) -> io::Result<u64> {
        match identity {
            Ok(now) if now.birth == expected.birth => sample
                .map_err(|e| observation_error("sample-footprint", FOOTPRINT_OPERATION, role, e)),
            Ok(_) => Ok(0),
            Err(error) if disappeared(&error) => Ok(0),
            Err(error) => Err(observation_error(
                "footprint-identity",
                IDENTITY_OPERATION,
                role,
                error,
            )),
        }
    }

    #[allow(clippy::unnecessary_cast)] // libc's statvfs field widths differ across Unix targets.
    fn disk(path: &Path) -> io::Result<u64> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(observation_error(
                "sample-disk",
                "statvfs",
                "host-filesystem",
                io::Error::last_os_error(),
            ));
        }
        let info = unsafe { info.assume_init() };
        Ok((info.f_bavail as u64).saturating_mul(info.f_frsize as u64))
    }

    // Only these fixed kernel metric names may appear in telemetry diagnostics.
    #[cfg(any(target_os = "macos", test))]
    #[derive(Clone, Copy)]
    enum MemoryMetric {
        Total,
        AvailablePercent,
        Swap,
        Pressure,
    }

    #[cfg(any(target_os = "macos", test))]
    impl MemoryMetric {
        fn name(self) -> &'static std::ffi::CStr {
            match self {
                Self::Total => c"hw.memsize",
                Self::AvailablePercent => c"memorystatus_get_level",
                Self::Swap => c"vm.swapusage",
                Self::Pressure => c"kern.memorystatus_vm_pressure_level",
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    // SAFETY: on success with the expected size, read must initialize a valid T.
    unsafe fn read_memory_metric<T: Copy>(
        metric: MemoryMetric,
        read: impl FnOnce(&mut std::mem::MaybeUninit<T>, &mut usize) -> io::Result<()>,
    ) -> io::Result<T> {
        let mut value = std::mem::MaybeUninit::<T>::uninit();
        let expected = std::mem::size_of::<T>();
        let mut size = expected;
        read(&mut value, &mut size).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "host memory telemetry unavailable: metric={} category=syscall errno={:?}",
                    metric.name().to_string_lossy(),
                    error.raw_os_error()
                ),
            )
        })?;
        if size != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "host memory telemetry unavailable: metric={} category=size-mismatch expected={expected} actual={size}",
                    metric.name().to_string_lossy()
                ),
            ));
        }
        Ok(unsafe { value.assume_init() })
    }

    #[cfg(target_os = "macos")]
    fn sysctl<T: Copy>(metric: MemoryMetric) -> io::Result<T> {
        // The callers pair each allowlisted metric with its kernel ABI type.
        unsafe {
            read_memory_metric(metric, |value: &mut std::mem::MaybeUninit<T>, size| {
                if libc::sysctlbyname(
                    metric.name().as_ptr(),
                    value.as_mut_ptr().cast(),
                    size,
                    std::ptr::null_mut(),
                    0,
                ) != 0
                {
                    // Capture errno immediately, before formatting or any further OS call.
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })
        }
    }

    #[cfg(target_os = "macos")]
    pub fn process(pid: i32) -> io::Result<Process> {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let returned = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if returned != size {
            // libproc reports a syscall failure with zero. A positive short read
            // is malformed data, not whatever errno an earlier syscall left.
            let error = if returned <= 0 {
                io::Error::last_os_error()
            } else {
                io::Error::from(io::ErrorKind::InvalidData)
            };
            if disappeared(&error) {
                return Err(error);
            }
            // sys/proc_info.h proc_bsdshortinfo (64 bytes): four u32s,
            // 16-byte comm, then flags, uid/gid, real uid/gid, saved uid/gid, rfu.
            // The pinned libc predates its Rust binding. Never read the comm bytes.
            const PROC_PIDT_SHORTBSDINFO: i32 = 13;
            let mut short = std::mem::MaybeUninit::<[u32; 16]>::uninit();
            let short_size = std::mem::size_of::<[u32; 16]>() as i32;
            let short_returned = unsafe {
                libc::proc_pidinfo(
                    pid,
                    PROC_PIDT_SHORTBSDINFO,
                    0,
                    short.as_mut_ptr().cast(),
                    short_size,
                )
            };
            let short_errno = (short_returned <= 0)
                .then(|| io::Error::last_os_error().raw_os_error())
                .flatten();
            let short = (short_returned == short_size).then(|| {
                let short = unsafe { short.assume_init() };
                (short[3], short[8], short[9], short[11])
            });
            return Err(io::Error::new(
                error.kind(),
                IdentityReadFailure {
                    pid,
                    returned,
                    errno: error.raw_os_error(),
                    short_returned,
                    short_errno,
                    short,
                },
            ));
        }
        let p = unsafe { info.assume_init() };
        if p.pbi_status == 5 {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(Process {
            pid,
            parent: p.pbi_ppid as i32,
            group: p.pbi_pgid as i32,
            birth: p.pbi_start_tvsec * 1_000_000 + p.pbi_start_tvusec,
        })
    }

    #[cfg(target_os = "macos")]
    #[allow(dead_code)]
    pub fn cpu_time(pid: i32) -> Option<u64> {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
        let returned = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        (returned == size).then(|| {
            let info = unsafe { info.assume_init() };
            info.pti_total_user.saturating_add(info.pti_total_system)
        })
    }

    /// Nanoseconds on a CPU, summed over live threads. The clock ticks in
    /// `stat` are too coarse to tell a light poll loop from a blocked process.
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    pub fn cpu_time(pid: i32) -> Option<u64> {
        schedstat_total(thread_files(pid, "schedstat")?)
    }

    #[cfg(target_os = "linux")]
    fn thread_files(pid: i32, name: &str) -> Option<Vec<String>> {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .ok()?
            .map(|task| std::fs::read_to_string(task.ok()?.path().join(name)).ok())
            .collect()
    }

    /// macOS does not show another process's system call.
    #[cfg(target_os = "macos")]
    #[allow(dead_code)]
    pub fn command_wait(_pid: i32) -> Option<CommandWait> {
        None
    }

    /// What a single-threaded process waits for. Shells wait for a child in
    /// `wait4`, `waitid` or, as zsh does, `rt_sigsuspend`.
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    pub fn command_wait(pid: i32) -> Option<CommandWait> {
        let threads = thread_files(pid, "syscall")?;
        let [thread] = threads.as_slice() else {
            return None;
        };
        let mut fields = thread.split_whitespace();
        let call: libc::c_long = fields.next()?.parse().ok()?;
        let first_argument = fields.next()?.strip_prefix("0x")?;
        if [libc::SYS_wait4, libc::SYS_waitid, libc::SYS_rt_sigsuspend].contains(&call) {
            return Some(CommandWait::Child);
        }
        if call != libc::SYS_read && call != libc::SYS_splice {
            return None;
        }
        // Some readers, such as the Rust coreutils, read a duplicate of stdin.
        let descriptor = u32::from_str_radix(first_argument, 16).ok()?;
        let target = |fd: u32| std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok();
        let stdin = target(0)?;
        if target(descriptor)? != stdin {
            return None;
        }
        let wait = input_wait(stdin.to_str()?)?;
        // `splice` also waits for a slow reader of its output.
        if call == libc::SYS_splice {
            let channel = std::fs::read_to_string(format!("/proc/{pid}/wchan")).ok()?;
            let input_channel = match wait {
                CommandWait::Terminal => "wait_woken",
                _ => "pipe_wait_readable",
            };
            if channel != input_channel {
                return None;
            }
        }
        Some(wait)
    }

    /// Whether a process that is neither in `command` nor started it can write
    /// to one of `pipes`, such as a job that detached from the command. The
    /// processes that started it are its idle adapter and this router. Another
    /// user's processes cannot be read and are not seen.
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    pub fn written_from_outside(
        pipes: &std::collections::BTreeSet<String>,
        command: &std::collections::BTreeSet<i32>,
    ) -> bool {
        let Ok(rows) = processes(&[]) else {
            return true;
        };
        let mut known = command.clone();
        for pid in command {
            let mut parent = rows.get(pid).map(|row| row.parent);
            while let Some(pid) = parent.filter(|pid| known.insert(*pid)) {
                parent = rows.get(&pid).map(|row| row.parent);
            }
        }
        rows.keys()
            .filter(|pid| !known.contains(pid))
            .any(|pid| writes_to(*pid, pipes))
    }

    #[cfg(target_os = "macos")]
    #[allow(dead_code)]
    pub fn written_from_outside(
        _pipes: &std::collections::BTreeSet<String>,
        _command: &std::collections::BTreeSet<i32>,
    ) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn writes_to(pid: i32, pipes: &std::collections::BTreeSet<String>) -> bool {
        let Ok(files) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        files.flatten().any(|file| {
            let is_pipe = std::fs::read_link(file.path())
                .is_ok_and(|target| target.to_str().is_some_and(|name| pipes.contains(name)));
            is_pipe && {
                let number = file.file_name();
                let info = std::fs::read_to_string(format!(
                    "/proc/{pid}/fdinfo/{}",
                    number.to_string_lossy()
                ));
                let flags = info.ok().and_then(|info| {
                    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
                    i32::from_str_radix(flags.trim(), 8).ok()
                });
                flags.is_none_or(|flags| flags & libc::O_ACCMODE != libc::O_RDONLY)
            }
        })
    }

    #[cfg(target_os = "macos")]
    pub fn processes(required: &[RequiredProcess]) -> io::Result<BTreeMap<i32, Process>> {
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return Err(observation_error(
                "sample-process-list",
                "proc_listallpids",
                "host",
                io::Error::last_os_error(),
            ));
        }
        let mut pids = vec![0i32; count as usize + 128];
        loop {
            let n = unsafe {
                libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32)
            };
            if n <= 0 {
                return Err(observation_error(
                    "sample-process-list",
                    "proc_listallpids",
                    "host",
                    io::Error::last_os_error(),
                ));
            }
            if (n as usize) < pids.len() {
                pids.truncate(n as usize);
                break;
            }
            pids.resize(pids.len() * 2, 0);
        }
        sample_processes(pids, required, process)
    }

    #[cfg(target_os = "macos")]
    pub fn footprint(p: &Process, role: &'static str) -> io::Result<u64> {
        // rusage_info_v0 from sys/resource.h: UUID then 10 u64 counters.
        let mut usage = [0u64; 12];
        let sample = if unsafe { libc::proc_pid_rusage(p.pid, 0, usage.as_mut_ptr().cast()) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            // phys_footprint includes compressed pages; RSS is only a lower bound.
            Ok(usage[9].max(usage[8]))
        };
        verified_footprint(p, role, sample, process(p.pid))
    }

    #[cfg(target_os = "macos")]
    pub fn resources(disks: &[PathBuf]) -> io::Result<Resources> {
        let total = sysctl::<u64>(MemoryMetric::Total)?;
        // Use the same read-only interface as Apple's memory_pressure utility.
        // The private kern.memorystatus_level sysctl is denied in managed sandboxes.
        unsafe extern "C" {
            fn memorystatus_get_level(level: *mut u32) -> libc::c_int;
        }
        let free = unsafe {
            read_memory_metric::<u32>(MemoryMetric::AvailablePercent, |value, _| {
                if memorystatus_get_level(value.as_mut_ptr()) != 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })?
        };
        if free > 100 {
            return Err(io::Error::other("invalid available memory percentage"));
        }
        let swap = sysctl::<libc::xsw_usage>(MemoryMetric::Swap)?;
        Ok(Resources {
            total,
            available: total / 100 * u64::from(free),
            pressure: sysctl(MemoryMetric::Pressure)?,
            swap: swap.xsu_used,
            disk: disks
                .iter()
                .map(|p| disk(p))
                .collect::<io::Result<Vec<_>>>()?
                .into_iter()
                .min()
                .unwrap_or(0),
        })
    }

    #[cfg(target_os = "linux")]
    fn stat(pid: i32) -> io::Result<Vec<String>> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let (_, fields) = text
            .rsplit_once(')')
            .ok_or_else(|| io::Error::other("invalid process stat"))?;
        Ok(fields.split_whitespace().map(str::to_owned).collect())
    }

    #[cfg(target_os = "linux")]
    pub fn process(pid: i32) -> io::Result<Process> {
        let f = stat(pid)?;
        let number = |at: usize| {
            f.get(at)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| io::Error::other("invalid process stat"))
        };
        if f.first().map(String::as_str) == Some("Z") {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Process {
            pid,
            parent: number(1)? as i32,
            group: number(2)? as i32,
            birth: number(19)?,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn processes(required: &[RequiredProcess]) -> io::Result<BTreeMap<i32, Process>> {
        let mut pids = Vec::new();
        let list_error = |e| observation_error("sample-process-list", "proc-directory", "host", e);
        for entry in std::fs::read_dir("/proc").map_err(list_error)? {
            let entry = entry.map_err(list_error)?;
            if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                pids.push(pid);
            }
        }
        sample_processes(pids, required, process)
    }

    #[cfg(target_os = "linux")]
    fn kb(text: &str, key: &str) -> io::Result<u64> {
        text.lines()
            .find_map(|line| {
                line.strip_prefix(key)
                    .and_then(|s| s.split_whitespace().next())
                    .and_then(|s| s.parse::<u64>().ok())
            })
            .map(|n| n * 1024)
            .ok_or_else(|| io::Error::other("memory counter unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub fn footprint(p: &Process, role: &'static str) -> io::Result<u64> {
        let sample = std::fs::read_to_string(format!("/proc/{}/status", p.pid))
            .and_then(|text| Ok(kb(&text, "VmRSS:")?.saturating_add(kb(&text, "VmSwap:")?)));
        verified_footprint(p, role, sample, process(p.pid))
    }

    #[cfg(target_os = "linux")]
    pub fn resources(disks: &[PathBuf]) -> io::Result<Resources> {
        let mem = std::fs::read_to_string("/proc/meminfo")?;
        Ok(Resources {
            total: kb(&mem, "MemTotal:")?,
            available: kb(&mem, "MemAvailable:")?,
            pressure: 1,
            swap: kb(&mem, "SwapTotal:")?.saturating_sub(kb(&mem, "SwapFree:")?),
            disk: disks
                .iter()
                .map(|p| disk(p))
                .collect::<io::Result<Vec<_>>>()?
                .into_iter()
                .min()
                .unwrap_or(0),
        })
    }
    #[cfg(test)]
    mod memory_tests {
        use super::*;

        #[test]
        fn footprint_requires_a_known_identity_even_when_counters_succeed() {
            let expected = Process {
                pid: 10,
                parent: 1,
                group: 10,
                birth: 100,
            };
            for counters_available in [false, true] {
                let sample = || {
                    if counters_available {
                        Ok(GIB)
                    } else {
                        Err(io::Error::from_raw_os_error(libc::EPERM))
                    }
                };
                for error in [io::ErrorKind::PermissionDenied, io::ErrorKind::InvalidData] {
                    let failure = verified_footprint(
                        &expected,
                        "owner-root",
                        sample(),
                        Err(io::Error::new(error, "private path or argument")),
                    )
                    .unwrap_err();
                    assert_eq!(failure.kind(), error);
                    let receipt = failure.to_string();
                    assert!(receipt.contains("phase=footprint-identity"));
                    assert!(receipt.contains(&format!("operation={IDENTITY_OPERATION}")));
                    assert!(receipt.contains("role=owner-root"));
                    assert!(!receipt.contains("private path or argument"));
                }
                for gone in [
                    io::Error::from(io::ErrorKind::NotFound),
                    io::Error::from_raw_os_error(libc::ESRCH),
                ] {
                    assert_eq!(
                        verified_footprint(&expected, "tracked", sample(), Err(gone)).unwrap(),
                        0
                    );
                }
                let mut reused = expected.clone();
                reused.birth += 1;
                assert_eq!(
                    verified_footprint(&expected, "tracked", sample(), Ok(reused)).unwrap(),
                    0
                );
                let current =
                    verified_footprint(&expected, "tracked", sample(), Ok(expected.clone()));
                if counters_available {
                    assert_eq!(current.unwrap(), GIB);
                } else {
                    let error = current.unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                    let receipt = error.to_string();
                    assert!(receipt.contains("phase=sample-footprint"));
                    assert!(receipt.contains(&format!("operation={FOOTPRINT_OPERATION}")));
                    assert!(receipt.contains("role=tracked"));
                    assert!(receipt.contains(&format!("errno=Some({})", libc::EPERM)));
                }
            }
        }

        #[test]
        fn identity_diagnostics_cannot_turn_a_denied_birth_read_into_an_exit() {
            let expected = Process {
                pid: 10,
                parent: 1,
                group: 10,
                birth: 100,
            };
            for short in [None, Some((5, 4, 0, 501))] {
                let denied = io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    IdentityReadFailure {
                        pid: expected.pid,
                        returned: 0,
                        errno: Some(libc::EPERM),
                        short_returned: if short.is_some() { 64 } else { 0 },
                        short_errno: short.is_none().then_some(libc::ESRCH),
                        short,
                    },
                );
                let failure =
                    verified_footprint(&expected, "tracked", Ok(GIB), Err(denied)).unwrap_err();
                assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
                let receipt = failure.to_string();
                assert!(receipt.contains("pid=10"));
                assert!(receipt.contains(&format!("errno=Some({})", libc::EPERM)));
                assert!(receipt.contains(&format!("short_status_flags_uid_ruid={short:?}")));
            }
        }

        #[test]
        fn denied_memory_metric_reports_which_probe_failed_and_why() {
            for metric in [
                MemoryMetric::Total,
                MemoryMetric::AvailablePercent,
                MemoryMetric::Swap,
                MemoryMetric::Pressure,
            ] {
                // This failure path never exposes the uninitialized value.
                let error = unsafe {
                    read_memory_metric::<u64>(metric, |_, size| {
                        // A failed call may also change the length: errno takes precedence.
                        *size = 0;
                        Err(io::Error::from_raw_os_error(libc::EPERM))
                    })
                }
                .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                let receipt = error.to_string();
                // These fields are the operator's diagnostic contract, not prose wording.
                assert!(receipt.contains(&format!("metric={}", metric.name().to_string_lossy())));
                assert!(receipt.contains("category=syscall"));
                assert!(receipt.contains(&format!("errno=Some({})", libc::EPERM)));
            }
        }

        #[test]
        fn unexpected_memory_metric_size_is_rejected_before_reading_value() {
            for actual in [0, 4, 16] {
                // A mismatched length must fail before reading the value.
                let error = unsafe {
                    read_memory_metric::<u64>(MemoryMetric::Total, |_, size| {
                        *size = actual;
                        Ok(())
                    })
                }
                .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                let receipt = error.to_string();
                assert!(receipt.contains("metric=hw.memsize"));
                assert!(receipt.contains("category=size-mismatch"));
                assert!(receipt.contains("expected=8"));
                assert!(receipt.contains(&format!("actual={actual}")));
                assert!(!receipt.contains("errno="));
            }
        }

        #[test]
        fn complete_memory_metric_preserves_the_sample() {
            // Initialize the complete u64 as a successful native read would.
            let value = unsafe {
                read_memory_metric::<u64>(MemoryMetric::Total, |value, _| {
                    value.write(64 * GIB);
                    Ok(())
                })
            }
            .unwrap();
            assert_eq!(value, 64 * GIB);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: i32, parent: i32, birth: u64) -> Process {
        Process {
            pid,
            parent,
            group: pid,
            birth,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zero_run_time_total_is_unknown() {
        let total = |threads: &[&str]| schedstat_total(threads.iter().map(|t| t.to_string()));
        assert_eq!(total(&["0 0 0\n"]), None);
        assert_eq!(total(&["1200 5 3\n"]), Some(1200));
        assert_eq!(total(&["1200 5 3\n", "0 0 0\n"]), Some(1200));
        assert_eq!(total(&["1200 5 3\n", ""]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_terminal_or_an_anonymous_pipe_is_an_input_wait() {
        for terminal in ["/dev/pts/3", "/dev/tty", "/dev/tty1", "/dev/ttyS0"] {
            assert_eq!(input_wait(terminal), Some(CommandWait::Terminal));
        }
        assert_eq!(
            input_wait("pipe:[123]"),
            Some(CommandWait::Pipe("pipe:[123]".into()))
        );
        for other in ["/dev/null", "/tmp/job.fifo", "socket:[123]"] {
            assert_eq!(input_wait(other), None);
        }
    }

    // A command the adapter's shell runs is a grandchild; unrelated processes
    // and the adapter itself are never its descendants.
    #[test]
    fn descendants_follow_parent_links_only() {
        let rows = BTreeMap::from([
            (10, p(10, 1, 100)),
            (11, p(11, 10, 110)),
            (12, p(12, 11, 120)),
            (20, p(20, 1, 200)),
            (21, p(21, 20, 210)),
        ]);
        assert_eq!(
            descendants_of(&rows, 10),
            std::collections::BTreeSet::from([(11, 110), (12, 120)])
        );
        assert!(descendants_of(&rows, 12).is_empty());
    }

    #[test]
    fn retains_detached_children_but_never_reused_pids_or_siblings() {
        let mut tree = Tree::new(p(10, 1, 100));
        tree.refresh(
            &BTreeMap::from([
                (10, p(10, 1, 100)),
                (11, p(11, 10, 101)),
                (12, p(12, 11, 102)),
                (13, p(13, 1, 103)),
                (14, p(14, 10, 104)),
            ]),
            14,
        );
        assert_eq!(tree.0.keys().copied().collect::<Vec<_>>(), [10, 11, 12]);
        tree.refresh(
            &BTreeMap::from([
                (11, p(11, 1, 201)),
                (12, p(12, 1, 102)),
                (13, p(13, 11, 202)),
                (15, p(15, 12, 105)),
            ]),
            14,
        );
        assert_eq!(tree.0.keys().copied().collect::<Vec<_>>(), [12, 15]);
    }

    #[test]
    fn group_cleanup_outlives_shell_but_does_not_take_a_reused_group() {
        let mut tree = Tree::new(p(10, 1, 100));
        let mut orphan = p(12, 1, 102);
        orphan.group = 10;
        tree.refresh(&BTreeMap::from([(12, orphan)]), 14);
        assert!(tree.0.contains_key(&12));
        tree.refresh(
            &BTreeMap::from([(10, p(10, 1, 300)), (15, p(15, 10, 301))]),
            14,
        );
        assert!(tree.0.is_empty());
    }

    #[test]
    fn recursive_launch_is_bounded_without_limiting_parallel_workers() {
        let mut tree = Tree::new(p(10, 1, 100));
        let parallel = (11..1011)
            .map(|pid| (pid, p(pid, 10, pid as u64)))
            .chain([(10, p(10, 1, 100))])
            .collect();
        tree.refresh(&parallel, -1);
        assert!(!tree.recursive_launch());
        let recursive = (11..50)
            .map(|pid| (pid, p(pid, pid - 1, pid as u64)))
            .chain([(10, p(10, 1, 100))])
            .collect();
        tree.refresh(&recursive, -1);
        assert!(tree.recursive_launch());
    }

    #[test]
    fn resource_floors_apply_during_work_including_compression_and_swap() {
        let mut r = Resources {
            total: 64 * GIB,
            available: 32 * GIB,
            pressure: 1,
            swap: 0,
            disk: 30 * GIB,
        };
        assert_eq!(r.violation(20 * GIB), None);
        assert_eq!(r.violation(60 * GIB), Some("process tree footprint"));
        r.disk = 9 * GIB;
        assert_eq!(r.violation(0), Some("disk floor"));
        r.disk = 30 * GIB;
        r.swap = 9 * GIB;
        assert_eq!(r.violation(0), Some("swap ceiling"));
        r.swap = 0;
        r.pressure = 2;
        assert_eq!(r.violation(0), Some("memory pressure"));
        r.pressure = 1;
        r.available = 7 * GIB;
        assert_eq!(r.violation(0), Some("host memory headroom"));
    }

    #[test]
    #[ignore = "host capability smoke: requires native process/memory/disk telemetry; run explicitly for activation"]
    fn host_native_sampling_is_available_and_footprint_nonzero() {
        let me = native::process(std::process::id() as i32).unwrap();
        assert_eq!(
            native::processes(&[(me.pid, "runner")])
                .unwrap()
                .get(&me.pid),
            Some(&me)
        );
        assert!(native::footprint(&me, "runner").unwrap() > 0);
        let r = native::resources(&[std::env::current_dir().unwrap()]).unwrap();
        assert!(r.total > 0 && r.disk > 0);
    }

    // This adapter retains every native read and cleanup effect. The successful
    // sample's pause boundary replaces a timing guess with an observed event.
    struct NativeOwner {
        native: NativeWatch,
        owner: std::process::Child,
        // Held outside the killed tree until every cleanup assertion finishes.
        _fixture_input: ChildStdin,
        descendants: Vec<Process>,
        owner_killed: bool,
    }

    impl Drop for NativeOwner {
        fn drop(&mut self) {
            for process in &self.descendants {
                if native::process(process.pid).is_ok_and(|now| now.birth == process.birth) {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
            let _ = self.owner.kill();
            let _ = self.owner.wait();
        }
    }

    impl WatchIo for NativeOwner {
        fn resources(&mut self) -> io::Result<Resources> {
            self.native.resources()
        }
        fn processes(
            &mut self,
            required: &[RequiredProcess],
        ) -> io::Result<BTreeMap<i32, Process>> {
            let rows = self.native.processes(required)?;
            if !self.owner_killed {
                for process in &self.descendants {
                    assert_eq!(
                        rows.get(&process.pid),
                        Some(process),
                        "host sample omitted a ready descendant"
                    );
                }
            }
            Ok(rows)
        }
        fn footprint(&mut self, process: &Process, role: &'static str) -> io::Result<u64> {
            self.native.footprint(process, role)
        }
        fn control_closed(&mut self) -> io::Result<bool> {
            // The fixture keeps its control channel open; owner death is the event.
            Ok(false)
        }
        fn ready(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn after_sample(&mut self) {
            assert!(!self.owner_killed, "watchdog missed the exited owner");
            self.owner.kill().unwrap();
            self.owner.wait().unwrap();
            self.owner_killed = true;
        }
        fn stop(&mut self, tree: &mut Tree, excluded: i32) {
            self.native.stop(tree, excluded);
        }
    }

    #[test]
    #[ignore = "host capability smoke: requires native telemetry, resource headroom, and process signalling; run explicitly for activation"]
    fn host_sampled_detached_descendants_are_cleaned_after_owner_death() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut owner = Command::new("/bin/sh")
            .args(["-c", "exec 3<&0; \"$1\" --ignored --exact resource_guard::tests::detached_fixture --nocapture <&3 3<&- & wait", "fixture"])
            .arg(std::env::current_exe().unwrap())
            .env("RESOURCE_DETACHED_FIXTURE", "1")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let fixture_input = owner.stdin.take().unwrap();
        let mut host = NativeOwner {
            native: NativeWatch {
                disks: [
                    std::env::current_dir().unwrap(),
                    PathBuf::from("/"),
                    std::env::temp_dir(),
                ],
            },
            owner,
            _fixture_input: fixture_input,
            descendants: vec![],
            owner_killed: false,
        };
        let stdout = host.owner.stdout.take().unwrap();
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "fixture exited before its ready receipt"
            );
            if let Some((_, pids)) = line.split_once("DETACHED_READY ") {
                for pid in pids.split_whitespace() {
                    host.descendants
                        .push(native::process(pid.parse().unwrap()).unwrap());
                }
                break;
            }
        }
        assert_eq!(host.descendants.len(), 2);
        assert_ne!(host.descendants[0].group, host.owner.id() as i32);
        assert_ne!(host.descendants[0].group, host.descendants[1].group);
        let root = native::process(host.owner.id() as i32).unwrap();
        let parent = native::process(std::process::id() as i32).unwrap();
        watch_with(
            root.clone(),
            root,
            (parent.pid, parent.birth),
            parent.pid,
            &mut host,
        )
        .unwrap();
        assert!(host.owner_killed);
        // SIGKILL completion is observed, never inferred from a fixed sleep. The
        // enclosing smoke job supplies its hang backstop.
        for process in &host.descendants {
            loop {
                match native::process(process.pid) {
                    Ok(now) if now.birth != process.birth => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(20)),
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            || error.raw_os_error() == Some(libc::ESRCH) =>
                    {
                        break;
                    }
                    Err(error) => panic!("cleanup observation unavailable: {error}"),
                }
            }
        }
    }

    #[test]
    #[ignore = "subprocess fixture, invoked only by the detached-descendant host smoke"]
    fn detached_fixture() {
        assert_eq!(
            std::env::var("RESOURCE_DETACHED_FIXTURE").as_deref(),
            Ok("1")
        );
        use std::os::unix::process::CommandExt;
        assert!(unsafe { libc::setsid() } > 0);
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::inherit())
            .process_group(0)
            .spawn()
            .unwrap();
        // The controller retains the pipe writer outside this entire tree.
        // Killing this fixture cannot make cat exit through EOF.
        println!("DETACHED_READY {} {}", std::process::id(), child.id());
        io::stdout().flush().unwrap();
        let _ = child.wait();
    }

    fn healthy() -> Resources {
        Resources {
            total: 64 * GIB,
            available: 32 * GIB,
            pressure: 1,
            swap: 0,
            disk: 30 * GIB,
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Unavailable {
        Resources,
        Processes,
        Footprint,
        Control,
    }

    struct Fixture {
        clock: Instant,
        complete_samples: usize,
        readings: std::collections::VecDeque<io::Result<Resources>>,
        unavailable: Option<Unavailable>,
        rounds: usize,
        ready: bool,
        pauses: usize,
        stopped: Vec<(Vec<i32>, i32)>,
        parent_exited: bool,
        per_pid_error: Option<(i32, io::ErrorKind)>,
        denied_rounds: usize,
        close_after_round: usize,
    }

    impl Fixture {
        fn is_unavailable(&self, phase: Unavailable) -> bool {
            self.unavailable == Some(phase) && self.rounds <= self.denied_rounds
        }

        fn new() -> Self {
            Self {
                clock: Instant::now(),
                complete_samples: 0,
                readings: [Ok(healthy()), Ok(healthy())].into(),
                unavailable: None,
                rounds: 0,
                ready: false,
                pauses: 0,
                stopped: vec![],
                parent_exited: false,
                per_pid_error: None,
                denied_rounds: usize::MAX,
                close_after_round: 2,
            }
        }

        fn run(&mut self) -> io::Result<()> {
            watch_with(p(10, 1, 100), p(10, 1, 100), (1, 1), 99, self)
        }
    }

    impl WatchIo for Fixture {
        fn resources(&mut self) -> io::Result<Resources> {
            if self.rounds > 0 && self.is_unavailable(Unavailable::Resources) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.readings
                .pop_front()
                .expect("unexpected resource sample")
        }

        fn processes(
            &mut self,
            required: &[RequiredProcess],
        ) -> io::Result<BTreeMap<i32, Process>> {
            self.rounds += 1;
            // A changed loop must fail deterministically rather than hang the test.
            assert!(
                self.rounds <= self.close_after_round,
                "watchdog ignored the terminal event"
            );
            if self.is_unavailable(Unavailable::Processes) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let mut rows = BTreeMap::from([
                (1, p(1, 0, 1)),
                (10, p(10, 1, 100)),
                (11, p(11, 10, 101)),
                (20, p(20, 1, 200)),
                (99, p(99, 10, 999)),
            ]);
            if self.parent_exited {
                rows.remove(&1);
            }
            // Use the same per-PID collection boundary as both native platforms.
            // Omit the failed PID from enumeration too, to exercise tracked rereads.
            let failed = self
                .per_pid_error
                .filter(|_| self.rounds >= 2 && self.rounds - 1 <= self.denied_rounds);
            if failed.is_some() && self.rounds == 3 {
                // Work spent rescanning must come out of the existing retry budget.
                self.clock += Duration::from_millis(15);
            }
            let pids = rows.keys().copied().filter(|pid| {
                !required.iter().any(|(required, _)| required == pid)
                    || failed.is_none_or(|(bad, _)| bad != *pid)
            });
            native::sample_processes(pids, required, |pid| {
                if let Some((_, error)) = failed.filter(|(bad, _)| *bad == pid) {
                    return Err(if error == io::ErrorKind::PermissionDenied {
                        io::Error::from_raw_os_error(libc::EPERM)
                    } else {
                        error.into()
                    });
                }
                rows.get(&pid)
                    .cloned()
                    .ok_or_else(|| io::ErrorKind::NotFound.into())
            })
        }

        fn footprint(&mut self, _: &Process, _: &'static str) -> io::Result<u64> {
            if self.is_unavailable(Unavailable::Footprint) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(GIB)
        }

        fn control_closed(&mut self) -> io::Result<bool> {
            if self.is_unavailable(Unavailable::Control) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(self.rounds == self.close_after_round)
        }

        fn ready(&mut self) -> io::Result<()> {
            self.ready = true;
            Ok(())
        }

        fn now(&self) -> Instant {
            self.clock
        }

        fn pause(&mut self, duration: Duration) {
            self.clock += duration;
            self.pauses += 1;
        }

        fn after_sample(&mut self) {
            self.complete_samples += 1;
            self.pause(INTERVAL);
        }

        fn stop(&mut self, tree: &mut Tree, excluded: i32) {
            self.stopped
                .push((tree.0.keys().copied().collect(), excluded));
        }
    }

    #[test]
    fn unavailable_startup_telemetry_never_releases_launch() {
        let mut host = Fixture::new();
        host.readings = [Err(io::ErrorKind::PermissionDenied.into())].into();
        assert_eq!(
            host.run().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!host.ready);
        assert!(host.stopped.is_empty());
    }

    #[test]
    fn resource_pressure_prevents_launch_and_stops_an_active_tree() {
        let mut pressure = healthy();
        pressure.pressure = 2;
        let mut host = Fixture::new();
        host.readings = [Ok(pressure)].into();
        assert!(host.run().is_err());
        assert!(!host.ready);
        assert!(host.stopped.is_empty());

        let mut pressure = healthy();
        pressure.pressure = 2;
        let mut host = Fixture::new();
        host.readings = [Ok(healthy()), Ok(pressure)].into();
        host.run().unwrap();
        assert!(host.ready);
        assert_eq!(host.stopped, [(vec![10, 11], 99)]);
        assert_eq!(host.pauses, 0);
    }

    #[test]
    fn lost_telemetry_stops_the_owned_tree_without_touching_siblings() {
        for unavailable in [
            Unavailable::Resources,
            Unavailable::Processes,
            Unavailable::Footprint,
            Unavailable::Control,
        ] {
            let mut host = Fixture::new();
            host.unavailable = Some(unavailable);
            host.close_after_round = 4;
            host.readings.extend([Ok(healthy()), Ok(healthy())]);
            let started = host.clock;
            assert!(host.run().is_err());
            assert!(host.ready);
            let owned = if matches!(unavailable, Unavailable::Processes) {
                vec![10]
            } else {
                vec![10, 11]
            };
            assert_eq!(host.stopped, [(owned, 99)]);
            assert_eq!(host.complete_samples, 0);
            assert_eq!(host.clock - started, INTERVAL);
        }
    }

    #[test]
    fn healthy_work_continues_until_control_closes_then_only_children_stop() {
        let mut host = Fixture::new();
        host.run().unwrap();
        assert!(host.ready);
        assert_eq!(host.pauses, 1);
        assert_eq!(host.stopped, [(vec![11], 10)]);
    }

    #[test]
    fn a_transient_denial_requires_fresh_telemetry_before_work_continues() {
        for unavailable in [Unavailable::Processes, Unavailable::Footprint] {
            // The retry must reach the fresh memory-pressure violation. Treating
            // denied data as zero, or reusing healthy counters, would miss it.
            let mut host = Fixture::new();
            host.unavailable = Some(unavailable);
            host.denied_rounds = 1;
            host.close_after_round = 3;
            let mut pressure = healthy();
            pressure.pressure = 2;
            host.readings = if unavailable == Unavailable::Footprint {
                [Ok(healthy()), Ok(healthy()), Ok(pressure)].into()
            } else {
                [Ok(healthy()), Ok(pressure)].into()
            };
            host.run().unwrap();
            assert_eq!(host.stopped, [(vec![10, 11], 99)]);
            assert_eq!(host.pauses, 1);
        }

        // A child denied after discovery remains owned through recovery and is
        // cleaned up normally when the controller closes its control channel.
        let mut host = Fixture::new();
        host.per_pid_error = Some((11, io::ErrorKind::PermissionDenied));
        host.denied_rounds = 2;
        host.close_after_round = 5;
        host.readings.push_back(Ok(healthy()));
        host.run().unwrap();
        assert_eq!(host.stopped, [(vec![11], 10)]);
        assert_eq!(host.complete_samples, 2);
    }

    #[test]
    fn malformed_identity_is_not_retried() {
        let mut host = Fixture::new();
        host.per_pid_error = Some((11, io::ErrorKind::InvalidData));
        assert_eq!(host.run().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(host.pauses, 1);
        assert_eq!(host.stopped, [(vec![10, 11], 99)]);
    }

    #[test]
    fn losing_the_launcher_stops_the_whole_owned_tree() {
        let mut host = Fixture::new();
        host.parent_exited = true;
        host.run().unwrap();
        assert!(host.ready);
        assert_eq!(host.stopped, [(vec![10, 11], 99)]);
        assert_eq!(host.pauses, 0);
    }

    #[test]
    fn denied_native_identity_preserves_the_tracked_tree_for_cleanup() {
        // Parent, owner/root, and a child discovered on the first healthy sample.
        for (pid, role) in [(1, "launcher"), (10, "owner-root"), (11, "tracked")] {
            let mut host = Fixture::new();
            host.per_pid_error = Some((pid, io::ErrorKind::PermissionDenied));
            host.close_after_round = 4;
            let started = host.clock;
            let error = host.run().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let receipt = error.to_string();
            // These bounded diagnostic fields let an operator attribute a refusal.
            assert!(receipt.contains("phase=sample-identity"));
            assert!(receipt.contains(&format!("operation={}", native::IDENTITY_OPERATION)));
            assert!(receipt.contains(&format!("role={role}")));
            assert!(receipt.contains(&format!("errno=Some({})", libc::EPERM)));
            assert_eq!(host.clock - started, INTERVAL * 2);
            assert_eq!(host.stopped, [(vec![10, 11], 99)]);
        }
    }

    #[test]
    fn native_exit_and_inaccessible_unrelated_process_allow_normal_cleanup() {
        for (pid, error, stopped) in [
            (11, io::ErrorKind::NotFound, vec![]),
            (20, io::ErrorKind::PermissionDenied, vec![11]),
        ] {
            let mut host = Fixture::new();
            host.per_pid_error = Some((pid, error));
            host.run().unwrap();
            assert_eq!(host.pauses, 1);
            assert_eq!(host.stopped, [(stopped, 10)]);
        }
    }
}
