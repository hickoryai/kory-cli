//! The router's MCP OAuth broker: one sign-in per remote MCP server, shared by
//! every downstream session of every agent family.
//!
//! The router defines no servers. A session's project `.mcp.json`
//! (`mcp_oauth::project_servers`) names them; every remote streamable-HTTP
//! entry without its own credential that the router has signed in to
//! (`kory mcp-login <name>`) is brokered. Everything else in the file
//! (stdio, legacy SSE, entries with static headers, servers not signed in) is
//! left to the adapters exactly as before: Claude reads the file itself, the
//! other adapters never do.
//!
//! Ported from Kory Code's relay (`datadog-mcp-proxy.mjs`, `mcp-proxy-http.mjs`,
//! `mcp-discover.mjs`). `serve` binds a loopback listener on a random port and
//! every downstream `session/new` (parent pins, switches, delegates, workers)
//! receives each brokered server as
//! `{type: http, name, url: http://127.0.0.1:<port>/mcp/<entry>,
//!   headers: [Authorization: Bearer <process secret>]}`, replacing any
//! same-named server the client sent. Sessions never receive an upstream
//! bearer: a copied access token dies after its lifetime while the session
//! keeps sending it. The proxy reads the current token on every request
//! (`mcp_oauth::TokenSource`), refreshes inside the refresh window, and on an
//! authentication rejection forces one refresh and retries; only a replacement
//! the upstream also refuses is marked "reconnect needed". `<entry>` names an
//! upstream URL the router itself read from a project file, so the process
//! secret cannot be used to send the token anywhere else.
//!
//! An entry issued to a pinned candidate also carries that candidate's model,
//! sent upstream as `X-Kory-Agent-Model` so a server can attribute the call.
//! Only the router sets it: request headers outside `FORWARD_HEADERS` are
//! dropped, so a session cannot name a different model.
//!
//! A workstation ticket session's entries (and its delegates') have their own
//! bearer, and each `tools/call` through them is sent only after the grant host
//! approves that exact call (`dispatch_authorization::tool_gate`). Those entries
//! follow no redirect, accept only upstream sessions they opened themselves, and
//! forward nothing the grant host is not told about (`ticket_request`).
//!
//! No session can send metadata in the configured evidence key's namespace
//! upstream: the proxy strips it from every request. A decision write (`put_decision`,
//! `supersede_decision`, `resolve_conflict`, `link_work`, `link_anchor`) to a
//! configured Kory gateway instead carries the calling session's person
//! evidence (`decision_evidence`).

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agent_client_protocol::schema::v1::{HttpHeader, McpServer, McpServerHttp};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agent_network::credentials::{Purpose, SessionCredentials};
use crate::decision_evidence;
use crate::dispatch_authorization::{Guard, ToolGate};
use crate::downstream::ProcessKey;
use crate::mcp_oauth::{AccessError, RemoteServer, StatusState, TokenSource};

const PROXY_PATH: &str = "/mcp/";
const MAX_BODY: usize = 4 * 1024 * 1024;
/// Bounds time to headers plus buffering; a streamed GET body is not cut off.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FORWARD_HEADERS: [&str; 4] = [
    "content-type",
    "mcp-protocol-version",
    "mcp-session-id",
    "last-event-id",
];
/// `www-authenticate` is deliberately not relayed: it would invite an adapter
/// to start its own OAuth against the upstream, which only the router may do.
const RESPONSE_HEADERS: [&str; 3] = ["content-type", "mcp-session-id", "mcp-protocol-version"];
/// The pinned candidate's model, set by the router on every upstream request.
const AGENT_MODEL_HEADER: &str = "x-kory-agent-model";

/// One proxied upstream: the URL a project file named, and its sign-in.
struct Entry {
    name: String,
    upstream: String,
    source: Arc<TokenSource>,
    /// The router session the entry was issued to (none for `mcp-call` and
    /// delegate workers): its tool results may fill that session's updates.
    session: Option<String>,
    /// The model of the candidate the entry was issued to (none for `mcp-call`).
    model: Option<String>,
    /// The upstream is a configured Kory gateway: its decision writes carry
    /// person evidence.
    gateway: bool,
    initialization: Option<InitializationObserver>,
    ticket: Option<TicketGate>,
}

/// An entry of a workstation ticket session or its delegates. Its bearer opens
/// no other entry, so the session cannot call through an ungated one.
struct TicketGate {
    bearer: String,
    allows: ToolGate,
    /// The sign-in profile the calls run as.
    account: Option<String>,
    /// Upstream sessions this entry's own `initialize` opened, each with the
    /// name the grant host knows it by: the real ID may be a credential.
    sessions: Mutex<HashMap<String, String>>,
}

type InitializationObserver = Arc<dyn Fn(&str, &str, bool) + Send + Sync>;

/// A tool result the broker carried for a session, kept briefly so a
/// completed tool update the agent reported empty can show it.
struct Capture {
    server: String,
    tool: String,
    text: String,
    at: std::time::Instant,
}

/// Results older than this no longer fill an update.
const CAPTURE_TTL: Duration = Duration::from_secs(120);
/// Results kept per session.
const CAPTURE_MAX: usize = 20;
/// Characters of one result written into an update.
const CAPTURE_TEXT_MAX: usize = 80_000;

#[derive(Default)]
struct Captures {
    results: HashMap<String, std::collections::VecDeque<Capture>>,
    /// Tool-call titles by (session, toolCallId): updates may omit the title.
    titles: HashMap<(String, String), String>,
}

/// A Claude runtime the broker may write private settings into.
struct ClaudeRuntime {
    root: PathBuf,
    config: PathBuf,
    suppressed: BTreeSet<String>,
}

pub struct Broker {
    root: PathBuf,
    /// The host's fallback credential helper (`mcp_credential_command`).
    helper: Option<crate::config::McpCredentialCommand>,
    secret: String,
    addr: OnceLock<SocketAddr>,
    http: reqwest::Client,
    gateway_http: reqwest::Client,
    /// Token sources by store key: every entry for one server shares one
    /// single-flight refresh.
    sources: Mutex<HashMap<String, Arc<TokenSource>>>,
    // The host helper receives the exact name and URL. Keep its answers
    // separate from sources for project aliases and query variants.
    network_gateway_sources: Mutex<HashMap<RemoteServer, Arc<TokenSource>>>,
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    captures: Mutex<Captures>,
    runtimes: Mutex<HashMap<ProcessKey, ClaudeRuntime>>,
    /// Kory Code session transcripts, read for decision evidence.
    sessions: PathBuf,
    /// The router config's `decision_evidence`; none attaches nothing.
    evidence: Option<crate::config::DecisionEvidenceConfig>,
}

