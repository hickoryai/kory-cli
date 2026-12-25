//! Against a fake of Kory Source's agent network: its MCP tools over
//! streamable HTTP and its `/mcp/agent-stream` WebSocket, with the merged
//! contract's leases, epochs, redelivery and close codes.

use super::*;
use crate::mcp_oauth::tests::{serve, server, signed_in, token_endpoint, tokens};
use agent_client_protocol::schema::v1::NewSessionRequest;
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

mod one_turn;

#[derive(Debug, Clone)]
struct FakeSession {
    lease: String,
    epoch: u64,
    live: bool,
    meta: serde_json::Map<String, Value>,
    /// The verified workstation (`""`: unverified).
    workstation: String,
}

#[derive(Debug, Clone)]
struct FakeMessage {
    id: String,
    to: String,
    body: String,
    mode: String,
    status: String,
}

#[derive(Default)]
struct FakeState {
    sessions: HashMap<String, FakeSession>,
    allocations: usize,
    gateway_replies: bool,
    /// Replace the next successful registration payload after the address is issued.
    registration_payload: Option<Value>,
    messages: Vec<FakeMessage>,
    calls: Vec<(String, Value)>,
    /// The whole `params` of each `tools/call`, as received.
    params: Vec<Value>,
    counter: usize,
    stream_opens: usize,
    /// The Authorization header of each stream handshake.
    stream_auth: Vec<String>,
    /// Refuse every stream handshake (403): the link must poll.
    refuse_stream: bool,
    /// Drop acknowledgements on the floor, as a connection lost right
    /// after the router accepted would.
    ignore_acks: bool,
    /// Answer the acknowledgement of this message with a server error.
    fail_ack: Option<String>,
    /// Never answer an acknowledgement; count them here.
    hang_acks: Option<usize>,
    /// Stream acknowledgements received, applied or not.
    stream_acks: usize,
    /// Close every open stream with this code (0 drops it without a frame).
    kill: Option<u16>,
    kill_generation: usize,
    /// Refuse the next registrations with these texts, in order.
    register_refusals: Vec<String>,
    /// Association tokens Source verifies, as workstation `w-1`.
    valid_associations: Vec<String>,
    /// Take only verified-workstation tokens: `<audience>|<identity>|<n>`.
    workstation_tokens: bool,
    /// The Authorization header of each tool call.
    tool_auth: Vec<String>,
    /// Bearers refused as expired.
    expired: Vec<String>,
}

/// The identity a workstation token carries, when it is for `audience`.
fn workstation_identity(bearer: &str, audience: &str) -> Option<String> {
    let mut parts = bearer.strip_prefix("Bearer ")?.split('|');
    (parts.next()? == audience)
        .then(|| parts.next())?
        .map(str::to_string)
}

/// Source's rules for a verified workstation caller: its one derived address,
/// and no workstation linking.
fn pin_workstation(state: &FakeState, name: &str, args: &mut Value, bearer: &str) -> Option<Value> {
    let Some(identity) = workstation_identity(bearer, "agent-messaging") else {
        return Some(tool_error("another audience"));
    };
    let address = format!("s-workstation-{identity}");
    for key in ["session_id", "from_session"] {
        if args[key].as_str().is_some_and(|given| given != address) {
            return Some(tool_error("this token may only act for its own session"));
        }
    }
    if !args["workstation_association"].is_null() || !args["launch_request"].is_null() {
        return Some(tool_error(
            "verified workstation messaging cannot link workstations or launches",
        ));
    }
    match name {
        "register_agent_session" => args["session_id"] = json!(address),
        "send_agent_message" if !state.sessions.get(&address).is_some_and(|s| s.live) => {
            return Some(tool_error(
                "register your pinned session before sending messages",
            ));
        }
        _ => {}
    }
    None
}

#[derive(Clone, Default)]
struct Fake {
    state: Arc<Mutex<FakeState>>,
}

impl Fake {
    fn calls(&self, tool: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, args)| args.clone())
            .collect()
    }

    fn push(&self, to: &str, body: &str, mode: &str) -> String {
        let mut state = self.state.lock().unwrap();
        state.counter += 1;
        let id = format!("m-{}", state.counter);
        state.messages.push(FakeMessage {
            id: id.clone(),
            to: to.into(),
            body: body.into(),
            mode: mode.into(),
            status: "queued".into(),
        });
        id
    }

    fn status(&self, id: &str) -> String {
        let state = self.state.lock().unwrap();
        state
            .messages
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.status.clone())
            .unwrap_or_default()
    }

    fn session(&self, address: &str) -> Option<FakeSession> {
        self.state.lock().unwrap().sessions.get(address).cloned()
    }

    fn kill_streams(&self, code: u16) {
        let mut state = self.state.lock().unwrap();
        state.kill = Some(code);
        state.kill_generation += 1;
    }

    fn opens(&self) -> usize {
        self.state.lock().unwrap().stream_opens
    }
}

fn public(message: &FakeMessage) -> Value {
    json!({"id": message.id, "client_message_id": message.id, "to": message.to,
        "mode": message.mode, "body": message.body, "status": message.status,
        "status_reason": "",
        "sender": {"kind": "agent", "sub": "agent-7", "owner": "pat@example.org",
            "model": "model-x", "session": "s-sender", "client": "kory"}})
}

