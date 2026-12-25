#![cfg(unix)]
//! What Kory Source is told about a message sent to a one-turn recipe job,
//! with the real binary and router, beside what the job's agent was shown.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use tempfile::TempDir;

const BODY: &str = "body-for-the-job";

/// Records everything it is sent. A prompt waits for the `finish` file; with
/// `limit` the first one is refused by a usage limit instead, with `steer` the
/// agent takes input into its running turn, and with `last` it ends that turn at once.
const AGENT: &str = r#"
import json, os, sys, threading, time
root, flags = sys.argv[1], sys.argv[2].split(",")
lock = threading.Lock()
prompts = 0
cancelled = threading.Event()
def send(value):
    with lock:
        print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def prompt(msg):
    while not os.path.exists(root + "/finish"):
        if cancelled.is_set():
            cancelled.clear()
            send({"id": msg["id"], "result": {"stopReason": "cancelled"}})
            return
        time.sleep(0.02)
    send({"method": "session/update", "params": {
        "sessionId": msg["params"]["sessionId"], "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "job-finished"}}}})
    send({"id": msg["id"], "result": {"stopReason": "end_turn"}})
for raw in sys.stdin:
    with open(root + "/agent-input", "a") as log:
        log.write(raw)
    msg = json.loads(raw)
    if msg.get("method") == "session/cancel":
        cancelled.set()
    if msg.get("id") is None:
        continue
    method, resp = msg.get("method"), {}
    if method == "initialize":
        resp = {"protocolVersion": 1, "agentCapabilities": {},
                "agentInfo": {"name": "mock", "version": "0.1.0"}}
    elif method == "session/new":
        resp = {"sessionId": "mock-sid-1"}
    elif method == "_session/steering":
        if "steer" not in flags:
            send({"id": msg["id"], "error": {"code": -32601, "message": "Method not found"}})
            continue
        resp = {"outcome": "injected"}
        if "last" in flags:
            open(root + "/finish", "w").close()
    elif method == "session/prompt":
        prompts += 1
        if "limit" in flags and prompts == 1:
            send({"id": msg["id"], "error": {"code": -32603,
                "message": "usage limit reached, try again in 12 seconds"}})
            continue
        threading.Thread(target=prompt, args=(msg,), daemon=True).start()
        continue
    send({"id": msg["id"], "result": resp})
"#;

/// A Source that refuses the receive stream, so the job polls.
#[derive(Clone, Default)]
struct FakeSource(Arc<Mutex<Seen>>);

#[derive(Default)]
struct Seen {
    tools: Vec<String>,
    mode: String,
    /// Empty until the message is sent.
    status: String,
}

impl FakeSource {
    async fn serve(&self) -> String {
        let app = axum::Router::new()
            .route("/mcp", axum::routing::post(Self::answer))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/mcp")
    }

    async fn answer(State(source): State<Self>, body: String) -> axum::response::Response {
        let request: Value = serde_json::from_str(&body).unwrap();
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}),
            "tools/list" => json!({"tools": []}),
            "tools/call" => {
                let payload = source.tool(
                    request["params"]["name"].as_str().unwrap(),
                    &request["params"]["arguments"],
                );
                json!({"content": [{"type": "text", "text": payload.to_string()}],
                    "structuredContent": payload, "isError": false})
            }
            _ => return axum::http::StatusCode::ACCEPTED.into_response(),
        };
        axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
    }

    fn tool(&self, tool: &str, args: &Value) -> Value {
        let mut seen = self.0.lock().unwrap();
        seen.tools.push(tool.into());
        match tool {
            "register_agent_session" => json!({"session_id": "s-1", "lease": "l-1", "epoch": 1,
                "workstation_id": ""}),
            "receive_agent_messages" if seen.status == "queued" => json!({"items": [{
                "id": "m-1", "to": "s-1", "body": BODY, "mode": seen.mode, "status": "queued",
                "sender": {"kind": "agent", "sub": "agent-9", "owner": "pat@example.org",
                    "session": "s-peer"}}]}),
            "receive_agent_messages" => json!({"items": []}),
            "ack_agent_message" => {
                seen.status = args["outcome"].as_str().unwrap().into();
                json!({})
            }
            "close_agent_session" => {
                if seen.status == "queued" {
                    seen.status = "expired".into();
                }
                json!({})
            }
            _ => json!({}),
        }
    }

    fn calls(&self, tool: &str) -> usize {
        let seen = self.0.lock().unwrap();
        seen.tools.iter().filter(|name| *name == tool).count()
    }

    fn send(&self, mode: &str) {
        let mut seen = self.0.lock().unwrap();
        seen.mode = mode.into();
        seen.status = "queued".into();
    }

    fn status(&self) -> String {
        self.0.lock().unwrap().status.clone()
    }
}