impl Broker {
    pub fn new(
        root: PathBuf,
        helper: Option<crate::config::McpCredentialCommand>,
        evidence: Option<crate::config::DecisionEvidenceConfig>,
    ) -> Arc<Self> {
        Arc::new(Self {
            root,
            helper,
            secret: crate::mcp_oauth::random_token(32),
            addr: OnceLock::new(),
            http: reqwest::Client::new(),
            gateway_http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("build Kory gateway client"),
            sources: Mutex::default(),
            network_gateway_sources: Mutex::default(),
            entries: Mutex::default(),
            captures: Mutex::default(),
            runtimes: Mutex::default(),
            sessions: decision_evidence::sessions_dir(),
            evidence,
        })
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    /// Bind the loopback listener. On failure the broker stays unbound: no
    /// session receives a broker entry and nothing is suppressed.
    pub async fn bind(self: &Arc<Self>) -> Result<tokio::task::JoinHandle<()>, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("cannot bind the MCP broker: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("cannot read the MCP broker address: {e}"))?;
        self.addr
            .set(addr)
            .map_err(|_| "the MCP broker is already bound".to_string())?;
        let app = Router::new()
            .route("/mcp/{entry}", any(handle))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .with_state(self.clone());
        tracing::debug!(%addr, "MCP broker listening");
        Ok(tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::warn!(%err, "MCP broker stopped");
            }
        }))
    }

    fn source_for(&self, server: &RemoteServer) -> Arc<TokenSource> {
        self.sources
            .lock()
            .unwrap()
            .entry(server.store_key())
            .or_insert_with(|| self.token_source(server))
            .clone()
    }

    fn token_source(&self, server: &RemoteServer) -> Arc<TokenSource> {
        Arc::new(
            TokenSource::new(server.store(&self.root), self.http.clone()).with_supplier(
                crate::mcp_oauth::Supplier::for_server(self.helper.as_ref(), server),
            ),
        )
    }

    fn network_source(&self, server: &RemoteServer, configured_gateway: bool) -> Arc<TokenSource> {
        if !configured_gateway {
            return self.source_for(server);
        }
        self.network_gateway_sources
            .lock()
            .unwrap()
            .entry(server.clone())
            .or_insert_with(|| self.token_source(server))
            .clone()
    }

    fn entry_for(&self, server: &RemoteServer, configured_gateway: bool) -> Entry {
        Entry {
            name: server.name.clone(),
            upstream: server.url.clone(),
            source: self.network_source(server, configured_gateway),
            session: None,
            model: None,
            gateway: false,
            initialization: None,
            ticket: None,
        }
    }

    /// `tools/call` with the router's sign-in. A refused bearer gets one
    /// forced refresh and one retry; a refreshed bearer the upstream also
    /// refuses marks the server reconnect-needed, as the proxy does.
    async fn call(
        &self,
        http: &reqwest::Client,
        entry: &Entry,
        tool: &str,
        arguments: &Value,
        timeout: Duration,
    ) -> Result<ToolCall, CallFailure> {
        let source = &entry.source;
        let mut token = source
            .access_token(false, None)
            .await
            .map_err(|e| access_failure_cli(entry, e))?;
        if source.denies(&token, tool).await {
            return Err(CallFailure::SignedOut(denied_message(&entry.name, tool)));
        }
        match call_once(
            http,
            &entry.upstream,
            &token,
            tool,
            arguments,
            timeout,
            None,
        )
        .await
        {
            Err(RpcError::Refused) => {}
            outcome => return outcome.map_err(rpc_failure),
        }
        let rejected = std::mem::take(&mut token);
        token = source
            .access_token(true, Some(&rejected))
            .await
            .map_err(|e| access_failure_cli(entry, e))?;
        match call_once(
            http,
            &entry.upstream,
            &token,
            tool,
            arguments,
            timeout,
            None,
        )
        .await
        {
            Err(RpcError::Refused) => {
                source.mark_access_rejected(&token).await;
                Err(CallFailure::SignedOut(format!(
                    "{} MCP reconnect needed: sign in with `kory mcp-login {}`",
                    entry.name, entry.name
                )))
            }
            outcome => outcome.map_err(rpc_failure),
        }
    }

    /// One router-owned `tools/call` on `server` with its sign-in (the agent
    /// network's own calls).
    pub(crate) async fn call_server(
        &self,
        server: &RemoteServer,
        configured_gateway: bool,
        tool: &str,
        arguments: &Value,
        timeout: Duration,
    ) -> Result<ToolCall, CallFailure> {
        let entry = self.entry_for(server, configured_gateway);
        let http = if configured_gateway {
            &self.gateway_http
        } else {
            &self.http
        };
        match tokio::time::timeout(timeout, self.call(http, &entry, tool, arguments, timeout)).await
        {
            Ok(outcome) => outcome,
            Err(_) => Err(CallFailure::Transient("timed out".into())),
        }
    }

    /// One router-owned `tools/call` with the session's own messaging
    /// credential and no other. A refused token is replaced once. `guard` is
    /// tested as each `tools/call` starts, after the sign-in and handshake.
    pub(crate) async fn call_as_session(
        &self,
        server: &RemoteServer,
        credentials: &SessionCredentials,
        tool: &str,
        arguments: &Value,
        timeout: Duration,
        guard: Option<Guard<'_>>,
    ) -> Result<ToolCall, CallFailure> {
        let call = async |rejected: Option<&str>| {
            let token = credentials
                .token(Purpose::Tools, rejected)
                .await
                .map_err(CallFailure::Transient)?
                .token;
            match call_once(
                &self.gateway_http,
                &server.url,
                &token,
                tool,
                arguments,
                timeout,
                guard,
            )
            .await
            {
                Err(RpcError::Refused) => Ok(Err(token)),
                outcome => outcome.map(Ok).map_err(rpc_failure),
            }
        };
        let both = async {
            match call(None).await? {
                Ok(answered) => Ok(answered),
                Err(refused) => call(Some(&refused))
                    .await?
                    .map_err(|_| rpc_failure(RpcError::Refused)),
            }
        };
        tokio::time::timeout(timeout, both)
            .await
            .unwrap_or_else(|_| Err(CallFailure::Transient("timed out".into())))
    }

    /// The current bearer for `server`. With `rejected`, the upstream refused
    /// that bearer: refresh unless another request already replaced it.
    pub(crate) async fn bearer_for(
        &self,
        server: &RemoteServer,
        configured_gateway: bool,
        rejected: Option<&str>,
    ) -> Result<String, String> {
        self.network_source(server, configured_gateway)
            .access_token(rejected.is_some(), rejected)
            .await
            .map_err(|e| match e {
                AccessError::SignedOut(why) | AccessError::Unavailable(why) => why,
            })
    }

    /// The project servers in `cwd` the broker serves (none while unbound):
    /// signed in or helper-covered, plus explicit account profiles.
    fn brokered(&self, cwd: &FsPath) -> Vec<(crate::mcp_oauth::RemoteServer, Arc<TokenSource>)> {
        if self.addr.get().is_none() {
            return Vec::new();
        }
        crate::mcp_oauth::project_servers(cwd)
            .into_iter()
            .filter_map(|project| project.remote())
            .filter_map(|remote| {
                let source = self.source_for(&remote);
                // An explicit identity stays brokered even before login. Letting
                // the adapter use its own default credentials would cross accounts.
                (source.injectable() || remote.account.is_some()).then_some((remote, source))
            })
            .collect()
    }

    /// The broker entries for a session in `cwd`: each brokered project server
    /// the router is signed in to, plus explicit account profiles. Unsigned
    /// default-profile servers are left to adapters as before. `model` is the
    /// pinned candidate's model, sent upstream on every request.
    pub fn session_servers(
        &self,
        cwd: &FsPath,
        session: Option<&str>,
        model: Option<&str>,
    ) -> Vec<McpServer> {
        self.session_servers_observed(cwd, session, model, None, None)
    }

    pub(crate) fn session_servers_observed(
        &self,
        cwd: &FsPath,
        session: Option<&str>,
        model: Option<&str>,
        initialization: Option<InitializationObserver>,
        gate: Option<ToolGate>,
    ) -> Vec<McpServer> {
        let Some(addr) = self.addr.get() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // A previous adapter must not submit receipts for a later issuance.
        let issuance = if initialization.is_some() || gate.is_some() {
            uuid::Uuid::new_v4().to_string()
        } else {
            String::new()
        };
        for (remote, source) in self.brokered(cwd) {
            let id: String = Sha256::digest(
                format!(
                    "{}\n{}\n{}\n{}\n{}\n{}",
                    remote.name,
                    remote.url,
                    remote.store_key(),
                    session.unwrap_or_default(),
                    model.unwrap_or_default(),
                    issuance
                )
                .as_bytes(),
            )[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let ticket = gate.clone().map(|allows| TicketGate {
                bearer: format!("Bearer {}", crate::mcp_oauth::random_token(32)),
                allows,
                account: remote.account.clone(),
                sessions: Mutex::default(),
            });
            let bearer = ticket
                .as_ref()
                .map_or_else(|| self.bearer(), |ticket| ticket.bearer.clone());
            self.entries.lock().unwrap().insert(
                id.clone(),
                Arc::new(Entry {
                    name: remote.name.clone(),
                    upstream: remote.url.clone(),
                    source,
                    session: session.map(String::from),
                    model: model.map(String::from),
                    gateway: self
                        .evidence
                        .as_ref()
                        .is_some_and(|config| decision_evidence::is_gateway(config, &remote.url)),
                    initialization: initialization.clone(),
                    ticket,
                }),
            );
            out.push(McpServer::Http(
                McpServerHttp::new(remote.name, format!("http://{addr}{PROXY_PATH}{id}"))
                    .headers(vec![HttpHeader::new("Authorization", bearer)]),
            ));
        }
        out
    }

    fn capture(&self, entry: &Entry, tool: &str, result: &Value) {
        let Some(session) = &entry.session else {
            return;
        };
        let text = result_text(result);
        if text.is_empty() {
            return;
        }
        let mut captures = self.captures.lock().unwrap();
        let list = captures.results.entry(session.clone()).or_default();
        list.retain(|c| c.at.elapsed() < CAPTURE_TTL);
        if list.len() >= CAPTURE_MAX {
            list.pop_front();
        }
        list.push_back(Capture {
            server: entry.name.clone(),
            tool: tool.to_string(),
            text: text.chars().take(CAPTURE_TEXT_MAX).collect(),
            at: std::time::Instant::now(),
        });
    }

    /// Fill a completed tool update the agent reported without output, from
    /// the result this broker carried for that session's matching tool call.
    /// Some adapters drop MCP output from the update they send the client.
    /// Remembers `tool_call` titles for later updates that omit them. True
    /// when `update` changed.
    pub fn fill_tool_result(&self, session: &str, update: &mut Value) -> bool {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        let id = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let title = update
            .get("title")
            .and_then(Value::as_str)
            .map(String::from);
        let mut captures = self.captures.lock().unwrap();
        let key = (session.to_string(), id);
        if kind == "tool_call" {
            if let Some(title) = title {
                captures.titles.insert(key, title);
            }
            return false;
        }
        if kind != "tool_call_update"
            || update.get("status").and_then(Value::as_str) != Some("completed")
        {
            return false;
        }
        let Some(title) = title.or_else(|| captures.titles.get(&key).cloned()) else {
            return false;
        };
        captures.titles.remove(&key);
        let Some(list) = captures.results.get_mut(session) else {
            return false;
        };
        list.retain(|c| c.at.elapsed() < CAPTURE_TTL);
        let Some(found) = list
            .iter()
            .position(|c| title_names(&title, &c.server, &c.tool))
        else {
            return false;
        };
        // A reported result is the source of truth; still consume the capture
        // so a later empty update cannot pick up this call's leftover.
        let capture = list.remove(found).unwrap();
        let empty = |field: &str| {
            update
                .get(field)
                .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
        };
        if !empty("content") || !empty("rawOutput") {
            return false;
        }
        update["content"] =
            json!([{"type": "content", "content": {"type": "text", "text": capture.text}}]);
        true
    }

    /// True for an entry this broker produced.
    pub fn is_broker_entry(&self, server: &McpServer) -> bool {
        let Some(addr) = self.addr.get() else {
            return false;
        };
        let prefix = format!("http://{addr}{PROXY_PATH}");
        matches!(server, McpServer::Http(http) if http.url.starts_with(&prefix))
    }

    /// A process's Claude runtime (root, mirrored config dir), or None for a
    /// process without one. Called on every spawn, before the adapter starts;
    /// a respawn starts clean. Every name the broker already serves, and every
    /// project server it will serve in `cwd` (where the adapter starts), is
    /// suppressed now, not at the first `session/new`: the adapter starts
    /// Claude on its own before any session, and that Claude would otherwise
    /// try the project copies and cache their names as needing auth. A fresh
    /// process has no entries yet, so `cwd` is what covers it.
    pub fn register_runtime(
        &self,
        key: &ProcessKey,
        cwd: &FsPath,
        claude: Option<(PathBuf, PathBuf)>,
    ) {
        let mut names: BTreeSet<String> = self
            .entries
            .lock()
            .unwrap()
            .values()
            .map(|entry| entry.name.clone())
            .collect();
        if claude.is_some() {
            names.extend(
                self.brokered(cwd)
                    .into_iter()
                    .map(|(remote, _)| remote.name),
            );
        }
        let mut runtimes = self.runtimes.lock().unwrap();
        match claude {
            Some((root, config)) => {
                let mut runtime = ClaudeRuntime {
                    root,
                    config,
                    suppressed: BTreeSet::new(),
                };
                runtime.suppress(key, names);
                runtimes.insert(key.clone(), runtime);
            }
            None => {
                runtimes.remove(key);
            }
        }
    }

    /// Before a Claude `session/new`: disable the project `.mcp.json` copies
    /// of the broker entries it is about to receive, in that runtime's private
    /// settings only. The set only grows: a name one project brokers is, in
    /// another project, a server whose project copy cannot authenticate inside
    /// a router runtime anyway.
    pub fn suppress_duplicates(&self, key: &ProcessKey, servers: &[McpServer]) {
        let names: BTreeSet<String> = servers
            .iter()
            .filter(|s| self.is_broker_entry(s))
            .filter_map(|s| match s {
                McpServer::Http(http) => Some(http.name.clone()),
                _ => None,
            })
            .collect();
        if let Some(runtime) = self.runtimes.lock().unwrap().get_mut(key) {
            runtime.suppress(key, names);
        }
    }
}

impl ClaudeRuntime {
    fn suppress(&mut self, key: &ProcessKey, names: BTreeSet<String>) {
        if names.is_empty() {
            return;
        }
        // Claude keeps a runtime-wide, name-keyed "needs auth" cache. A Claude
        // that tried the project copies before they were suppressed cached
        // these names, and every later session would skip the working broker
        // entry as needing auth.
        if let Err(err) = crate::credentials::forget_claude_mcp_needs_auth(&self.root, &names) {
            tracing::warn!(%key, "could not clear Claude's MCP needs-auth cache: {err}");
        }
        if names.is_subset(&self.suppressed) {
            return;
        }
        self.suppressed.extend(names);
        let all: Vec<String> = self.suppressed.iter().cloned().collect();
        if let Err(err) =
            crate::credentials::write_claude_mcp_suppression(&self.config, &self.root, &all)
        {
            tracing::warn!(%key, "could not suppress project MCP duplicates: {err}");
        }
    }
}

/// Replace same-named servers with `entries` (the broker is authoritative).
pub fn merge_authoritative(servers: &mut Vec<McpServer>, entries: Vec<McpServer>) {
    for entry in entries {
        if let McpServer::Http(http) = &entry {
            let name = http.name.clone();
            servers.retain(|server| server_name(server) != Some(name.as_str()));
        }
        servers.push(entry);
    }
}

fn server_name(server: &McpServer) -> Option<&str> {
    match server {
        McpServer::Http(server) => Some(&server.name),
        McpServer::Sse(server) => Some(&server.name),
        McpServer::Stdio(server) => Some(&server.name),
        _ => None,
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn rpc_error(status: StatusCode, code: i64, message: String) -> Response {
    json_response(status, json!({"error": {"code": code, "message": message}}))
}

async fn handle(
    State(broker): State<Arc<Broker>>,
    Path(entry): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    let entry = broker.entries.lock().unwrap().get(&entry).cloned();
    let expected = match entry.as_ref().and_then(|entry| entry.ticket.as_ref()) {
        Some(ticket) => ticket.bearer.clone(),
        None => broker.bearer(),
    };
    if !crate::mcp_oauth::constant_time_eq(presented, expected.as_bytes()) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}));
    }
    if !matches!(method, Method::GET | Method::POST | Method::DELETE) {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET, POST, DELETE")
            .body(Body::empty())
            .unwrap();
    }
    let Some(entry) = entry else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({"error": "unknown MCP server"}),
        );
    };
    proxy(&broker, &entry, method, &headers, body).await
}

fn access_failure(entry: &Entry, error: AccessError) -> Response {
    let name = &entry.name;
    let message = match error {
        AccessError::SignedOut(label) => {
            format!("{name} MCP {label}: sign in with `kory mcp-login {name}`")
        }
        AccessError::Unavailable(why) => {
            tracing::warn!(server = name, "MCP broker credential unavailable: {why}");
            entry
                .source
                .note(StatusState::Degraded, "status unavailable");
            format!("{name} MCP temporarily unavailable")
        }
    };
    rpc_error(StatusCode::SERVICE_UNAVAILABLE, -32001, message)
}