fn tool_error(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn tool_ok(payload: Value) -> Value {
    json!({"content": [{"type": "text", "text": payload.to_string()}],
        "structuredContent": payload, "isError": false})
}

/// The address a session tool names, when the lease is current and live.
fn bound(state: &FakeState, args: &Value) -> Result<String, Value> {
    let address = args["session_id"].as_str().unwrap_or_default();
    let Some(session) = state.sessions.get(address) else {
        return Err(tool_error("not found"));
    };
    if args["lease"].as_str() != Some(session.lease.as_str()) {
        return Err(tool_error(
            "this session was replaced by a newer registration",
        ));
    }
    if !session.live {
        return Err(tool_error(
            "this session ended; register the same address again",
        ));
    }
    Ok(address.to_string())
}

fn call(state: &mut FakeState, name: &str, args: &Value) -> Value {
    state.calls.push((name.to_string(), args.clone()));
    let meta = |args: &Value| {
        let mut meta = serde_json::Map::new();
        for key in [
            "task",
            "repo",
            "workstation",
            "ticket",
            "pr",
            "client",
            "parent_session",
        ] {
            if let Some(v) = args.get(key) {
                meta.insert(key.into(), v.clone());
            }
        }
        meta
    };
    let verify = |state: &FakeState, args: &Value| {
        args["workstation_association"]
            .as_str()
            .map(|token| state.valid_associations.iter().any(|t| t == token))
    };
    let accepted = |workstation: &str, args: &Value| {
        let launch = match workstation {
            "" => "",
            _ => args["launch_request"].as_str().unwrap_or_default(),
        };
        json!({"workstation_id": workstation, "launch_request": launch})
    };
    match name {
        "register_agent_session" => {
            if !state.register_refusals.is_empty() {
                return tool_error(&state.register_refusals.remove(0));
            }
            for (key, value) in meta(args) {
                if value.as_str().is_some_and(|v| v.chars().count() > 300) {
                    return tool_error(&format!("{key} is longer than 300 characters"));
                }
            }
            state.counter += 1;
            let lease = format!("lease-{}", state.counter);
            let address = match args["session_id"].as_str() {
                Some(a) if !a.is_empty() => a.to_string(),
                _ => {
                    state.allocations += 1;
                    format!("s-{}", state.counter)
                }
            };
            let epoch = state.sessions.get(&address).map_or(1, |s| s.epoch + 1);
            let workstation = match verify(state, args) {
                Some(true) => "w-1",
                _ => "",
            };
            state.sessions.insert(
                address.clone(),
                FakeSession {
                    lease: lease.clone(),
                    epoch,
                    live: true,
                    meta: meta(args),
                    workstation: workstation.into(),
                },
            );
            let mut payload = json!({"session_id": address, "lease": lease, "epoch": epoch,
                "expires_at": registration::checked_at() + 90.0,
                "renew_within_seconds": 30, "session_ttl_seconds": 90});
            payload
                .as_object_mut()
                .unwrap()
                .extend(accepted(workstation, args).as_object().unwrap().clone());
            tool_ok(state.registration_payload.take().unwrap_or(payload))
        }
        "renew_agent_session" => match bound(state, args) {
            Ok(address) => {
                let verified = verify(state, args);
                let session = state.sessions.get_mut(&address).unwrap();
                session.meta.extend(meta(args));
                // Omitted on renewal: the association is kept.
                match verified {
                    Some(true) => session.workstation = "w-1".into(),
                    Some(false) => session.workstation.clear(),
                    None => {}
                }
                let mut reply = accepted(&session.workstation.clone(), args);
                reply["ok"] = json!(true);
                reply["session_id"] = json!(address);
                reply["epoch"] = json!(session.epoch);
                reply["expires_at"] = json!(registration::checked_at() + 90.0);
                tool_ok(reply)
            }
            Err(e) => e,
        },
        "close_agent_session" => match bound(state, args) {
            Ok(address) => {
                state.sessions.get_mut(&address).unwrap().live = false;
                tool_ok(json!({"ok": true}))
            }
            Err(e) => e,
        },
        "receive_agent_messages" => match bound(state, args) {
            Ok(address) => {
                let items: Vec<Value> = state
                    .messages
                    .iter()
                    .filter(|m| m.to == address && m.status == "queued")
                    .map(public)
                    .collect();
                tool_ok(json!({"session_id": address, "items": items, "queued": items.len()}))
            }
            Err(e) => e,
        },
        "ack_agent_message" => match bound(state, args) {
            Ok(_) => {
                let id = args["message_id"].as_str().unwrap_or_default();
                let outcome = args["outcome"].as_str().unwrap_or("accepted").to_string();
                let message = state.messages.iter_mut().find(|m| m.id == id).unwrap();
                if message.status == "queued" {
                    message.status = outcome;
                }
                tool_ok(public(message))
            }
            Err(e) => e,
        },
        "send_agent_message" => {
            state.counter += 1;
            let message = FakeMessage {
                id: format!("m-{}", state.counter),
                to: args["to"].as_str().unwrap_or_default().into(),
                body: args["body"].as_str().unwrap_or_default().into(),
                mode: args["mode"].as_str().unwrap_or("queue").into(),
                status: "queued".into(),
            };
            let reply = public(&message);
            state.messages.push(message);
            tool_ok(reply)
        }
        "get_agent_message_status" => {
            let ids: Vec<&str> = args["message_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let items: Vec<Value> = state
                .messages
                .iter()
                .filter(|m| ids.contains(&m.id.as_str()))
                .map(public)
                .collect();
            tool_ok(json!({"items": items}))
        }
        "get_live_decisions" => tool_ok(json!({"scoped_by": "ids", "groups": [], "history": []})),
        _ => tool_error("unknown tool"),
    }
}

async fn mcp(State(fake): State<Fake>, headers: HeaderMap, body: String) -> Response {
    let bearer = headers["authorization"].to_str().unwrap().to_string();
    let message: Value = serde_json::from_str(&body).unwrap();
    let id = message["id"].clone();
    match message["method"].as_str().unwrap_or_default() {
        "initialize" => axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-source", "version": "1"}}}))
        .into_response(),
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            let hangs = name == "ack_agent_message"
                && fake
                    .state
                    .lock()
                    .unwrap()
                    .hang_acks
                    .as_mut()
                    .map(|hung| *hung += 1)
                    .is_some();
            if hangs {
                std::future::pending::<()>().await;
            }
            let mut state = fake.state.lock().unwrap();
            state.params.push(message["params"].clone());
            state.tool_auth.push(bearer.clone());
            if state.expired.contains(&bearer) {
                return axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32001, "message": "verified workstation token has expired"}}))
                .into_response();
            }
            let mut args = message["params"]["arguments"].clone();
            let sent = args.clone();
            if name == "ack_agent_message"
                && args["message_id"].as_str() == state.fail_ack.as_deref()
            {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let refused = state
                .workstation_tokens
                .then(|| pin_workstation(&state, name, &mut args, &bearer))
                .flatten();
            let mut result = match refused {
                Some(refused) => {
                    state.calls.push((name.to_string(), sent));
                    refused
                }
                None => {
                    let result = call(&mut state, name, &args);
                    // Assert on what the router sent, not on the pinned address.
                    state.calls.last_mut().unwrap().1 = sent;
                    result
                }
            };
            if state.gateway_replies && result["isError"] == false {
                // FastMCP 3.4.10 serializes the gateway's string-returning tools this way.
                result["_meta"] = json!({"fastmcp": {"wrap_result": true}});
                result["structuredContent"] = json!({"result": result["content"][0]["text"]});
            }
            axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn stream(
    State(fake): State<Fake>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let address = header("x-kory-agent-session");
    let lease = header("x-kory-agent-lease");
    {
        let mut state = fake.state.lock().unwrap();
        let bearer = header("authorization");
        let foreign = state.workstation_tokens
            && workstation_identity(&bearer, "agent-messaging-stream")
                .is_none_or(|identity| address != format!("s-workstation-{identity}"));
        if state.refuse_stream || foreign || !bearer.starts_with("Bearer ") {
            return StatusCode::FORBIDDEN.into_response();
        }
        state.stream_opens += 1;
        state.stream_auth.push(header("authorization"));
    }
    upgrade.on_upgrade(move |socket| serve_stream(fake, socket, address, lease))
}

async fn serve_stream(fake: Fake, mut socket: WebSocket, address: String, lease: String) {
    let generation = fake.state.lock().unwrap().kill_generation;
    let _ = socket
        .send(WsMessage::Text(
            json!({"type": "ready", "session_id": address})
                .to_string()
                .into(),
        ))
        .await;
    let mut sent: HashSet<String> = HashSet::new();
    loop {
        let (close, outgoing) = {
            let state = fake.state.lock().unwrap();
            let close = match state.sessions.get(&address) {
                Some(s) if s.lease != lease => Some(4409),
                Some(s) if !s.live => Some(4410),
                None => Some(4410),
                _ if state.kill_generation != generation => state.kill,
                _ => None,
            };
            let outgoing: Vec<Value> = state
                .messages
                .iter()
                .filter(|m| m.to == address && m.status == "queued" && !sent.contains(&m.id))
                .map(public)
                .collect();
            (close, outgoing)
        };
        if let Some(code) = close {
            if code != 0 {
                let _ = socket
                    .send(WsMessage::Close(Some(CloseFrame {
                        code,
                        reason: "closed".into(),
                    })))
                    .await;
            }
            return;
        }
        for message in outgoing {
            sent.insert(message["id"].as_str().unwrap().to_string());
            let frame = json!({"type": "message", "message": message});
            if socket
                .send(WsMessage::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
        match tokio::time::timeout(Duration::from_millis(20), socket.recv()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                if frame["type"] == "ack" {
                    let mut state = fake.state.lock().unwrap();
                    state.stream_acks += 1;
                    if !state.ignore_acks {
                        let id = frame["message_id"].as_str().unwrap_or_default();
                        if let Some(m) = state.messages.iter_mut().find(|m| m.id == id)
                            && m.status == "queued"
                        {
                            m.status = frame["outcome"].as_str().unwrap_or("accepted").into();
                        }
                    }
                }
            }
            Ok(Some(Ok(_))) | Err(_) => {}
            Ok(Some(Err(_)) | None) => return,
        }
    }
}

/// A fake Source and the router-side `Source` signed in to it.
async fn fake_source(root: &Path, name: &str) -> (Fake, Arc<Source>) {
    fake_source_with_network(root, network(name, &["example/*"]), None).await
}

async fn fake_source_with_network(
    root: &Path,
    mut network: AgentNetworkConfig,
    checkout: Option<&Path>,
) -> (Fake, Arc<Source>) {
    let fake = Fake::default();
    let app = Router::new()
        .route("/mcp", post(mcp))
        .route("/mcp/agent-stream", get(stream))
        .with_state(fake.clone());
    let base = serve(app).await;
    let url = format!("{base}/mcp");
    let remote = match checkout {
        Some(cwd) => {
            // The loopback fixture uses plain HTTP. Config validation tests
            // exercise the HTTPS requirement at the YAML entry point.
            network.gateway_url = Some(url);
            resolve(std::slice::from_ref(&network), cwd).unwrap().1
        }
        None => server(&network.server, &url),
    };
    let (token_url, _) = token_endpoint((
        200,
        json!({"access_token": "bearer-2", "refresh_token": "refresh-2", "expires_in": 3600}),
    ))
    .await;
    signed_in(root, &remote, &token_url, &tokens("bearer-1", 3_600_000));
    let broker = Broker::new(root.to_path_buf(), None, None);
    (fake, Arc::new(Source::new(broker, remote, &network)))
}

/// A router session in a real state store: messages go through the same
/// `send-input` queue a live session's wake loop delivers.
struct TestInbox {
    store: Arc<Mutex<StateStore>>,
    sid: String,
    meta: Arc<Mutex<Option<Metadata>>>,
    accepted: Arc<AtomicUsize>,
}

impl Inbox for TestInbox {
    async fn metadata(&self) -> Option<Metadata> {
        self.meta.lock().unwrap().clone()
    }

    fn accept(&self, message: &Value) -> Result<(), Refusal> {
        self.accepted.fetch_add(1, Ordering::SeqCst);
        queue_message(
            &self.store.lock().unwrap(),
            &self.sid,
            message,
            Reply::Command,
        )
    }
}

struct Session {
    dir: tempfile::TempDir,
    store: Arc<Mutex<StateStore>>,
    sid: String,
    meta: Arc<Mutex<Option<Metadata>>>,
    accepted: Arc<AtomicUsize>,
}

impl Session {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("checkout");
        std::fs::create_dir_all(&cwd).unwrap();
        let store = StateStore::load(&dir.path().join("state.db"), Default::default());
        let sid = store.new_session_id(&cwd).unwrap();
        store.upsert(
            sid.clone(),
            crate::state::PersistedSession {
                cwd,
                ..Default::default()
            },
        );
        Self {
            dir,
            store: Arc::new(Mutex::new(store)),
            sid,
            meta: Arc::new(Mutex::new(Some(Metadata {
                task: "first task".into(),
                repo: "example/app".into(),
                workstation: "box-1".into(),
                ticket: "EX-1".into(),
                pr: "12".into(),
                client: CLIENT.into(),
                ..Default::default()
            }))),
            accepted: Arc::default(),
        }
    }

    fn book(&self, source: &Source) -> AddressBook {
        AddressBook::new(&self.dir.path().join("state.db"), &source.key())
    }

    fn start(&self, source: &Arc<Source>) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let inbox = TestInbox {
            store: self.store.clone(),
            sid: self.sid.clone(),
            meta: self.meta.clone(),
            accepted: self.accepted.clone(),
        };
        self.start_with(source, inbox)
    }

    fn start_with(
        &self,
        source: &Arc<Source>,
        inbox: impl Inbox,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let link = Link::new(source.clone(), self.book(source), self.sid.clone(), inbox)
            .with_timing(fast());
        let (stop, stopped) = watch::channel(false);
        (stop, tokio::spawn(link.run(stopped)))
    }

    /// The `send-input` documents queued for this session.
    fn inputs(&self) -> Vec<(String, Value)> {
        self.store
            .lock()
            .unwrap()
            .session_inputs(&self.sid)
            .unwrap()
            .into_iter()
            .map(|(id, _, value)| (id, value))
            .collect()
    }
}

fn fast() -> Timing {
    Timing {
        tick: Duration::from_millis(20),
        metadata_every: Duration::from_millis(50),
        renew_every: Duration::from_millis(200),
        poll_every: Duration::from_millis(50),
        backoff_min: Duration::from_millis(20),
        backoff_max: Duration::from_millis(200),
        refused_retry: Duration::from_secs(30),
        silence: Duration::from_secs(30),
        close: Duration::from_secs(2),
    }
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn tool_payload_reads_native_and_gateway_results() {
    let payload = json!({"session_id": "s-1", "lease": "lease-1"});
    let content = json!([{"type": "text", "text": payload.to_string()}]);
    assert_eq!(
        tool_payload(&json!({"structuredContent": payload, "content": []})),
        Some(payload.clone())
    );
    assert_eq!(
        tool_payload(&json!({"structuredContent": {"result": payload.to_string()}, "content": []})),
        Some(payload.clone())
    );
    assert_eq!(
        tool_payload(&json!({"structuredContent": {"result": "invalid JSON"}, "content": content})),
        Some(payload.clone())
    );
    assert_eq!(tool_payload(&json!({"content": content})), Some(payload));
}

#[tokio::test]
async fn gateway_registration_persists_one_address_for_renewal_and_reconnection() {
    let root = tempfile::tempdir().unwrap();
    let checkout = git_checkout("git@github.com:example/app.git", None);
    let (fake, source) = fake_source_with_network(
        root.path(),
        network("source", &["example/*"]),
        Some(checkout.path()),
    )
    .await;
    fake.state.lock().unwrap().gateway_replies = true;
    let session = Session::new();
    let book = session.book(&source);
    let (stop, link) = session.start(&source);

    until("first gateway stream or duplicate allocation", || {
        let state = fake.state.lock().unwrap();
        state.stream_opens == 1 || state.allocations > 1
    })
    .await;
    assert_eq!(fake.state.lock().unwrap().allocations, 1);
    let address = book.live(&session.sid).unwrap();
    let before = fake.push(&address, "before reconnect", "queue");
    until("first delivery", || fake.status(&before) == "accepted").await;
    session.meta.lock().unwrap().as_mut().unwrap().task = "renamed task".into();
    until("metadata renewal", || {
        fake.session(&address).unwrap().meta["task"] == "renamed task"
    })
    .await;
    assert_eq!(fake.calls("renew_agent_session")[0]["session_id"], address);

    fake.kill_streams(0);
    until("gateway stream reconnect", || fake.opens() >= 2).await;
    let after = fake.push(&address, "after reconnect", "queue");
    until("delivery after reconnect", || {
        fake.status(&after) == "accepted"
    })
    .await;
    assert_eq!(fake.calls("register_agent_session").len(), 1);
    stop.send(true).unwrap();
    link.await.unwrap();

    assert!(book.live(&session.sid).is_none());
    assert_eq!(
        std::fs::read_to_string(book.file(&session.sid)).unwrap(),
        address
    );
    let (stop, link) = session.start(&source);
    until("restart with saved address", || {
        fake.session(&address).unwrap().epoch == 2
    })
    .await;
    let restarted = fake.push(&address, "after restart", "queue");
    until("delivery after restart", || {
        fake.status(&restarted) == "accepted"
    })
    .await;
    assert_eq!(session.inputs().len(), 3);
    assert_eq!(
        fake.calls("register_agent_session")[1]["session_id"],
        address
    );
    assert_eq!(fake.state.lock().unwrap().allocations, 1);
    stop.send(true).unwrap();
    link.await.unwrap();
}

#[tokio::test]
async fn a_successful_registration_without_an_address_does_not_allocate_again() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    {
        let mut state = fake.state.lock().unwrap();
        state.gateway_replies = true;
        state.registration_payload = Some(json!({"lease": "lease-1"}));
    }
    let session = Session::new();
    let (_stop, link) = session.start(&source);

    tokio::time::timeout(Duration::from_secs(2), link)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fake.calls("register_agent_session").len(), 1);
    assert_eq!(fake.state.lock().unwrap().allocations, 1);
    assert!(session.book(&source).get(&session.sid).is_none());
}

