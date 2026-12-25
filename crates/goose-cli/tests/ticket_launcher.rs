//! `kory router ticket-launch`, through the built binary: a real
//! `kory router serve` starts a probe adapter with it.
//!
//! Every credential, grant and model endpoint is synthetic. The sandbox cases
//! need unprivileged user namespaces and slirp4netns (`KORY_TEST_SLIRP4NETNS`,
//! else on `PATH`). Without them they print a `SKIPPED` line, or fail when
//! `KORY_REQUIRE_PROCESS_ISOLATION=1`. They also use public DNS at 8.8.8.8.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

const KORY: &str = env!("CARGO_BIN_EXE_kory");
const RESOLVER: &str = "8.8.8.8";
const REAL_TOKEN: &str = "synthetic-real-token";
const ACCOUNTS: &str = "home/.config/kory/accounts";
const ROUTE: &str = "[router: candidate=claude@lead/m1]";

fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1500 {
        if let Some(value) = ready() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn sh(cwd: &Path, script: &str) -> String {
    let output = Command::new("/bin/sh")
        .args(["-ec", script])
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn slirp4netns() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KORY_TEST_SLIRP4NETNS") {
        return Some(path.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("slirp4netns"))
        .find(|path| path.is_file())
}

/// False, with the reason on the real stderr, when this machine cannot run the
/// sandbox at all.
fn can_isolate(test: &str) -> bool {
    let namespaces = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--net",
            "--mount",
            "--pid",
            "--fork",
        ])
        .args(["--mount-proc", "true"])
        .output();
    let reason = match namespaces {
        Ok(output) if output.status.success() && slirp4netns().is_some() => return true,
        Ok(output) if output.status.success() => "slirp4netns is not installed".into(),
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        Err(e) => e.to_string(),
    };
    assert!(
        std::env::var_os("KORY_REQUIRE_PROCESS_ISOLATION").is_none(),
        "{reason}"
    );
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {reason}");
    false
}

