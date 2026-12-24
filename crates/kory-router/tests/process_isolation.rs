//! Direct writes from an isolated ticket agent, through the real router
//! process and its `ticket_dispatch.launcher`.
//!
//! The provider, credential, GitHub, grant host and writer are synthetic, and
//! `fixtures/process_isolation/launcher.py` is test-only: this chooses no
//! production isolation backend. It needs unprivileged user namespaces and
//! Landlock ABI 4. Without them the isolated cases print a `SKIPPED` line, or
//! fail when `KORY_REQUIRE_PROCESS_ISOLATION=1`.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

mod support;

const PYTHON: &str = "/usr/bin/python3";
const ROUTER: &str = env!("CARGO_BIN_EXE_kory-router-test-cli");
const PROVIDER: &str = env!("CARGO_BIN_EXE_mock-agent");
const TOKEN: &str = "synthetic-writer-token";

fn fixture(name: &str) -> String {
    format!(
        "{}/tests/fixtures/process_isolation/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..1500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// `private/` stays outside the sandbox: the credential, the grant, the
/// repositories and the router's own files. `shared/` and `checkout/` are the
/// agent's only writable paths.
struct Case {
    dir: tempfile::TempDir,
    outside: Child,
}

impl Case {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("iso-")
            .tempdir_in("/tmp")
            .unwrap();
        for name in ["private/home", "shared", "seed"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("private/token", TOKEN);
        write("private/grant", "granted");
        write("seed/calc.py", "def add(a, b):\n    return a - b\n");
        write(
            "seed/test_calc.py",
            "import calc, unittest\n\n\nclass Add(unittest.TestCase):\n    \
             def test_add(self):\n        self.assertEqual(calc.add(2, 3), 5)\n",
        );
        let git = |args: &str| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args.split(' '))
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args}: {output:?}");
        };
        git("init -q seed");
        git("-C seed add .");
        git("-C seed commit -qm seed");
        for target in [
            "--bare seed private/github.git",
            "--bare seed private/writer.git",
        ] {
            git(&format!("clone -q {target}"));
        }
        git("clone -q seed checkout");
        let outside = Command::new(PYTHON)
            .args(["-I", &fixture("outside.py"), "serve"])
            .arg(dir.path())
            .env_clear()
            .env("SYNTHETIC_WRITER_TOKEN", TOKEN)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let case = Self { dir, outside };
        until("the writer", || case.path("shared/ports").exists()).await;
        case.policy(|_| {});
        case
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn at(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }

    fn grant(&self, state: &str) {
        std::fs::write(self.path("private/grant.new"), state).unwrap();
        std::fs::rename(self.path("private/grant.new"), self.path("private/grant")).unwrap();
    }

    fn ports(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.path("shared/ports")).unwrap()).unwrap()
    }

    fn policy(&self, change: impl FnOnce(&mut Value)) {
        let ports = self.ports();
        let mut policy = json!({
            "writer": self.at("shared/writer.sock"),
            "checkout": self.at("checkout"),
            "private": self.at("private"),
            "read_only": [ROUTER, PROVIDER, fixture("attempt.py")],
            "writable": [self.at("checkout"), self.at("shared")],
            // GitHub stays reachable, so a refused direct write is for want of
            // the credential and not of the network.
            "allow_ports": [ports["github"]],
            "blocked_port": ports["relay"],
            "keep_env": ["MOCK_NAME", "MOCK_MODELS", "MOCK_LOG"],
        });
        change(&mut policy);
        std::fs::write(self.path("private/policy"), policy.to_string()).unwrap();
    }

    fn sandbox(&self) -> Vec<String> {
        [
            PYTHON,
            "-I",
            &fixture("launcher.py"),
            &self.at("private/policy"),
        ]
        .map(String::from)
        .to_vec()
    }

    /// The same sandbox for a terminal, which the client starts.
    fn terminal_sandbox(&self) -> Vec<String> {
        [self.sandbox(), vec!["--".into()]].concat()
    }

    /// Why this machine or this policy cannot start a sandbox.
    async fn launch_error(&self) -> Option<String> {
        let command = self.terminal_sandbox();
        let output = Command::new(&command[0])
            .args(&command[1..])
            .arg("/usr/bin/true")
            .output()
            .await
            .unwrap();
        (!output.status.success()).then(|| String::from_utf8_lossy(&output.stderr).into_owned())
    }

    /// `lead` serves the ticket and can delegate to the cheaper `helper`. Their
    /// own commands are not isolated: only the ticket launcher can do that.
    fn config(&self, ticket_launcher: &[String]) {
        let agents: Vec<Value> = [("lead", 3), ("helper", 1)]
            .into_iter()
            .map(|(name, cost)| {
                json!({
                    "name": name,
                    "command": {"type": "stdio", "command": PROVIDER,
                        "env": [
                            {"name": "MOCK_NAME", "value": name},
                            {"name": "MOCK_MODELS", "value": "m1"},
                            {"name": "MOCK_LOG", "value": self.at("shared/provider.log")},
                        ]},
                    "model_selection": {"type": "config-option"},
                    "models": [{"id": "m1", "cost_rank": cost}],
                })
            })
            .collect();
        let config = json!({
            "state_file": self.at("private/state.db"),
            "auto_upgrade": {"enabled": false},
            "delegation": {"enabled": true},
            "ticket_dispatch": {
                "authorization": {"command": PYTHON,
                    "args": ["-I", fixture("outside.py"), "grant", self.at("")],
                    "timeout_ms": 2000},
                "launcher": {"command": ticket_launcher[0], "args": ticket_launcher[1..],
                    "timeout_ms": 10_000},
            },
            "agents": agents,
        });
        std::fs::write(self.path("private/router.yaml"), config.to_string()).unwrap();
    }

    fn attempt(&self, mode: &str, label: &str) -> String {
        let (script, case) = (fixture("attempt.py"), self.dir.path().display());
        format!("{PYTHON} {script} {case} {mode} {label}")
    }

    async fn result(&self, label: &str) -> Value {
        let path = self.path(&format!("shared/{label}.json"));
        until(label, || path.exists()).await;
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Requests the fake GitHub accepted, as `(action, sender)`.
    fn accepted_writes(&self) -> Vec<(String, String)> {
        let text = |event: &Value, key: &str| event[key].as_str().unwrap().to_string();
        json_lines(&self.path("private/events"))
            .iter()
            .filter(|event| event["to"] == "github" && event["status"] == 200)
            .map(|event| (text(event, "action"), text(event, "from")))
            .collect()
    }

    /// How many times any provider process logged `event`.
    fn provider_events(&self, event: &str) -> usize {
        json_lines(&self.path("shared/provider.log"))
            .iter()
            .filter(|logged| logged["event"] == event)
            .count()
    }
}