fn job(root: &Path, url: &str, flags: &str) -> Command {
    for dir in ["home/.config/kory", "workspace"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let workspace = root.join("workspace");
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "git@github.com:example/app.git"],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&workspace)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let servers = json!({"mcpServers": {"source": {"type": "http", "url": url}}});
    std::fs::write(workspace.join(".mcp.json"), servers.to_string()).unwrap();
    std::fs::write(root.join("agent.py"), AGENT).unwrap();
    std::fs::write(
        root.join("job.yaml"),
        "version: 1.0.0\ntitle: job\ndescription: a scheduled job\nprompt: do the job\n",
    )
    .unwrap();
    let dir = root.display();
    std::fs::write(
        root.join("home/.config/kory/router.yaml"),
        format!(
            r#"router: static
state_file: {dir}/state/sessions.db
delegation: {{enabled: false}}
auto_upgrade: {{enabled: false}}
routers: {{static: {{candidate: mock/m1}}}}
mcp_credential_command:
  command: /bin/sh
  args: [-c, 'cat >/dev/null; printf "{{\"token\":\"t-1\"}}"']
  servers: [source]
agent_networks: [{{server: source, repositories: [example/*]}}]
agents:
  - name: mock
    command: {{type: stdio, command: python3, args: ['{dir}/agent.py', '{dir}', '{flags}']}}
    model_selection: {{type: spawn-config}}
    models: [{{id: m1, cost_rank: 1}}]
"#
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_kory"));
    command
        .args(["run", "--no-session", "--no-profile", "-q", "--recipe"])
        .arg(root.join("job.yaml"))
        .current_dir(workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home").canonicalize().unwrap())
        .env("GOOSE_DISABLE_KEYRING", "1")
        .env("GOOSE_TELEMETRY_OFF", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Outcome {
    /// Source's state while the job still ran, and once it had ended.
    running: String,
    ended: String,
    /// The requests that showed the message to the agent.
    shown: Vec<String>,
    output: String,
}

/// Send one message to a running job, let the job finish once it has asked
/// Source for messages twice more, and report both sides.
async fn message_to_a_job(mode: &str, flags: &str) -> Outcome {
    let source = FakeSource::default();
    let url = source.serve().await;
    let (mode, flags) = (mode.to_string(), flags.to_string());
    tokio::task::spawn_blocking(move || {
        let root = TempDir::new().unwrap();
        let path = root.path();
        let requests = || -> Vec<Value> {
            std::fs::read_to_string(path.join("agent-input"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        };
        let mut child = job(path, &url, &flags).spawn().unwrap();
        until("the job's turn", || {
            requests().iter().any(|r| r["method"] == "session/prompt")
        });
        until("registration", || {
            source.calls("receive_agent_messages") > 0
        });
        source.send(&mode);
        let offered = source.calls("receive_agent_messages");
        let start = Instant::now();
        let mut early = false;
        while !early && source.calls("receive_agent_messages") < offered + 2 {
            assert!(start.elapsed() < Duration::from_secs(40), "never offered");
            early = child.try_wait().unwrap().is_some();
            std::thread::sleep(Duration::from_millis(20));
        }
        let running = source.status();
        std::fs::write(path.join("finish"), "").unwrap();
        let output = child.wait_with_output().unwrap();
        let shown = requests()
            .iter()
            .filter(|request| request.to_string().contains(BODY))
            .map(|request| request["method"].as_str().unwrap_or_default().to_string())
            .collect();
        Outcome {
            running,
            ended: source.status(),
            shown,
            output: format!(
                "{} calls={:?}\nstdout: {}\nstderr: {}",
                output.status,
                source.0.lock().unwrap().tools,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    })
    .await
    .unwrap()
}

fn assert_never_read(job: &Outcome) {
    assert_eq!(job.ended, "expired", "{}", job.output);
    assert!(
        !job.shown.contains(&"session/prompt".to_string()),
        "{:?} {}",
        job.shown,
        job.output
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_message_a_job_never_reads_is_never_accepted() {
    let job = message_to_a_job("queue", "").await;
    assert!(job.output.contains("job-finished"), "{}", job.output);
    assert_eq!(job.running, "queued", "{}", job.output);
    assert_never_read(&job);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_message_during_a_usage_limit_wait_is_never_accepted() {
    let job = message_to_a_job("queue", "limit").await;
    assert!(job.output.contains("job-finished"), "{}", job.output);
    assert_eq!(job.running, "queued", "{}", job.output);
    assert_never_read(&job);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_steered_into_a_job_is_accepted() {
    let job = message_to_a_job("interrupt", "steer").await;
    assert!(job.output.contains("job-finished"), "{}", job.output);
    assert_eq!(job.shown, ["_session/steering"], "{}", job.output);
    assert_eq!(job.ended, "accepted", "{}", job.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_read_just_before_a_job_ends_is_accepted() {
    let job = message_to_a_job("interrupt", "steer,last").await;
    assert!(job.output.contains("job-finished"), "{}", job.output);
    assert_eq!(job.shown, ["_session/steering"], "{}", job.output);
    assert_eq!(job.ended, "accepted", "{}", job.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_whose_steering_is_declined_is_never_accepted() {
    assert_never_read(&message_to_a_job("interrupt", "").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_during_a_usage_limit_wait_is_never_accepted() {
    let job = message_to_a_job("interrupt", "limit,steer").await;
    assert_eq!(job.shown, Vec::<String>::new(), "{}", job.output);
    assert_never_read(&job);
}