#[tokio::test]
async fn a_successful_registration_without_a_lease_reuses_the_returned_address() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    {
        let mut state = fake.state.lock().unwrap();
        state.gateway_replies = true;
        state.registration_payload = Some(json!({"session_id": "s-1"}));
    }
    let session = Session::new();
    let (stop, link) = session.start(&source);

    until("stream after retrying with the address", || {
        fake.opens() == 1
    })
    .await;
    assert_eq!(fake.calls("register_agent_session")[1]["session_id"], "s-1");
    assert_eq!(fake.state.lock().unwrap().allocations, 1);
    assert_eq!(
        session.book(&source).live(&session.sid).as_deref(),
        Some("s-1")
    );
    stop.send(true).unwrap();
    link.await.unwrap();
}

#[tokio::test]
async fn a_session_registers_its_metadata_renews_changes_and_closes_on_stop() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (stop, task) = session.start(&source);

    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let register = &fake.calls("register_agent_session")[0];
    assert_eq!(register["task"], "first task");
    assert_eq!(register["repo"], "example/app");
    assert_eq!(register["workstation"], "box-1");
    assert_eq!(register["ticket"], "EX-1");
    assert_eq!(register["pr"], "12");
    assert_eq!(register["client"], CLIENT);
    assert!(
        register.get("owner").is_none(),
        "the owner comes from the token"
    );
    assert!(
        register.get("session_id").is_none(),
        "Source issues a new address"
    );
    let address = session.book(&source).get(&session.sid).unwrap();
    assert!(fake.session(&address).unwrap().live);

    session.meta.lock().unwrap().as_mut().unwrap().task = "second task".into();
    until("metadata renewal", || {
        fake.calls("renew_agent_session")
            .iter()
            .any(|a| a["task"] == "second task")
    })
    .await;
    assert_eq!(fake.session(&address).unwrap().meta["task"], "second task");
    for call in fake
        .calls("register_agent_session")
        .iter()
        .chain(&fake.calls("renew_agent_session"))
    {
        assert!(
            call.get("workstation_association").is_none() && call.get("launch_request").is_none(),
            "no association or launch request without one: {call}"
        );
    }

    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(fake.calls("close_agent_session").len(), 1);
    assert!(!fake.session(&address).unwrap().live);
}

#[tokio::test]
async fn a_closed_session_ends_its_registration() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (_stop, task) = session.start(&source);
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    *session.meta.lock().unwrap() = None;
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    let address = session.book(&source).get(&session.sid).unwrap();
    assert!(!fake.session(&address).unwrap().live);
}

#[tokio::test]
async fn an_idle_session_receives_over_the_stream_and_acks_once_queued() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (stop, task) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    let address = session.book(&source).get(&session.sid).unwrap();

    let id = fake.push(&address, "please rebase onto main", "queue");
    until("acknowledgement", || fake.status(&id) == "accepted").await;
    let inputs = session.inputs();
    assert_eq!(inputs.len(), 1);
    let (input_id, input) = &inputs[0];
    assert_eq!(input_id, &format!("{INPUT_PREFIX}{id}"));
    let text = input["text"].as_str().unwrap();
    assert!(text.starts_with("Agent network message from pat@example.org (session s-sender"));
    assert!(text.ends_with("\n\nplease rebase onto main"));
    assert_eq!(input["sender"], "pat at example.org");
    assert_eq!(input["origin"], "agent");
    assert!(input.get("interrupt").is_none());
    assert!(
        fake.calls("receive_agent_messages").is_empty(),
        "the stream delivered it"
    );

    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_dropped_stream_reconnects_and_a_redelivered_interrupt_applies_once() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (stop, task) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    let address = session.book(&source).get(&session.sid).unwrap();

    // The router takes the interrupt, but its acknowledgement never lands.
    fake.state.lock().unwrap().ignore_acks = true;
    let id = fake.push(&address, "stop and re-run the tests", "interrupt");
    until("the lost acknowledgement", || {
        fake.state.lock().unwrap().stream_acks == 1
    })
    .await;
    assert_eq!(fake.status(&id), "queued");
    fake.state.lock().unwrap().ignore_acks = false;
    fake.kill_streams(0);

    until("reconnect and acknowledgement", || {
        fake.opens() >= 2 && fake.status(&id) == "accepted"
    })
    .await;
    assert!(
        session.accepted.load(Ordering::SeqCst) >= 2,
        "Source delivered it again"
    );
    let inputs = session.inputs();
    assert_eq!(inputs.len(), 1, "the redelivered interrupt is applied once");
    assert_eq!(inputs[0].1["interrupt"], true);
    assert_eq!(
        fake.calls("register_agent_session").len(),
        1,
        "a dropped connection keeps its lease"
    );

    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_expired_token_reconnects_on_the_same_lease() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (stop, task) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    fake.kill_streams(4401);
    until("reconnect", || fake.opens() >= 2).await;
    assert_eq!(fake.calls("register_agent_session").len(), 1);
    let auth = fake.state.lock().unwrap().stream_auth.clone();
    assert_eq!(auth[0], "Bearer bearer-1");
    assert_eq!(
        auth[1], "Bearer bearer-2",
        "the expired token was refreshed"
    );
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_ended_session_registers_the_same_address_again() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (stop, task) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    let address = session.book(&source).get(&session.sid).unwrap();

    fake.state
        .lock()
        .unwrap()
        .sessions
        .get_mut(&address)
        .unwrap()
        .live = false;
    until("re-registration", || {
        fake.calls("register_agent_session").len() == 2
    })
    .await;
    assert_eq!(
        fake.calls("register_agent_session")[1]["session_id"],
        address
    );
    until("stream again", || fake.opens() >= 2).await;
    let id = fake.push(&address, "still there?", "queue");
    until("acknowledgement", || fake.status(&id) == "accepted").await;
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_restarted_session_keeps_its_address_and_fences_the_old_lease() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (_old_stop, old) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    let address = session.book(&source).get(&session.sid).unwrap();
    let old_lease = fake.session(&address).unwrap().lease;

    // The router restarts and loads the same session while the old link is
    // still connected (a crashed process whose socket lingers).
    let (stop, restarted) = session.start(&source);
    until("re-registration", || {
        fake.calls("register_agent_session").len() == 2
    })
    .await;
    assert_eq!(
        fake.calls("register_agent_session")[1]["session_id"],
        address
    );
    let current = fake.session(&address).unwrap();
    assert_eq!(current.epoch, 2);
    assert_ne!(current.lease, old_lease);

    // The old stream is closed 4409 and its link stops for good.
    tokio::time::timeout(Duration::from_secs(10), old)
        .await
        .expect("the replaced link stops")
        .unwrap();
    let stale = call(
        &mut fake.state.lock().unwrap(),
        "renew_agent_session",
        &json!({"session_id": address, "lease": old_lease}),
    );
    assert_eq!(classify(&tool_text(&stale)), SourceError::Replaced);

    let id = fake.push(&address, "after the restart", "interrupt");
    until("acknowledgement", || fake.status(&id) == "accepted").await;
    assert_eq!(session.inputs().len(), 1);
    assert!(!restarted.is_finished());
    stop.send(true).unwrap();
    restarted.await.unwrap();
    assert!(!fake.session(&address).unwrap().live);
}

/// A session whose pull request comes from `pr_command` on an unchanged branch.
struct PrInbox {
    meta: Metadata,
    cwd: PathBuf,
    pr: PrLookup,
}

impl Inbox for PrInbox {
    async fn metadata(&self) -> Option<Metadata> {
        let pr = self.pr.number(Some("feature"), &self.cwd).await;
        Some(Metadata {
            pr,
            ..self.meta.clone()
        })
    }

    fn accept(&self, _: &Value) -> Result<(), Refusal> {
        Ok(())
    }
}