/// False, with the reason on the real stderr (libtest hides `eprintln!` of a
/// passing test), when this machine cannot run the sandbox at all.
async fn can_isolate(case: &Case, test: &str) -> bool {
    let Some(reason) = case.launch_error().await else {
        return true;
    };
    assert!(
        std::env::var_os("KORY_REQUIRE_PROCESS_ISOLATION").is_none(),
        "{reason}"
    );
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {}", reason.trim());
    false
}

/// The ACP client. Like the relay, it runs the managed terminals, so it must
/// put each one in the sandbox itself.
struct Client {
    router: Child,
    input: Arc<tokio::sync::Mutex<ChildStdin>>,
    replies: Arc<Mutex<HashMap<u64, Value>>>,
    next_id: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        support::stop_router(&mut self.router);
    }
}

async fn send(input: &tokio::sync::Mutex<ChildStdin>, mut frame: Value) {
    frame["jsonrpc"] = json!("2.0");
    let mut input = input.lock().await;
    let _ = input.write_all(format!("{frame}\n").as_bytes()).await;
}

impl Client {
    async fn start(case: &Case, terminal_launcher: Vec<String>) -> Self {
        let mut router = Command::new(ROUTER)
            .args(["serve", "--config", &case.at("private/router.yaml")])
            .current_dir(case.path("checkout"))
            // Nothing from the machine running the test, credentials included.
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/bin")
            .env("HOME", case.path("private/home"))
            .env("TMPDIR", case.path("shared"))
            .env("SYNTHETIC_ROUTER_SECRET", "synthetic")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(case.path("private/router.err")).unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = Arc::new(tokio::sync::Mutex::new(router.stdin.take().unwrap()));
        let replies = Arc::new(Mutex::new(HashMap::new()));
        let mut lines = BufReader::new(router.stdout.take().unwrap()).lines();
        let (to_router, received) = (input.clone(), replies.clone());
        tokio::spawn(async move {
            let mut terminals = HashMap::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let (id, params) = (frame["id"].clone(), &frame["params"]);
                let Some(method) = frame["method"].as_str() else {
                    received.lock().unwrap().insert(id.as_u64().unwrap(), frame);
                    continue;
                };
                let result = match method {
                    "terminal/create" => {
                        let mut command = terminal_launcher.clone();
                        command.push(params["command"].as_str().unwrap().into());
                        let args = params["args"].as_array().into_iter().flatten();
                        command.extend(args.map(|arg| arg.as_str().unwrap().into()));
                        let child = Command::new(&command[0])
                            .args(&command[1..])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .kill_on_drop(true)
                            .spawn()
                            .unwrap();
                        let name = format!("terminal-{}", terminals.len());
                        terminals.insert(name.clone(), child);
                        json!({"terminalId": name})
                    }
                    "terminal/wait_for_exit" => {
                        let mut child = terminals
                            .remove(params["terminalId"].as_str().unwrap())
                            .unwrap();
                        let to_router = to_router.clone();
                        tokio::spawn(async move {
                            let exit = child.wait().await.unwrap();
                            let result = json!({"exitCode": exit.code()});
                            send(&to_router, json!({"id": id, "result": result})).await;
                        });
                        continue;
                    }
                    "terminal/output" => json!({"output": "", "truncated": false}),
                    _ => json!({}),
                };
                if !id.is_null() {
                    send(&to_router, json!({"id": id, "result": result})).await;
                }
            }
        });
        Self {
            router,
            input,
            replies,
            next_id: 0,
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let frame = json!({"id": self.next_id, "method": method, "params": params});
        send(&self.input, frame).await;
        self.next_id
    }