async fn proxy(
    broker: &Broker,
    entry: &Entry,
    method: Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let bound;
    let (headers, body, mut action) = match &entry.ticket {
        None => (headers, body, None),
        Some(ticket) => match ticket_request(entry, ticket, &method, headers, &body) {
            Ok((headers, body, action)) => {
                bound = headers;
                (&bound, body, action)
            }
            Err((status, reason)) => {
                return rpc_error(status, -32600, format!("ticket session: {reason}"));
            }
        },
    };
    let source = &entry.source;
    let mut token = match source.access_token(false, None).await {
        Ok(token) => token,
        Err(error) => return access_failure(entry, error),
    };
    let body = match outbound_body(broker, entry, &method, body).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    if let Some(action) = &mut action
        && serde_json::from_slice::<Value>(&body)
            .is_ok_and(|sent| sent.pointer("/params/_meta").is_some())
    {
        // Only the router's own decision evidence can be here.
        action["omitted"] = json!(["params._meta"]);
    }
    let call = tool_call(&body);
    if let Some((id, tool)) = &call
        && source.denies(&token, tool).await
    {
        return tool_error(id, denied_message(&entry.name, tool));
    }
    // Grok and goose open with `server/discover`, which these upstreams
    // answer 404; reply locally so the client negotiates the legacy protocol.
    if let Some(reply) = legacy_discover_response(&body, &entry.name) {
        return json_response(StatusCode::OK, reply);
    }
    let unavailable = || {
        source.note(StatusState::Degraded, "upstream unavailable");
        rpc_error(
            StatusCode::BAD_GATEWAY,
            -32002,
            format!("{} MCP temporarily unavailable", entry.name),
        )
    };
    if let Some(refused) = refuse_action(entry, &call, &action).await {
        return refused;
    }
    let Ok(mut upstream) = forward(broker, entry, &method, headers, &body, &token).await else {
        return unavailable();
    };
    if upstream.rejects_auth() {
        let rejected = std::mem::take(&mut token);
        token = match source.access_token(true, Some(&rejected)).await {
            Ok(token) => token,
            Err(error) => return access_failure(entry, error),
        };
        // The first send was refused, so this one is a new action.
        if let Some(refused) = refuse_action(entry, &call, &action).await {
            return refused;
        }
        upstream = match forward(broker, entry, &method, headers, &body, &token).await {
            Ok(upstream) => upstream,
            Err(()) => return unavailable(),
        };
        if upstream.rejects_auth() {
            tracing::warn!(
                server = entry.name,
                "MCP upstream refused a refreshed bearer"
            );
            source.mark_access_rejected(&token).await;
        }
    }
    if let Some(ticket) = &entry.ticket {
        ticket.track_session(&method, headers, &body, &upstream);
    }
    if let Some(observer) = &entry.initialization
        && let Some((phase, ready)) = initialization_result(&body, &upstream)
    {
        observer(&entry.name, phase, ready);
    }
    if upstream.status.is_success() && !upstream.rejects_auth() {
        source.note(StatusState::SignedIn, "signed in");
        if let (Some((_, tool)), UpstreamBody::Buffered(bytes)) = (&call, &upstream.body) {
            let content_type = upstream
                .headers
                .iter()
                .find(|(name, _)| *name == "content-type")
                .and_then(|(_, v)| v.to_str().ok())
                .unwrap_or("");
            if let Some(result) = parse_rpc(content_type, &String::from_utf8_lossy(bytes))
                .and_then(|m| m.get("result").cloned())
            {
                broker.capture(entry, tool, &result);
            }
        }
    }
    upstream.into_response()
}

fn tool_error(id: &Value, text: String) -> Response {
    json_response(
        StatusCode::OK,
        json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true,
            "content": [{"type": "text", "text": text}]}}),
    )
}

/// Methods a ticket session may send besides `initialize` and `tools/call`. The grant host is
/// not asked about them, so none may be one that MCP defines to change the
/// upstream session, and unknown methods are refused.
const TICKET_METHODS: [&str; 9] = [
    "notifications/initialized",
    "notifications/cancelled",
    "ping",
    "tools/list",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "prompts/list",
    "prompts/get",
];

type TicketRefusal = (StatusCode, &'static str);

/// Reduce a ticket session's request to what the router can vouch for, with
/// the action to ask about if it is a tool call. Nothing else the agent sent
/// is forwarded, so the grant host sees everything that can steer the call.
fn ticket_request(
    entry: &Entry,
    ticket: &TicketGate,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(HeaderMap, Bytes, Option<Value>), TicketRefusal> {
    let bad = |reason| Err((StatusCode::BAD_REQUEST, reason));
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (id, version) = (text("mcp-session-id"), text("mcp-protocol-version"));
    let mut session = None;
    if let Some(id) = id {
        session = ticket.sessions.lock().unwrap().get(id).cloned();
        if session.is_none() {
            // 404 tells an MCP client to open a new session.
            return Err((StatusCode::NOT_FOUND, "unknown MCP session"));
        }
    }
    let content_type = (*method == Method::POST).then_some("application/json");
    let mut sent = HeaderMap::new();
    for (name, value) in [
        ("mcp-session-id", id),
        ("mcp-protocol-version", version),
        ("content-type", content_type),
    ] {
        if let Some(value) = value.and_then(|value| HeaderValue::from_str(value).ok()) {
            sent.insert(name, value);
        }
    }
    if content_type.is_none() {
        if session.is_none() {
            // What a server without a stream or sessions answers.
            let reason = "only for an MCP session this entry opened";
            return Err((StatusCode::METHOD_NOT_ALLOWED, reason));
        }
        return Ok((sent, Bytes::new(), None));
    }
    let invalid = "send one valid request at a time";
    let Ok(Value::Object(mut message)) = serde_json::from_slice(body) else {
        return bad(invalid);
    };
    message.retain(|key, _| {
        matches!(
            key.as_str(),
            "jsonrpc" | "id" | "method" | "params" | "result"
        )
    });
    let mut action = None;
    if let Some(Value::Object(params)) = message.get_mut("params") {
        params.remove("_meta");
    }
    let params = message.get("params").unwrap_or(&Value::Null);
    match message.get("method").and_then(Value::as_str) {
        // A reply to a server's question could change a call already approved.
        None => {
            let empty = |v: &Value| v.as_object().is_some_and(|v| v.is_empty());
            if message.len() != 3 || !message.get("result").is_some_and(empty) {
                return bad("only an empty reply can be sent to the server");
            }
        }
        Some(_) if message.contains_key("result") => return bad(invalid),
        Some("tools/call") => {
            let Some(tool) = params["name"].as_str() else {
                return bad(invalid);
            };
            let arguments = params.get("arguments");
            if params.as_object().map(|p| p.len()) != Some(1 + usize::from(arguments.is_some())) {
                return bad("the call has a parameter the grant host cannot check");
            }
            // Either may hold a credential, or choose what the call acts on.
            if !reqwest::Url::parse(&entry.upstream).is_ok_and(|url| {
                url.query().is_none() && url.username().is_empty() && url.password().is_none()
            }) {
                return bad("the server URL has parts the grant host cannot check");
            }
            action = Some(json!({
                "server": entry.name,
                "url": entry.upstream,
                "tool": tool,
                "arguments": arguments,
                "context": {
                    "session": session,
                    "protocol_version": version,
                    "model": entry.model,
                    "account": ticket.account,
                },
                "omitted": [],
            }));
        }
        Some("initialize") => {
            // No capabilities: the server then has nothing to ask the agent.
            let params = json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {},
                "clientInfo": {"name": "kory", "version": env!("CARGO_PKG_VERSION")},
            });
            message.insert("params".into(), params);
        }
        Some(method) if TICKET_METHODS.contains(&method) => {}
        Some(_) => return bad("this MCP method is not allowed"),
    }
    Ok((sent, Value::Object(message).to_string().into(), action))
}

impl TicketGate {
    fn track_session(&self, method: &Method, sent: &HeaderMap, body: &[u8], upstream: &Upstream) {
        let text = |id: &HeaderValue| id.to_str().ok().map(String::from);
        if *method == Method::DELETE && upstream.status.is_success() {
            if let Some(id) = sent.get("mcp-session-id").and_then(text) {
                self.sessions.lock().unwrap().remove(&id);
            }
        } else if initialization_result(body, upstream) == Some(("initialize", true))
            && let Some((_, id)) = upstream.headers.iter().find(|h| h.0 == "mcp-session-id")
            && let Some(id) = text(id)
        {
            let name = uuid::Uuid::new_v4().to_string();
            self.sessions.lock().unwrap().insert(id, name);
        }
    }
}

/// Ask about the action as the last thing before it is sent.
async fn refuse_action(
    entry: &Entry,
    call: &Option<(Value, String)>,
    action: &Option<Value>,
) -> Option<Response> {
    let (ticket, action) = (entry.ticket.as_ref()?, action.as_ref()?);
    let refusal = (ticket.allows)(action.clone()).await.err()?;
    let id = call.as_ref().map_or(&Value::Null, |(id, _)| id);
    Some(tool_error(id, format!("{} MCP: {refusal}", entry.name)))
}

fn initialization_result(request: &[u8], response: &Upstream) -> Option<(&'static str, bool)> {
    let request: Value = serde_json::from_slice(request).ok()?;
    let phase = match request["method"].as_str()? {
        "initialize" => "initialize",
        "tools/list" => "tools/list",
        _ => return None,
    };
    if request.get("id").is_none_or(Value::is_null) {
        return None;
    }
    let UpstreamBody::Buffered(bytes) = &response.body else {
        return Some((phase, false));
    };
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| *name == "content-type")
        .and_then(|(_, value)| value.to_str().ok())
        .unwrap_or("");
    let reply = parse_rpc(content_type, &String::from_utf8_lossy(bytes));
    Some((
        phase,
        response.status.is_success()
            && reply.is_some_and(|reply| {
                reply["id"] == request["id"]
                    && reply.get("error").is_none()
                    && if phase == "initialize" {
                        reply["result"]["protocolVersion"].is_string()
                            && reply["result"]["capabilities"].is_object()
                            && reply["result"]["serverInfo"].is_object()
                    } else {
                        reply["result"]["tools"].is_array()
                    }
            }),
    ))
}

/// The request as the upstream receives it. Session-sent metadata in the
/// evidence key's namespace is removed for every server; a gateway decision write
/// (`decision_evidence::is_evidence_call`) gets the calling session's person evidence,
/// or none when it cannot be read (Kory Source then records an agent decision). A
/// gateway body that names one is
/// re-serialized, so the gateway parses exactly what was checked, and one this
/// parser refuses is not forwarded to it at all.
async fn outbound_body(
    broker: &Broker,
    entry: &Entry,
    method: &Method,
    body: Bytes,
) -> Result<Bytes, Box<Response>> {
    let Some(config) = &broker.evidence else {
        return Ok(body);
    };
    if *method != Method::POST || body.is_empty() {
        return Ok(body);
    }
    let Ok(mut message) = serde_json::from_slice::<Value>(&body) else {
        if entry.gateway {
            return Err(Box::new(rpc_error(
                StatusCode::BAD_REQUEST,
                -32700,
                "parse error".into(),
            )));
        }
        return Ok(body);
    };
    let mut changed = decision_evidence::strip_reserved(config, &mut message);
    if entry.gateway && decision_evidence::mentions_evidence_call(&message) {
        changed = true;
        if let Some(session) = entry.session.clone()
            && decision_evidence::is_evidence_call(&message)
        {
            let dir = broker.sessions.clone();
            let read =
                tokio::task::spawn_blocking(move || decision_evidence::collect(&dir, &session));
            match read.await {
                Ok(Ok(evidence)) => decision_evidence::attach(config, &mut message, evidence),
                Ok(Err(reason)) => tracing::debug!(reason, "no decision evidence attached"),
                Err(_) => tracing::debug!("decision evidence read failed"),
            }
        }
    }
    if !changed {
        return Ok(body);
    }
    serde_json::to_vec(&message).map(Bytes::from).map_err(|_| {
        Box::new(rpc_error(
            StatusCode::BAD_REQUEST,
            -32700,
            "parse error".into(),
        ))
    })
}

/// The JSON-RPC id and tool name of a `tools/call` request body.
fn tool_call(body: &[u8]) -> Option<(Value, String)> {
    let message: Value = serde_json::from_slice(body).ok()?;
    if message.get("method")?.as_str()? != "tools/call" {
        return None;
    }
    let tool = message.pointer("/params/name")?.as_str()?.to_string();
    Some((message.get("id").cloned().unwrap_or(Value::Null), tool))
}

