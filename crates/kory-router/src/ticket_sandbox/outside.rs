//! The launcher outside the sandbox: request checks, the mark, slirp4netns and
//! the port forwarding.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context as _, bail, ensure};
use serde::Deserialize;

use super::inside::{self, Mount, Sandbox};
use super::marker::{self, Marker};
use super::{LaunchArgs, sys, without_deleted};

const MAX_REQUEST: usize = 1 << 20;
/// What an agent receives from the router's environment, besides `LC_*` and the
/// names the host lists.
const PASSED: [&str; 11] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TZ",
    "TERM",
    "TMPDIR",
    "CLAUDE_CONFIG_DIR",
    BASE_URL,
];
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
/// Programs an agent runs that may be installed outside the system folders.
const TOOLS: [&str; 4] = ["node", "claude", "uv", "uvx"];
/// Git settings that would run programs for whoever uses the checkout next.
/// `commondir` can point git at other settings, so it is pinned too.
const GIT_SETTINGS: [&str; 5] = ["config", "config.worktree", "hooks", "info", "commondir"];
const COMMONDIR: &str = ".\n";

/// The line the router writes. Every field is required and no other is allowed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    event: String,
    launch_id: String,
    claim_id: String,
    session: String,
    checkout: PathBuf,
    cwd: PathBuf,
    command: String,
    args: Vec<String>,
}

/// Returns only when the launch is refused. Otherwise the process ends with the
/// agent's exit status.
pub(super) fn run(args: LaunchArgs) -> anyhow::Result<Infallible> {
    clean_environment(&args)?;
    // Descriptors that a router started by another program may have passed on.
    sys::close_from(3)?;
    let router = Router::parent()?;
    let request: Request =
        serde_json::from_slice(&read_line()?).context("the launch request is not valid")?;
    let ports = router.listeners()?;
    let launch = Launch::check(&args, &request, &router, &ports)?;

    marker::bind_router(
        &launch.marker_dir,
        &router.record,
        &request.session,
        &request.launch_id,
    )?;
    let name = launch.cwd.file_name().context("no checkout name")?;
    let mut mark = launch.marks.join(name).into_os_string();
    mark.push(".json");
    let mark = Marker::set(
        mark.into(),
        &launch.cwd,
        &request.session,
        &request.claim_id,
        &request.launch_id,
    )?;
    // After the mark: from here on the checkout is changed.
    let sandbox = launch.sandbox(&args, &request, &router, &ports)?;
    start(&args, sandbox, mark, &ports.tcp)
}

/// Start again with only the allowed variables. Removing them later is not
/// enough: `/proc/1/environ` inside shows what a process started with.
fn clean_environment(args: &LaunchArgs) -> anyhow::Result<()> {
    let passed = |name: &OsStr| {
        let Some(name) = name.to_str() else {
            return false;
        };
        let listed = PASSED.contains(&name)
            || name.starts_with("LC_")
            || args.pass_env.iter().any(|passed| passed == name);
        listed && !crate::accounts::AUTH_ENV.contains(&name)
    };
    if std::env::vars_os().all(|(name, _)| passed(&name)) {
        return Ok(());
    }
    let mut own = std::env::args_os();
    let mut again = Command::new("/proc/self/exe");
    if let Some(name) = own.next() {
        again.arg0(name);
    }
    again
        .args(own)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| passed(name)));
    if args.state.is_none()
        && let Some(state) = state_file()
    {
        again.arg("--state").arg(state);
    }
    Err(again.exec()).context("cannot start again with a clean environment")
}

/// The state database of the router that started this process.
fn state_file() -> Option<PathBuf> {
    let config = std::env::var_os("KORY_ROUTER_CONFIG")?;
    let config = crate::config::Config::load_or_default(Path::new(&config)).ok()?;
    Some(config.state_file)
}

/// By byte: anything after the line belongs to the agent.
fn read_line() -> anyhow::Result<Vec<u8>> {
    let mut input = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut line = Vec::new();
    let mut byte = [0];
    while line.last() != Some(&b'\n') {
        ensure!(line.len() < MAX_REQUEST, "the launch request is too long");
        ensure!(input.read(&mut byte)? == 1, "no launch request");
        line.push(byte[0]);
    }
    Ok(line)
}

