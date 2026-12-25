use super::*;
use std::sync::Mutex;

use axum::extract::State;
use axum::response::IntoResponse;
use futures::StreamExt;
use goose_providers::conversation::message::Message;
use goose_providers::model::ModelConfig;
use serde_json::{json, Value};

use crate::config::GooseMode;
use crate::providers::base::Provider;

const GRANT: &str = "grant-of-this-run";
const AGENT: &str = r#"
import json, os, sys, time
root = sys.argv[1]
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("id") is None:
        continue
    method, resp = msg.get("method"), {}
    if method == "initialize":
        resp = {"protocolVersion": 1, "agentCapabilities": {},
                "agentInfo": {"name": "mock", "version": "0.1.0"}}
    elif method == "session/new":
        resp = {"sessionId": "mock-sid-1"}
    elif method == "session/prompt":
        while not os.path.exists(root + "/finish"):
            time.sleep(0.02)
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": msg["params"]["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "job-finished"}}}}), flush=True)
        resp = {"stopReason": "end_turn"}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": resp}), flush=True)
"#;

/// A Source with the agent-network tools and no receive stream.
#[derive(Clone, Default)]
struct FakeSource {
    /// (tool, bearer)
    calls: Arc<Mutex<Vec<(String, String)>>>,
    /// (id, body, status)
    messages: Arc<Mutex<Vec<(String, String, String)>>>,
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

    async fn answer(
        State(source): State<FakeSource>,
        headers: axum::http::HeaderMap,
        body: String,
    ) -> axum::response::Response {
        let request: Value = serde_json::from_str(&body).unwrap();
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}),
            "tools/call" => {
                let tool = request["params"]["name"].as_str().unwrap();
                let bearer = headers["authorization"].to_str().unwrap();
                source
                    .calls
                    .lock()
                    .unwrap()
                    .push((tool.to_string(), bearer.to_string()));
                let payload = source.tool(tool, &request["params"]["arguments"]);
                json!({"content": [{"type": "text", "text": payload.to_string()}],
                    "structuredContent": payload, "isError": false})
            }
            _ => return axum::http::StatusCode::ACCEPTED.into_response(),
        };
        axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
    }

    fn tool(&self, tool: &str, args: &Value) -> Value {
        let mut messages = self.messages.lock().unwrap();
        match tool {
            "register_agent_session" => json!({"session_id": "s-1", "lease": "l-1", "epoch": 1,
                "workstation_id": ""}),
            "receive_agent_messages" => json!({"items": messages
                .iter()
                .filter(|(_, _, status)| status == "queued")
                .map(|(id, body, status)| json!({"id": id, "to": "s-1", "body": body,
                    "mode": "queue", "status": status, "sender": {"kind": "agent",
                    "sub": "agent-9", "owner": "pat@example.org", "session": "s-peer"}}))
                .collect::<Vec<_>>()}),
            "ack_agent_message" => {
                for message in messages.iter_mut() {
                    if message.0 == args["message_id"] {
                        message.2 = args["outcome"].as_str().unwrap().to_string();
                    }
                }
                json!({})
            }
            _ => json!({}),
        }
    }

    fn queue(&self, id: &str, body: &str) {
        self.messages
            .lock()
            .unwrap()
            .push((id.into(), body.into(), "queued".into()));
    }

    fn status(&self, id: &str) -> String {
        let messages = self.messages.lock().unwrap();
        messages.iter().find(|m| m.0 == id).unwrap().2.clone()
    }

    fn called(&self, tool: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|(t, _)| t == tool)
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting: {what}"));
}

/// The state store holds `text`, in its database or its write-ahead log.
fn saved(dir: &Path, text: &str) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
        if entry.file_type().unwrap().is_dir() {
            return saved(&entry.path(), text);
        }
        std::fs::read(entry.path()).is_ok_and(|bytes| {
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        })
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_granted_run_registers_as_itself_and_never_acknowledges_an_unsaved_message() {
    let source = FakeSource::default();
    let url = source.serve().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let checkout = path.join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "git@github.com:example/app.git"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    std::fs::write(path.join("agent.py"), AGENT).unwrap();
    let config = path.join("router.yaml");
    let dir = path.display();
    std::fs::write(
        &config,
        format!(
            r#"router: static
state_file: {dir}/state/sessions.db
delegation: {{enabled: false}}
failover: {{enabled: false}}
auto_upgrade: {{enabled: false}}
routers: {{static: {{candidate: mock/m1}}}}
agent_networks: [{{server: source, repositories: [example/*]}}]
agents:
  - name: mock
    command: {{type: stdio, command: python3, args: ['{dir}/agent.py', '{dir}']}}
    model_selection: {{type: spawn-config}}
    models: [{{id: m1, cost_rank: 1}}]
"#
        ),
    )
    .unwrap();
    let mut cfg = load_router_config(&config, true).unwrap();
    // Set after loading: a configuration file may name only an HTTPS gateway.
    cfg.agent_networks[0].gateway_url = Some(url);
    cfg.agent_networks[0].messaging_credential_command =
        Some(kory_router::config::McpCredentialCommand {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"request=$(cat)
                field() { printf '%s' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
                printf '{"token":"%s|%s","purpose":"%s","expiresAt":%s000}' "$(field purpose)" \
                    "$(field grant)" "$(field purpose)" "$(( $(date +%s) + 200 ))""#
                    .into(),
            ],
            timeout_ms: 5_000,
            servers: Vec::new(),
        });
    let shared = kory_router::session::Shared::new_in_process(cfg, checkout.clone(), None).unwrap();
    let provider_config = AcpProviderConfig {
        command: PathBuf::new(),
        args: vec![],
        env: vec![],
        env_remove: vec![],
        work_dir: checkout,
        mcp_servers: vec![],
        session_mode_id: None,
        session_config_options: vec![],
        model_config_option_id: None,
        mode_mapping: HashMap::new(),
        terminal: false,
        notification_callback: None,
        messaging_grant: Some(MessagingGrant::new(GRANT)),
    };
    let provider = connect_shared(KORY_PROVIDER_NAME, GooseMode::Auto, provider_config, shared)
        .await
        .unwrap();

    let job = async {
        let mut stream = provider
            .stream(
                &ModelConfig::new(ACP_CURRENT_MODEL),
                "",
                &[Message::user().with_text("do the job")],
                &[],
            )
            .await
            .unwrap();
        let mut reply = String::new();
        while let Some(part) = stream.next().await {
            if let (Some(message), _) = part.unwrap() {
                reply.push_str(&message.as_concat_text());
            }
        }
        reply
    };
    let ending = async {
        until("registration", || source.called("register_agent_session")).await;
        source.queue("m-last-moment", "body-of-the-last-moment");
        until("the message to be taken", || {
            source.status("m-last-moment") != "queued"
        })
        .await;
        std::fs::write(path.join("finish"), "").unwrap();
    };
    let (reply, ()) = tokio::join!(job, ending);
    assert!(reply.contains("job-finished"), "{reply}");
    drop(provider);
    until("the registration to close", || {
        source.called("close_agent_session")
    })
    .await;
    source.queue("m-too-late", "body-too-late");
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(source.status("m-last-moment"), "accepted");
    assert!(saved(&path.join("state"), "body-of-the-last-moment"));
    assert_eq!(source.status("m-too-late"), "queued");
    assert!(!saved(path, "body-too-late"));
    for (tool, bearer) in source.calls.lock().unwrap().iter() {
        assert_eq!(bearer, &format!("Bearer agent-messaging|{GRANT}"), "{tool}");
    }
}