#[tokio::test]
async fn a_pull_request_opened_after_the_branch_reaches_the_registration() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let cwd = session.dir.path().join("checkout");
    let mut meta = session.meta.lock().unwrap().clone().unwrap();
    meta.pr = String::new();
    let command = ["/bin/sh", "-c", "cat pr.txt 2>/dev/null || true"];
    let inbox = PrInbox {
        meta,
        cwd: cwd.clone(),
        pr: PrLookup::new(
            command.iter().map(|a| a.to_string()).collect(),
            Duration::from_millis(100),
        ),
    };
    let (stop, task) = session.start_with(&source, inbox);
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    assert_eq!(fake.calls("register_agent_session")[0]["pr"], "");

    std::fs::write(cwd.join("pr.txt"), "#42\n").unwrap();
    until("renewal with the pull request", || {
        fake.calls("renew_agent_session")
            .iter()
            .any(|a| a["pr"] == "42")
    })
    .await;
    let address = session.book(&source).get(&session.sid).unwrap();
    assert_eq!(fake.session(&address).unwrap().meta["pr"], "42");
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_long_title_is_cut_to_what_source_accepts() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    session.meta.lock().unwrap().as_mut().unwrap().task = "é".repeat(400);
    let (stop, task) = session.start(&source);
    until("registration", || {
        session.book(&source).get(&session.sid).is_some()
    })
    .await;
    let register = &fake.calls("register_agent_session")[0];
    assert_eq!(register["task"].as_str().unwrap(), "é".repeat(300));
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn only_a_refusal_of_the_address_itself_forgets_it() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    session.book(&source).put(&session.sid, "s-kept");
    fake.state.lock().unwrap().register_refusals = vec![
        "this caller holds too many session addresses; register an address it already holds".into(),
    ];
    let (stop, task) = session.start(&source);
    until("registration after the refusal", || {
        fake.calls("register_agent_session").len() == 2
    })
    .await;
    let calls = fake.calls("register_agent_session");
    assert_eq!(calls[0]["session_id"], "s-kept");
    assert_eq!(calls[1]["session_id"], "s-kept", "the address is kept");
    assert!(fake.session("s-kept").unwrap().live);
    stop.send(true).unwrap();
    task.await.unwrap();

    let session = Session::new();
    session.book(&source).put(&session.sid, "s-taken");
    fake.state.lock().unwrap().register_refusals =
        vec!["that session address is held by another caller".into()];
    let (stop, task) = session.start(&source);
    until("a new address", || {
        session
            .book(&source)
            .get(&session.sid)
            .is_some_and(|a| a != "s-taken")
    })
    .await;
    let calls = fake.calls("register_agent_session");
    assert_eq!(calls[2]["session_id"], "s-taken");
    assert!(
        calls[3].get("session_id").is_none(),
        "Source issues another"
    );
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[test]
fn address_refusals_follow_the_contract_wording() {
    assert!(refuses_address(
        "that session address is held by another caller"
    ));
    assert!(refuses_address(
        "addresses starting with 'agent-' are issued by the server; omit session_id for a new one"
    ));
    assert!(refuses_address(
        "session_id must be 1-200 characters of letters, digits, '.', '_', ':' or '-'"
    ));
    assert!(!refuses_address("task is longer than 300 characters"));
    assert!(!refuses_address(
        "this caller holds too many session addresses; register an address it already holds"
    ));
}

#[tokio::test]
async fn a_refused_stream_falls_back_to_polling() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    fake.state.lock().unwrap().refuse_stream = true;
    let session = Session::new();
    let (stop, task) = session.start(&source);
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let address = session.book(&source).get(&session.sid).unwrap();
    let id = fake.push(&address, "polled", "queue");
    until("acknowledgement", || fake.status(&id) == "accepted").await;
    assert_eq!(fake.calls("ack_agent_message").len(), 1);
    until("heartbeat renewal", || {
        !fake.calls("renew_agent_session").is_empty()
    })
    .await;
    assert_eq!(fake.opens(), 0);
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_unreachable_source_leaves_the_session_alone() {
    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);
    let remote = server("source", &dead);
    signed_in(
        root.path(),
        &remote,
        "http://127.0.0.1:1/token",
        &tokens("bearer-1", 3_600_000),
    );
    let network = network("source", &["example/*"]);
    let source = Arc::new(Source::new(
        Broker::new(root.path().into(), None, None),
        remote,
        &network,
    ));
    let session = Session::new();
    let (stop, task) = session.start(&source);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "the link keeps retrying");
    assert!(session.book(&source).get(&session.sid).is_none());
    assert!(session.inputs().is_empty());
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("stop is prompt")
        .unwrap();
}

#[tokio::test]
async fn two_sources_stay_isolated() {
    let root = tempfile::tempdir().unwrap();
    let (first, first_source) = fake_source(root.path(), "source").await;
    let (second, second_source) = fake_source(root.path(), "source").await;
    assert_ne!(first_source.key(), second_source.key());

    // One router session per instance: each registers, streams and receives
    // only through its own.
    let a = Session::new();
    let b = Session::new();
    let (stop_a, task_a) = a.start(&first_source);
    let (stop_b, task_b) = b.start(&second_source);
    until("streams", || first.opens() == 1 && second.opens() == 1).await;
    let address_a = a.book(&first_source).get(&a.sid).unwrap();
    let address_b = b.book(&second_source).get(&b.sid).unwrap();
    assert!(b.book(&first_source).get(&b.sid).is_none());
    assert!(a.book(&second_source).get(&a.sid).is_none());
    assert_eq!(first.calls("register_agent_session").len(), 1);
    assert_eq!(second.calls("register_agent_session").len(), 1);

    let to_a = first.push(&address_a, "for a", "queue");
    until("a's acknowledgement", || first.status(&to_a) == "accepted").await;
    let to_b = second.push(&address_b, "for b", "queue");
    until("b's acknowledgement", || second.status(&to_b) == "accepted").await;
    assert_eq!(a.inputs().len(), 1);
    assert_eq!(b.inputs().len(), 1);
    assert!(a.inputs()[0].1["text"].as_str().unwrap().ends_with("for a"));
    assert!(b.inputs()[0].1["text"].as_str().unwrap().ends_with("for b"));

    // A send from a's network reaches only a's Source.
    let sent = send_via(
        &first_source,
        Some(&address_a),
        "s-elsewhere",
        "x-1",
        "hi",
        false,
    )
    .await
    .unwrap();
    assert_eq!(first.calls("send_agent_message").len(), 1);
    assert!(second.calls("send_agent_message").is_empty());
    assert_eq!(sent["status"], "queued");

    stop_a.send(true).unwrap();
    stop_b.send(true).unwrap();
    task_a.await.unwrap();
    task_b.await.unwrap();
}

#[tokio::test]
async fn a_record_read_sends_only_the_tool_and_its_arguments() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let asked = json!({"ids": ["dec_0123456789ab"]});
    let answer = source
        .call("get_live_decisions", asked.clone())
        .await
        .unwrap();
    assert_eq!(answer["scoped_by"], "ids");
    assert_eq!(
        fake.state.lock().unwrap().params,
        [json!({"name": "get_live_decisions", "arguments": asked})]
    );
}

#[tokio::test]
async fn a_remote_send_names_its_session_and_reports_delivery_status() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let sent = send_via(
        &source,
        Some("s-me"),
        "s-peer",
        "ask-1",
        "can you review?",
        true,
    )
    .await
    .unwrap();
    let args = &fake.calls("send_agent_message")[0];
    assert_eq!(args["to"], "s-peer");
    assert_eq!(args["from_session"], "s-me");
    assert_eq!(args["mode"], "interrupt");
    assert_eq!(args["message_id"], "ask-1");
    assert_eq!(sent["remote"], true);
    assert_eq!(sent["status"], "queued");
    let message_id = sent["message_id"].as_str().unwrap();

    let status = status_via(&source, "s-peer", message_id).await.unwrap();
    assert_eq!(status["status"], "queued");
    fake.state
        .lock()
        .unwrap()
        .messages
        .iter_mut()
        .for_each(|m| m.status = "accepted".into());
    let status = status_via(&source, "s-peer", message_id).await.unwrap();
    assert_eq!(status["status"], "accepted");
    assert!(status_via(&source, "s-peer", "m-unknown").await.is_err());
}

#[test]
fn a_rejected_message_is_one_the_session_can_never_take() {
    let session = Session::new();
    let store = session.store.lock().unwrap();
    let missing_body = json!({"id": "m-1", "mode": "queue", "sender": {}});
    assert!(matches!(
        queue_message(&store, &session.sid, &missing_body, Reply::Command),
        Err(Refusal::Rejected(_))
    ));
    let bad_id = json!({"id": "m 1/../x", "body": "hi", "sender": {}});
    assert!(matches!(
        queue_message(&store, &session.sid, &bad_id, Reply::Command),
        Err(Refusal::Rejected(_))
    ));
    let unknown = json!({"id": "m-2", "body": "hi", "sender": {}});
    assert!(matches!(
        queue_message(&store, "rtr-missing", &unknown, Reply::Command),
        Err(Refusal::Later(_))
    ));
}

fn git_checkout(origin: &str, mcp: Option<Value>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    run(&["init", "-q"]);
    run(&["remote", "add", "origin", origin]);
    if let Some(mcp) = mcp {
        std::fs::write(dir.path().join(".mcp.json"), mcp.to_string()).unwrap();
    }
    dir
}

fn network(server: &str, repositories: &[&str]) -> AgentNetworkConfig {
    AgentNetworkConfig {
        server: server.into(),
        repositories: repositories.iter().map(|r| r.to_string()).collect(),
        gateway_url: None,
        stream_url: None,
        stream_token_tool: None,
        pr_command: Vec::new(),
        workstation: None,
        workstation_association_file: None,
        messaging_credential_command: None,
    }
}

const GATEWAY: &str = "https://gateway.example/mcp";

fn configured_network() -> AgentNetworkConfig {
    AgentNetworkConfig {
        gateway_url: Some(GATEWAY.into()),
        ..network("source", &["example/*"])
    }
}

#[test]
fn the_gateway_requires_an_eligible_checkout_and_confirmed_project_absence() {
    let parent = git_checkout("git@github.com:other/app.git", Some(json!({})));
    let checkout = git_checkout("git@github.com:example/app.git", None);
    let checkout_path = parent.path().join("nested-checkout");
    std::fs::rename(checkout.path(), &checkout_path).unwrap();
    let cwd = checkout_path.join("src/nested");
    std::fs::create_dir_all(&cwd).unwrap();
    let network = configured_network();
    let networks = std::slice::from_ref(&network);
    assert!(resolve(networks, parent.path()).is_none());
    let bare = tempfile::tempdir().unwrap();
    assert!(resolve(networks, bare.path()).is_none());
    let (_, server, repo) = resolve(networks, &cwd).unwrap();
    assert_eq!(repo, "example/app");
    assert_eq!(server, RemoteServer::new("source", GATEWAY));

    let project = json!({"mcpServers": {"source": {"url": GATEWAY,
        "oauth": {"account": "project", "clientId": "project-client"}}}});
    std::fs::write(checkout_path.join(".mcp.json"), project.to_string()).unwrap();
    let (_, server, _) = resolve(networks, &cwd).unwrap();
    assert_eq!(server.account.as_deref(), Some("project"));
    assert_eq!(server.client_id.as_deref(), Some("project-client"));
    assert_ne!(
        server.store_key(),
        RemoteServer::new("source", GATEWAY).store_key()
    );

    std::fs::write(cwd.join(".mcp.json"), "{}").unwrap();
    assert!(
        resolve(networks, &cwd).is_none(),
        "the closer file takes precedence"
    );
}