/// The process that started this one.
struct Router {
    pid: libc::pid_t,
    /// `<pid>-<start time>`: one process, also after its pid is reused.
    record: String,
    /// Where its program was started from.
    program: PathBuf,
}

struct Listeners {
    tcp: BTreeSet<u16>,
    unix: Vec<PathBuf>,
}

impl Router {
    fn parent() -> anyhow::Result<Self> {
        let pid = unsafe { libc::getppid() };
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).context("no parent process")?;
        let program = without_deleted(&exe);
        // By path and not by file: an installed update replaces the file while
        // routers keep running the old one.
        ensure!(
            program == without_deleted(&std::fs::read_link("/proc/self/exe")?),
            "the parent process is not this kory"
        );
        let birth =
            crate::resource_guard::process_birth(pid as u32).context("no parent process")?;
        Ok(Self {
            pid,
            record: format!("{pid}-{birth}"),
            program,
        })
    }

    /// The loopback TCP ports and Unix sockets the router listens on now.
    fn listeners(&self) -> anyhow::Result<Listeners> {
        let mut sockets = BTreeSet::new();
        for fd in std::fs::read_dir(format!("/proc/{}/fd", self.pid))? {
            if let Ok(target) = std::fs::read_link(fd?.path())
                && let Some(inode) = target.to_str().and_then(socket_inode)
            {
                sockets.insert(inode.to_owned());
            }
        }
        let read = |table: &str| std::fs::read_to_string(format!("/proc/{}/net/{table}", self.pid));
        Ok(Listeners {
            tcp: tcp_ports(&read("tcp")?, &sockets),
            unix: unix_sockets(&read("unix")?, &sockets),
        })
    }
}

fn socket_inode(link: &str) -> Option<&str> {
    link.strip_prefix("socket:[")?.strip_suffix(']')
}

fn tcp_ports(table: &str, sockets: &BTreeSet<String>) -> BTreeSet<u16> {
    const LISTEN: &str = "0A";
    let loopback = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (address, port) = fields.get(1)?.split_once(':')?;
            let listens = *fields.get(3)? == LISTEN && address == loopback;
            (listens && sockets.contains(*fields.get(9)?))
                .then(|| u16::from_str_radix(port, 16).ok())?
        })
        .collect()
}

fn unix_sockets(table: &str, sockets: &BTreeSet<String>) -> Vec<PathBuf> {
    const ACCEPTS: &str = "00010000";
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let accepts = fields.nth(3)? == ACCEPTS;
            let inode = fields.nth(2)?;
            let path = line.split_once(&format!(" {inode} "))?.1;
            (accepts && path.starts_with('/') && sockets.contains(inode)).then(|| path.into())
        })
        .collect()
}

/// A request that passed every check.
struct Launch {
    marker_dir: PathBuf,
    /// Where this checkout's mark goes.
    marks: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
    temp: PathBuf,
    runtime: PathBuf,
    state: Option<PathBuf>,
}