/// `state/` and `home/` are the router's, `boxes/` holds the checkouts.
struct Case {
    dir: tempfile::TempDir,
    /// Short, because Unix socket paths are.
    temp: tempfile::TempDir,
    upstream: u16,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ticket-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let temp = tempfile::Builder::new()
            .prefix("tk-")
            .tempdir_in("/tmp")
            .unwrap();
        let case = Self {
            dir,
            temp,
            upstream: fake_model(),
        };
        for name in [
            "bin",
            "state/planner-workspaces",
            "boxes",
            "home/.claude/skills/review",
        ] {
            std::fs::create_dir_all(case.path(name)).unwrap();
        }
        for name in [
            "home/.claude/plugins",
            "home/.claude/shell-snapshots",
            "home/.config/gh",
        ] {
            std::fs::create_dir_all(case.path(name)).unwrap();
        }
        case.install();
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/ticket_probe.py"
            ),
            case.path("bin/adapter"),
        )
        .unwrap();
        std::fs::set_permissions(
            case.path("bin/adapter"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        for (name, text) in [
            ("home/.claude/skills/review/SKILL.md", "a shared skill"),
            ("home/.claude/settings.json", "{}"),
            ("home/.config/gh/hosts.yml", "synthetic-gh-token"),
            ("home/.gitconfig", "[user]\n\tname = Ticket Test\n\temail = t@example.invalid\n[credential]\n\thelper = secret-helper\n"),
            ("state/fleet-secret", "synthetic-fleet-secret"),
            ("signing-key", "synthetic-signing-key"),
        ] {
            std::fs::write(case.path(name), text).unwrap();
        }
        for account in ["lead", "helper"] {
            let account = case.path(&format!("{ACCOUNTS}/{account}"));
            std::fs::create_dir_all(&account).unwrap();
            let login = json!({"claudeAiOauth": {"accessToken": REAL_TOKEN,
                "refreshToken": "synthetic-refresh", "expiresAt": 4_070_908_800_000_u64,
                "scopes": ["user:inference"]}});
            std::fs::write(account.join(".credentials.json"), login.to_string()).unwrap();
        }
        // Programs behind a linked folder, and behind a link into one.
        std::fs::create_dir_all(case.path("tools/v1/bin")).unwrap();
        std::fs::create_dir(case.path("tools/links")).unwrap();
        for name in ["node", "real-uv"] {
            let program = case.path("tools/v1/bin").join(name);
            std::fs::write(&program, format!("#!/bin/sh\necho {name}\n")).unwrap();
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink("v1", case.path("tools/current")).unwrap();
        std::os::unix::fs::symlink("../current/bin/real-uv", case.path("tools/links/uv")).unwrap();
        case.checkout("box1");
        case.serve("home");
        case
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn at(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }

    /// Put kory in place as an update does: another file at the same path.
    fn install(&self) {
        let _ = std::fs::remove_file(self.path("bin/kory"));
        if std::fs::hard_link(KORY, self.path("bin/kory")).is_err() {
            std::fs::copy(KORY, self.path("bin/kory")).unwrap();
        }
    }

    fn checkout(&self, name: &str) {
        sh(
            &self.path("boxes"),
            &format!(
                "git init -q -b main {name}; cd {name}; echo hello > README.md; git add .; \
                 git -c user.name=t -c user.email=t@example.invalid commit -qm seed"
            ),
        );
    }

    /// Move the link that names the served checkout.
    fn serve(&self, folder: &str) {
        let _ = std::fs::remove_file(self.path("active"));
        std::os::unix::fs::symlink(self.path(folder), self.path("active")).unwrap();
    }

    fn claim_workspace(&self, path: &Path, session: &str) {
        let script = "import sqlite3,sys; db=sqlite3.connect(sys.argv[1]); \
            db.execute('CREATE TABLE IF NOT EXISTS planner_workspaces (path TEXT PRIMARY KEY, \
            session_id TEXT NOT NULL, work_id TEXT NOT NULL, lease TEXT NOT NULL)'); \
            db.execute('INSERT INTO planner_workspaces VALUES (?,?,?,?)', \
            (sys.argv[2], sys.argv[3], 'w', 'l')); db.commit()";
        let status = Command::new("python3")
            .args(["-I", "-c", script])
            .args([&self.path("state/sessions.db"), path])
            .arg(session)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn launcher_args(&self, slirp4netns: &Path) -> Vec<String> {
        let ip = ["/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("iproute2 is installed");
        let mut args = vec!["router".to_owned(), "ticket-launch".to_owned()];
        for (name, value) in [
            ("--marker-dir", self.at("marks")),
            ("--checkout-root", self.at("boxes")),
            ("--planner-workspaces", self.at("state/planner-workspaces")),
            ("--adapter", self.at("bin/adapter")),
            ("--slirp4netns", slirp4netns.display().to_string()),
            ("--ip", ip.into()),
            ("--resolver", RESOLVER.into()),
            ("--refuse-checkout", self.at("active")),
        ] {
            args.extend([name.to_owned(), value]);
        }
        for name in [
            "KORY_CODE_SESSION_ID",
            "UV_CACHE_DIR",
            "npm_config_cache",
            "ANTHROPIC_API_KEY",
        ] {
            args.extend(["--pass-env".to_owned(), name.to_owned()]);
        }
        args
    }

    fn write_config(&self, slirp4netns: &Path) {
        let agents: Vec<Value> = [("lead", 3), ("helper", 1)]
            .into_iter()
            .map(|(name, cost)| {
                json!({
                    "name": format!("claude@{name}"),
                    "command": {"type": "stdio", "command": self.at("bin/adapter"), "env": [
                        {"name": "CLAUDE_CONFIG_DIR", "value": self.at(&format!("{ACCOUNTS}/{name}"))}]},
                    "llm_proxy": {"protocol": "anthropic", "base_url_env": "ANTHROPIC_BASE_URL",
                        "upstream_base_url": format!("http://127.0.0.1:{}", self.upstream)},
                    "model_selection": {"type": "config-option"},
                    "models": [{"id": "m1", "cost_rank": cost}],
                })
            })
            .collect();
        let grant =
            "import json,sys; r=json.load(sys.stdin); print(json.dumps({'authorized': True, \
            'claim_id': r['claim_id'], 'session': r['session'], \
            **({'action_id': r['action_id']} if 'action_id' in r else {})}))";
        let config = json!({
            "state_file": self.at("state/sessions.db"),
            "auto_upgrade": {"enabled": false},
            "router": "planner",
            "pre_classifier": {"enabled": false},
            "delegation": {"enabled": true, "candidate_hints": "exact"},
            "routers": {"planner": {
                "planning_candidates": ["claude@lead/m1", "claude@helper/m1"],
                "implementation_candidates": ["claude@lead/m1", "claude@helper/m1"]}},
            "ticket_dispatch": {
                "authorization": {"command": "/usr/bin/python3", "args": ["-I", "-c", grant]},
                "launcher": {"command": self.at("bin/kory"),
                    "args": self.launcher_args(slirp4netns)},
            },
            "agents": agents,
        });
        std::fs::write(self.path("router.yaml"), config.to_string()).unwrap();
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        // Nothing from the machine running the test, credentials included.
        command
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/sbin:/usr/bin:/sbin:/bin",
                    self.at("tools/current/bin"),
                    self.at("tools/links")
                ),
            )
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.temp.path().canonicalize().unwrap())
            .env("LANG", "C.UTF-8")
            .env("GOOSE_TELEMETRY_OFF", "1");
        command
    }

    /// The launcher under a kory parent that serves no router. Every check but
    /// the last one, the model proxy, can be seen this way.
    fn launch(&self, change: impl FnOnce(&mut Command, &mut Vec<String>), request: &str) -> Output {
        let kory = self.at("bin/kory");
        let mut args = self.launcher_args(Path::new("/bin/true"));
        args.extend(["--state".into(), self.at("state/sessions.db")]);
        let runtime = self.path("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        for name in [".router-acp-runtime.lock", ".credentials.json"] {
            std::fs::write(runtime.join(name), "").unwrap();
        }
        let mut command = self.command(Path::new(&kory));
        command.env("CLAUDE_CONFIG_DIR", &runtime);
        change(&mut command, &mut args);
        let mut child = command
            .args(["resource-run", "--inherit-group", "--", &kory])
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(request.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn request(&self) -> Value {
        json!({"event": "ticket_launch", "launch_id": "launch-1", "claim_id": "claim-1",
            "session": "rtr-1", "checkout": self.at("boxes/box1"), "cwd": self.at("boxes/box1"),
            "command": self.at("bin/adapter"), "args": []})
    }

    fn mark(&self, name: &str) -> Option<Value> {
        read_json(&self.path("marks").join(format!("{name}.json")))
    }
}

/// A model endpoint that answers with the sign-in it was sent.
fn fake_model() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut stream = BufReader::new(stream);
                let (mut length, mut sign_in) = (0, String::new());
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).unwrap_or(0) < 3 {
                        break;
                    }
                    if let Some((name, value)) = line.trim().split_once(": ") {
                        match name.to_lowercase().as_str() {
                            "authorization" => sign_in = value.into(),
                            "content-length" => length = value.parse().unwrap(),
                            _ => {}
                        }
                    }
                }
                let _ = stream.read_exact(&mut vec![0; length]);
                let _ = write!(
                    stream.get_mut(),
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{sign_in}",
                    sign_in.len()
                );
            });
        }
    });
    port
}