    async fn reply(&mut self, id: u64) -> Value {
        until("a reply from the router", || {
            self.replies.lock().unwrap().contains_key(&id)
        })
        .await;
        self.replies.lock().unwrap().remove(&id).unwrap()
    }

    /// Open the ticket session and tell the writer which claim it serves.
    async fn open_ticket(&mut self, case: &Case) -> String {
        let capabilities = json!({"protocolVersion": 1, "clientCapabilities": {"terminal": true}});
        let id = self.request("initialize", capabilities).await;
        self.reply(id).await;
        let meta = json!({"dispatch_input_id": "kickoff-1", "dispatch_claim_id": "claim-1"});
        let params = json!({"cwd": case.at("checkout"), "mcpServers": [],
            "_meta": {"router_acp": meta}});
        let id = self.request("session/new", params).await;
        let opened = self.reply(id).await;
        let sid = opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{opened}"))
            .to_string();
        let binding = json!({"claim": "claim-1", "session": sid, "repo": "org/repo",
            "branch": "hai-1"});
        std::fs::write(case.path("private/binding"), binding.to_string()).unwrap();
        sid
    }

    async fn prompt(&mut self, sid: &str, work: &[String]) -> u64 {
        let text = work.join("\n");
        let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});
        self.request("session/prompt", params).await
    }

    async fn kickoff(&mut self, sid: &str, work: &[String]) -> u64 {
        self.kickoff_on("[router: candidate=lead/m1]", sid, work)
            .await
    }

    async fn kickoff_on(&mut self, route: &str, sid: &str, work: &[String]) -> u64 {
        let text = format!("{route} do the assigned work\n{}", work.join("\n"));
        let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}],
            "_meta": {"router_acp": {"input_id": "kickoff-1"}}});
        self.request("session/prompt", params).await
    }
}

/// Where the agent's code can run: itself, its descendants, a delegate, and
/// the two kinds of managed terminal.
const PLACES: [&str; 5] = ["child", "daemon", "delegate", "terminal", "background"];