impl Launch {
    fn check(
        args: &LaunchArgs,
        request: &Request,
        router: &Router,
        listeners: &Listeners,
    ) -> anyhow::Result<Self> {
        ensure!(request.event == "ticket_launch", "not a launch request");
        ensure!(
            plain_id(&request.launch_id) && !request.launch_id.starts_with('.'),
            "the launch ID is not valid"
        );
        ensure!(
            plain_id(&request.claim_id) && plain_id(&request.session),
            "the claim or session is not valid"
        );
        ensure!(
            request.command == args.adapter,
            "only the Claude adapter may serve a ticket"
        );
        for tool in [&args.slirp4netns, &args.ip] {
            ensure!(
                tool.is_absolute() && tool.is_file(),
                "{} is missing",
                tool.display()
            );
        }

        let root = args
            .checkout_root
            .canonicalize()
            .context("--checkout-root")?;
        let children = args.planner_workspaces.canonicalize().ok();
        let within = |path: &Path, folder: &Path| path.parent() == Some(folder);
        real_checkout(&request.checkout)?;
        ensure!(within(&request.checkout, &root), "unknown checkout");
        ensure!(
            args.marker_dir.is_absolute(),
            "--marker-dir is not absolute"
        );
        let mut marks = args.marker_dir.clone();
        if request.cwd != request.checkout {
            real_checkout(&request.cwd)?;
            let in_children = children.is_some_and(|folder| within(&request.cwd, &folder));
            ensure!(
                in_children || within(&request.cwd, &root),
                "unknown working folder"
            );
            let state = args.state.as_deref().context("no router state")?;
            ensure!(
                workspace_holder(state, &request.cwd)?.as_deref() == Some(&request.session),
                "the working folder is not a workspace of this session"
            );
            if in_children {
                marks.push("workspaces");
            }
        }

        for refused in &args.refuse_checkout {
            ensure!(refused.is_absolute(), "--refuse-checkout is not absolute");
            let folder = refused
                .canonicalize()
                .with_context(|| format!("--refuse-checkout {}", refused.display()))?;
            ensure!(
                !folder.starts_with(&request.checkout) && !folder.starts_with(&request.cwd),
                "{} is this checkout, which no ticket may use",
                refused.display()
            );
        }

        let folder = |name: &str| {
            let path = PathBuf::from(std::env::var_os(name).with_context(|| format!("no {name}"))?);
            let plain = path.is_absolute()
                && path.parent().is_some()
                && !path.components().any(|part| part == Component::ParentDir);
            ensure!(plain, "{name} is not a usable folder");
            Ok(path)
        };
        let runtime = folder("CLAUDE_CONFIG_DIR")?;
        // The router creates it for one adapter process. Any other folder is
        // shared with ordinary sessions and must not be writable inside.
        ensure!(
            is_plain_file(&runtime.join(".router-acp-runtime.lock"))
                && is_plain_file(&runtime.join(".credentials.json")),
            "the adapter has no private runtime folder"
        );
        // What stays hidden must not be inside what is shown.
        for (hidden, what) in [
            (Some(&args.marker_dir), "marker folder"),
            (args.state.as_ref(), "router state"),
            (Some(&runtime), "runtime folder"),
            (Some(&router.program), "kory program"),
        ] {
            ensure!(
                !hidden.is_some_and(|path| path.starts_with(&request.cwd)),
                "the {what} is inside the checkout"
            );
        }
        let port = std::env::var(BASE_URL)
            .ok()
            .and_then(|url| proxy_port(&url));
        ensure!(
            port.is_some_and(|port| listeners.tcp.contains(&port)),
            "the adapter does not use this router's model proxy"
        );
        Ok(Self {
            marker_dir: args.marker_dir.clone(),
            marks,
            cwd: request.cwd.clone(),
            home: folder("HOME")?,
            temp: folder("TMPDIR").unwrap_or_else(|_| "/tmp".into()),
            runtime,
            state: args.state.clone(),
        })
    }