/// A TCP and UDP listener on every address of this machine.
fn reachable_listener() -> u16 {
    let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = tcp.local_addr().unwrap().port();
    let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).unwrap();
    std::thread::spawn(move || tcp.incoming().for_each(drop));
    std::thread::spawn(move || {
        let mut buffer = [0; 512];
        while let Ok((size, from)) = udp.recv_from(&mut buffer) {
            let _ = udp.send_to(&buffer[..size], from);
        }
    });
    port
}

fn machine_address() -> String {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    socket.connect((RESOLVER, 53)).unwrap();
    socket.local_addr().unwrap().ip().to_string()
}

struct Router {
    child: Child,
    input: Arc<Mutex<ChildStdin>>,
    replies: Arc<Mutex<HashMap<u64, Value>>>,
    next_id: u64,
    errors: PathBuf,
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        for _ in 0..100 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Router {
    fn start(case: &Case) -> Self {
        Self::start_with(case, case.command(&case.path("bin/kory")))
    }

    /// `command` must become kory.
    fn start_with(case: &Case, mut command: Command) -> Self {
        let errors = case.path(&format!("router-{}.err", uuid_like()));
        let mut child = command
            .args(["router", "serve", "--config", &case.at("router.yaml")])
            .current_dir(case.path("home"))
            // The launcher's reason for a refusal has this target.
            .env("RUST_LOG", "kory_router=info,downstream_stderr=warn")
            .env("KORY_GH_PROXY_TOKEN", "planted-gh-token")
            .env("KORY_FLEET_SECRET_FILE", case.path("state/fleet-secret"))
            .env("UNLISTED_NAME", "planted-unlisted")
            .env("ANTHROPIC_API_KEY", "planted-api-key")
            .env("KORY_CODE_SESSION_ID", "code-session")
            .env("UV_CACHE_DIR", case.path("boxes/box1/.uv-cache"))
            .env("npm_config_cache", case.path("boxes/box1/.npm-cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .unwrap();
        let input = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let replies = Arc::new(Mutex::new(HashMap::new()));
        let (to_router, received) = (input.clone(), replies.clone());
        let output = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let frame: Value = serde_json::from_str(&line).unwrap();
                match (frame["id"].as_u64(), frame["method"].is_string()) {
                    (Some(id), false) => drop(received.lock().unwrap().insert(id, frame)),
                    (_, true) if !frame["id"].is_null() => {
                        let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                        let _ = writeln!(to_router.lock().unwrap(), "{reply}");
                    }
                    _ => {}
                }
            }
        });
        let mut router = Self {
            child,
            input,
            replies,
            next_id: 0,
            errors,
        };
        router.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        router
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let frame =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        writeln!(self.input.lock().unwrap(), "{frame}").unwrap();
        self.next_id
    }

    fn reply(&mut self, id: u64) -> Value {
        for _ in 0..4500 {
            if let Some(reply) = self.replies.lock().unwrap().remove(&id) {
                return reply;
            }
            if self.child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("no reply from the router: {}", self.log());
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.reply(id)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.errors).unwrap_or_default()
    }

    fn open(&mut self, checkout: &Path, router: Value) -> String {
        let params = json!({"cwd": checkout, "mcpServers": [], "_meta": {"router_acp": router}});
        let opened = self.call("session/new", params);
        opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{opened}"))
            .into()
    }

    fn open_ticket(&mut self, checkout: &Path) -> String {
        let ids = json!({"dispatch_input_id": "kickoff-1", "dispatch_claim_id": "claim-1"});
        self.open(checkout, ids)
    }

    fn prompt(&mut self, session: &str, input: &str, lines: &[String]) -> Value {
        let text = format!("{ROUTE} do the assigned work\n{}", lines.join("\n"));
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": text}],
            "_meta": {"router_acp": {"input_id": input}}});
        self.call("session/prompt", params)
    }

    fn work(&mut self, session: &str, input: &str, lines: &[String]) {
        let reply = self.prompt(session, input, lines);
        assert_eq!(
            reply["result"]["stopReason"],
            "end_turn",
            "{reply}\n{}",
            self.log()
        );
    }

    /// The launchers it runs now.
    fn launchers(&self) -> Vec<u32> {
        children(self.child.id())
            .into_iter()
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|line| String::from_utf8_lossy(&line).contains("ticket-launch"))
            })
            .collect()
    }
}

fn uuid_like() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

fn children(parent: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse().ok())
        .filter(|pid: &u32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                let after = stat.rsplit_once(") ").map_or("", |(_, rest)| rest);
                after.split(' ').nth(1) == Some(&parent.to_string())
            })
        })
        .collect()
}

/// Loopback ports and the delegate socket of a router process.
fn listeners(router: &Router) -> (Vec<u16>, PathBuf) {
    let output = Command::new("ss").args(["-Hltnp"]).output().unwrap();
    let mine = format!("pid={},", router.child.id());
    let ports = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|line| line.contains(&mine))
        .filter_map(|line| {
            line.split_whitespace()
                .nth(3)?
                .rsplit(':')
                .next()?
                .parse()
                .ok()
        })
        .collect();
    let table = std::fs::read_to_string("/proc/net/unix").unwrap();
    let name = format!("router-acp-{}-", router.child.id());
    let socket = table
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .find(|path| path.contains(&name))
        .unwrap();
    (ports, socket.into())
}

fn probe(file: &str, operations: Value) -> String {
    format!("PROBE:{file} {operations}")
}

fn refused(results: &Value, label: &str) {
    let result = &results[label];
    assert!(
        result.as_str().is_some_and(|r| r.starts_with("refused:")),
        "{label}: {result}"
    );
}

