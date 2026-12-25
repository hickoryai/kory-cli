//! PID 1 of the sandbox, and the process that becomes the agent.
//!
//! The root is an allowlist: a new empty file system that receives only what
//! `Sandbox` names. Everything else on the machine has no path in here.

use std::convert::Infallible;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, ensure};

use super::sys;

/// The bytes the two sides exchange. After `FAILED` comes the reason.
pub(super) const NAMESPACES_READY: u8 = b'n';
pub(super) const NETWORK_READY: u8 = b'g';
pub(super) const LISTENING: u8 = b'l';
const FAILED: u8 = b'!';

/// Stands where the adapter expects its sign-in. The router's model proxy
/// replaces it with the account's real token on every request.
const PLACEHOLDER: &str = r#"{"claudeAiOauth":{"accessToken":"kory-ticket-placeholder","refreshToken":"","expiresAt":4102444800000,"scopes":["user:inference","user:profile"]}}"#;
const HOST: &str = "ticket";
/// The sandbox's own address, which slirp4netns fixes.
pub(super) const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 100);
/// The address is a /32 so the rest of slirp4netns's network, its resolver
/// included, has no direct route.
const NETWORK: &str = "\
link set lo up
address add 10.0.2.100/32 dev tap0
link set tap0 up
route add default via 10.0.2.2 dev tap0 onlink
route add unreachable 0.0.0.0/8
route add unreachable 10.0.0.0/8
route add unreachable 172.16.0.0/12
route add unreachable 192.168.0.0/16
route add unreachable 169.254.0.0/16
route add unreachable 100.64.0.0/10
route add unreachable 192.0.0.0/24
route add unreachable 198.18.0.0/15
route add unreachable 224.0.0.0/4
route add unreachable 240.0.0.0/4
";
const NO_IPV6: &str = "route add unreachable ::/0\n";
const BLOCKED: [&str; 13] = [
    "10.0.2.2:53",
    "10.0.2.3:53",
    "10.255.255.254:53",
    "172.16.0.1:53",
    "192.168.0.1:53",
    "169.254.169.254:80",
    "100.64.0.1:53",
    "0.0.0.1:53",
    "192.0.0.1:53",
    "198.18.0.1:53",
    "224.0.0.1:53",
    "240.0.0.1:53",
    "[2001:4860:4860::8888]:53",
];
pub(super) const SYSTEM: [&str; 7] = [
    "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32",
];
const SETTINGS: [&str; 24] = [
    "alternatives",
    "bash.bashrc",
    "ca-certificates",
    "ca-certificates.conf",
    "crypto-policies",
    "debian_version",
    "fonts",
    "group",
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    "locale.alias",
    "localtime",
    "login.defs",
    "mime.types",
    "nsswitch.conf",
    "os-release",
    "passwd",
    "pki",
    "profile",
    "protocols",
    "services",
    "ssl",
    "timezone",
];
const DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

pub(super) struct Mount {
    source: PathBuf,
    target: PathBuf,
    read_only: bool,
}

impl Mount {
    /// `source` must be a real path: links are not resolved inside.
    pub(super) fn at(source: PathBuf, target: PathBuf, read_only: bool) -> Self {
        Self {
            source,
            target,
            read_only,
        }
    }

    pub(super) fn writable(path: &Path) -> Self {
        Self::at(path.into(), path.into(), false)
    }

    pub(super) fn read_only(path: &Path) -> Self {
        Self::at(path.into(), path.into(), true)
    }
}

pub(super) struct Sandbox {
    pub(super) mounts: Vec<Mount>,
    /// Links to make: where, and to what.
    pub(super) links: Vec<(PathBuf, PathBuf)>,
    /// Empty, writable, and gone with the sandbox.
    pub(super) private: Vec<PathBuf>,
    pub(super) credentials: PathBuf,
    pub(super) git_config: String,
    /// Must not be writable inside.
    pub(super) protected: Vec<PathBuf>,
    /// Must not exist inside.
    pub(super) hidden: Vec<PathBuf>,
    pub(super) cwd: PathBuf,
    pub(super) resolver: Ipv4Addr,
    /// The machine's own addresses. slirp4netns connects from the machine, so
    /// even a public one would reach its services without passing a firewall.
    pub(super) machine: Vec<Ipv4Addr>,
    pub(super) ports: Vec<u16>,
    pub(super) ip: PathBuf,
    pub(super) command: String,
    pub(super) args: Vec<String>,
    pub(super) confirmation: String,
}