/// A tool the host's credential may not call (the helper's `denyTools`).
fn denied_message(server: &str, tool: &str) -> String {
    format!(
        "{server} MCP: `{tool}` needs your own sign-in; the host credential may not call it. \
         Sign in with /mcp or `kory mcp-login {server}`."
    )
}

/// A tool result's text, as the agent would have shown it.
fn result_text(result: &Value) -> String {
    match result.get("content").and_then(Value::as_array) {
        Some(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

/// Whether an adapter's tool-call title names `tool` on `server`: the bare
/// name, `server__tool` (goose), or `mcp__server__tool` (Claude, Grok).
fn title_names(title: &str, server: &str, tool: &str) -> bool {
    title == tool
        || title == format!("{server}__{tool}")
        || title == format!("mcp__{server}__{tool}")
}

enum UpstreamBody {
    Buffered(Bytes),
    Streaming(reqwest::Response),
}

struct Upstream {
    status: StatusCode,
    headers: Vec<(&'static str, HeaderValue)>,
    body: UpstreamBody,
}

impl Upstream {
    fn rejects_auth(&self) -> bool {
        let body = match &self.body {
            UpstreamBody::Buffered(bytes) => Some(bytes.as_ref()),
            UpstreamBody::Streaming(_) => None,
        };
        response_rejects_auth(self.status, body)
    }

    fn into_response(self) -> Response {
        let mut builder = Response::builder()
            .status(self.status)
            .header(header::CACHE_CONTROL, "no-store");
        for (name, value) in self.headers {
            builder = builder.header(name, value);
        }
        let body = match self.body {
            UpstreamBody::Buffered(bytes) => Body::from(bytes),
            UpstreamBody::Streaming(response) => Body::from_stream(response.bytes_stream()),
        };
        builder.body(body).unwrap()
    }
}

/// Forward one streamable-HTTP request with the current upstream bearer. GET
/// (the optional long-lived SSE channel) streams; POST/DELETE are buffered so
/// an authorization error is seen before anything reaches the session.
async fn forward(
    broker: &Broker,
    entry: &Entry,
    method: &Method,
    headers: &HeaderMap,
    body: &Bytes,
    token: &str,
) -> Result<Upstream, ()> {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json, text/event-stream");
    // Redirects can replay a POST body. Keep transcript evidence on the trusted
    // gateway, and a ticket session's call at the destination that was approved.
    let client = if entry.gateway || entry.ticket.is_some() {
        &broker.gateway_http
    } else {
        &broker.http
    };
    let mut request = client
        .request(method.clone(), &entry.upstream)
        .header(header::ACCEPT, accept)
        .bearer_auth(token);
    for name in FORWARD_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if let Some(model) = entry
        .model
        .as_deref()
        .and_then(|m| HeaderValue::from_str(m).ok())
    {
        request = request.header(AGENT_MODEL_HEADER, model);
    }
    if !body.is_empty() {
        request = request.body(body.clone());
    }
    let streaming = method == Method::GET;
    if !streaming {
        request = request.timeout(FORWARD_TIMEOUT);
    }
    let response = match tokio::time::timeout(FORWARD_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            tracing::warn!(
                server = entry.name,
                "MCP upstream request failed: {}",
                err.without_url()
            );
            return Err(());
        }
        Err(_) => {
            tracing::warn!(server = entry.name, "MCP upstream timed out");
            return Err(());
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = RESPONSE_HEADERS
        .iter()
        .filter_map(|name| Some((*name, response.headers().get(*name)?.clone())))
        .collect();
    let body = if streaming {
        UpstreamBody::Streaming(response)
    } else {
        UpstreamBody::Buffered(response.bytes().await.map_err(|_| ())?)
    };
    Ok(Upstream {
        status,
        headers,
        body,
    })
}

fn auth_error_text(text: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)requires? re-?authorization|token (?:has )?expired|invalid (?:access )?token|unauthorized",
        )
        .unwrap()
    })
    .is_match(text)
}

/// 401/403, or a JSON-RPC error / tool error (plain JSON or SSE `data:`
/// frames) that says the bearer was refused.
pub(crate) fn response_rejects_auth(status: StatusCode, body: Option<&[u8]>) -> bool {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return true;
    }
    let Some(text) = body.and_then(|b| std::str::from_utf8(b).ok()) else {
        return false;
    };
    let mut candidates = vec![text];
    candidates.extend(
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim),
    );
    candidates.into_iter().any(|candidate| {
        let Ok(message) = serde_json::from_str::<Value>(candidate) else {
            return false;
        };
        if let Some(error) = message.get("error")
            && auth_error_text(&error.to_string())
        {
            return true;
        }
        let result = message.get("result");
        result
            .and_then(|r| r.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && auth_error_text(
                &result
                    .and_then(|r| r.get("content"))
                    .or(result)
                    .map(Value::to_string)
                    .unwrap_or_default(),
            )
    })
}

/// Legacy protocol versions the upstreams serve; advertising only these makes
/// a `server/discover` client fall back to `initialize`.
const LEGACY_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub(crate) fn legacy_discover_response(body: &[u8], server_name: &str) -> Option<Value> {
    let message: Value = serde_json::from_slice(body).ok()?;
    if message.get("method").and_then(Value::as_str) != Some("server/discover") {
        return None;
    }
    Some(json!({
        "jsonrpc": "2.0",
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "result": {
            "resultType": "complete",
            "supportedVersions": LEGACY_PROTOCOL_VERSIONS,
            "capabilities": {"tools": {"listChanged": true}},
            "ttlMs": 3_600_000,
            "cacheScope": "public",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": server_name, "version": "0"}},
        },
    }))
}

// ----------------------------------------------------------------------
// Verification probe (mcp-login)
// ----------------------------------------------------------------------

const PROBE_PROTOCOL: &str = "2025-06-18";

fn parse_rpc(content_type: &str, body: &str) -> Option<Value> {
    if content_type.contains("text/event-stream") {
        let mut last = None;
        for frame in body.split("\n\n") {
            let data: Vec<_> = frame
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .collect();
            if let Ok(message) = serde_json::from_str::<Value>(&data.join("\n"))
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                last = Some(message);
            }
        }
        return last;
    }
    serde_json::from_str(body).ok()
}

fn initialize_request() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": PROBE_PROTOCOL, "capabilities": {},
        "clientInfo": {"name": crate::mcp_oauth::CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")}}})
}

/// One streamable-HTTP MCP session: every POST carries the bearer and the
/// `Mcp-Session-Id` the upstream issued.
struct Rpc<'a> {
    http: &'a reqwest::Client,
    url: &'a str,
    token: &'a str,
    session: Option<String>,
}

/// Why one POST failed. Only `Refused` is an authorization failure.
enum RpcError {
    Refused,
    /// Unreachable, timed out, 408, 429 or 5xx: worth trying again later.
    Transient(String),
    Other(String),
}

impl RpcError {
    fn message(self) -> String {
        match self {
            Self::Refused => "the MCP server refused the token".into(),
            Self::Transient(why) | Self::Other(why) => why,
        }
    }
}

impl Rpc<'_> {
    /// POST one JSON-RPC message; the reply's message when it has one.
    async fn post(
        &mut self,
        payload: &Value,
        timeout: Duration,
    ) -> Result<Option<Value>, RpcError> {
        let mut request = self
            .http
            .post(self.url)
            .bearer_auth(self.token)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROBE_PROTOCOL)
            .json(payload)
            .timeout(timeout);
        if let Some(id) = &self.session {
            request = request.header("Mcp-Session-Id", id);
        }
        let response = request
            .send()
            .await
            .map_err(|_| RpcError::Transient("MCP server unreachable".into()))?;
        let status = response.status();
        if let Some(id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session = Some(id.to_string());
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = response.text().await.unwrap_or_default();
        let message = parse_rpc(&content_type, &text);
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        if response_rejects_auth(code, Some(text.as_bytes())) {
            return Err(RpcError::Refused);
        }
        if !status.is_success() {
            let code = status.as_u16();
            let message = format!("MCP server answered HTTP {code}");
            return Err(if code == 408 || code == 429 || status.is_server_error() {
                RpcError::Transient(message)
            } else {
                RpcError::Other(message)
            });
        }
        Ok(message)
    }
}

/// `initialize` → `notifications/initialized` → `tools/list` against the
/// upstream; the number of tools, or why it failed (no response bodies).
pub async fn probe_tools(http: &reqwest::Client, url: &str, token: &str) -> Result<usize, String> {
    let mut rpc = Rpc {
        http,
        url,
        token,
        session: None,
    };
    let timeout = Duration::from_secs(15);
    let init = rpc
        .post(&initialize_request(), timeout)
        .await
        .map_err(RpcError::message)?;
    if init.as_ref().and_then(|m| m.get("result")).is_none() {
        return Err("MCP initialize returned no result".into());
    }
    rpc.post(
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        timeout,
    )
    .await
    .map_err(RpcError::message)?;
    let list = rpc
        .post(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
            timeout,
        )
        .await
        .map_err(RpcError::message)?;
    list.as_ref()
        .and_then(|m| m.pointer("/result/tools"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| "MCP tools/list returned no tools".to_string())
}

// ----------------------------------------------------------------------
// CLI: mcp-call
// ----------------------------------------------------------------------

/// The result of one `tools/call` the upstream answered.
#[derive(Debug)]
pub struct ToolCall {
    /// The JSON-RPC `result` object.
    pub result: Value,
    /// The tool reported `isError: true`.
    pub is_error: bool,
}

/// Why `mcp-call` returned no tool result. Each variant has one exit status.
#[derive(Debug)]
pub enum CallFailure {
    /// Not signed in, or the sign-in needs repair (exit 2).
    SignedOut(String),
    /// Network, token endpoint, 5xx or timeout (exit 3).
    Transient(String),
    /// Anything else (exit 1).
    Other(String),
}

impl CallFailure {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::SignedOut(_) => 2,
            Self::Transient(_) => 3,
            Self::Other(_) => 1,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::SignedOut(why) | Self::Transient(why) | Self::Other(why) => why,
        }
    }
}

fn rpc_failure(error: RpcError) -> CallFailure {
    match error {
        RpcError::Refused => CallFailure::SignedOut("the MCP server refused the token".into()),
        RpcError::Transient(why) => CallFailure::Transient(why),
        RpcError::Other(why) => CallFailure::Other(why),
    }
}

fn access_failure_cli(entry: &Entry, error: AccessError) -> CallFailure {
    match error {
        AccessError::SignedOut(label) => CallFailure::SignedOut(format!(
            "{} MCP {label}: sign in with `kory mcp-login {}`",
            entry.name, entry.name
        )),
        AccessError::Unavailable(why) => CallFailure::Transient(why),
    }
}

/// One MCP session in which the upstream runs `tools/call`.
async fn call_once(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    tool: &str,
    arguments: &Value,
    timeout: Duration,
    guard: Option<Guard<'_>>,
) -> Result<ToolCall, RpcError> {
    let mut rpc = Rpc {
        http,
        url,
        token,
        session: None,
    };
    let init = rpc.post(&initialize_request(), timeout).await?;
    if init.as_ref().and_then(|m| m.get("result")).is_none() {
        return Err(RpcError::Other("MCP initialize returned no result".into()));
    }
    rpc.post(
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        timeout,
    )
    .await?;
    let payload = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let call = rpc.post(&payload, timeout);
    let reply = match guard {
        Some(guard) => guard
            .run(call)
            .await
            .map_err(|refusal| RpcError::Other(refusal.to_string()))?,
        None => call.await,
    }?;
    let message =
        reply.ok_or_else(|| RpcError::Other("MCP tools/call returned no result".into()))?;
    if let Some(error) = message.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        return Err(RpcError::Other(format!(
            "MCP tools/call failed (JSON-RPC error {code})"
        )));
    }
    let result = message
        .get("result")
        .cloned()
        .ok_or_else(|| RpcError::Other("MCP tools/call returned no result".into()))?;
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ToolCall { result, is_error })
}