#[test]
fn an_existing_project_configuration_cannot_trigger_the_gateway_fallback() {
    let checkout = git_checkout("https://github.com/example/app", None);
    let path = checkout.path().join(".mcp.json");
    let networks = [configured_network()];
    for text in [
        "{",
        "{}",
        r#"{"mcpServers":{"other":{"url":"https://gateway.example/mcp"}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/other"}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/mcp?tools=x"}}}"#,
        r#"{"mcpServers":{"source":{"url":"${AGENT_NETWORK_TEST_UNSET_URL}"}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/mcp","headers":{"Authorization":"static"}}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/mcp","headersHelper":"example"}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/mcp","type":"sse"}}}"#,
        r#"{"mcpServers":{"source":{"url":"https://gateway.example/mcp","type":"unknown"}}}"#,
        r#"{"mcpServers":{"source":{"command":"example"}}}"#,
    ] {
        std::fs::write(&path, text).unwrap();
        assert!(resolve(&networks, checkout.path()).is_none(), "{text}");
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(resolve(&networks, checkout.path()).is_none());
    std::fs::remove_dir(&path).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("missing.json", &path).unwrap();
        assert!(resolve(&networks, checkout.path()).is_none());
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::write(path, [0xff]).unwrap();
    assert!(resolve(&networks, checkout.path()).is_none());
}

#[tokio::test]
async fn the_gateway_uses_exact_helper_identity_and_stays_out_of_provider_mcp() {
    let checkout = git_checkout("https://github.com/example/app", None);
    let root = tempfile::tempdir().unwrap();
    let (mut network, server, _) = resolve(&[configured_network()], checkout.path()).unwrap();
    let requests = root.path().join("helper-requests.jsonl");
    let helper = crate::config::McpCredentialCommand {
        command: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                r#"
            request=$(cat)
            printf '%s\n' "$request" >> "$1"
            case "$request" in
                *'"name":"alias"'*) printf '{{"token":"alias-token"}}' ;;
                *'"url":"{GATEWAY}"'*) printf '{{"token":"gateway-token"}}' ;;
            esac
        "#
            ),
            "credential-helper".into(),
            requests.to_str().unwrap().into(),
        ],
        servers: vec!["alias".into(), "source".into()],
        timeout_ms: 5_000,
    };
    let broker = Broker::new(root.path().to_path_buf(), Some(helper), None);
    let _bound = broker.bind().await.unwrap();
    let alias = RemoteServer::new("alias", format!("{GATEWAY}?tools=other"));
    assert_eq!(server.store_key(), alias.store_key());
    assert_eq!(
        broker.bearer_for(&alias, false, None).await.unwrap(),
        "alias-token"
    );
    assert_eq!(
        broker.bearer_for(&server, true, None).await.unwrap(),
        "gateway-token"
    );
    let other = RemoteServer::new("source", "https://gateway.example/other");
    assert!(broker.bearer_for(&other, true, None).await.is_err());
    assert!(
        broker
            .session_servers(checkout.path(), None, None)
            .is_empty()
    );

    network.stream_url = Some("wss://other.example/mcp/agent-stream".into());
    let source = Source::new(broker.clone(), server, &network);
    assert!(matches!(
        source.stream_credential(None).await,
        Err(StreamError::Refused { token: None })
    ));

    let settings = checkout.path().join(".kory/router.yaml");
    std::fs::create_dir(settings.parent().unwrap()).unwrap();
    std::fs::write(
        settings,
        format!("mcp_accounts:\n  {GATEWAY}: {{account: alternate}}\n"),
    )
    .unwrap();
    let (_, server, _) = resolve(&[network], checkout.path()).unwrap();
    assert_eq!(server.account.as_deref(), Some("alternate"));
    assert!(broker.bearer_for(&server, true, None).await.is_err());
    let requests: Vec<Value> = std::fs::read_to_string(requests)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1],
        json!({"name":"source", "url":GATEWAY, "resource":GATEWAY})
    );
}

#[test]
fn a_checkout_joins_only_a_configured_network_its_project_names() {
    let mcp = |url: &str| json!({"mcpServers": {"source": {"type": "http", "url": url}}});
    let first = git_checkout(
        "git@github.com:first-org/app.git",
        Some(mcp("https://source.first.example/mcp")),
    );
    let second = git_checkout(
        "https://github.com/second-org/tool",
        Some(mcp("https://source.second.example/mcp")),
    );
    let networks = [
        network("source", &["first-org/*"]),
        network("source", &["second-org/tool"]),
    ];
    let (net, server, repo) = resolve(&networks, first.path()).unwrap();
    assert_eq!(repo, "first-org/app");
    assert_eq!(net.repositories, ["first-org/*"]);
    assert_eq!(server.url, "https://source.first.example/mcp");
    let (net, server, _) = resolve(&networks, second.path()).unwrap();
    assert_eq!(net.repositories, ["second-org/tool"]);
    assert_eq!(server.url, "https://source.second.example/mcp");

    // Not configured, not a participating repository, no such server, no
    // origin: the session runs without a network.
    assert!(resolve(&[], first.path()).is_none());
    assert!(resolve(&[network("source", &["other/*"])], first.path()).is_none());
    assert!(resolve(&[network("absent", &["first-org/*"])], first.path()).is_none());
    let bare = tempfile::tempdir().unwrap();
    assert!(resolve(&networks, bare.path()).is_none());
    let no_mcp = git_checkout("git@github.com:first-org/app.git", None);
    assert!(resolve(&networks, no_mcp.path()).is_none());
}

#[test]
fn repository_slugs_and_globs() {
    for (remote, slug) in [
        ("git@github.com:owner/name.git", "owner/name"),
        ("https://github.com/owner/name", "owner/name"),
        ("https://github.com/owner/name.git/", "owner/name"),
        ("ssh://git@host:22/owner/name.git", "owner/name"),
        ("https://gitlab.example/group/sub/name", "sub/name"),
    ] {
        assert_eq!(repo_slug(remote).as_deref(), Some(slug), "{remote}");
    }
    assert_eq!(repo_slug("name"), None);
    assert!(glob_match("owner/*", "Owner/Name"));
    assert!(glob_match("*/name", "owner/name"));
    assert!(glob_match("ow*r/n*e", "owner/name"));
    assert!(glob_match("owner/name", "OWNER/NAME"));
    assert!(!glob_match("owner/*", "other/name"));
    assert!(!glob_match("owner/n", "owner/name"));
    assert!(!glob_match("*/name", "owner/names"));
}

#[test]
fn the_stream_sits_beside_the_mcp_endpoint_and_takes_its_bearer_only_there() {
    assert_eq!(
        default_stream_url("https://source.example/mcp").as_deref(),
        Some("wss://source.example/mcp/agent-stream")
    );
    assert_eq!(
        default_stream_url("http://127.0.0.1:9/mcp/?x=1").as_deref(),
        Some("ws://127.0.0.1:9/mcp/agent-stream")
    );
    assert_eq!(default_stream_url("https://gateway.example/v1/tools"), None);
    assert!(same_origin(
        "wss://source.example/mcp/agent-stream",
        "https://source.example/mcp"
    ));
    assert!(!same_origin(
        "wss://elsewhere.example/mcp/agent-stream",
        "https://source.example/mcp"
    ));
    assert!(!same_origin(
        "ws://source.example/mcp/agent-stream",
        "https://source.example/mcp"
    ));
    assert!(!same_origin(
        "wss://source.example:444/s",
        "https://source.example/mcp"
    ));
}

#[test]
fn tickets_come_from_the_branch_or_title_and_senders_are_safe_labels() {
    let rules = vec![TicketRule {
        prefix: "EX-".into(),
        command: vec!["true".into()],
    }];
    assert_eq!(ticket_in(&rules, &["pat/ex-42-fix", "title"]), "EX-42");
    assert_eq!(ticket_in(&rules, &["main", "Fix EX-7 crash"]), "EX-7");
    assert_eq!(ticket_in(&rules, &["main", "no ticket"]), "");
    assert_eq!(ticket_in(&[], &["pat/ex-42"]), "");

    let label = |sender: Value| sender_label(&json!({"sender": sender}));
    assert_eq!(
        label(json!({"owner": "pat@example.org"})),
        "pat at example.org"
    );
    assert_eq!(label(json!({"owner": "", "sub": "agent:7"})), "agent-7");
    assert_eq!(label(json!({})), "unknown owner");
    assert_eq!(label(json!({"owner": "x".repeat(80)})).len(), 48);
    assert!(
        crate::external_message::validate_sender(&label(json!({"owner": "a\n> kory"}))).is_ok()
    );
}

#[test]
fn source_errors_follow_the_contract_wording() {
    assert_eq!(
        classify("this session was replaced by a newer registration"),
        SourceError::Replaced
    );
    assert_eq!(
        classify("this token may only act for its own session"),
        SourceError::Replaced
    );
    assert_eq!(
        classify("this session ended; register the same address again"),
        SourceError::Ended
    );
    assert!(matches!(classify("not found"), SourceError::Refused(_)));
}

#[test]
fn delegate_ids_differing_only_in_punctuation_keep_distinct_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let book = AddressBook::new(&dir.path().join("state.db"), "source");
    book.put("rtr-a-1", "s-primary");
    book.put("rtr-a-1::delegate-worker.1", "s-dot");
    book.put("rtr-a-1::delegate-worker_1", "s-underscore");

    let reopened = AddressBook::new(&dir.path().join("state.db"), "source");
    assert_eq!(reopened.get("rtr-a-1").as_deref(), Some("s-primary"));
    assert_eq!(
        reopened.get("rtr-a-1::delegate-worker.1").as_deref(),
        Some("s-dot")
    );
    assert_eq!(
        reopened.get("rtr-a-1::delegate-worker_1").as_deref(),
        Some("s-underscore")
    );
    assert!(
        dir.path().join("agent-network/source/rtr-a-1").exists(),
        "a primary session keeps its existing file"
    );
    let long = format!("rtr-a-1::delegate-{}", "w.".repeat(200));
    book.put(&long, "s-long");
    assert_eq!(
        AddressBook::new(&dir.path().join("state.db"), "source")
            .get(&long)
            .as_deref(),
        Some("s-long")
    );
    let name = book.file(&long);
    assert!(name.exists(), "a long id is saved");
    assert_eq!(name.file_name().unwrap().len(), 65);
}

#[tokio::test]
async fn a_failed_pull_request_lookup_keeps_the_known_number() {
    let dir = tempfile::tempdir().unwrap();
    let script = "n=$(cat step 2>/dev/null || echo 0); echo $((n+1)) > step; \
                  case $n in 0) echo 42;; 1) exit 1;; *) true;; esac";
    let lookup = PrLookup::new(
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        Duration::ZERO,
    );
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(lookup.number(Some("feature"), dir.path()).await);
    }
    assert_eq!(seen, ["42", "42", ""]);
    assert_eq!(
        lookup.number(Some("other"), dir.path()).await,
        "",
        "a known number belongs to its branch"
    );
}

/// A delegate whose parent joins the same network.
struct DelegateInbox {
    inner: TestInbox,
    parent: String,
    book: AddressBook,
}

impl Inbox for DelegateInbox {
    async fn metadata(&self) -> Option<Metadata> {
        let mut meta = self.inner.metadata().await?;
        meta.parent_session = self.book.live(&self.parent).unwrap_or_default();
        Some(meta)
    }

    fn accept(&self, message: &Value) -> Result<(), Refusal> {
        self.inner.accept(message)
    }

    fn awaiting_parent(&self) -> bool {
        self.book.live(&self.parent).is_none()
    }
}