/// Build the sandbox and run the agent in it. Returns only after a failure,
/// which it has reported on `channel`.
pub(super) fn run(sandbox: &Sandbox, uid: libc::uid_t, gid: libc::gid_t, channel: UnixStream) {
    let mut report = &channel;
    let Err(error) = build(sandbox, uid, gid, &channel);
    let _ = report.write_all(&[FAILED]);
    let _ = report.write_all(format!("{error:#}").as_bytes());
}

fn build(
    sandbox: &Sandbox,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mut channel: &UnixStream,
) -> anyhow::Result<Infallible> {
    sys::die_with_parent()?;
    // Whoever started the launcher may have a terminal, which the agent could open.
    sys::check(unsafe { libc::setsid() })?;
    // An agent that were user 0 here would keep capabilities across an exec.
    let inner = |id: u32| if id == 0 { 1000 } else { id };
    std::fs::write("/proc/self/setgroups", "deny")?;
    std::fs::write("/proc/self/uid_map", format!("{} {uid} 1", inner(uid)))?;
    std::fs::write("/proc/self/gid_map", format!("{} {gid} 1", inner(gid)))?;
    sys::check(unsafe { libc::sethostname(HOST.as_ptr().cast(), HOST.len()) })?;
    let _ = sys::new_keyring();

    channel.write_all(&[NAMESPACES_READY])?;
    let mut byte = [0];
    channel.read_exact(&mut byte)?;
    ensure!(byte == [NETWORK_READY], "no network");
    let machine = sandbox
        .machine
        .iter()
        .map(|address| format!("route add unreachable {address}/32\n"));
    let network: String = std::iter::once(NETWORK.to_owned()).chain(machine).collect();
    configure(&sandbox.ip, &network).context("cannot set the network blocks")?;
    // Fails where the kernel has no IPv6. The check below decides.
    let _ = configure(&sandbox.ip, NO_IPV6);
    let listeners = sandbox
        .ports
        .iter()
        .map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)))
        .collect::<Result<Vec<_>, _>>()?;
    sys::send_listeners(channel, LISTENING, &listeners)?;
    drop(listeners);

    mount_all(sandbox)?;
    sys::drop_privileges().context("cannot drop privileges")?;
    // This process still runs kory from the machine's writable mount. The agent
    // has the same user and could change the file through `/proc/1/exe`.
    sys::hide_process()?;
    std::env::set_current_dir(&sandbox.cwd)?;

    let agent = sys::check(unsafe { libc::fork() })?;
    if agent == 0 {
        return become_agent(sandbox, channel);
    }
    // PID 1 stays as the reaper, with nothing of the agent's or the launcher's.
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    for stream in [0, 1] {
        sys::redirect(null.as_raw_fd(), stream)?;
    }
    sys::close_from(3)?;
    reap(agent)
}

/// Wait for the agent. Whatever it left running ends with this process.
fn reap(agent: libc::pid_t) -> ! {
    loop {
        let mut status = 0;
        let ended = unsafe { libc::waitpid(-1, &mut status, 0) };
        if ended == agent {
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                128 + libc::WTERMSIG(status)
            };
            unsafe { libc::_exit(code) };
        }
    }
}

fn become_agent(sandbox: &Sandbox, channel: &UnixStream) -> anyhow::Result<Infallible> {
    const REPORT: libc::c_int = 3;
    let mut found = sandbox
        .exposed()
        .context("the sandbox could not be checked")?;
    // Closes itself on exec, which is how the launcher learns of the start.
    if channel.as_raw_fd() != REPORT {
        sys::check(unsafe { libc::dup3(channel.as_raw_fd(), REPORT, libc::O_CLOEXEC) })?;
    }
    sys::close_from(REPORT + 1)?;
    let open = std::fs::read_dir("/proc/self/fd")?.count();
    // 0, 1, 2, the report and the listing itself.
    if open != 5 {
        found.push("an open descriptor".into());
    }
    let result = (|| {
        ensure!(found.is_empty(), "visible inside: {}", found.join(", "));
        let mut stdout = std::io::stdout();
        writeln!(stdout, "{}", sandbox.confirmation)?;
        stdout.flush()?;
        Err(Command::new(&sandbox.command)
            .args(&sandbox.args)
            .current_dir(&sandbox.cwd)
            .exec())
        .context("cannot start the adapter")
    })();
    let Err(error) = &result else { return result };
    // The caller's descriptor is closed by now, so the report is written here.
    let text = format!("{}{error:#}", char::from(FAILED));
    unsafe {
        libc::write(REPORT, text.as_ptr().cast(), text.len());
        libc::_exit(1)
    }
}