    fn sandbox(
        &self,
        args: &LaunchArgs,
        request: &Request,
        router: &Router,
        listeners: &Listeners,
    ) -> anyhow::Result<Sandbox> {
        let git = self.cwd.join(".git");
        protect_git_settings(&git)?;
        let settings = GIT_SETTINGS.map(|name| git.join(name));
        let mut mounts = vec![
            Mount::writable(&self.cwd),
            // A mount of its own, so it cannot be moved aside.
            Mount::writable(&git),
            Mount::writable(&self.runtime),
        ];
        mounts.extend(settings.iter().map(|path| Mount::read_only(path)));
        mounts.extend(listeners.unix.iter().map(|path| Mount::read_only(path)));

        let mut links = Vec::new();
        for name in ["skills", "plugins"] {
            if let Ok(shared) = std::fs::read_link(self.runtime.join(name))
                && shared.is_absolute()
                && let Ok(source) = shared.canonicalize()
            {
                mounts.push(Mount::at(source, shared, true));
            }
        }
        let installed = router
            .program
            .canonicalize()
            .context("kory is not installed where the router runs it")?;
        // The delegate helper runs this path.
        mounts.push(Mount::at(installed, router.program.clone(), true));
        let adapter = find_program(&request.command).context("the adapter is not installed")?;
        let tools = TOOLS.iter().filter_map(|tool| find_program(tool));
        for program in std::iter::once(adapter).chain(tools) {
            let real = program.canonicalize()?;
            if !in_system(&real) {
                mounts.push(Mount::read_only(&package(&real)));
            }
            links.extend(
                ways_to(program, &real)?
                    .into_iter()
                    .map(|way| (way, real.clone())),
            );
        }
        let pythons = self.home.join(".local/share/uv/python");
        if let Ok(source) = pythons.canonicalize() {
            mounts.push(Mount::at(source, pythons, true));
        }

        let mut hidden = vec![self.marker_dir.clone()];
        hidden.extend(self.state.clone());
        if self.cwd != request.checkout {
            hidden.push(request.checkout.clone());
        }
        Ok(Sandbox {
            mounts,
            links,
            private: vec![self.home.clone(), self.temp.clone(), "/tmp".into()],
            credentials: self.runtime.join(".credentials.json"),
            git_config: git_identity(&self.home),
            protected: settings
                .into_iter()
                .chain([router.program.clone()])
                .collect(),
            hidden,
            cwd: self.cwd.clone(),
            resolver: args.resolver,
            machine: machine_addresses(&args.ip)?,
            ports: listeners.tcp.iter().copied().collect(),
            ip: args.ip.clone(),
            command: request.command.clone(),
            args: request.args.clone(),
            confirmation: serde_json::json!({
                "isolated": true,
                "launch_id": request.launch_id,
                "claim_id": request.claim_id,
                "session": request.session,
                "checkout": request.checkout,
                "cwd": request.cwd,
            })
            .to_string(),
        })
    }
}

/// What the programs that read a mark accept.
fn plain_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The port of `http://127.0.0.1:<port>/…`.
fn proxy_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    rest.split('/').next()?.parse().ok()
}

fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn is_plain_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// A folder named by its real path, with git data of its own.
fn real_checkout(path: &Path) -> anyhow::Result<()> {
    let real = path.canonicalize().is_ok_and(|real| real == path);
    ensure!(
        real && is_plain_folder(&path.join(".git")),
        "{} is not a real checkout",
        path.display()
    );
    Ok(())
}

/// The session whose planner owns the workspace at `path`.
fn workspace_holder(state: &Path, path: &Path) -> anyhow::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    let db = rusqlite::Connection::open_with_flags(
        state,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("cannot read the router state")?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let path = path.to_str().context("the working folder is not UTF-8")?;
    Ok(db
        .query_row(
            "SELECT session_id FROM planner_workspaces WHERE path = ?1",
            [path],
            |row| row.get(0),
        )
        .optional()?)
}