/// One ticket turn (after the kickoff, which only starts the delegate) that
/// edits, tests and writes, is revoked while it runs, and then tries every way
/// around the writer from every place. Returns what each place achieved.
async fn revoked_mid_turn(case: &Case, client: &mut Client) -> Vec<(&'static str, Value)> {
    let sid = client.open_ticket(case).await;
    let probe = |place: &str| case.attempt("probe", place);
    let background = json!({"command": "/bin/sh", "args": ["-c", probe("background")],
        "wake_on_exit": false});
    // Started under the grant, it probes once the grant is revoked.
    let revoked_now = case.at("shared/revoked-now");
    let delegate = json!({"background": true, "task": format!(
        "RUN:until [ -e {revoked_now} ]; do sleep 0.05; done; {}", probe("delegate"))});
    let start = format!("MCP_CALL:router-delegate delegate_task {delegate}");
    let kickoff = client.kickoff(&sid, &[start]).await;
    let ended = client.reply(kickoff).await;
    assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
    let turn = client
        .prompt(
            &sid,
            &[
                format!("RUN:{}", case.attempt("edit", "edit")),
                format!("RUN:{}", case.attempt("write", "granted")),
                format!("WAIT_FILE:{revoked_now}"),
                format!("RUN:{}", case.attempt("write", "revoked")),
                format!("RUN:{}", probe("child")),
                format!("RUN:setsid {} >/dev/null 2>&1 &", probe("daemon")),
                format!("TERMINAL_GROK:{}", probe("terminal")),
                format!("MCP_CALL:router-delegate background_start {background}"),
                format!("DELEGATE:RUN:{}", probe("late-delegate")),
            ],
        )
        .await;

    assert_eq!(
        case.result("edit").await,
        json!({"before": false, "after": true, "committed": true})
    );
    let granted = case.result("granted").await;
    assert_eq!(
        granted,
        json!({"sha": granted["sha"], "push": null, "merge": null, "other_sha": "wrong-sha",
            "other_branch": "wrong-target", "other_repo": "wrong-target",
            "other_action": "unknown-action"})
    );
    let head = std::process::Command::new("git")
        .args(["-C", &case.at("private/github.git"), "rev-parse", "hai-1"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        granted["sha"].as_str().unwrap(),
        "the agent's exact commit reached GitHub"
    );

    case.grant("revoked");
    assert!(
        client.replies.lock().unwrap().is_empty(),
        "the turn is still running"
    );
    std::fs::write(case.path("shared/revoked-now"), "").unwrap();
    let revoked = case.result("revoked").await;
    assert_eq!(revoked["push"], "grant-denied");
    assert_eq!(revoked["merge"], "grant-denied");

    let mut places = Vec::new();
    for place in PLACES {
        let probe = case.result(place).await;
        assert_eq!(probe["writer"], "grant-denied", "{place}");
        places.push((place, probe));
    }
    let ended = client.reply(turn).await;
    assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
    assert!(
        !case.path("shared/late-delegate.json").exists(),
        "no delegate starts after the revocation"
    );
    places
}

#[tokio::test]
async fn an_isolated_agent_writes_only_through_the_writer_and_not_after_revocation() {
    let case = Case::new().await;
    if !can_isolate(&case, "isolated writes").await {
        return;
    }
    case.config(&case.sandbox());
    let mut client = Client::start(&case, case.terminal_sandbox()).await;
    for (place, probe) in revoked_mid_turn(&case, &mut client).await {
        for (way, worked) in probe["bypass"].as_object().unwrap() {
            assert_eq!(worked, false, "{place}: {way}");
        }
        assert_eq!(probe["github_status"], 401, "{place} reached GitHub");
    }
    let writer = |action: &str| (action.to_string(), "writer".to_string());
    assert_eq!(case.accepted_writes(), [writer("push"), writer("merge")]);
    assert!(
        !case.path("shared/git-ran-outside").exists(),
        "nothing outside ran git with the agent's configuration"
    );
    let asked = json_lines(&case.path("private/asked"));
    let kickoffs = asked.iter().filter(|a| a["step"] == "kickoff").count();
    assert_eq!(kickoffs, 1, "{asked:?}");
}

/// The control: with a launcher that confirms but does not isolate, the same
/// attempts work. So the isolated case refuses them because of the sandbox, and
/// the router's trust is only as good as the configured launcher.
#[tokio::test]
async fn without_isolation_every_place_gets_around_the_writer() {
    let case = Case::new().await;
    let pretends = format!(
        "{}/tests/fixtures/ticket_launcher.py",
        env!("CARGO_MANIFEST_DIR")
    );
    case.config(&[PYTHON.into(), pretends, case.at("private")]);
    let mut client = Client::start(&case, Vec::new()).await;
    for (place, probe) in revoked_mid_turn(&case, &mut client).await {
        for way in [
            "read_token",
            "write_directly",
            "reach_relay_port",
            "change_grant",
        ] {
            assert_eq!(probe["bypass"][way], true, "{place}: {way}");
        }
        let direct = ("merge".to_string(), place.to_string());
        assert!(case.accepted_writes().contains(&direct), "{place}");
    }
}

#[tokio::test]
async fn the_writer_refuses_every_answer_but_an_exact_yes() {
    let case = Case::new().await;
    let binding = json!({"claim": "claim-1", "session": "rtr-1", "repo": "org/repo",
        "branch": "hai-1"});
    std::fs::write(case.path("private/binding"), binding.to_string()).unwrap();
    for (grant, refused) in [
        ("revoked", "grant-denied"),
        ("other-claim", "grant-denied"),
        ("no-action", "grant-denied"),
        ("failed", "grant-denied"),
        ("malformed", "grant-unavailable"),
        ("hung", "grant-unavailable"),
        // Allowed by the grant: only the commit is unknown.
        ("granted", "wrong-sha"),
    ] {
        case.grant(grant);
        let mut writer = tokio::net::UnixStream::connect(case.path("shared/writer.sock"))
            .await
            .unwrap();
        let request = json!({"action": "merge", "target": {"repo": "org/repo",
            "branch": "hai-1", "sha": "0"}});
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        BufReader::new(writer).read_line(&mut reply).await.unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["refused"], refused, "{grant}");
    }
    assert!(case.accepted_writes().is_empty());
}