#[tokio::test]
async fn a_delegate_registers_only_once_its_parent_has_an_address() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let parent = "rtr-parent".to_string();
    let stale = session.book(&source).file(&parent);
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, "s-stale").unwrap();
    let inbox = DelegateInbox {
        inner: TestInbox {
            store: session.store.clone(),
            sid: session.sid.clone(),
            meta: session.meta.clone(),
            accepted: session.accepted.clone(),
        },
        parent: parent.clone(),
        book: session.book(&source),
    };
    let (stop, task) = session.start_with(&source, inbox);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        fake.calls("register_agent_session").is_empty(),
        "a file from an earlier process is not the parent's address"
    );

    let parent_lease = Lease {
        session_id: "s-parent".into(),
        lease: "lease-1".into(),
    };
    session.book(&source).publish(&parent, &parent_lease);
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    assert_eq!(
        fake.calls("register_agent_session")[0]["parent_session"],
        "s-parent"
    );
    stop.send(true).unwrap();
    task.await.unwrap();

    let waiting = Session::new();
    let inbox = DelegateInbox {
        inner: TestInbox {
            store: waiting.store.clone(),
            sid: waiting.sid.clone(),
            meta: waiting.meta.clone(),
            accepted: waiting.accepted.clone(),
        },
        parent: "rtr-never".into(),
        book: waiting.book(&source),
    };
    let (stop, task) = waiting.start_with(&source, inbox);
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("a waiting delegate stops when closed")
        .unwrap();
}