/// Make sure every protected path exists, because a missing one could be
/// created inside.
fn protect_git_settings(git: &Path) -> anyhow::Result<()> {
    for name in ["hooks", "info"] {
        match std::fs::create_dir(git.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
    }
    let commondir = git.join("commondir");
    let worktree = git.join("config.worktree");
    for (path, content) in [(&commondir, COMMONDIR), (&worktree, "")] {
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(path);
        match created {
            Ok(mut file) => file.write_all(content.as_bytes())?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let plain = is_plain_file(&git.join("config"))
        && is_plain_file(&worktree)
        && is_plain_folder(&git.join("hooks"))
        && is_plain_folder(&git.join("info"))
        && is_plain_file(&commondir)
        && std::fs::read_to_string(&commondir)?.trim_end() == COMMONDIR.trim_end();
    ensure!(plain, "the checkout's git settings are not plain files");
    Ok(())
}

/// Every address this machine answers on, loopback aside.
fn machine_addresses(ip: &Path) -> anyhow::Result<Vec<Ipv4Addr>> {
    let output = Command::new(ip)
        .args(["-4", "route", "show", "table", "local"])
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "cannot list this machine's addresses: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    local_addresses(&String::from_utf8(output.stdout)?)
}

fn local_addresses(table: &str) -> anyhow::Result<Vec<Ipv4Addr>> {
    let mut found = BTreeSet::new();
    for line in table.lines() {
        let Some(address) = line.strip_prefix("local ") else {
            continue;
        };
        let address = address.split_whitespace().next().unwrap_or_default();
        if address.starts_with("127.") {
            continue;
        }
        let address: Ipv4Addr = address
            .parse()
            .with_context(|| format!("cannot block this machine's address {address}"))?;
        // Inside, it names the sandbox itself.
        if address != inside::ADDRESS {
            found.insert(address);
        }
    }
    Ok(found.into_iter().collect())
}

fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return Some(name.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// Whether the sandbox shows `path` anyway, with the rest of the system.
fn in_system(path: &Path) -> bool {
    inside::SYSTEM.iter().any(|folder| path.starts_with(folder))
}

/// Every other path that leads from `program` to `real`. A link the sandbox
/// shows keeps its target, which may go through more links or linked folders.
fn ways_to(program: PathBuf, real: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    let mut ways = BTreeSet::new();
    let mut way = program;
    loop {
        let folder = way.parent().context("no folder")?.canonicalize()?;
        let direct = folder.join(way.file_name().context("no program name")?);
        let target = std::fs::read_link(&direct);
        ways.extend([way, direct]);
        let Ok(target) = target else { break };
        way = PathBuf::new();
        for part in folder.join(target).components() {
            match part {
                // The parent of where a link leads, not of the link.
                Component::ParentDir => {
                    way = way.canonicalize()?;
                    way.pop();
                }
                part => way.push(part),
            }
        }
    }
    ways.retain(|way| way != real && !in_system(way));
    Ok(ways)
}

/// What a program needs beside it: the outermost `node_modules` that holds it,
/// or only itself.
fn package(program: &Path) -> PathBuf {
    program
        .ancestors()
        .filter(|path| path.file_name() == Some(OsStr::new("node_modules")))
        .last()
        .unwrap_or(program)
        .into()
}

/// The user's name and email, without the credential helpers beside them.
fn git_identity(home: &Path) -> String {
    let mut config = String::from("[user]\n");
    for key in ["name", "email"] {
        let output = Command::new("git")
            .arg("config")
            .arg("--file")
            .arg(home.join(".gitconfig"))
            .args(["--get", &format!("user.{key}")])
            .current_dir("/")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(output) = output
            && let Ok(value) = String::from_utf8(output.stdout)
            && !value.trim().is_empty()
        {
            let value = value.trim().replace('\\', "\\\\").replace('"', "\\\"");
            config.push_str(&format!("\t{key} = \"{value}\"\n"));
        }
    }
    config
}

fn start(
    args: &LaunchArgs,
    sandbox: Sandbox,
    mark: Marker,
    ports: &BTreeSet<u16>,
) -> anyhow::Result<Infallible> {
    let (ours, theirs) = UnixStream::pair()?;
    let namespaces = libc::CLONE_NEWUSER
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUTS;
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let first = sys::fork_into(namespaces).context("cannot create the namespaces")?;
    if first == 0 {
        drop(ours);
        // Never back into the caller's frames: the mark is not this process's.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inside::run(&sandbox, uid, gid, theirs)
        }));
        unsafe { libc::_exit(1) };
    }
    drop(theirs);
    // Not before the fork: only the forwarding needs it, not the agent.
    crate::transport::raise_open_file_limit();
    // The agent's streams are its own from here on. The router stops reading the
    // reason of a refusal once its output ends, so that stays open in every failure.
    let output = std::io::stdout()
        .as_fd()
        .try_clone_to_owned()?
        .into_raw_fd();
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    for stream in [0, 1] {
        sys::redirect(null.as_raw_fd(), stream)?;
    }

    expect(&ours, inside::NAMESPACES_READY)?;
    let mut network = start_network(&args.slirp4netns, first)?;
    (&ours).write_all(&[inside::NETWORK_READY])?;
    let listeners = expect(&ours, inside::LISTENING)?;
    ensure!(
        listeners.len() == ports.len(),
        "the sandbox did not open every port"
    );
    // Ends when the agent's program replaces the last process holding it.
    if sys::receive_listeners(&ours)?.is_some() {
        bail!(failure(&ours));
    }
    mark.keep();
    drop(unsafe { OwnedFd::from_raw_fd(output) });
    for (listener, port) in listeners.into_iter().zip(ports) {
        let port = *port;
        std::thread::spawn(move || forward(&listener, port));
    }

    let mut status = 0;
    while let Err(e) = sys::check(unsafe { libc::waitpid(first, &mut status, 0) }) {
        ensure!(e.kind() == std::io::ErrorKind::Interrupted, e);
    }
    let _ = network.kill();
    let status = ExitStatus::from_raw(status);
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
    );
}