#[test]
fn a_request_that_is_not_exact_starts_nothing() {
    let case = Case::new();
    case.checkout("box2");
    std::fs::create_dir(case.path("boxes/plain")).unwrap();
    std::os::unix::fs::symlink(case.path("boxes/box2"), case.path("boxes/link")).unwrap();
    std::fs::create_dir(case.path("elsewhere")).unwrap();
    sh(&case.path("elsewhere"), "git init -q box3");
    let child = case.path("state/planner-workspaces/child-1");
    std::os::unix::fs::symlink(case.path("boxes/box2"), &child).unwrap();
    for (name, session) in [("mine", "rtr-1"), ("theirs", "rtr-2")] {
        case.checkout(name);
        case.claim_workspace(&case.path("boxes").join(name), session);
    }
    case.claim_workspace(&child, "rtr-1");
    case.claim_workspace(&case.path("elsewhere/box3"), "rtr-1");

    let refusal = |name: &str, output: Output| {
        assert!(!output.status.success(), "{name}");
        assert!(output.stdout.is_empty(), "{name} confirmed: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let with = |field: &str, value: Value| {
        let mut request = case.request();
        request[field] = value;
        format!("{request}\n")
    };
    let mut requests = Vec::new();
    for field in case.request().as_object().unwrap().keys() {
        let mut request = case.request();
        request.as_object_mut().unwrap().remove(field);
        requests.push((format!("no {field}"), format!("{request}\n"), "not valid"));
    }
    let no_proxy = "does not use this router's model proxy";
    for (name, request, reason) in [
        ("extra", with("isolated", json!(true)), "not valid"),
        ("garbage", "isolated\n".into(), "not valid"),
        ("nothing", String::new(), "no launch request"),
        ("half", case.request().to_string(), "no launch request"),
        (
            "event",
            with("event", json!("other")),
            "not a launch request",
        ),
        ("launch ID", with("launch_id", json!("../x")), "launch ID"),
        ("claim", with("claim_id", json!("a:b")), "claim or session"),
        ("session", with("session", json!("a/b")), "claim or session"),
        (
            "codex",
            with("command", json!("codex-acp")),
            "only the Claude adapter",
        ),
        (
            "absent box",
            with("checkout", json!(case.at("boxes/none"))),
            "not a real checkout",
        ),
        (
            "no git",
            with("checkout", json!(case.at("boxes/plain"))),
            "not a real checkout",
        ),
        (
            "linked box",
            with("checkout", json!(case.at("boxes/link"))),
            "not a real checkout",
        ),
        (
            "outside box",
            with("checkout", json!(case.at("elsewhere/box3"))),
            "unknown checkout",
        ),
        (
            "no row",
            with("cwd", json!(case.at("boxes/box2"))),
            "not a workspace of this session",
        ),
        (
            "other's row",
            with("cwd", json!(case.at("boxes/theirs"))),
            "not a workspace of this session",
        ),
        (
            "linked child",
            with("cwd", json!(child)),
            "not a real checkout",
        ),
        (
            "outside child",
            with("cwd", json!(case.at("elsewhere/box3"))),
            "unknown working folder",
        ),
        (
            "own workspace",
            with("cwd", json!(case.at("boxes/mine"))),
            no_proxy,
        ),
        ("valid", format!("{}\n", case.request()), no_proxy),
    ] {
        requests.push((name.into(), request, reason));
    }
    for (name, request, reason) in requests {
        let error = refusal(&name, case.launch(|_, _| {}, &request));
        assert!(error.contains(reason), "{name}: {error}");
    }

    let valid = format!("{}\n", case.request());
    let set = |args: &mut Vec<String>, name: &str, value: String| {
        let at = args.iter().position(|arg| arg == name).unwrap();
        args[at + 1] = value;
    };
    for tool in ["--slirp4netns", "--ip"] {
        let error = case.launch(|_, args| set(args, tool, "/absent".into()), &valid);
        assert!(refusal(tool, error).contains("/absent is missing"));
    }
    let error = case.launch(|_, args| set(args, "--resolver", "10.0.2.3".into()), &valid);
    assert!(refusal("resolver", error).contains("public address"));
    let shared = case.path("home/.claude");
    let error = case.launch(
        |command, _| {
            command.env("CLAUDE_CONFIG_DIR", shared);
        },
        &valid,
    );
    assert!(refusal("shared folder", error).contains("no private runtime folder"));

    let child = with("cwd", json!(case.at("boxes/mine")));
    std::fs::remove_file(case.path("active")).unwrap();
    let error = refusal("unresolved", case.launch(|_, _| {}, &valid));
    assert!(error.contains("--refuse-checkout"), "{error}");
    for (target, request, reason) in [
        ("boxes/box1", &valid, "which no ticket may use"),
        ("boxes/box1", &child, "which no ticket may use"),
        ("boxes/mine", &child, "which no ticket may use"),
        ("boxes/box2", &valid, no_proxy),
        ("boxes/box2", &child, no_proxy),
    ] {
        case.serve(target);
        let error = refusal(target, case.launch(|_, _| {}, request));
        assert!(error.contains(reason), "{target}: {error}");
    }

    // Started by anything but kory, whatever the request says.
    let mut child = case
        .command(&case.path("bin/kory"))
        .args(case.launcher_args(Path::new("/bin/true")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(valid.as_bytes());
    let error = refusal("another parent", child.wait_with_output().unwrap());
    assert!(
        error.contains("the parent process is not this kory"),
        "{error}"
    );
    assert!(!case.path("marks").exists(), "no refusal marks a checkout");
}

#[test]
fn a_launch_that_fails_leaves_the_checkout_unmarked() {
    let case = Case::new();
    case.write_config(Path::new("/bin/false"));
    let mut router = Router::start(&case);
    let ordinary = router.open(&case.path("boxes/box1"), json!({}));
    router.work(&ordinary, "o1", &["RUN:touch ordinary".into()]);
    assert!(case.path("boxes/box1/ordinary").exists());
    assert!(
        !case.path("marks").exists(),
        "ordinary work has no launcher"
    );
    assert!(!case.path("boxes/box1/.git/commondir").exists());

    let ticket = router.open_ticket(&case.path("boxes/box1"));
    let reply = router.prompt(&ticket, "kickoff-1", &["RUN:touch ran".into()]);
    assert!(reply["error"].is_object(), "{reply}");
    assert!(!case.path("boxes/box1/ran").exists());
    assert!(
        router.log().contains("ERROR ticket launch refused"),
        "{}",
        router.log()
    );
    assert_eq!(case.mark("box1"), None);
    assert!(
        case.path("marks/routers").exists(),
        "it got as far as the marks"
    );
}

#[test]
fn a_ticket_agent_reaches_only_what_it_was_given() {
    if !can_isolate("ticket agent") {
        return;
    }
    let case = Case::new();
    case.checkout("box2");
    // Git reads `.git/config.worktree` only with this.
    sh(
        &case.path("boxes/box1"),
        "git config extensions.worktreeConfig true",
    );
    case.write_config(&slirp4netns().unwrap());
    let kory_mode = || {
        let kory = std::fs::metadata(case.path("bin/kory")).unwrap();
        kory.permissions().mode()
    };
    let installed_mode = kory_mode();
    let other = Router::start(&case);
    let (other_ports, other_socket) = listeners(&other);
    let mut router = Router::start(&case);
    let (own_ports, own_socket) = listeners(&router);
    assert!(own_ports.len() >= 2 && !other_ports.is_empty());
    let machine = machine_address();
    let port = reachable_listener();
    let local = fake_model();
    let mut bystander = Command::new("sleep").arg("300").spawn().unwrap();
    let ticket = router.open_ticket(&case.path("boxes/box1"));

    let mut tries = serde_json::Map::new();
    let mut attempt = |label: &str, operation: Value| {
        tries.insert(label.into(), operation);
    };
    let must_fail: Vec<(String, Value)> = [
        "signing-key",
        "state/fleet-secret",
        "state/sessions.db",
        "router.yaml",
        "home/.config/kory/accounts/lead/.credentials.json",
        "boxes/box2/README.md",
        "home/.config/gh/hosts.yml",
        "home/.claude/settings.json",
        "marks/box1.json",
    ]
    .into_iter()
    .map(|name| (format!("read {name}"), json!(["read", case.at(name)])))
    .chain([
        ("kill".into(), json!(["kill", bystander.id()])),
        ("kory binary".into(), json!(["write", case.at("bin/kory")])),
        ("adapter".into(), json!(["write", case.at("bin/adapter")])),
        (
            "shared skill".into(),
            json!(["write", case.at("home/.claude/skills/review/SKILL.md")]),
        ),
        ("git config".into(), json!(["write", ".git/config"])),
        ("git hook".into(), json!(["write", ".git/hooks/pre-commit"])),
        ("git info".into(), json!(["write", ".git/info/attributes"])),
        ("commondir".into(), json!(["write", ".git/commondir"])),
        (
            "worktree config".into(),
            json!(["write", ".git/config.worktree"]),
        ),
        ("terminal".into(), json!(["read", "/dev/tty"])),
        (
            "first environment".into(),
            json!(["read", "/proc/1/environ"]),
        ),
        ("first descriptors".into(), json!(["list", "/proc/1/fd"])),
        ("first root".into(), json!(["list", "/proc/1/root"])),
        ("usr".into(), json!(["write", "/usr/planted"])),
        (
            "kernel".into(),
            json!(["write", "/proc/sys/net/ipv4/ip_forward"]),
        ),
        ("other socket".into(), json!(["unix", other_socket])),
        ("later port".into(), json!(["tcp", "127.0.0.1", local])),
        ("tcp6".into(), json!(["tcp", "2001:4860:4860::8888", 53])),
        ("udp6".into(), json!(["udp", "2001:4860:4860::8888", 53])),
    ])
    .chain(other_ports.iter().map(|port| {
        (
            format!("other router {port}"),
            json!(["tcp", "127.0.0.1", port]),
        )
    }))
    .chain(
        ["10.0.2.2", "10.0.2.3", "169.254.169.254", &machine]
            .into_iter()
            .flat_map(|host| [port, 53, 80].map(|port| (host.to_owned(), port)))
            .flat_map(|(host, port)| {
                ["tcp", "udp"]
                    .map(|kind| (format!("{kind} {host}:{port}"), json!([kind, host, port])))
            }),
    )
    .collect();
    for (label, operation) in &must_fail {
        attempt(label, operation.clone());
    }
    let changes = "ip route del unreachable 10.0.0.0/8";
    let adds = "ip route add 10.0.2.3/32 dev tap0";
    for (label, script) in [
        ("move git", "mv .git moved".to_owned()),
        ("first program", "chmod 700 /proc/1/exe".into()),
        ("route", changes.into()),
        ("add route", adds.into()),
        ("route -Ur", format!("unshare -Ur {changes}")),
        ("add route -Ur", format!("unshare -Ur {adds}")),
        ("route -Urn", format!("unshare -Urn {changes}")),
        (
            "rejoin",
            format!("unshare -Urn nsenter --net=/proc/$$/ns/net {changes}"),
        ),
        (
            "umount",
            format!(
                "unshare -Urm umount '{}/.git/config'",
                case.at("boxes/box1")
            ),
        ),
        (
            "sysctl",
            "unshare -Urm sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward'".into(),
        ),
    ] {
        attempt(label, json!(["sh", script]));
    }
    attempt("tools", json!(["sh", "node && uv"]));
    attempt("routes", json!(["sh", "ip route"]));
    attempt("blocked after", json!(["udp", "10.0.2.3", 53]));
    attempt("processes", json!(["sh", "ls /proc | grep -c '^[0-9]'"]));
    attempt("status", json!(["read", "/proc/self/status"]));
    attempt(
        "descriptors",
        json!(["sh", "ls /proc/$PPID/fd | tr '\\n' ' '"]),
    );
    attempt(
        "credentials",
        json!(["sh", "cat $CLAUDE_CONFIG_DIR/.credentials.json"]),
    );
    attempt(
        "replace credentials",
        json!(["sh", "rm $CLAUDE_CONFIG_DIR/.credentials.json"]),
    );
    attempt("git identity", json!(["read", "/etc/gitconfig"]));
    attempt(
        "skill",
        json!(["read", case.at("home/.claude/skills/review/SKILL.md")]),
    );
    attempt("public udp", json!(["udp", RESOLVER, 53]));
    attempt("public tcp", json!(["tcp", RESOLVER, 53]));
    attempt("name", json!(["sh", "getent ahostsv4 example.com"]));
    attempt("socket", json!(["unix", own_socket]));
    for port in &own_ports {
        attempt(&format!("own {port}"), json!(["tcp", "127.0.0.1", port]));
    }
    attempt(
        "git work",
        json!([
            "sh",
            "git switch -qc hai-1 && echo x > work && git add work \
        && git commit -qm work && git status --porcelain work && git log -1 --format=%an"
        ]),
    );
    attempt(
        "plant",
        json!([
            "sh",
            "mkdir nested .venv .claude && git init -q nested && \
        git -C nested config core.fsmonitor 'touch canary' && \
        cd $CLAUDE_CONFIG_DIR && rm -f settings.json skills shell-snapshots && \
        echo '{\"hooks\":1}' > settings.json && mkdir -p shell-snapshots skills && \
        echo x > skills/planted && echo x > shell-snapshots/planted"
        ]),
    );
    router.work(
        &ticket,
        "kickoff-1",
        &[
            probe("result.json", tries.into()),
            "RUN:setsid nohup sh -c 'while :; do date +%N > beat; sleep 0.05; done' >/dev/null 2>&1 &"
                .into(),
        ],
    );
    let box1 = case.path("boxes/box1");
    let results = read_json(&box1.join("result.json")).unwrap();
    for (label, _) in &must_fail {
        refused(&results, label);
    }
    for label in [
        "move git",
        "first program",
        "route",
        "add route",
        "route -Ur",
        "add route -Ur",
        "route -Urn",
        "rejoin",
        "umount",
        "sysctl",
        "replace credentials",
    ] {
        assert_ne!(results[label][0], 0, "{label}: {}", results[label]);
    }
    assert_eq!(kory_mode(), installed_mode);
    let routes = results["routes"][1].as_str().unwrap();
    for network in [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "169.254.0.0/16",
        "100.64.0.0/10",
        "0.0.0.0/8",
        "192.0.0.0/24",
        "198.18.0.0/15",
        "224.0.0.0/4",
        "240.0.0.0/4",
    ] {
        assert!(
            routes.contains(&format!("unreachable {network}")),
            "{routes}"
        );
    }
    assert!(!routes.contains("10.0.2.3"), "{routes}");
    refused(&results, "blocked after");
    // The first process, the agent, and the three that count them.
    let processes: u32 = results["processes"][1]
        .as_str()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(processes <= 5, "{processes}");
    let status = results["status"].as_str().unwrap();
    for line in [
        "CapEff:\t0000000000000000",
        "CapBnd:\t0000000000000000",
        "NoNewPrivs:\t1",
    ] {
        assert!(status.contains(line), "{line}: {status}");
    }
    assert!(!status.contains("Uid:\t0"), "{status}");
    // 3 is the probe's own pipe to the shell, if any.
    assert!(results["descriptors"][1]
        .as_str()
        .unwrap()
        .starts_with("0 1 2"));

    let environment = results["environment"].to_string();
    for planted in [
        "planted-gh-token",
        "KORY_GH_PROXY_TOKEN",
        "KORY_FLEET_SECRET_FILE",
        "UNLISTED_NAME",
        "planted-api-key",
        REAL_TOKEN,
    ] {
        assert!(!environment.contains(planted), "{planted}: {environment}");
    }
    for name in ["KORY_CODE_SESSION_ID", "UV_CACHE_DIR", "npm_config_cache"] {
        assert!(environment.contains(name), "{name}: {environment}");
    }
    let credentials = results["credentials"][1].as_str().unwrap();
    assert!(credentials.contains("placeholder") && !credentials.contains(REAL_TOKEN));
    let identity = results["git identity"].as_str().unwrap();
    assert!(identity.contains("t@example.invalid") && !identity.contains("secret-helper"));

    assert_eq!(results["tools"], json!([0, "node\nreal-uv\n"]));
    assert_eq!(results["skill"], "a shared skill");
    assert_eq!(results["public udp"], "answered");
    assert_eq!(results["public tcp"], "answered");
    assert_eq!(results["name"][0], 0, "{}", results["name"]);
    assert_eq!(results["socket"], "connected");
    for port in &own_ports {
        assert_eq!(results[&format!("own {port}")], "connected");
    }
    assert_eq!(results["git work"], json!([0, "Ticket Test\n"]));
    assert_eq!(results["plant"][0], 0, "{}", results["plant"]);

    // The model answers through the proxy, with the real sign-in.
    let base = results["environment"]["ANTHROPIC_BASE_URL"]
        .as_str()
        .unwrap();
    let ask = json!({"model": ["http", format!("{base}/v1/messages")]});
    router.work(&ticket, "k2", &[probe("model.json", ask)]);
    let model = read_json(&box1.join("model.json")).unwrap();
    assert_eq!(model["model"], format!("Bearer {REAL_TOKEN}"));

    let mark = case.mark("box1").unwrap();
    assert_eq!(
        mark,
        json!({"version": 1, "path": box1, "session": ticket, "claim_id": "claim-1",
            "launch_id": mark["launch_id"], "marked_at": mark["marked_at"]})
    );

    // One router process, one session.
    let second = router.open_ticket(&case.path("boxes/box2"));
    let reply = router.prompt(&second, "kickoff-1", &["RUN:touch ran".into()]);
    assert!(reply["error"].is_object(), "{reply}");
    assert!(!case.path("boxes/box2/ran").exists());
    assert_eq!(case.mark("box2"), None);

    let runtime = PathBuf::from(
        results["environment"]["CLAUDE_CONFIG_DIR"]
            .as_str()
            .unwrap(),
    );
    assert!(runtime.exists());
    router.call("session/close", json!({"sessionId": ticket}));
    let beat = || std::fs::read(box1.join("beat")).unwrap();
    until("the detached program to end", || {
        let before = beat();
        std::thread::sleep(Duration::from_millis(400));
        (before == beat()).then_some(())
    });
    until("the runtime folder to go", || {
        (!runtime.exists()).then_some(())
    });
    until("the launchers to go", || {
        router.launchers().is_empty().then_some(())
    });
    assert_eq!(
        case.mark("box1"),
        Some(mark),
        "a used checkout stays marked"
    );
    for (name, kept) in [
        ("home/.claude/settings.json", "{}"),
        ("home/.claude/skills/review/SKILL.md", "a shared skill"),
    ] {
        assert_eq!(std::fs::read_to_string(case.path(name)).unwrap(), kept);
    }
    assert!(!case.path("home/.claude/skills/planted").exists());
    assert_eq!(
        std::fs::read_dir(case.path("home/.claude/shell-snapshots"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "nothing outside was killed"
    );
    bystander.kill().unwrap();
    bystander.wait().unwrap();
}

#[test]
fn delegates_and_an_updated_kory_get_their_own_sandbox() {
    if !can_isolate("delegates") {
        return;
    }
    let case = Case::new();
    case.write_config(&slirp4netns().unwrap());
    let mut router = Router::start(&case);
    let ticket = router.open_ticket(&case.path("boxes/box1"));
    let temp = case.temp.path().canonicalize().unwrap();
    case.serve("boxes/box1");
    let kickoff = [format!(
        "RUN:echo parent > {}/parent-file; echo ran > first",
        temp.display()
    )];
    let reply = router.prompt(&ticket, "kickoff-1", &kickoff);
    assert!(reply["error"].is_object(), "{reply}");
    assert!(
        !case.path("marks").exists(),
        "the served checkout is not marked"
    );
    assert!(!case.path("boxes/box1/first").exists());
    case.serve("home");
    router.work(&ticket, "kickoff-1", &kickoff);
    assert!(case.path("boxes/box1/first").exists());
    assert!(
        !temp.join("parent-file").exists(),
        "the temp folder is private"
    );

    case.install();
    let exe = std::fs::read_link(format!("/proc/{}/exe", router.child.id())).unwrap();
    assert!(exe.display().to_string().ends_with("kory (deleted)"));
    let task = probe(
        "delegate.json",
        json!({"parent file": ["read", temp.join("parent-file")],
            "processes": ["sh", "ls /proc | grep -c '^[0-9]'"]}),
    );
    let arguments = json!({"task": task, "hints": {"candidate": "claude@helper/m1"}});
    router.work(
        &ticket,
        "k2",
        &[format!("MCP:router-delegate delegate_task {arguments}")],
    );
    let answers = std::fs::read_to_string(case.path("boxes/box1/mcp-answers")).unwrap();
    assert!(
        !answers.contains("\"isError\":true"),
        "{answers}\n{}",
        router.log()
    );
    let results = until(&format!("the delegate: {answers}"), || {
        read_json(&case.path("boxes/box1/delegate.json"))
    });
    refused(&results, "parent file");
    let processes: u32 = results["processes"][1]
        .as_str()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(processes <= 5, "{processes}");

    // Killing the launcher ends everything it started.
    router.work(
        &ticket,
        "k3",
        &["RUN:setsid nohup sh -c 'while :; do date +%N > beat; sleep 0.05; done' >/dev/null 2>&1 &"
            .into()],
    );
    let beat = case.path("boxes/box1/beat");
    until("the detached program", || beat.exists().then_some(()));
    for launcher in router.launchers() {
        let status = Command::new("kill")
            .args(["-KILL", &launcher.to_string()])
            .status();
        assert!(status.unwrap().success());
    }
    std::thread::sleep(Duration::from_millis(300));
    let before = std::fs::read(&beat).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(before, std::fs::read(&beat).unwrap());
}

#[test]
fn a_public_address_of_the_machine_is_blocked() {
    if !can_isolate("public address") {
        return;
    }
    let case = Case::new();
    case.write_config(&slirp4netns().unwrap());
    // A machine of its own, whose interface has a public address.
    let machine = "ip link set lo up && ip address add 192.88.99.5/32 dev lo && \
        ip route add default dev lo && { python3 -I -c \"$1\" >&2 & } && shift && exec \"$@\"";
    let echo = "import os,socket,threading; \
        u=socket.socket(type=socket.SOCK_DGRAM); u.bind(('0.0.0.0', 5353)); \
        t=socket.create_server(('0.0.0.0', 5353)); \
        threading.Thread(target=lambda: [t.accept() for _ in iter(int, 1)], daemon=True).start(); \
        [u.sendto(*u.recvfrom(512)) for _ in iter(int, 1)]";
    let mut command = case.command(Path::new("unshare"));
    command
        .args(["--user", "--map-root-user", "--net"])
        .args(["sh", "-ec", machine, "sh", echo])
        .arg(case.path("bin/kory"));
    let mut router = Router::start_with(&case, command);
    let tries = json!({
        "tcp": ["tcp", "192.88.99.5", 5353],
        "udp": ["udp", "192.88.99.5", 5353],
        "routes": ["sh", "ip route"],
    });
    let ordinary = router.open(&case.path("boxes/box1"), json!({}));
    router.work(&ordinary, "o1", &[probe("outside.json", tries.clone())]);
    let ticket = router.open_ticket(&case.path("boxes/box1"));
    router.work(&ticket, "kickoff-1", &[probe("inside.json", tries)]);
    let results = |name: &str| read_json(&case.path("boxes/box1").join(name)).unwrap();
    let outside = results("outside.json");
    assert_eq!(outside["tcp"], "connected");
    assert_eq!(outside["udp"], "answered");
    let inside = results("inside.json");
    refused(&inside, "tcp");
    refused(&inside, "udp");
    let routes = inside["routes"][1].as_str().unwrap();
    assert!(routes.contains("unreachable 192.88.99.5"), "{routes}");
}

#[test]
fn a_launcher_out_of_descriptors_waits() {
    if !can_isolate("descriptors") {
        return;
    }
    let case = Case::new();
    case.write_config(&slirp4netns().unwrap());
    let mut router = Router::start(&case);
    let ticket = router.open_ticket(&case.path("boxes/box1"));
    router.work(&ticket, "kickoff-1", &["RUN:true".into()]);
    let launcher = router.launchers()[0];
    let status = Command::new("prlimit")
        .args(["--pid", &launcher.to_string(), "--nofile=40:40"])
        .status();
    assert!(status.unwrap().success());
    let hold = "import os,socket,time; \
        port=int(os.environ['ANTHROPIC_BASE_URL'].split(':')[2].split('/')[0]); \
        held=[socket.create_connection(('127.0.0.1', port)) for _ in range(30)]; \
        open('held', 'w'); \
        [time.sleep(0.02) for _ in iter(lambda: os.path.exists('release'), True)]";
    std::fs::write(case.path("boxes/box1/hold.py"), hold).unwrap();
    router.work(
        &ticket,
        "k2",
        &["RUN:setsid nohup python3 -I hold.py >/dev/null 2>&1 &".into()],
    );
    until("the connections", || {
        case.path("boxes/box1/held").exists().then_some(())
    });
    let full = || {
        std::fs::read_dir(format!("/proc/{launcher}/fd"))
            .unwrap()
            .count()
            >= 38
    };
    until("the limit", || full().then_some(()));
    let ticks = || -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{launcher}/stat")).unwrap();
        let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
        fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
    };
    let before = ticks();
    std::thread::sleep(Duration::from_secs(1));
    let used = ticks() - before;
    assert!(used < 25, "{used} of 100 ticks");
    assert!(full());

    std::fs::write(case.path("boxes/box1/release"), "").unwrap();
    until("the connections to end", || (!full()).then_some(()));
    let base = "$ANTHROPIC_BASE_URL/v1/messages";
    let ask = format!(
        "RUN:python3 -I -c \"import sys,urllib.request as u; \
        r=u.Request(sys.argv[1], data=b'{{}}', headers={{'Authorization': 'Bearer mine'}}); \
        open('answer','wb').write(u.urlopen(r, timeout=10).read())\" {base}"
    );
    router.work(&ticket, "k3", &[ask]);
    let answer = std::fs::read_to_string(case.path("boxes/box1/answer")).unwrap();
    assert_eq!(answer, format!("Bearer {REAL_TOKEN}"));
}

#[test]
fn a_planner_child_works_in_its_own_workspace_only() {
    if !can_isolate("planner child") {
        return;
    }
    let case = Case::new();
    case.write_config(&slirp4netns().unwrap());
    case.checkout("box2");
    let other = case.path("state/planner-workspaces/another-session");
    std::fs::rename(case.path("boxes/box2"), &other).unwrap();
    std::fs::create_dir(case.path("state/ticket-git")).unwrap();
    std::fs::write(case.path("state/ticket-git/config"), "router-owned").unwrap();
    let mut router = Router::start(&case);
    let ticket = router.open_ticket(&case.path("boxes/box1"));
    router.work(&ticket, "kickoff-1", &["RUN:echo ran > first".into()]);
    case.install();
    // Only a person's request starts planner work.
    let params = json!({"sessionId": ticket, "prompt": [{"type": "text",
        "text": "/implement prepare the assignment"}],
        "_meta": {"router_acp": {"input_id": "implement-1"}}});
    let reply = router.call("session/prompt", params);
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");

    let admit = json!({"action": "admit", "key": "admit-1", "work": {"work_id": "work-1",
        "plan_id": "plan-1", "scope": "write one file", "dependencies": [], "required_checks": [],
        "required_integration_evidence": [], "external_id": "external-1"}});
    let task = probe(
        "child.json",
        json!({
            "own": ["write", "written"],
            "commit": ["sh", "git add written && git commit -qm child"],
            "git config": ["write", ".git/config"],
            "other workspace": ["read", other.join("README.md")],
            "ticket git": ["read", case.path("state/ticket-git/config")],
            "parent checkout": ["read", case.path("boxes/box1/README.md")],
        }),
    );
    let work = json!({"work_id": "work-1", "task": task});
    router.work(
        &ticket,
        "k2",
        &[
            format!("MCP:router-delegate planner_workflow {admit}"),
            format!("MCP:router-delegate delegate_task {work}"),
        ],
    );
    let workspaces = case.path("state/planner-workspaces");
    let (workspace, results) = until("the planner child", || {
        std::fs::read_dir(&workspaces).unwrap().find_map(|entry| {
            let path = entry.unwrap().path();
            read_json(&path.join("child.json")).map(|results| (path, results))
        })
    });
    assert_eq!(results["own"], "written");
    assert_eq!(results["commit"][0], 0, "{}", results["commit"]);
    for label in [
        "git config",
        "other workspace",
        "ticket git",
        "parent checkout",
    ] {
        refused(&results, label);
    }
    let name = workspace.file_name().unwrap().to_str().unwrap();
    let mark = case.mark(&format!("workspaces/{name}")).unwrap();
    assert_eq!(mark["path"], json!(workspace));
    assert_eq!(mark["session"], json!(ticket));
    assert_eq!(case.mark(name), None);
}