#[tokio::test]
async fn a_delegate_waits_again_once_its_parents_lease_ends() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let book = session.book(&source);
    let parent = "rtr-parent-2";
    let first = Lease {
        session_id: "s-parent".into(),
        lease: "lease-1".into(),
    };
    let second = Lease {
        session_id: "s-parent".into(),
        lease: "lease-2".into(),
    };
    book.publish(parent, &first);
    book.publish(parent, &second);
    book.retire(parent, &first);
    assert_eq!(
        book.live(parent).as_deref(),
        Some("s-parent"),
        "an older lease leaves its successor live"
    );
    book.retire(parent, &second);
    assert_eq!(book.live(parent), None);

    let inbox = DelegateInbox {
        inner: TestInbox {
            store: session.store.clone(),
            sid: session.sid.clone(),
            meta: session.meta.clone(),
            accepted: session.accepted.clone(),
        },
        parent: parent.into(),
        book: session.book(&source),
    };
    let (stop, task) = session.start_with(&source, inbox);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        fake.calls("register_agent_session").is_empty(),
        "an ended parent lease is not an address to register under"
    );
    book.publish(
        parent,
        &Lease {
            session_id: "s-parent-again".into(),
            lease: "lease-3".into(),
        },
    );
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    assert_eq!(
        fake.calls("register_agent_session")[0]["parent_session"],
        "s-parent-again"
    );
    until("the delegate's own address", || {
        book.live(&session.sid).is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(
        book.live(&session.sid),
        None,
        "a stopped link's address is no longer live"
    );
    assert!(book.get(&session.sid).is_some(), "but stays saved");
}

#[test]
fn a_registered_delegate_keeps_its_parent_while_the_parent_is_between_leases() {
    let dir = tempfile::tempdir().unwrap();
    let book = AddressBook::new(&dir.path().join("state.db"), "source");
    let parent = ParentAddress::default();
    assert_eq!(parent.current(&book, Some("rtr-p")), "");
    let first = Lease {
        session_id: "s-parent".into(),
        lease: "lease-1".into(),
    };
    book.publish("rtr-p", &first);
    assert_eq!(parent.current(&book, Some("rtr-p")), "s-parent");
    book.retire("rtr-p", &first);
    assert_eq!(
        parent.current(&book, Some("rtr-p")),
        "s-parent",
        "kept between leases"
    );
    book.publish(
        "rtr-p",
        &Lease {
            session_id: "s-parent-2".into(),
            lease: "lease-2".into(),
        },
    );
    assert_eq!(parent.current(&book, Some("rtr-p")), "s-parent-2");
    assert_eq!(ParentAddress::default().current(&book, None), "");
}

/// A session whose host hands it a workstation association and a start
/// request.
struct AttestedInbox {
    inner: TestInbox,
    attestation: Arc<Mutex<Attestation>>,
}

impl Inbox for AttestedInbox {
    async fn metadata(&self) -> Option<Metadata> {
        self.inner.metadata().await
    }

    fn accept(&self, message: &Value) -> Result<(), Refusal> {
        self.inner.accept(message)
    }

    fn attestation(&self) -> Attestation {
        self.attestation.lock().unwrap().clone()
    }
}

impl Session {
    fn start_attested(
        &self,
        source: &Arc<Source>,
        attestation: Attestation,
    ) -> (
        Arc<Mutex<Attestation>>,
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let attestation = Arc::new(Mutex::new(attestation));
        let inbox = AttestedInbox {
            inner: TestInbox {
                store: self.store.clone(),
                sid: self.sid.clone(),
                meta: self.meta.clone(),
                accepted: self.accepted.clone(),
            },
            attestation: attestation.clone(),
        };
        let (stop, task) = self.start_with(source, inbox);
        (attestation, stop, task)
    }
}

fn attested(token: &str, launch_request: Option<&str>) -> Attestation {
    Attestation {
        association: Some(token.into()),
        launch_request: launch_request.map(str::to_string),
    }
}

fn carries_association(call: &Value) -> bool {
    call.get("workstation_association").is_some()
}

#[test]
fn an_association_file_counts_only_while_its_token_is_current() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("association.json");
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let read = |body: &str| {
        std::fs::write(&path, body).unwrap();
        association_token(&path, now)
    };
    assert_eq!(association_token(&path, now), None, "missing");
    assert_eq!(
        read(r#"{"token": "t-1", "expires_at": 1800000900}"#).as_deref(),
        Some("t-1")
    );
    assert_eq!(
        read(r#"{"token": "t-2", "expires_at": "2027-01-15T08:15:00Z"}"#).as_deref(),
        Some("t-2")
    );
    for body in [
        r#"{"token": "t-3", "expires_at": 1800000000}"#,
        r#"{"token": "t-3", "expires_at": 1799999999}"#,
        r#"{"token": "t-3"}"#,
        r#"{"token": "", "expires_at": 1800000900}"#,
        r#"{"token": 3, "expires_at": 1800000900}"#,
        r#"{"token": "t-3", "expires_at": "tomorrow"}"#,
        "not json",
        "",
    ] {
        assert_eq!(read(body), None, "{body}");
    }
}

#[tokio::test]
async fn a_verified_session_sends_its_association_on_every_registration_only() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let long = format!("t-{}", "a".repeat(400));
    let rotated = "t-rotated".to_string();
    fake.state.lock().unwrap().valid_associations = vec![long.clone(), rotated.clone()];
    let session = Session::new();
    let (attestation, stop, task) = session.start_attested(&source, attested(&long, Some("lr-1")));

    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let register = &fake.calls("register_agent_session")[0];
    assert_eq!(
        register["workstation_association"], long,
        "a token is never cut to the metadata limit"
    );
    assert_eq!(register["launch_request"], "lr-1");
    let address = session.book(&source).get(&session.sid).unwrap();
    assert_eq!(fake.session(&address).unwrap().workstation, "w-1");

    *attestation.lock().unwrap() = attested(&rotated, Some("lr-1"));
    session.meta.lock().unwrap().as_mut().unwrap().task = "second task".into();
    until("metadata renewal", || {
        !fake.calls("renew_agent_session").is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for renew in fake.calls("renew_agent_session") {
        assert!(
            !carries_association(&renew) && renew.get("launch_request").is_none(),
            "a verified renewal keeps the association by omitting it: {renew}"
        );
    }
    assert_eq!(fake.session(&address).unwrap().workstation, "w-1");

    fake.state
        .lock()
        .unwrap()
        .sessions
        .get_mut(&address)
        .unwrap()
        .live = false;
    until("registration again", || {
        fake.calls("register_agent_session").len() >= 2
    })
    .await;
    let again = &fake.calls("register_agent_session")[1];
    assert_eq!(again["session_id"], address, "the same address");
    assert_eq!(
        again["workstation_association"], rotated,
        "the file is read again"
    );
    assert_eq!(again["launch_request"], "lr-1");
    assert_eq!(fake.session(&address).unwrap().workstation, "w-1");
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_unverified_session_sends_a_newer_token_on_one_renewal() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    fake.state.lock().unwrap().valid_associations = vec!["t-good".into()];
    let session = Session::new();
    let (attestation, stop, task) =
        session.start_attested(&source, attested("t-forged", Some("lr-1")));

    until("registration", || {
        session.book(&source).live(&session.sid).is_some()
    })
    .await;
    let address = session.book(&source).get(&session.sid).unwrap();
    assert_eq!(fake.session(&address).unwrap().workstation, "");
    assert!(!registration::has_proof(
        &session.book(&source),
        &session.sid,
        "source"
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        fake.calls("renew_agent_session")
            .iter()
            .all(|r| !carries_association(r)),
        "the token already sent is not sent again"
    );

    *attestation.lock().unwrap() = attested("t-good", Some("lr-1"));
    until("catch-up renewal", || {
        fake.session(&address).unwrap().workstation == "w-1"
    })
    .await;
    until("persisted verified registration", || {
        registration::has_proof(&session.book(&source), &session.sid, "source")
    })
    .await;
    *attestation.lock().unwrap() = attested("t-good-2", Some("lr-1"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let catch_up: Vec<Value> = fake
        .calls("renew_agent_session")
        .into_iter()
        .filter(carries_association)
        .collect();
    assert_eq!(catch_up.len(), 1, "{catch_up:?}");
    assert_eq!(catch_up[0]["workstation_association"], "t-good");
    assert_eq!(catch_up[0]["launch_request"], "lr-1");
    assert_eq!(catch_up[0]["session_id"], address);
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(!registration::has_proof(
        &session.book(&source),
        &session.sid,
        "source"
    ));
}

#[tokio::test]
async fn a_session_without_a_current_token_registers_unverified_at_once() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    let session = Session::new();
    let (_attestation, stop, task) = session.start_attested(&source, Attestation::default());
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let register = &fake.calls("register_agent_session")[0];
    assert!(!carries_association(register) && register.get("launch_request").is_none());
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_verified_lease_takes_a_late_start_request_once_without_its_token() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    fake.state.lock().unwrap().valid_associations = vec!["t-good".into()];
    let session = Session::new();
    let (attestation, stop, task) = session.start_attested(&source, attested("t-good", None));
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let address = session.book(&source).get(&session.sid).unwrap();
    assert_eq!(fake.session(&address).unwrap().workstation, "w-1");

    *attestation.lock().unwrap() = attested("t-good", Some("lr-late"));
    let carried = || {
        fake.calls("renew_agent_session")
            .into_iter()
            .filter(|renew| renew.get("launch_request").is_some())
            .collect::<Vec<_>>()
    };
    until("late start request", || !carried().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let carried = carried();
    assert_eq!(carried.len(), 1, "{carried:?}");
    assert_eq!(carried[0]["launch_request"], "lr-late");
    assert_eq!(carried[0]["session_id"], address);
    assert!(!carries_association(&carried[0]), "{}", carried[0]);
    assert_eq!(fake.calls("register_agent_session").len(), 1);
    assert_eq!(fake.session(&address).unwrap().workstation, "w-1");
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_unverified_lease_holds_a_late_start_request_until_it_has_a_token() {
    let root = tempfile::tempdir().unwrap();
    let (fake, source) = fake_source(root.path(), "source").await;
    fake.state.lock().unwrap().valid_associations = vec!["t-good".into()];
    let session = Session::new();
    let (attestation, stop, task) = session.start_attested(&source, attested("t-forged", None));
    until("registration", || {
        !fake.calls("register_agent_session").is_empty()
    })
    .await;
    let address = session.book(&source).get(&session.sid).unwrap();
    *attestation.lock().unwrap() = attested("t-forged", Some("lr-late"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        fake.calls("renew_agent_session")
            .iter()
            .all(|r| r.get("launch_request").is_none()),
        "nothing to attach a start request to"
    );
    *attestation.lock().unwrap() = attested("t-good", Some("lr-late"));
    until("catch-up renewal", || {
        fake.session(&address).unwrap().workstation == "w-1"
    })
    .await;
    let catch_up: Vec<Value> = fake
        .calls("renew_agent_session")
        .into_iter()
        .filter(carries_association)
        .collect();
    assert_eq!(catch_up.len(), 1, "{catch_up:?}");
    assert_eq!(catch_up[0]["launch_request"], "lr-late");
    stop.send(true).unwrap();
    task.await.unwrap();
}

// ----------------------------------------------------------------------
// Session messaging grants
// ----------------------------------------------------------------------

/// A gateway's helper: it answers `<purpose>|<grant>[-<delegate>]|<n>` and logs
/// each request. A `declined` file beside the log makes it refuse; a
/// `stream-url` file names where the stream token goes.
fn grant_helper(dir: &Path) -> crate::config::McpCredentialCommand {
    crate::config::McpCredentialCommand {
        command: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"
            request=$(cat)
            [ -e "$1/declined" ] && exit 1
            field() { printf '%s' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
            printf '%s\n' "$request" >> "$1/grant-requests"
            n=$(wc -l < "$1/grant-requests")
            delegate=$(field delegate)
            url=
            if [ -e "$1/stream-url" ] && [ "$(field purpose)" = agent-messaging-stream ]; then
                url=$(printf ',"stream_url":"%s"' "$(cat "$1/stream-url")")
            fi
            printf '{"token":"%s|%s%s|%s","purpose":"%s","expiresAt":%s000%s}' \
                "$(field purpose)" "$(field grant)" "${delegate:+-$delegate}" "$((n))" \
                "$(field purpose)" "$(( $(date +%s) + 200 ))" "$url"
            "#
            .into(),
            "grant-helper".into(),
            dir.display().to_string(),
        ],
        timeout_ms: 5_000,
        servers: Vec::new(),
    }
}

fn grant_requests(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("grant-requests"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// `base` speaking for the session the host issued `grant` to. The router's
/// own sign-in (`bearer-1`) stays present beside it.
fn granted(base: &Source, dir: &Path, grant: &str) -> Arc<Source> {
    Arc::new(
        Source {
            broker: base.broker.clone(),
            server: base.server.clone(),
            configured_gateway: false,
            stream_url: base.stream_url.clone(),
            token_tool: Some("must_not_be_called".into()),
            session: None,
        }
        .for_session(SessionCredentials::new(
            grant_helper(dir),
            base.server.clone(),
            grant.into(),
            None,
        )),
    )
}

async fn workstation_source(root: &Path) -> (Fake, Arc<Source>) {
    let (fake, source) = fake_source(root, "source").await;
    fake.state.lock().unwrap().workstation_tokens = true;
    (fake, source)
}

#[tokio::test]
async fn a_granted_session_uses_only_its_two_scoped_tokens() {
    let root = tempfile::tempdir().unwrap();
    let (fake, base) = workstation_source(root.path()).await;
    let session = Session::new();
    let source = granted(&base, root.path(), "g1");
    // An address the ordinary path saved earlier belongs to someone else.
    session.book(&base).put(&session.sid, "s-ordinary");
    let inbox = AttestedInbox {
        inner: TestInbox {
            store: session.store.clone(),
            sid: session.sid.clone(),
            meta: session.meta.clone(),
            accepted: session.accepted.clone(),
        },
        attestation: Arc::new(Mutex::new(attested("t-1", Some("lr-1")))),
    };
    let (stop, task) = session.start_with(&source, inbox);
    until("stream", || fake.opens() == 1).await;
    let address = session.book(&source).live(&session.sid).unwrap();
    assert_eq!(address, "s-workstation-g1");
    let registered = fake.calls("register_agent_session");
    assert!(registered[0].get("session_id").is_none());
    assert!(!carries_association(&registered[0]));
    assert!(registered[0].get("launch_request").is_none());

    let id = fake.push(&address, "hello", "queue");
    until("idle delivery", || fake.status(&id) == "accepted").await;
    fake.kill_streams(4401);
    until("reconnect", || fake.opens() == 2).await;
    fake.kill_streams(4410);
    until("re-registration", || {
        fake.calls("register_agent_session").len() == 2
    })
    .await;
    assert_eq!(
        fake.calls("register_agent_session")[1]["session_id"],
        address
    );
    until("stream again", || fake.opens() >= 3).await;

    let expired = fake.state.lock().unwrap().tool_auth.last().unwrap().clone();
    fake.state.lock().unwrap().expired.push(expired.clone());
    let sent = send_via(&source, Some(&address), "s-peer", "ask-1", "hi", false)
        .await
        .unwrap();
    assert_eq!(sent["status"], "queued");
    {
        let state = fake.state.lock().unwrap();
        assert_ne!(state.tool_auth.last().unwrap(), &expired);
        assert!(
            state
                .tool_auth
                .iter()
                .all(|auth| auth.starts_with("Bearer agent-messaging|g1|")),
            "{:?}",
            state.tool_auth
        );
        assert!(
            state
                .stream_auth
                .iter()
                .all(|auth| auth.starts_with("Bearer agent-messaging-stream|g1|"))
        );
        assert_ne!(state.stream_auth[0], state.stream_auth[1]);
        assert!(
            !state
                .calls
                .iter()
                .any(|(tool, _)| tool == "must_not_be_called")
        );
    }
    let requests = grant_requests(root.path());
    assert!(requests.iter().all(|request| request["grant"] == "g1"
        && request.get("delegate").is_none()
        && request["url"] == json!(base.server.url)));
    for purpose in ["agent-messaging", "agent-messaging-stream"] {
        assert!(
            requests
                .iter()
                .any(|request| request["purpose"] == purpose && request["rejected"] == true),
            "the refused {purpose} token was replaced: {requests:?}"
        );
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(!fake.session(&address).unwrap().live);
    assert_eq!(
        session.book(&base).get(&session.sid).as_deref(),
        Some("s-ordinary")
    );
}

/// A gateway that only relays tools, and the Source behind it on another
/// origin, which alone has the receive stream.
#[tokio::test]
async fn a_granted_stream_goes_where_the_helper_sends_its_receive_only_token() {
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    fake.state.lock().unwrap().workstation_tokens = true;
    let gateway = serve(
        Router::new()
            .route("/mcp", post(mcp))
            .with_state(fake.clone()),
    )
    .await;
    let source_origin = serve(
        Router::new()
            .route("/mcp/agent-stream", get(stream))
            .with_state(fake.clone()),
    )
    .await;
    let elsewhere = format!(
        "{}/mcp/agent-stream",
        source_origin.replace("http://", "ws://")
    );
    let base = |stream_url: Option<String>| {
        Source::new(
            Broker::new(root.path().to_path_buf(), None, None),
            server("source", &format!("{gateway}/mcp")),
            &AgentNetworkConfig {
                stream_url,
                ..network("source", &["example/*"])
            },
        )
    };

    // Configuration alone never sends a token to another origin: the link polls.
    let session = Session::new();
    let source = granted(&base(Some(elsewhere.clone())), root.path(), "g1");
    let (stop, task) = session.start(&source);
    until("registration", || {
        session.book(&source).live(&session.sid).is_some()
    })
    .await;
    let polled = fake.push("s-workstation-g1", "polled", "queue");
    until("polled delivery", || fake.status(&polled) == "accepted").await;
    assert_eq!(fake.opens(), 0);
    stop.send(true).unwrap();
    task.await.unwrap();

    std::fs::write(root.path().join("stream-url"), &elsewhere).unwrap();
    let session = Session::new();
    let source = granted(&base(None), root.path(), "g2");
    let (stop, task) = session.start(&source);
    until("stream on Source", || fake.opens() == 1).await;
    let idle = fake.push("s-workstation-g2", "idle", "queue");
    until("idle delivery", || fake.status(&idle) == "accepted").await;
    fake.kill_streams(4401);
    until("reconnect", || fake.opens() == 2).await;
    let again = fake.push("s-workstation-g2", "again", "queue");
    until("delivery after reconnect", || {
        fake.status(&again) == "accepted"
    })
    .await;
    {
        let state = fake.state.lock().unwrap();
        assert_ne!(state.stream_auth[0], state.stream_auth[1]);
        assert!(
            state
                .stream_auth
                .iter()
                .all(|auth| auth.starts_with("Bearer agent-messaging-stream|g2|"))
        );
        assert!(
            state
                .tool_auth
                .iter()
                .all(|auth| auth.starts_with("Bearer agent-messaging|"))
        );
    }
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_declined_grant_never_falls_back_to_another_credential() {
    let root = tempfile::tempdir().unwrap();
    let (fake, base) = workstation_source(root.path()).await;
    std::fs::write(root.path().join("declined"), "").unwrap();
    let session = Session::new();
    let source = granted(&base, root.path(), "g1");
    let (stop, task) = session.start(&source);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!task.is_finished(), "the link keeps trying");
    assert!(
        send_via(&source, None, "s-peer", "ask-1", "hi", false)
            .await
            .is_err()
    );
    assert!(fake.state.lock().unwrap().tool_auth.is_empty());
    assert!(fake.state.lock().unwrap().stream_auth.is_empty());
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_grant_for_another_identity_registers_that_identitys_address() {
    let root = tempfile::tempdir().unwrap();
    let (fake, base) = workstation_source(root.path()).await;
    let session = Session::new();
    let source = granted(&base, root.path(), "g2");
    session
        .book(&source)
        .put(&session.sid, "s-workstation-earlier");
    let (stop, task) = session.start(&source);
    until("stream", || fake.opens() == 1).await;
    assert_eq!(
        session.book(&source).live(&session.sid).as_deref(),
        Some("s-workstation-g2")
    );
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_newer_registration_fences_a_granted_link() {
    let root = tempfile::tempdir().unwrap();
    let (fake, base) = workstation_source(root.path()).await;
    let session = Session::new();
    let (_old_stop, old) = session.start(&granted(&base, root.path(), "g1"));
    until("stream", || fake.opens() == 1).await;
    let (stop, task) = session.start(&granted(&base, root.path(), "g1"));
    tokio::time::timeout(Duration::from_secs(10), old)
        .await
        .expect("the replaced link stops")
        .unwrap();
    assert_eq!(fake.session("s-workstation-g1").unwrap().epoch, 2);
    assert!(!task.is_finished());
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_granted_registration_reports_registered_without_a_workstation() {
    let root = tempfile::tempdir().unwrap();
    let checkout = git_checkout("git@github.com:example/app.git", None);
    let (fake, base) = fake_source_with_network(
        root.path(),
        network("source", &["example/*"]),
        Some(checkout.path()),
    )
    .await;
    fake.state.lock().unwrap().workstation_tokens = true;
    let session = Session::new();
    let source = granted(&base, root.path(), "g1");
    let state_file = session.dir.path().join("state.db");
    let mut cfg = Config::from_yaml(
        "agents:\n  - name: mock\n    command: { type: stdio, command: mock-agent }\n    \
         model_selection: { type: config-option }\n    models:\n      - { id: m1, cost_rank: 1 }",
    )
    .unwrap();
    cfg.state_file = state_file.clone();
    cfg.agent_networks = vec![AgentNetworkConfig {
        gateway_url: Some(base.server.url.clone()),
        messaging_credential_command: Some(grant_helper(root.path())),
        ..network("source", &["example/*"])
    }];
    let query = || query_registration(&cfg, &session.sid, "source");
    let refused = |cfg: &Config, sid: &str| {
        refuse_granted_sender(cfg, &state_file, sid, checkout.path()).is_err()
    };
    assert!(!refused(&cfg, &session.sid));
    let mark = grant_mark(&state_file, &session.sid);
    std::fs::create_dir_all(mark.parent().unwrap()).unwrap();
    std::fs::write(&mark, "").unwrap();
    // Before it registers, and for its delegates, too.
    assert!(refused(&cfg, &session.sid));
    assert!(refused(&cfg, &format!("{}::delegate-d1", session.sid)));
    let mut without_command = cfg.clone();
    without_command.agent_networks[0].messaging_credential_command = None;
    assert!(!refused(&without_command, &session.sid));
    let inbox = TestInbox {
        store: session.store.clone(),
        sid: session.sid.clone(),
        meta: session.meta.clone(),
        accepted: session.accepted.clone(),
    };
    let mut link = Link::new(
        source.clone(),
        session.book(&source),
        session.sid.clone(),
        inbox,
    )
    .with_timing(fast());
    link.registration_cwd = Some(checkout.path().to_path_buf());
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(link.run(stopped));
    until("stream", || fake.opens() == 1).await;
    assert_eq!(
        query(),
        json!({"status": "registered", "source_session_id": "s-workstation-g1"})
    );
    let renewals = fake.calls("renew_agent_session").len();
    until("a renewal while the stream is up", || {
        fake.calls("renew_agent_session").len() > renewals
    })
    .await;
    assert_eq!(query()["status"], "registered");
    for refused in [
        remote_status(
            &cfg,
            &state_file,
            &session.sid,
            checkout.path(),
            "s-peer",
            "m-1",
        )
        .await,
        send_remote(
            &cfg,
            &state_file,
            &session.sid,
            checkout.path(),
            "s-peer",
            "ask-1",
            "hi",
            false,
        )
        .await,
    ] {
        assert!(refused.unwrap_err().contains(SEND_TOOL_NAME));
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(query(), json!({"status": "unknown"}));
    assert!(refused(&cfg, &session.sid));

    let mut dirs = vec![session.dir.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
            assert!(!text.contains("agent-messaging|"), "{}", path.display());
        }
    }
}

#[test]
fn a_chosen_account_conflicts_with_a_grant_and_neither_replaces_the_other() {
    let checkout = git_checkout("git@github.com:example/app.git", None);
    let routed =
        |network: AgentNetworkConfig| route(&[network], checkout.path(), Trust::Host).unwrap();
    let with_command = || AgentNetworkConfig {
        messaging_credential_command: Some(grant_helper(checkout.path())),
        ..configured_network()
    };
    let (granted, ungranted) = (true, false);
    let ordinary = Some(false);
    assert_eq!(routed(configured_network()).joins_with(granted), ordinary);
    assert_eq!(routed(with_command()).joins_with(granted), Some(true));
    assert_eq!(routed(with_command()).joins_with(ungranted), ordinary);
    let settings = checkout.path().join(".kory/router.yaml");
    std::fs::create_dir(settings.parent().unwrap()).unwrap();
    // `null` explicitly selects the shared system login: also a choice.
    for account in ["alternate", "null"] {
        std::fs::write(
            &settings,
            format!("mcp_accounts:\n  {GATEWAY}: {{account: {account}}}\n"),
        )
        .unwrap();
        let conflicted = routed(with_command());
        assert_eq!(conflicted.grants, Grants::Conflict, "{account}");
        assert_eq!(conflicted.joins_with(granted), None, "{account}");
        assert_eq!(conflicted.joins_with(ungranted), ordinary, "{account}");
        assert_eq!(
            routed(configured_network()).joins_with(granted),
            ordinary,
            "{account}"
        );
    }
}

/// One tool connection of a session that messages with a grant.
struct Messaging {
    root: tempfile::TempDir,
    fake: Fake,
    shared: Arc<Shared>,
    source: Arc<Source>,
    caller: Arc<Caller>,
}

impl Messaging {
    const SID: &str = "ada";

    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (fake, base) = fake_source(root.path(), "source").await;
        let mut cfg = Config::from_yaml(
            "agents:\n  - name: mock\n    command: { type: stdio, command: mock-agent }\n    \
             model_selection: { type: config-option }\n    models:\n      - { id: m1, cost_rank: 1 }",
        )
        .unwrap();
        cfg.state_file = root.path().join("state.db");
        let shared = Shared::new(cfg).unwrap();
        // A send is refused for a session that is not live.
        let request = NewSessionRequest::new(root.path());
        let session = crate::session::RouterSession::new(&shared.cfg, &request);
        shared
            .sessions
            .lock()
            .unwrap()
            .insert(Self::SID.into(), session);
        let source = granted(&base, root.path(), "ada");
        shared.agent_network.joined.lock().unwrap().insert(
            Self::SID.into(),
            Joined::Running {
                held: Held::default(),
                stop: watch::channel(false).0,
                task: tokio::spawn(async {}),
                source: source.clone(),
            },
        );
        Self {
            root,
            fake,
            shared,
            source,
            caller: Arc::default(),
        }
    }

    fn lease() -> Lease {
        Lease {
            session_id: "s-ada".into(),
            lease: "lease-ada".into(),
        }
    }

    fn book(&self) -> AddressBook {
        AddressBook::new(&self.root.path().join("state.db"), &self.source.key())
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        call_session_tool(&self.shared, &self.caller, Self::SID, tool, arguments).await
    }

    async fn send(&self) -> Result<Value, String> {
        self.send_id("n-1").await
    }

    async fn send_id(&self, id: &str) -> Result<Value, String> {
        let message = json!({"to": "s-peer", "message": "hi", "id": id});
        self.call(SEND_TOOL_NAME, message).await
    }

    async fn status(&self) -> Result<Value, String> {
        self.status_of("n-1").await
    }

    async fn status_of(&self, id: &str) -> Result<Value, String> {
        self.call(STATUS_TOOL_NAME, json!({"message_id": id})).await
    }

    /// The session's adapter reports `answer` as the result of its send call.
    fn answer_reaches_the_agent(&self, answer: &Value) {
        let tool = format!(
            "mcp__{}__{SEND_TOOL_NAME}",
            crate::delegate_mcp::DELEGATE_SERVER_NAME
        );
        for (kind, status) in [("tool_call", "pending"), ("tool_call_update", "completed")] {
            let update = json!({"sessionUpdate": kind, "toolCallId": "t", "status": status,
                "_meta": {"claudeCode": {"toolName": tool}},
                "rawOutput": [{"type": "text", "text": answer.to_string()}]});
            self.shared.agent_network.receipts.note(Self::SID, &update);
        }
    }

    fn sends(&self) -> usize {
        self.fake.calls("send_agent_message").len()
    }
}

#[tokio::test]
async fn a_repeated_send_whose_receipt_stays_out_never_hides_the_one_that_went() {
    let session = Messaging::new().await;
    session.book().publish(Messaging::SID, &Messaging::lease());
    // The second call only waits for the first one's receipt.
    tokio::time::pause();
    let first = session.send().await.unwrap();
    let second = session.send().await.unwrap();
    tokio::time::resume();
    assert_ne!(first["receipt"], second["receipt"]);
    session.answer_reaches_the_agent(&first);
    until("the send", || session.sends() == 1).await;
    // While the second receipt is still out, and after its time is over.
    let status = tokio::time::timeout(Duration::from_secs(20), session.status()).await;
    assert_eq!(
        status.expect("a prompt answer").unwrap()["status"],
        "queued"
    );
    tokio::time::pause();
    tokio::time::advance(RECEIPT_LIFE + Duration::from_secs(1)).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(session.status().await.unwrap()["status"], "queued");
    assert_eq!(session.sends(), 1);

    session.book().retire(Messaging::SID, &Messaging::lease());
    assert!(session.send().await.is_err());
    assert_eq!(session.status().await.unwrap()["status"], "queued");
}

#[tokio::test]
async fn a_failed_send_that_is_retried_reports_the_retry() {
    let session = Messaging::new().await;
    let answer = session.send().await.unwrap();
    session.answer_reaches_the_agent(&answer);
    let failed = session.status().await.unwrap_err();
    assert!(failed.contains("not registered"), "{failed}");
    assert_eq!(session.sends(), 0);

    session.book().publish(Messaging::SID, &Messaging::lease());
    assert_eq!(session.send().await.unwrap()["status"], "queued");
    assert_eq!(session.status().await.unwrap()["status"], "queued");
    assert_eq!(session.sends(), 1);
}

#[tokio::test]
async fn a_message_first_sent_on_a_proven_connection_keeps_its_source_id() {
    let session = Messaging::new().await;
    session.book().publish(Messaging::SID, &Messaging::lease());
    let answer = session.send().await.unwrap();
    session.answer_reaches_the_agent(&answer);
    assert_eq!(session.status().await.unwrap()["status"], "queued");

    let second = session.send_id("n-2").await.unwrap();
    assert_eq!(second["message_id"], "m-2");
    let asked = || {
        let calls = session.fake.calls("get_agent_message_status");
        calls.last().unwrap()["message_ids"].clone()
    };
    for id in ["n-2", "m-2"] {
        assert_eq!(session.status_of(id).await.unwrap()["status"], "queued");
        assert_eq!(asked(), json!(["m-2"]), "{id}");
    }
    assert_eq!(session.sends(), 2);
}