/// Wait for `tag` from inside, or report why the sandbox failed.
fn expect(channel: &UnixStream, tag: u8) -> anyhow::Result<Vec<TcpListener>> {
    match sys::receive_listeners(channel)? {
        Some((found, listeners)) if found == tag => Ok(listeners),
        Some(_) => bail!(failure(channel)),
        None => bail!("the sandbox ended while it was built"),
    }
}

/// The text after `inside::FAILED`.
fn failure(mut channel: &UnixStream) -> String {
    let mut text = Vec::new();
    let _ = channel.read_to_end(&mut text);
    String::from_utf8_lossy(&text).into_owned()
}

/// Give the sandbox an outbound interface, `tap0`.
fn start_network(slirp4netns: &Path, sandbox: libc::pid_t) -> anyhow::Result<std::process::Child> {
    let (mut ready, theirs) = UnixStream::pair()?;
    let ready_fd = theirs.as_raw_fd();
    let mut command = Command::new(slirp4netns);
    command
        .args(["--disable-host-loopback", "--ready-fd=3"])
        .arg(sandbox.to_string())
        .arg("tap0")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            sys::die_with_parent()?;
            if ready_fd == 3 {
                // Same number: only the close-on-exec mark has to go.
                sys::check(libc::fcntl(3, libc::F_SETFD, 0)).map(drop)
            } else {
                sys::redirect(ready_fd, 3)
            }
        });
    }
    let child = command.spawn().context("slirp4netns")?;
    drop(theirs);
    let mut byte = [0];
    ensure!(
        ready.read(&mut byte)? == 1 && byte == *b"1",
        "slirp4netns did not start the network"
    );
    Ok(child)
}