impl Sandbox {
    /// What this process can reach and must not. Asked as the agent, with the
    /// agent's rights.
    fn exposed(&self) -> anyhow::Result<Vec<String>> {
        let mut found = Vec::new();
        let mut wrong = |is: bool, what: String| {
            if is {
                found.push(what);
            }
        };
        let status = std::fs::read_to_string("/proc/self/status")?;
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
        };
        for set in ["CapInh:", "CapPrm:", "CapEff:", "CapBnd:", "CapAmb:"] {
            let empty = field(set).is_some_and(|set| set.bytes().all(|digit| digit == b'0'));
            wrong(!empty, format!("capabilities ({set})"));
        }
        wrong(field("NoNewPrivs:") != Some("1"), "new privileges".into());
        wrong(unsafe { libc::geteuid() } == 0, "user 0".into());
        wrong(std::fs::File::open("/dev/tty").is_ok(), "a terminal".into());
        wrong(
            std::fs::metadata("/proc/1/exe").is_ok(),
            "the first process".into(),
        );

        for process in std::fs::read_dir("/proc")? {
            let name = process?.file_name();
            let pid = name.to_str().and_then(|name| name.parse::<u32>().ok());
            let other = pid.is_some_and(|pid| pid != 1 && pid != std::process::id());
            wrong(other, "another process".into());
        }
        for path in &self.hidden {
            let absent = std::fs::symlink_metadata(path).is_err();
            wrong(!absent, path.display().to_string());
        }
        for path in &self.protected {
            wrong(
                writable(path)?,
                format!("write access to {}", path.display()),
            );
        }
        wrong(writable(Path::new("/proc/sys"))?, "kernel settings".into());
        let credentials = std::fs::read_to_string(&self.credentials)?;
        wrong(credentials != PLACEHOLDER, "a sign-in".into());

        // Connecting a datagram socket only looks for a route. Nothing is sent.
        let route = |to: SocketAddr| {
            let any = if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
            UdpSocket::bind(any).and_then(|socket| socket.connect(to))
        };
        for address in BLOCKED {
            wrong(route(address.parse()?).is_ok(), address.into());
        }
        for address in &self.machine {
            wrong(route((*address, 53).into()).is_ok(), address.to_string());
        }
        route((self.resolver, 53).into()).context("no route to the resolver")?;
        Ok(found)
    }
}

fn writable(path: &Path) -> anyhow::Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    Ok(unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
}