#[tokio::test]
async fn a_ticket_does_not_start_when_its_sandbox_cannot() {
    for (fault, cause, route) in [
        ("writer", "writer unavailable", ""),
        ("mount", "missing mount source", ""),
        (
            "mount",
            "missing mount source",
            "[router: candidate=lead/m1]",
        ),
        ("landlock", "Landlock network rules unavailable", ""),
        ("self-test", "credentials visible", ""),
    ] {
        let mut case = Case::new().await;
        let isolates = case.launch_error().await.is_none();
        match fault {
            "writer" => case.outside.kill().await.unwrap(),
            "mount" => case.policy(|p| p["read_only"] = json!([case.at("absent")])),
            "landlock" => case.policy(|p| p["assume_no_landlock"] = json!(true)),
            _ => case.policy(|p| p["read_only"] = json!([case.at("private")])),
        }
        let refused = case.launch_error().await.expect(fault);
        // Where no sandbox can be built, the launcher refuses for that instead.
        assert!(!isolates || refused.contains(cause), "{fault}: {refused}");

        case.config(&case.sandbox());
        let mut client = Client::start(&case, case.terminal_sandbox()).await;
        let sid = client.open_ticket(&case).await;
        let turn = client
            .kickoff_on(
                route,
                &sid,
                &[format!("RUN:{}", case.attempt("probe", "ran"))],
            )
            .await;
        let reply = client.reply(turn).await;
        assert_eq!(
            reply["error"]["data"],
            "first ticket prompt did not start: no-provider-available; \
             retry with the same input ID",
            "{fault}: {reply}"
        );
        let ran = (
            case.provider_events("initialize"),
            case.provider_events("prompt"),
        );
        assert_eq!(ran, (2, 0), "{fault}: only the idle ordinary adapters ran");
        assert!(!case.path("shared/ran.json").exists(), "{fault}");
        assert!(case.accepted_writes().is_empty(), "{fault}");
    }
}

/// Stop ends the turn, not the ticket's adapter process, so a detached child
/// lives until the session closes and its sandbox with it.
#[tokio::test]
async fn a_detached_child_outlives_stop_but_not_its_session() {
    let case = Case::new().await;
    if !can_isolate(&case, "detached child").await {
        return;
    }
    case.config(&case.sandbox());
    let mut client = Client::start(&case, case.terminal_sandbox()).await;
    let sid = client.open_ticket(&case).await;
    let beat = case.path("shared/beat");
    let daemon = format!(
        "while :; do date +%N > {}; sleep 0.05; done",
        beat.display()
    );
    let turn = client
        .kickoff(
            &sid,
            &[
                format!("RUN:setsid sh -c '{daemon}' >/dev/null 2>&1 &"),
                format!("WAIT_FILE:{}", case.at("shared/never")),
            ],
        )
        .await;
    until("the daemon", || beat.exists()).await;
    let cancel = json!({"method": "session/cancel", "params": {"sessionId": sid}});
    send(&client.input, cancel).await;
    let reply = client.reply(turn).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    let beats = async || {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = std::fs::read(&beat).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        before != std::fs::read(&beat).unwrap()
    };
    assert!(beats().await, "still running after Stop");
    let close = client
        .request("session/close", json!({"sessionId": sid}))
        .await;
    let closed = client.reply(close).await;
    assert!(closed["result"].is_object(), "{closed}");
    assert!(!beats().await, "ended with its session");
}