/// `listener` was opened inside the sandbox and works from here, because a
/// socket stays in the network it was made in. The connection onward is made
/// in this process's network.
fn forward(listener: &TcpListener, port: u16) {
    for inside in listener.incoming() {
        let Ok(inside) = inside else {
            // Out of descriptors, most likely. The connection stays queued.
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        };
        std::thread::spawn(move || {
            let router = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
            let _ = (inside.set_nodelay(true), router.set_nodelay(true));
            let (from, to) = (inside.try_clone()?, router.try_clone()?);
            let requests = std::thread::spawn(move || pump(from, to));
            pump(router, inside);
            let _ = requests.join();
            std::io::Result::Ok(())
        });
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    if std::io::copy(&mut from, &mut to).is_err() {
        let _ = from.shutdown(Shutdown::Both);
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inodes(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn only_the_routers_own_loopback_listeners_are_found() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:2256 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 11 1 0 100 0 0 10 0\n\
   1: 0100007F:2257 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 12 1 0 100 0 0 10 0\n\
   2: 00000000:2258 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 13 1 0 100 0 0 10 0\n\
   3: 0100007F:2259 0100007F:1538 01 00000000:00000000 00:00000000 00000000  1001        0 14 1 0 100 0 0 10 0\n";
        assert_eq!(
            tcp_ports(table, &inodes(&["11", "13", "14"])),
            BTreeSet::from([0x2256])
        );
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00010000 0001 01 21 /tmp/a b.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 22 @abstract\n\
0000000000000000: 00000003 00000000 00000000 0001 03 23 /tmp/connected.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 24 /tmp/other.sock\n";
        assert_eq!(
            unix_sockets(table, &inodes(&["21", "22", "23"])),
            [PathBuf::from("/tmp/a b.sock")]
        );
    }

    #[test]
    fn only_a_loopback_url_names_a_proxy_port() {
        assert_eq!(proxy_port("http://127.0.0.1:4321/proxy/t/v1"), Some(4321));
        for url in [
            "https://api.anthropic.com",
            "http://127.0.0.1:4321@evil.example/",
            "http://localhost:4321/",
            "",
        ] {
            assert_eq!(proxy_port(url), None, "{url}");
        }
    }

    #[test]
    fn ids_fit_the_programs_that_read_a_mark() {
        for id in ["rtr-0.1_x", &"a".repeat(200)] {
            assert!(plain_id(id), "{id}");
        }
        for id in ["", "a:b", "a/b", "a b", "é", &"a".repeat(201)] {
            assert!(!plain_id(id), "{id}");
        }
    }

    #[test]
    fn every_address_of_the_machine_is_found() {
        let table = "local 203.0.113.5 dev ens4 proto kernel scope host src 203.0.113.5 \n\
local 10.0.2.100 dev tap0 proto kernel scope host src 10.0.2.100 \n\
local 127.0.0.0/8 dev lo proto kernel scope host src 127.0.0.1 \n\
broadcast 203.0.113.255 dev ens4 proto kernel scope link src 203.0.113.5 \n\
local 172.17.0.1 dev docker0 proto kernel scope host src 172.17.0.1 \n";
        let found = [Ipv4Addr::new(172, 17, 0, 1), Ipv4Addr::new(203, 0, 113, 5)];
        assert_eq!(local_addresses(table).unwrap(), found);
        assert!(local_addresses("local 198.51.100.0/24 dev lo\n").is_err());
    }

    #[test]
    fn every_way_to_a_program_is_found() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let at = |name: &str| root.join(name);
        for folder in ["v1/bin", "bin", "deep/links"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        std::fs::write(at("v1/bin/node"), "").unwrap();
        symlink("v1", at("current")).unwrap();
        symlink("deep/links", at("links")).unwrap();
        symlink(at("current/bin/node"), at("bin/node")).unwrap();
        symlink("../../bin/node", at("deep/links/node")).unwrap();
        for (program, ways) in [
            ("v1/bin/node", &[][..]),
            ("current/bin/node", &["current/bin/node"]),
            ("bin/node", &["bin/node", "current/bin/node"]),
            (
                "links/node",
                &[
                    "bin/node",
                    "current/bin/node",
                    "deep/links/node",
                    "links/node",
                ],
            ),
        ] {
            let found = ways_to(at(program), &at("v1/bin/node")).unwrap();
            assert_eq!(found, ways.iter().map(|way| at(way)).collect(), "{program}");
        }
    }

    #[test]
    fn a_node_program_brings_its_packages() {
        for (program, mounted) in [
            (
                "/opt/x/node_modules/a/node_modules/b/i.js",
                "/opt/x/node_modules",
            ),
            ("/opt/x/probe", "/opt/x/probe"),
        ] {
            assert_eq!(package(Path::new(program)), Path::new(mounted));
        }
    }

    #[test]
    fn a_request_has_exactly_the_routers_fields() {
        let request = serde_json::json!({"event": "ticket_launch", "launch_id": "l", "claim_id": "c",
            "session": "s", "checkout": "/c", "cwd": "/c", "command": "x", "args": []});
        let parse =
            |value: &serde_json::Value| serde_json::from_str::<Request>(&value.to_string()).is_ok();
        assert!(parse(&request));
        for field in request.as_object().unwrap().keys() {
            let mut wrong = request.clone();
            wrong[field] = serde_json::json!(7);
            assert!(!parse(&wrong), "wrong {field}");
            wrong.as_object_mut().unwrap().remove(field);
            assert!(!parse(&wrong), "missing {field}");
        }
        let mut extra = request.clone();
        extra["isolated"] = true.into();
        assert!(!parse(&extra));
    }
}