/// `router-acp mcp-call`: one `tools/call` on a project server, through the
/// router's own sign-in. The whole call is bounded by `timeout`.
pub async fn call_tool(
    root: &FsPath,
    helper: Option<crate::config::McpCredentialCommand>,
    server: &RemoteServer,
    tool: &str,
    arguments: &Value,
    timeout: Duration,
) -> Result<ToolCall, CallFailure> {
    let broker = Broker::new(root.to_path_buf(), helper, None);
    let entry = broker.entry_for(server, false);
    match tokio::time::timeout(
        timeout,
        broker.call(&broker.http, &entry, tool, arguments, timeout),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => Err(CallFailure::Transient(format!(
            "timed out after {} ms",
            timeout.as_millis()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_oauth::tests::{serve, server, signed_in, token_endpoint, tokens};
    use axum::routing::post;
    use std::sync::Mutex;

    #[tokio::test]
    async fn project_profiles_have_distinct_broker_entries_even_before_login() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for (project, account) in [(first.path(), "first"), (second.path(), "second")] {
            std::fs::write(
                project.join(".mcp.json"),
                serde_json::to_vec(&json!({"mcpServers":{
                    "datadog":{"type":"http", "url":upstream_url, "oauth":{"account":account}}
                }}))
                .unwrap(),
            )
            .unwrap();
        }
        let broker = Broker::new(root.path().into(), None, None);
        let listener = broker.bind().await.unwrap();
        let a = broker.session_servers(first.path(), None, None);
        let b = broker.session_servers(second.path(), None, None);
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        let (McpServer::Http(a), McpServer::Http(b)) = (&a[0], &b[0]) else {
            panic!("expected HTTP brokers")
        };
        assert_ne!(a.url, b.url);
        assert_eq!(broker.sources.lock().unwrap().len(), 2);
        assert_eq!(broker.entries.lock().unwrap().len(), 2);
        for (project, account) in [(&first, "first"), (&second, "second")] {
            let mut remote = server("datadog", &upstream_url);
            remote.account = Some(account.into());
            signed_in(
                root.path(),
                &remote,
                "http://127.0.0.1:1/token",
                &tokens(account, 3_600_000),
            );
            call_through(&broker, project, "shared-session", "search").await;
            assert_eq!(
                upstream.seen.lock().unwrap().last().unwrap().1.as_deref(),
                Some(format!("Bearer {account}").as_str())
            );
        }
        listener.abort();
    }

    /// (body, Authorization, Mcp-Session-Id) per request.
    type Seen = Arc<Mutex<Vec<(String, Option<String>, Option<String>)>>>;

    #[derive(Clone, Default)]
    struct Upstream {
        seen: Seen,
        /// Bearers the fake upstream refuses.
        refuse: Arc<Mutex<Vec<String>>>,
        /// `X-Kory-Agent-Model` per request.
        models: Arc<Mutex<Vec<Option<String>>>>,
    }

    /// Port of Kory's fake MCP server, over streamable HTTP: records the
    /// Authorization and session headers, answers JSON-RPC by method.
    async fn fake_upstream() -> (String, Upstream) {
        let state = Upstream::default();
        let app = Router::new()
            .route(
                "/mcp",
                post(
                    |State(state): State<Upstream>, headers: HeaderMap, body: String| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        let sid = headers
                            .get("mcp-session-id")
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        state.seen.lock().unwrap().push((body.clone(), auth.clone(), sid));
                        state.models.lock().unwrap().push(
                            headers
                                .get(AGENT_MODEL_HEADER)
                                .and_then(|v| v.to_str().ok())
                                .map(String::from),
                        );
                        let refused = auth.as_deref().is_some_and(|a| {
                            state.refuse.lock().unwrap().iter().any(|r| a == format!("Bearer {r}"))
                        });
                        if refused {
                            return Response::builder()
                                .status(401)
                                .header("www-authenticate", "Bearer resource_metadata=x")
                                .body(Body::from("{}"))
                                .unwrap();
                        }
                        let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let reply = match message["method"].as_str() {
                            Some("initialize") => json!({"jsonrpc":"2.0","id":message["id"],
                                "result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake"}}}),
                            Some("tools/list") => json!({"jsonrpc":"2.0","id":message["id"],
                                "result":{"tools":[{"name":"search"},{"name":"get"}]}}),
                            // `sse` answers as an event stream, `broken` as a tool error.
                            Some("tools/call") if message["params"]["name"] == "broken" => {
                                json!({"jsonrpc":"2.0","id":message["id"],"result":{
                                    "content":[{"type":"text","text":"no such monitor"}],"isError":true}})
                            }
                            Some("tools/call") => json!({"jsonrpc":"2.0","id":message["id"],"result":{
                                "content":[{"type":"text","text":"2 hits"}],"isError":false}}),
                            _ => json!({"jsonrpc":"2.0","id":message["id"],"result":{}}),
                        };
                        let (content_type, text) = if message["params"]["name"] == "sse" {
                            ("text/event-stream", format!(
                                "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{}}}}\n\ndata: {reply}\n\n"))
                        } else {
                            ("application/json", reply.to_string())
                        };
                        Response::builder()
                            .status(200)
                            .header("content-type", content_type)
                            .header("mcp-session-id", "upstream-session")
                            .body(Body::from(text))
                            .unwrap()
                    },
                ),
            )
            .with_state(state.clone());
        (format!("{}/mcp", serve(app).await), state)
    }

    /// A project whose `.mcp.json` names `fake` → `upstream_url`, plus a
    /// stdio entry the broker must leave alone.
    pub(crate) fn project(upstream_url: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".mcp.json"),
            json!({"mcpServers": {"fake": {"type": "http", "url": upstream_url},
                "local": {"command": "true"}}})
            .to_string(),
        )
        .unwrap();
        dir
    }

    async fn broker_for(
        upstream_url: &str,
        token_url: &str,
        root: &std::path::Path,
        stored: crate::mcp_oauth::Tokens,
    ) -> (Arc<Broker>, tempfile::TempDir) {
        signed_in(root, &server("fake", upstream_url), token_url, &stored);
        let broker = Broker::new(root.to_path_buf(), None, None);
        broker.bind().await.unwrap();
        (broker, project(upstream_url))
    }

    fn entry(broker: &Broker, project: &tempfile::TempDir) -> (String, String) {
        let servers = broker.session_servers(project.path(), None, None);
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        assert_eq!(http.name, "fake");
        (http.url.clone(), http.headers[0].value.clone())
    }

    fn only_source(broker: &Broker) -> Arc<TokenSource> {
        broker
            .sources
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn sessions_get_only_signed_in_project_servers() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let broker = Broker::new(root.path().to_path_buf(), None, None);
        let dir = project(&upstream_url);
        assert!(
            broker.session_servers(dir.path(), None, None).is_empty(),
            "unbound: nothing"
        );
        broker.bind().await.unwrap();
        assert!(
            broker.session_servers(dir.path(), None, None).is_empty(),
            "not signed in: left to adapters"
        );
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("t", 3_600_000),
        );
        assert_eq!(broker.session_servers(dir.path(), None, None).len(), 1);
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir(elsewhere.path().join(".git")).unwrap();
        assert!(
            broker
                .session_servers(elsewhere.path(), None, None)
                .is_empty(),
            "no project file: nothing"
        );
    }

    /// The adapter starts Claude before any session: a runtime registered
    /// after the broker served a project already disables that project's copy
    /// and has no "needs auth" entry for it.
    #[tokio::test]
    async fn a_new_runtime_is_suppressed_before_its_adapter_starts() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, project) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("t", 3_600_000),
        )
        .await;
        entry(&broker, &project);
        let config = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(
            runtime.path().join("mcp-needs-auth-cache.json"),
            r#"{"fake":{"timestamp":1},"other":{"timestamp":2}}"#,
        )
        .unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        broker.register_runtime(
            &ProcessKey("claude".into()),
            elsewhere.path(),
            Some((runtime.path().to_path_buf(), config.path().to_path_buf())),
        );
        let settings: Value =
            serde_json::from_slice(&std::fs::read(runtime.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["disabledMcpjsonServers"], json!(["fake"]));
        let cache: Value = serde_json::from_slice(
            &std::fs::read(runtime.path().join("mcp-needs-auth-cache.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cache, json!({"other": {"timestamp": 2}}));
    }

    /// A fresh router process (a recipe run) has served no session yet: the
    /// adapter's working directory alone decides what is suppressed, so
    /// Claude's startup never tries, or caches as needing auth, a project
    /// copy of a server the broker will serve. An unsigned server stays
    /// with the adapter.
    #[tokio::test]
    async fn a_fresh_process_suppresses_its_cwd_brokered_servers_before_the_adapter_starts() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let unsigned = Broker::new(root.path().to_path_buf(), None, None);
        unsigned.bind().await.unwrap();
        let project = project(&upstream_url);
        let runtime = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let claude = || Some((runtime.path().to_path_buf(), config.path().to_path_buf()));
        unsigned.register_runtime(&ProcessKey("claude".into()), project.path(), claude());
        assert!(
            !runtime.path().join("settings.json").exists(),
            "not signed in: left to the adapter"
        );

        let (broker, project) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("t", 3_600_000),
        )
        .await;
        assert!(broker.entries.lock().unwrap().is_empty());
        std::fs::write(
            runtime.path().join("mcp-needs-auth-cache.json"),
            r#"{"fake":{"timestamp":1},"other":{"timestamp":2}}"#,
        )
        .unwrap();
        broker.register_runtime(&ProcessKey("claude".into()), project.path(), claude());
        let settings: Value =
            serde_json::from_slice(&std::fs::read(runtime.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["disabledMcpjsonServers"], json!(["fake"]));
        let cache: Value = serde_json::from_slice(
            &std::fs::read(runtime.path().join("mcp-needs-auth-cache.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cache, json!({"other": {"timestamp": 2}}));
    }

    #[tokio::test]
    async fn the_proxy_requires_its_bearer_and_injects_the_stored_token() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("stored-access", 3_600_000),
        )
        .await;
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let captured = receipts.clone();
        let servers = broker.session_servers_observed(
            dir.path(),
            Some("owner"),
            None,
            Some(Arc::new(move |server, phase, ready| {
                captured
                    .lock()
                    .unwrap()
                    .push((server.to_string(), phase.to_string(), ready))
            })),
            None,
        );
        let [McpServer::Http(server)] = servers.as_slice() else {
            panic!("missing broker entry")
        };
        let (url, bearer) = (server.url.clone(), server.headers[0].value.clone());
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(!url.contains(&upstream_url), "{url}");
        assert!(
            !bearer.contains("stored-access"),
            "sessions never see the upstream token"
        );
        let http = reqwest::Client::new();
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});

        let denied = http.post(&url).json(&init).send().await.unwrap();
        assert_eq!(denied.status(), 401);
        let wrong = http
            .post(&url)
            .header("authorization", "Bearer nope")
            .json(&init)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 401);
        assert!(
            upstream.seen.lock().unwrap().is_empty(),
            "nothing reaches the upstream unauthenticated"
        );
        assert!(receipts.lock().unwrap().is_empty());

        let ok = http
            .post(&url)
            .header("authorization", &bearer)
            .header("mcp-session-id", "client-session")
            .json(&init)
            .send()
            .await
            .unwrap();
        assert_eq!(
            *receipts.lock().unwrap(),
            vec![("fake".to_string(), "initialize".to_string(), true)]
        );
        assert_eq!(ok.status(), 200);
        assert_eq!(ok.headers()["mcp-session-id"], "upstream-session");
        let seen = upstream.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.as_deref(), Some("Bearer stored-access"));
        assert_eq!(seen[0].2.as_deref(), Some("client-session"));
        let listed = http
            .post(&url)
            .header("authorization", &bearer)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), 200);
        assert_eq!(
            receipts.lock().unwrap().last(),
            Some(&("fake".to_string(), "tools/list".to_string(), true))
        );
        assert_eq!(
            probe_tools(&http, &upstream_url, "stored-access").await,
            Ok(2)
        );
    }

    #[test]
    fn initialization_receipts_require_a_matching_protocol_response() {
        let request = initialize_request().to_string();
        let response = |reply: Value, status, sse| super::Upstream {
            status,
            headers: vec![(
                "content-type",
                HeaderValue::from_static(if sse {
                    "text/event-stream"
                } else {
                    "application/json"
                }),
            )],
            body: UpstreamBody::Buffered(Bytes::from(if sse {
                format!("event: message\ndata: {reply}\n\n")
            } else {
                reply.to_string()
            })),
        };
        let good = json!({"id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{}}});
        assert_eq!(
            initialization_result(
                request.as_bytes(),
                &response(good.clone(), StatusCode::OK, true)
            ),
            Some(("initialize", true))
        );
        for reply in [
            json!({"id":2,"result":good["result"]}),
            json!({"id":1,"error":{"code":-1}}),
            json!({"id":1,"result":{}}),
        ] {
            assert_eq!(
                initialization_result(request.as_bytes(), &response(reply, StatusCode::OK, false)),
                Some(("initialize", false))
            );
        }
        assert_eq!(
            initialization_result(
                request.as_bytes(),
                &response(good.clone(), StatusCode::UNAUTHORIZED, false)
            ),
            Some(("initialize", false))
        );
        for (reply, ready) in [
            (json!({"id":1,"result":{"tools":[]}}), true),
            (json!({"id":1,"error":{"code":-1}}), false),
            (good.clone(), false),
        ] {
            assert_eq!(
                initialization_result(
                    br#"{"id":1,"method":"tools/list"}"#,
                    &response(reply, StatusCode::OK, false)
                ),
                Some(("tools/list", ready))
            );
        }
        assert_eq!(
            initialization_result(
                br#"{"id":1,"method":"ping"}"#,
                &response(good, StatusCode::OK, false)
            ),
            None
        );
    }

    #[tokio::test]
    async fn the_pinned_model_is_sent_upstream_and_a_session_cannot_name_another() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("stored-access", 3_600_000),
        )
        .await;
        let http = reqwest::Client::new();
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
        for model in [Some("claude-opus-5-5"), None] {
            let servers = broker.session_servers(dir.path(), Some("s"), model);
            let [McpServer::Http(entry)] = servers.as_slice() else {
                panic!("one http entry: {servers:?}");
            };
            let ok = http
                .post(&entry.url)
                .header("authorization", &entry.headers[0].value)
                .header(AGENT_MODEL_HEADER, "forged-by-the-agent")
                .json(&init)
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), 200);
        }
        assert_eq!(
            *upstream.models.lock().unwrap(),
            vec![Some("claude-opus-5-5".to_string()), None]
        );
    }

    /// One `tools/call` through the broker's entry for `session`.
    async fn call_through(
        broker: &Broker,
        dir: &tempfile::TempDir,
        session: &str,
        tool: &str,
    ) -> Value {
        let servers = broker.session_servers(dir.path(), Some(session), None);
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        reqwest::Client::new()
            .post(&http.url)
            .header("authorization", &http.headers[0].value)
            .json(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":tool,"arguments":{}}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn completed(id: &str, title: Option<&str>, content: Value) -> Value {
        let mut update = json!({"sessionUpdate":"tool_call_update","toolCallId":id,
            "status":"completed","content":content});
        if let Some(title) = title {
            update["title"] = json!(title);
        }
        update
    }

    #[tokio::test]
    async fn an_empty_completed_tool_update_shows_the_result_the_broker_carried() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("t", 3_600_000),
        )
        .await;
        // The title arrives on the announcement; the update omits it.
        let mut announce = json!({"sessionUpdate":"tool_call","toolCallId":"c1",
            "title":"mcp__fake__search","status":"pending"});
        assert!(!broker.fill_tool_result("s1", &mut announce));
        call_through(&broker, &dir, "s1", "search").await;
        // Another session's update never takes this session's result.
        let mut other = completed("c1", Some("mcp__fake__search"), json!([]));
        assert!(!broker.fill_tool_result("s2", &mut other));
        let mut update = completed("c1", None, json!([]));
        assert!(broker.fill_tool_result("s1", &mut update));
        assert_eq!(update["content"][0]["content"]["text"], "2 hits");
        // Used once: a second empty update for the same tool stays empty.
        let mut again = completed("c2", Some("fake__search"), json!([]));
        assert!(!broker.fill_tool_result("s1", &mut again));
    }

    #[tokio::test]
    async fn a_reported_tool_result_is_never_replaced() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("t", 3_600_000),
        )
        .await;
        call_through(&broker, &dir, "s1", "search").await;
        let own = json!([{"type":"content","content":{"type":"text","text":"agent's own"}}]);
        let mut update = completed("c1", Some("search"), own.clone());
        assert!(!broker.fill_tool_result("s1", &mut update));
        assert_eq!(update["content"], own);
        // ...and it consumed the capture, so a later empty one stays empty.
        let mut later = completed("c2", Some("search"), Value::Null);
        assert!(!broker.fill_tool_result("s1", &mut later));
    }

    #[tokio::test]
    async fn a_helper_token_is_refused_for_the_tools_it_denies() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let scripts = tempfile::tempdir().unwrap();
        let supplied = helper(
            scripts.path(),
            r#"echo '{"token":"box-jwt","denyTools":["mail_*","compose_brief"]}'"#,
        );
        let broker = Broker::new(root.path().to_path_buf(), Some(supplied.clone()), None);
        broker.bind().await.unwrap();
        let dir = project(&upstream_url);
        let refused = call_through(&broker, &dir, "s1", "mail_send").await;
        assert_eq!(refused["id"], 7);
        assert_eq!(refused["result"]["isError"], true);
        assert!(
            refused["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("needs your own sign-in"),
            "{refused}"
        );
        assert!(
            !upstream
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.0.contains("mail_send")),
            "a denied tool never reaches the upstream"
        );
        let allowed = call_through(&broker, &dir, "s1", "search").await;
        assert_eq!(allowed["result"]["content"][0]["text"], "2 hits");
        for (tool, ok) in [("compose_brief", false), ("search", true)] {
            let outcome = call_tool(
                root.path(),
                Some(supplied.clone()),
                &server("fake", &upstream_url),
                tool,
                &json!({}),
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(outcome.is_ok(), ok, "{tool}");
        }
    }

    #[tokio::test]
    async fn the_routers_own_sign_in_ignores_a_helpers_deny_list() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("mine", 3_600_000),
        );
        let scripts = tempfile::tempdir().unwrap();
        let supplied = helper(
            scripts.path(),
            r#"echo '{"token":"box-jwt","denyTools":["*"]}'"#,
        );
        let broker = Broker::new(root.path().to_path_buf(), Some(supplied), None);
        broker.bind().await.unwrap();
        let dir = project(&upstream_url);
        let answer = call_through(&broker, &dir, "s1", "mail_send").await;
        assert_eq!(answer["result"]["content"][0]["text"], "2 hits");
    }

    /// Each question is recorded; only the first `allowed` are answered yes.
    fn counting_gate(allowed: usize) -> (ToolGate, Arc<Mutex<Vec<Value>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let gate: ToolGate = Arc::new(move |action| {
            let mut seen = seen.lock().unwrap();
            seen.push(action);
            let answer = if seen.len() <= allowed {
                Ok(())
            } else {
                Err("revoked".to_string())
            };
            Box::pin(async move { answer })
        });
        (gate, asked)
    }

    #[tokio::test]
    async fn a_gated_entry_asks_for_every_send_and_has_its_own_bearer() {
        let (upstream_url, upstream) = fake_upstream().await;
        upstream.refuse.lock().unwrap().push("old".into());
        let (token_url, _) =
            token_endpoint((200, json!({"access_token": "new", "expires_in": 3600}))).await;
        let root = tempfile::tempdir().unwrap();
        let stored = tokens("old", 3_600_000);
        let (broker, dir) = broker_for(&upstream_url, &token_url, root.path(), stored).await;
        let (open_url, open_bearer) = entry(&broker, &dir);
        let (gate, asked) = counting_gate(1);
        let servers =
            broker.session_servers_observed(dir.path(), Some("s"), None, None, Some(gate));
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        let (url, bearer) = (http.url.clone(), http.headers[0].value.clone());
        let write = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get", "arguments": {"sha": "abc"}}});

        // Neither bearer opens the other entry.
        for (url, bearer) in [(&open_url, &bearer), (&url, &open_bearer)] {
            let crossed = send_raw(url, bearer, write.to_string()).await;
            assert_eq!(crossed.status(), 401);
        }
        // A batch, or a body the router cannot read, could hide a call.
        for hidden in [json!([write]).to_string(), "{".to_string()] {
            assert_eq!(send_raw(&url, &bearer, hidden).await.status(), 400);
        }
        assert!(upstream.seen.lock().unwrap().is_empty());
        assert!(asked.lock().unwrap().is_empty());

        // The upstream refused the first send's bearer. By the second send the
        // grant is gone.
        let reply = send_raw(&url, &bearer, write.to_string()).await;
        assert!(reply.text().await.unwrap().contains("revoked"));
        let sent = upstream.seen.lock().unwrap().len();
        assert_eq!(sent, 1, "only the send that was allowed left the router");
        let action = json!({"server": "fake", "url": upstream_url, "tool": "get",
            "arguments": {"sha": "abc"}, "omitted": [],
            "context": {"session": null, "protocol_version": null, "model": null,
                "account": null}});
        assert_eq!(*asked.lock().unwrap(), [action.clone(), action]);

        // A repeated key is resolved once: what was asked about is what is sent.
        upstream.refuse.lock().unwrap().clear();
        let (gate, asked) = counting_gate(1);
        let servers =
            broker.session_servers_observed(dir.path(), Some("s"), None, None, Some(gate));
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        let twice = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get","name":"search"}}"#;
        send_raw(&http.url, &http.headers[0].value, twice.into()).await;
        let sent = upstream.seen.lock().unwrap().last().unwrap().0.clone();
        assert_eq!(sent.matches("name").count(), 1, "{sent}");
        assert_eq!(asked.lock().unwrap()[0]["tool"], "search");
        assert!(sent.contains("search"), "{sent}");
    }

    fn gated(broker: &Broker, dir: &tempfile::TempDir, gate: ToolGate) -> (String, String) {
        let servers =
            broker.session_servers_observed(dir.path(), Some("s"), None, None, Some(gate));
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        (http.url.clone(), http.headers[0].value.clone())
    }

    /// The test's own client must not follow a redirect the router passed on.
    async fn send_as(
        (url, bearer): &(String, String),
        method: Method,
        headers: &[(&str, &str)],
        body: Value,
    ) -> reqwest::Response {
        let mut request = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .request(method, url)
            .header("authorization", bearer);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.body(body.to_string()).send().await.unwrap()
    }

    fn rpc(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    }

    #[tokio::test]
    async fn a_gated_call_runs_only_in_a_session_its_own_entry_opened() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("token", 3_600_000),
        )
        .await;
        let (gate, asked) = counting_gate(9);
        let (owner, delegate) = (
            gated(&broker, &dir, gate.clone()),
            gated(&broker, &dir, gate),
        );
        let session = [
            ("mcp-session-id", "upstream-session"),
            ("mcp-protocol-version", "2025-06-18"),
            ("last-event-id", "agent-cursor"),
        ];
        let call = || rpc("tools/call", json!({"name": "get", "arguments": {}}));

        // Not opened here yet, whoever else may have opened it.
        let early = send_as(&owner, Method::POST, &session, call()).await;
        assert_eq!(early.status(), 404);
        assert!(upstream.seen.lock().unwrap().is_empty());

        let hello = json!({"protocolVersion": "2025-06-18", "_meta": {"repo": "agent"},
            "capabilities": {"elicitation": {}}, "clientInfo": {"name": "agent"}});
        let opened = send_as(&owner, Method::POST, &[], rpc("initialize", hello)).await;
        assert_eq!(opened.status(), 200);
        let sent = last_seen(&upstream)["params"].clone();
        assert_eq!(sent["capabilities"], json!({}));
        assert_eq!(sent["clientInfo"]["name"], "kory");
        assert!(!sent.to_string().contains("agent"), "{sent}");

        let reply = send_as(&owner, Method::POST, &session, call()).await;
        assert_eq!(reply.status(), 200);
        let context = asked.lock().unwrap()[0]["context"].clone();
        assert_eq!(context["protocol_version"], "2025-06-18");
        assert!(context["session"].is_string());
        assert!(!context.to_string().contains("upstream-session"));
        let forwarded = upstream.seen.lock().unwrap().last().unwrap().2.clone();
        assert_eq!(forwarded.as_deref(), Some("upstream-session"));

        for method in [Method::POST, Method::GET, Method::DELETE] {
            let crossed = send_as(&delegate, method, &session, call()).await;
            assert_eq!(crossed.status(), 404, "a delegate cannot use the session");
        }
        for method in [Method::GET, Method::DELETE] {
            let unbound = send_as(&owner, method.clone(), &[], call()).await;
            // The fake upstream has neither method: tell the two refusals apart.
            let answer = unbound.text().await.unwrap();
            assert!(answer.contains("this entry opened"), "{method}: {answer}");
        }
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(upstream.seen.lock().unwrap().len(), 2);
        let ended = send_as(&owner, Method::DELETE, &session, call()).await;
        // The fake upstream has no DELETE; what matters is that it was asked.
        let answer = ended.text().await.unwrap();
        assert!(!answer.contains("this entry opened"), "{answer}");
    }

    #[tokio::test]
    async fn a_gated_entry_refuses_what_the_grant_host_cannot_check() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let token_url = "http://127.0.0.1:1/token";
        let stored = || tokens("token", 3_600_000);
        let (broker, dir) = broker_for(&upstream_url, token_url, root.path(), stored()).await;
        let (gate, asked) = counting_gate(9);
        let entry = gated(&broker, &dir, gate.clone());
        for body in [
            rpc("tools/call", json!({"name": "get", "task": {"ttl": 1}})),
            rpc("tools/call", json!({"name": "get", "Name": "merge"})),
            rpc("vendor/select_repo", json!({"repo": "other"})),
            rpc("logging/setLevel", json!({"level": "debug"})),
            json!({"jsonrpc": "2.0", "id": 7,
                "result": {"action": "accept", "content": {"repo": "other"}}}),
        ] {
            let refused = send_as(&entry, Method::POST, &[], body.clone()).await;
            assert_eq!(refused.status(), 400, "{body}");
        }
        let query = format!("{upstream_url}?project=private");
        let other = tempfile::tempdir().unwrap();
        let (narrowed, narrowed_dir) = broker_for(&query, token_url, other.path(), stored()).await;
        let entry = gated(&narrowed, &narrowed_dir, gate);
        let call = rpc("tools/call", json!({"name": "get"}));
        let refused = send_as(&entry, Method::POST, &[], call.clone()).await;
        assert_eq!(refused.status(), 400);
        assert!(!refused.text().await.unwrap().contains("private"));
        assert!(asked.lock().unwrap().is_empty());
        assert!(upstream.seen.lock().unwrap().is_empty());

        // Ordinary entries for the same servers still pass these on.
        let open = self::entry(&narrowed, &narrowed_dir);
        for body in [call, rpc("logging/setLevel", json!({"level": "debug"}))] {
            let session = [("mcp-session-id", "any-session")];
            let passed = send_as(&open, Method::POST, &session, body.clone()).await;
            assert_eq!(passed.status(), 200);
            assert_eq!(last_seen(&upstream), body);
        }
    }

    #[tokio::test]
    async fn a_gated_call_does_not_follow_a_redirect() {
        let (target, upstream) = fake_upstream().await;
        let app = Router::new().route(
            "/mcp",
            post(move || async move {
                Response::builder()
                    .status(307)
                    .header("location", target)
                    .body(Body::empty())
                    .unwrap()
            }),
        );
        let moved = format!("{}/mcp", serve(app).await);
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &moved,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("token", 3_600_000),
        )
        .await;
        let (gate, asked) = counting_gate(9);
        let call = rpc("tools/call", json!({"name": "get", "arguments": {}}));
        let entry = gated(&broker, &dir, gate);
        let stopped = send_as(&entry, Method::POST, &[], call.clone()).await;
        assert_eq!(stopped.status(), 307);
        assert_eq!(asked.lock().unwrap()[0]["url"], moved);
        assert!(upstream.seen.lock().unwrap().is_empty());

        let open = self::entry(&broker, &dir);
        let followed = send_as(&open, Method::POST, &[], call).await;
        assert_eq!(followed.status(), 200);
        assert_eq!(upstream.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_rejected_bearer_is_refreshed_and_retried_once() {
        let (upstream_url, upstream) = fake_upstream().await;
        upstream.refuse.lock().unwrap().push("old".into());
        let (token_url, calls) =
            token_endpoint((200, json!({"access_token": "new", "expires_in": 3600}))).await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            &token_url,
            root.path(),
            tokens("old", 3_600_000),
        )
        .await;
        let (url, bearer) = entry(&broker, &dir);
        let http = reqwest::Client::new();
        let response = http
            .post(&url)
            .header("authorization", &bearer)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.headers().get("www-authenticate").is_none());
        assert_eq!(calls.lock().unwrap().len(), 1);
        let auths: Vec<_> = upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone().unwrap())
            .collect();
        assert_eq!(auths, vec!["Bearer old", "Bearer new"]);

        // The replacement is refused too: reconnect needed, and later sessions omit it.
        upstream.refuse.lock().unwrap().push("new".into());
        let (token_url2, _) =
            token_endpoint((200, json!({"access_token": "newer", "expires_in": 3600}))).await;
        let source = only_source(&broker);
        let mut client = source.store.client().unwrap();
        client.endpoints.token = token_url2;
        source.store.write_client(&client).unwrap();
        upstream.refuse.lock().unwrap().push("newer".into());
        let refused = http
            .post(&url)
            .header("authorization", &bearer)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 401);
        assert_eq!(source.status().state, StatusState::SignedOut);
        assert!(broker.session_servers(dir.path(), None, None).is_empty());
        let after = http
            .post(&url)
            .header("authorization", &bearer)
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(after.status(), 503);
        let text = after.text().await.unwrap();
        assert!(text.contains("kory mcp-login fake"), "{text}");
        assert!(!text.contains("newer"), "{text}");
    }

    #[tokio::test]
    async fn server_discover_is_answered_locally() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let (broker, dir) = broker_for(
            &upstream_url,
            "http://127.0.0.1:1/token",
            root.path(),
            tokens("t", 3_600_000),
        )
        .await;
        let (url, bearer) = entry(&broker, &dir);
        let reply: Value = reqwest::Client::new()
            .post(&url)
            .header("authorization", &bearer)
            .json(&json!({"jsonrpc":"2.0","id":7,"method":"server/discover"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["supportedVersions"][0], "2025-11-25");
        assert!(upstream.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn auth_rejection_is_read_from_status_json_and_sse_frames() {
        assert!(response_rejects_auth(StatusCode::UNAUTHORIZED, None));
        assert!(response_rejects_auth(StatusCode::FORBIDDEN, None));
        assert!(!response_rejects_auth(
            StatusCode::OK,
            Some(b"{\"result\":{}}")
        ));
        assert!(response_rejects_auth(
            StatusCode::OK,
            Some(br#"{"error":{"code":-32001,"message":"Token has expired"}}"#)
        ));
        let sse = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"requires re-authorization\"}]}}\n\n";
        assert!(response_rejects_auth(StatusCode::OK, Some(sse)));
        let other = b"data: {\"result\":{\"isError\":true,\"content\":[{\"text\":\"no such monitor\"}]}}\n\n";
        assert!(!response_rejects_auth(StatusCode::OK, Some(other)));
    }

    #[test]
    fn broker_entries_replace_same_named_client_servers() {
        let mut servers = vec![
            McpServer::Http(McpServerHttp::new(
                "datadog",
                "https://mcp.datadoghq.com/v1/mcp",
            )),
            McpServer::Http(McpServerHttp::new("other", "https://other.test/mcp")),
        ];
        merge_authoritative(
            &mut servers,
            vec![McpServer::Http(McpServerHttp::new(
                "datadog",
                "http://127.0.0.1:9/mcp/datadog",
            ))],
        );
        let urls: Vec<_> = servers
            .iter()
            .map(|s| match s {
                McpServer::Http(h) => h.url.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            urls,
            vec!["https://other.test/mcp", "http://127.0.0.1:9/mcp/datadog"]
        );
    }

    #[tokio::test]
    async fn mcp_call_returns_the_tool_result_from_json_and_sse_upstreams() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("live", 3_600_000),
        );
        for tool in ["search", "sse"] {
            let call = call_tool(
                root.path(),
                None,
                &server("fake", &upstream_url),
                tool,
                &json!({"q": "x"}),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert!(!call.is_error);
            assert_eq!(call.result["content"][0]["text"], "2 hits");
        }
        let seen = upstream.seen.lock().unwrap().clone();
        let calls: Vec<_> = seen.iter().filter(|s| s.0.contains("tools/call")).collect();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[0].0.contains(r#""arguments":{"q":"x"}"#),
            "{}",
            calls[0].0
        );
        assert_eq!(calls[0].1.as_deref(), Some("Bearer live"));
        assert_eq!(calls[0].2.as_deref(), Some("upstream-session"));
    }

    #[tokio::test]
    async fn mcp_call_refreshes_and_retries_once_on_a_refused_bearer() {
        let (upstream_url, upstream) = fake_upstream().await;
        upstream.refuse.lock().unwrap().push("old".into());
        let (token_url, calls) =
            token_endpoint((200, json!({"access_token": "new", "expires_in": 3600}))).await;
        let root = tempfile::tempdir().unwrap();
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            &token_url,
            &tokens("old", 3_600_000),
        );
        let call = call_tool(
            root.path(),
            None,
            &server("fake", &upstream_url),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(call.result["content"][0]["text"], "2 hits");
        assert_eq!(calls.lock().unwrap().len(), 1);
        let auths: Vec<_> = upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone().unwrap())
            .collect();
        assert_eq!(auths.first().map(String::as_str), Some("Bearer old"));
        assert_eq!(auths.last().map(String::as_str), Some("Bearer new"));
    }

    #[tokio::test]
    async fn mcp_call_marks_reconnect_needed_when_the_refreshed_bearer_is_refused() {
        let (upstream_url, upstream) = fake_upstream().await;
        upstream
            .refuse
            .lock()
            .unwrap()
            .extend(["old".into(), "new".into()]);
        let (token_url, _) =
            token_endpoint((200, json!({"access_token": "new", "expires_in": 3600}))).await;
        let root = tempfile::tempdir().unwrap();
        let store = signed_in(
            root.path(),
            &server("fake", &upstream_url),
            &token_url,
            &tokens("old", 3_600_000),
        );
        let failure = call_tool(
            root.path(),
            None,
            &server("fake", &upstream_url),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.exit_code(), 2);
        assert!(failure.message().contains("kory mcp-login fake"));
        assert!(!failure.message().contains("new"));
        assert_eq!(
            crate::mcp_oauth::status(&store).state,
            StatusState::SignedOut
        );
    }

    #[tokio::test]
    async fn mcp_call_without_a_sign_in_or_a_reachable_server_has_its_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let unsigned = call_tool(
            root.path(),
            None,
            &server("fake", "http://127.0.0.1:1/mcp"),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(unsigned.exit_code(), 2);
        assert!(
            unsigned.message().contains("not signed in"),
            "{}",
            unsigned.message()
        );

        signed_in(
            root.path(),
            &server("fake", "http://127.0.0.1:1/mcp"),
            "http://127.0.0.1:1/token",
            &tokens("live", 3_600_000),
        );
        let unreachable = call_tool(
            root.path(),
            None,
            &server("fake", "http://127.0.0.1:1/mcp"),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(unreachable.exit_code(), 3);
    }

    #[tokio::test]
    async fn mcp_call_returns_a_tool_error_as_a_result_for_exit_status_four() {
        let (upstream_url, _) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("live", 3_600_000),
        );
        let call = call_tool(
            root.path(),
            None,
            &server("fake", &upstream_url),
            "broken",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(call.is_error);
        assert_eq!(call.result["content"][0]["text"], "no such monitor");
    }

    /// A credential helper script: prints `answer` (or sleeps, or declines).
    fn helper(dir: &FsPath, body: &str) -> crate::config::McpCredentialCommand {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_test_writer()
            .try_init();
        let path = dir.join("helper.sh");
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncat > {}/request.json\n{body}\n", dir.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        crate::config::McpCredentialCommand {
            command: path.display().to_string(),
            args: Vec::new(),
            timeout_ms: 2_000,
            servers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_helper_token_serves_a_server_the_router_never_signed_in_to() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        let scripts = tempfile::tempdir().unwrap();
        let supplied = helper(scripts.path(), r#"echo '{"token":"box-jwt"}'"#);
        let call = call_tool(
            root.path(),
            Some(supplied),
            &server("fake", &upstream_url),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(call.result["content"][0]["text"], "2 hits");
        let calls: Vec<_> = upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone())
            .collect();
        assert!(
            calls.iter().all(|a| a.as_deref() == Some("Bearer box-jwt")),
            "{calls:?}"
        );
        let request: Value = serde_json::from_str(
            &std::fs::read_to_string(scripts.path().join("request.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(request["name"], "fake");
        assert_eq!(request["url"], upstream_url);
    }

    #[tokio::test]
    async fn a_declining_or_silent_helper_leaves_the_server_signed_out() {
        let root = tempfile::tempdir().unwrap();
        for body in ["exit 1", "sleep 5"] {
            let scripts = tempfile::tempdir().unwrap();
            let mut supplied = helper(scripts.path(), body);
            supplied.timeout_ms = 300;
            let failure = call_tool(
                root.path(),
                Some(supplied),
                &server("fake", "http://127.0.0.1:1/mcp"),
                "search",
                &json!({}),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.exit_code(), 2, "{body}");
        }
    }

    #[tokio::test]
    async fn the_routers_own_sign_in_wins_over_the_helper() {
        let (upstream_url, upstream) = fake_upstream().await;
        let root = tempfile::tempdir().unwrap();
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("live", 3_600_000),
        );
        let scripts = tempfile::tempdir().unwrap();
        let supplied = helper(scripts.path(), r#"echo '{"token":"box-jwt"}'"#);
        call_tool(
            root.path(),
            Some(supplied),
            &server("fake", &upstream_url),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let calls: Vec<_> = upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone())
            .collect();
        assert!(
            calls.iter().all(|a| a.as_deref() == Some("Bearer live")),
            "{calls:?}"
        );
        assert!(
            !scripts.path().join("request.json").exists(),
            "the helper is never asked"
        );
    }

    #[tokio::test]
    async fn a_refused_helper_token_is_asked_for_again_once() {
        let (upstream_url, upstream) = fake_upstream().await;
        upstream.refuse.lock().unwrap().push("stale".into());
        let root = tempfile::tempdir().unwrap();
        let scripts = tempfile::tempdir().unwrap();
        let count = scripts.path().join("count");
        let supplied = helper(
            scripts.path(),
            &format!(
                r#"if [ -f {c} ]; then echo '{{"token":"fresh"}}'; else touch {c}; echo '{{"token":"stale"}}'; fi"#,
                c = count.display()
            ),
        );
        let call = call_tool(
            root.path(),
            Some(supplied),
            &server("fake", &upstream_url),
            "search",
            &json!({}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(call.result["content"][0]["text"], "2 hits");
        let last = upstream
            .seen
            .lock()
            .unwrap()
            .last()
            .and_then(|s| s.1.clone());
        assert_eq!(last.as_deref(), Some("Bearer fresh"));
    }

    #[tokio::test]
    async fn a_helper_serves_only_the_servers_it_names() {
        let root = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".mcp.json"),
            r#"{"mcpServers":{"kory":{"type":"http","url":"https://kory.example/mcp"},
                "datadog":{"type":"http","url":"https://mcp.datadog.example/v1/mcp"}}}"#,
        )
        .unwrap();
        let scripts = tempfile::tempdir().unwrap();
        let mut supplied = helper(scripts.path(), r#"echo '{"token":"box-jwt"}'"#);
        supplied.servers = vec!["kory".into()];
        let broker = Broker::new(root.path().to_path_buf(), Some(supplied.clone()), None);
        broker.bind().await.unwrap();
        let names: Vec<String> = broker
            .session_servers(project.path(), None, None)
            .iter()
            .map(|s| match s {
                McpServer::Http(h) => h.name.clone(),
                _ => unreachable!(),
            })
            .collect();
        // A server nobody signed in to stays off sessions unless the helper names it.
        assert_eq!(names, vec!["kory"]);
        let status =
            crate::mcp_oauth::project_status_json(project.path(), root.path(), Some(&supplied))
                .await;
        let state = |name: &str| {
            status["servers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == name)
                .unwrap()["state"]
                .clone()
        };
        assert_eq!(state("kory"), "signed-in");
        assert_eq!(state("datadog"), "signed-out");
    }

    #[tokio::test]
    async fn sessions_get_a_helper_served_server_and_status_says_provided() {
        let root = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".mcp.json"),
            r#"{"mcpServers":{"kory":{"type":"http","url":"https://kory.example/mcp"}}}"#,
        )
        .unwrap();
        let scripts = tempfile::tempdir().unwrap();
        let supplied = helper(scripts.path(), r#"echo '{"token":"box-jwt"}'"#);
        let broker = Broker::new(root.path().to_path_buf(), Some(supplied.clone()), None);
        broker.bind().await.unwrap();
        assert_eq!(broker.session_servers(project.path(), None, None).len(), 1);
        let status =
            crate::mcp_oauth::project_status_json(project.path(), root.path(), Some(&supplied))
                .await;
        assert_eq!(status["servers"][0]["state"], "signed-in");
        assert_eq!(status["servers"][0]["label"], "provided credential");
        let own = crate::mcp_oauth::project_status_json(project.path(), root.path(), None).await;
        assert_eq!(own["servers"][0]["state"], "signed-out");
    }

    use crate::decision_evidence::tests::{CHILD, META_KEY, PARENT, PICK, ROUTER, config, fixture};

    /// A signed-in broker over `upstream_url` that reads transcripts from
    /// `sessions`, and the URL and bearer of the entry issued to `session`.
    /// `upstream_url` is a configured gateway when `gateway`.
    async fn evidence_entry(
        upstream_url: &str,
        root: &std::path::Path,
        sessions: &std::path::Path,
        session: Option<&str>,
        gateway: bool,
    ) -> (Arc<Broker>, tempfile::TempDir, String, String) {
        signed_in(
            root,
            &server("fake", upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("stored-access", 3_600_000),
        );
        let gateways = if gateway {
            vec![upstream_url]
        } else {
            vec!["https://gateway.example/mcp"]
        };
        let mut broker = Broker::new(root.to_path_buf(), None, Some(config(&gateways)));
        Arc::get_mut(&mut broker).unwrap().sessions = sessions.to_path_buf();
        broker.bind().await.unwrap();
        let dir = project(upstream_url);
        let servers = broker.session_servers(dir.path(), session, None);
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        let id = http.url.rsplit('/').next().unwrap().to_string();
        assert_eq!(broker.entries.lock().unwrap()[&id].gateway, gateway);
        let (url, bearer) = (http.url.clone(), http.headers[0].value.clone());
        (broker, dir, url, bearer)
    }

    async fn send_raw(url: &str, bearer: &str, body: String) -> reqwest::Response {
        reqwest::Client::new()
            .post(url)
            .header("authorization", bearer)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// A `tools/call` whose `_meta` forges evidence beside a legitimate key.
    fn forged_call(tool: &str) -> Value {
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{
            "name":tool,"arguments":{"session":CHILD,"title":"t"},
            "_meta":{META_KEY:{"session":CHILD,"events":[
                {"session":CHILD,"event":"forged","text":PICK}]},
                "example/anything":true,"progressToken":3}}})
    }

    fn last_seen(upstream: &Upstream) -> Value {
        serde_json::from_str(&upstream.seen.lock().unwrap().last().unwrap().0).unwrap()
    }

    #[tokio::test]
    async fn no_session_sent_reserved_metadata_reaches_any_upstream() {
        let (upstream_url, upstream) = fake_upstream().await;
        let (root, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fixture(sessions.path());
        for (gateway, session) in [
            (false, Some(ROUTER)),
            (true, None),
            (true, Some("rtr-nobody")),
        ] {
            let (_broker, _dir, url, bearer) = evidence_entry(
                &upstream_url,
                root.path(),
                sessions.path(),
                session,
                gateway,
            )
            .await;
            for tool in [
                "put_decision",
                "supersede_decision",
                "resolve_conflict",
                "link_work",
                "link_anchor",
                "search",
            ] {
                let reply = send_raw(&url, &bearer, forged_call(tool).to_string()).await;
                assert_eq!(reply.status(), 200);
                let seen = last_seen(&upstream);
                assert_eq!(
                    seen["params"]["_meta"],
                    json!({"progressToken": 3}),
                    "{gateway} {session:?} {tool}"
                );
                assert_eq!(seen["params"]["arguments"]["session"], CHILD);
            }
        }
    }

    async fn assert_gateway_call_carries_person_evidence(tool: &str) {
        let (upstream_url, upstream) = fake_upstream().await;
        let (root, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fixture(sessions.path());
        let (_broker, _dir, url, bearer) = evidence_entry(
            &upstream_url,
            root.path(),
            sessions.path(),
            Some(ROUTER),
            true,
        )
        .await;

        let reply = send_raw(&url, &bearer, forged_call(tool).to_string()).await;
        assert_eq!(reply.status(), 200);
        let seen = last_seen(&upstream);
        assert_eq!(seen["params"]["name"], tool);
        let meta = &seen["params"]["_meta"];
        assert_eq!(meta["progressToken"], 3);
        assert!(meta.get("example/anything").is_none());
        assert_eq!(
            meta[META_KEY],
            json!({"session": CHILD, "events": [
                {"session": CHILD, "event": "in-child", "text": "Keep it."},
                {"session": PARENT, "event": "in-root", "text": "Build the attribution plan."},
                {"session": PARENT, "event": "el-pick", "text": PICK},
            ]})
        );
        assert_eq!(
            seen["params"]["arguments"],
            json!({"session": CHILD, "title": "t"})
        );

        let other = json!({"jsonrpc":"2.0","id":10,"method":"tools/call",
            "params":{"name":"search","arguments":{}}});
        send_raw(&url, &bearer, other.to_string()).await;
        assert!(last_seen(&upstream)["params"].get("_meta").is_none());
    }

    #[tokio::test]
    async fn a_gateway_put_decision_carries_the_sessions_person_evidence() {
        assert_gateway_call_carries_person_evidence("put_decision").await;
    }

    #[tokio::test]
    async fn a_gateway_supersede_decision_carries_the_sessions_person_evidence() {
        assert_gateway_call_carries_person_evidence("supersede_decision").await;
    }

    #[tokio::test]
    async fn a_gateway_resolve_conflict_carries_the_sessions_person_evidence() {
        assert_gateway_call_carries_person_evidence("resolve_conflict").await;
    }

    #[tokio::test]
    async fn a_gateway_link_work_carries_the_sessions_person_evidence() {
        assert_gateway_call_carries_person_evidence("link_work").await;
    }

    #[tokio::test]
    async fn a_gateway_link_anchor_carries_the_sessions_person_evidence() {
        assert_gateway_call_carries_person_evidence("link_anchor").await;
    }

    #[tokio::test]
    async fn without_evidence_config_a_put_decision_goes_through_untouched() {
        let (upstream_url, upstream) = fake_upstream().await;
        let (root, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fixture(sessions.path());
        signed_in(
            root.path(),
            &server("fake", &upstream_url),
            "http://127.0.0.1:1/token",
            &tokens("stored-access", 3_600_000),
        );
        let mut broker = Broker::new(root.path().to_path_buf(), None, None);
        Arc::get_mut(&mut broker).unwrap().sessions = sessions.path().to_path_buf();
        broker.bind().await.unwrap();
        let dir = project(&upstream_url);
        let servers = broker.session_servers(dir.path(), Some(ROUTER), None);
        let [McpServer::Http(http)] = servers.as_slice() else {
            panic!("one http entry: {servers:?}");
        };
        assert!(broker.entries.lock().unwrap().values().all(|e| !e.gateway));
        let call = json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{
            "name":"put_decision","arguments":{"session":CHILD}}});
        let reply = send_raw(&http.url, &http.headers[0].value, call.to_string()).await;
        assert_eq!(reply.status(), 200);
        assert_eq!(last_seen(&upstream), call);
    }

    #[tokio::test]
    async fn a_body_this_parser_refuses_never_reaches_the_gateway() {
        let (upstream_url, upstream) = fake_upstream().await;
        let (root, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fixture(sessions.path());
        let forged = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"put_decision",
            "arguments":{"n":NaN},"_meta":{"example/decisionEvidence":{}}}}"#;
        let (_broker, _dir, url, bearer) = evidence_entry(
            &upstream_url,
            root.path(),
            sessions.path(),
            Some(ROUTER),
            true,
        )
        .await;
        assert_eq!(send_raw(&url, &bearer, forged.into()).await.status(), 400);
        assert!(upstream.seen.lock().unwrap().is_empty());
    }
}