fn configure(ip: &Path, commands: &str) -> anyhow::Result<()> {
    let mut command = Command::new(ip);
    command
        .args(["-batch", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    unsafe { command.pre_exec(sys::pass_net_admin) };
    let mut child = command.spawn()?;
    child
        .stdin
        .take()
        .context("no input")?
        .write_all(commands.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Where the machine's own files are while the new root is built.
const OLD: &str = "/old";
const NEW: &str = "/new";

fn old(path: &Path) -> PathBuf {
    Path::new(OLD).join(path.strip_prefix("/").unwrap_or(path))
}

fn new(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    Path::new(NEW).join(path.strip_prefix("/").unwrap_or(path))
}

fn mount_all(sandbox: &Sandbox) -> anyhow::Result<()> {
    let staging = Path::new("/tmp");
    sys::mount(
        None,
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
        None,
    )?;
    empty(staging, "0755")?;
    for folder in ["new", "old"] {
        std::fs::create_dir(staging.join(folder))?;
    }
    sys::pivot_root(staging, &staging.join("old"))?;
    std::env::set_current_dir("/")?;
    empty(Path::new(NEW), "0755")?;

    system()?;
    std::fs::write(
        new("/etc/resolv.conf"),
        format!("nameserver {}\n", sandbox.resolver),
    )?;
    std::fs::write(new("/etc/hosts"), format!("127.0.0.1 localhost {HOST}\n"))?;
    std::fs::write(new("/etc/gitconfig"), &sandbox.git_config)?;

    // Outer folders first, so a mount never hides one made before it.
    enum Step<'a> {
        Private(&'a Path),
        Bind(&'a Mount),
    }
    let private = sandbox.private.iter().map(|path| Step::Private(path));
    let mut steps: Vec<Step> = private
        .chain(sandbox.mounts.iter().map(Step::Bind))
        .collect();
    steps.sort_by_key(|step| match step {
        Step::Private(path) => path.components().count(),
        Step::Bind(mount) => mount.target.components().count(),
    });
    for step in steps {
        match step {
            Step::Private(path) => {
                std::fs::create_dir_all(new(path))?;
                empty(&new(path), "0700")
            }
            Step::Bind(mount) => bind(mount),
        }?;
    }
    for (link, target) in &sandbox.links {
        let link = new(link);
        if std::fs::symlink_metadata(&link).is_err() {
            std::fs::create_dir_all(link.parent().context("no folder")?)?;
            std::os::unix::fs::symlink(target, &link)
                .with_context(|| link.display().to_string())?;
        }
    }
    std::fs::write("/placeholder", PLACEHOLDER)?;
    let credentials = new(&sandbox.credentials);
    attach(Path::new("/placeholder"), &credentials, true)?;

    sys::restrict(Path::new(NEW), sys::RDONLY | sys::NOSUID, false)?;
    std::env::set_current_dir(NEW)?;
    // Stacks the old root over the new one, then drops it with everything in it.
    let here = Path::new(".");
    sys::pivot_root(here, here)?;
    sys::detach(here)?;
    std::env::set_current_dir("/")?;
    Ok(())
}

/// The parts of a Linux system every program expects.
fn system() -> anyhow::Result<()> {
    for folder in SYSTEM.map(Path::new) {
        let Ok(kind) = std::fs::symlink_metadata(old(folder)) else {
            continue;
        };
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(old(folder))?, new(folder))?;
        } else {
            bind(&Mount::read_only(folder))?;
        }
    }
    std::fs::create_dir(new("/etc"))?;
    for name in SETTINGS {
        let path = Path::new("/etc").join(name);
        let Ok(kind) = std::fs::symlink_metadata(old(&path)) else {
            continue;
        };
        if kind.is_symlink() {
            // Every distribution points these into /usr.
            std::os::unix::fs::symlink(std::fs::read_link(old(&path))?, new(&path))?;
        } else {
            bind(&Mount::read_only(&path))?;
        }
    }

    std::fs::create_dir(new("/proc"))?;
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    sys::mount(
        Some(Path::new("proc")),
        &new("/proc"),
        Some("proc"),
        flags,
        None,
    )
    .context("cannot mount /proc")?;
    attach(&new("/proc/sys"), &new("/proc/sys"), true)?;

    std::fs::create_dir(new("/dev"))?;
    for name in DEVICES {
        let device = Path::new("/dev").join(name);
        std::fs::File::create(new(&device))?;
        // Without `nodev`, or the device would not open.
        sys::mount(
            Some(&old(&device)),
            &new(&device),
            None,
            libc::MS_BIND,
            None,
        )
        .with_context(|| device.display().to_string())?;
    }
    for (name, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        std::os::unix::fs::symlink(target, new(Path::new("/dev").join(name)))?;
    }
    std::fs::create_dir(new("/dev/shm"))?;
    empty(&new("/dev/shm"), "1777")?;
    std::fs::create_dir(new("/dev/pts"))?;
    let options = "newinstance,ptmxmode=0666,mode=0620";
    sys::mount(
        Some(Path::new("devpts")),
        &new("/dev/pts"),
        Some("devpts"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some(options),
    )
    .context("cannot mount /dev/pts")
}

fn empty(target: &Path, mode: &str) -> anyhow::Result<()> {
    sys::mount(
        Some(Path::new("tmpfs")),
        target,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(&format!("mode={mode}")),
    )
    .with_context(|| format!("cannot mount {}", target.display()))
}

/// Show one of the machine's own files or folders inside.
fn bind(mount: &Mount) -> anyhow::Result<()> {
    let (source, target) = (old(&mount.source), new(&mount.target));
    let kind = std::fs::symlink_metadata(&source)
        .with_context(|| format!("{} is missing", mount.source.display()))?;
    if kind.is_dir() {
        std::fs::create_dir_all(&target)
    } else if std::fs::symlink_metadata(&target).is_err() {
        std::fs::create_dir_all(target.parent().context("no folder")?)
            .and_then(|()| std::fs::File::create(&target).map(drop))
    } else {
        Ok(())
    }
    .with_context(|| format!("cannot place {}", mount.target.display()))?;
    attach(&source, &target, mount.read_only)
}

fn attach(source: &Path, target: &Path, read_only: bool) -> anyhow::Result<()> {
    let flags = libc::MS_BIND | libc::MS_REC;
    let write = if read_only { sys::RDONLY } else { 0 };
    sys::mount(Some(source), target, None, flags, None)
        .and_then(|()| sys::restrict(target, write | sys::NOSUID | sys::NODEV, true))
        .with_context(|| format!("cannot mount {}", target.display()))
}
