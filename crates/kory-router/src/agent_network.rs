//! Cross-workstation agent messaging through a Kory Source agent network
//! (Kory Source `docs/agent-network.md`).
//!
//! Every session this router has loaded whose checkout is a participating
//! repository (`agent_networks[].repositories`, matched against `origin`) and
//! whose project `.mcp.json` names the network's `server` joins that network:
//!
//! - **Registration.** `register_agent_session` with the session's metadata
//!   (title, repository, workstation, ticket, PR, client). The owner is never
//!   sent: Kory Source takes it from the token. The address Source issued is
//!   kept per network and router session (`AddressBook`), so a restarted
//!   router re-registers the same address; Source then fences every older
//!   lease.
//! - **Workstation association.** With `workstation_association_file`, every
//!   registration (reconnect and restart included) reads the workstation's
//!   current association token and sends it as `workstation_association`, so
//!   Source lists the session under its verified workstation. A missing,
//!   unreadable, malformed or expired file sends nothing and never delays or
//!   fails registration. While Source still reports the session unverified
//!   (`workstation_id` `""`), a newer token goes out on one renewal; verified
//!   renewals omit it, which keeps the association. A session the host
//!   started for a start request (`_meta.router_acp.launch_request` on
//!   session/new, load or resume) sends that request id as `launch_request`
//!   on its registration; a lease Source already verified takes one handed
//!   over later on its next renewal, sent alone so the association and
//!   address stay. A delegate never sends one. Both are credentials: never
//!   logged, stored or truncated.
//! - **Receive stream.** One outbound WebSocket per session (`stream_url`).
//!   Its token is the server's own bearer (only on the server's origin) or
//!   the answer of `stream_token_tool`. A dropped connection reconnects with
//!   bounded backoff; `4401` reconnects with a fresh token, `4410` registers
//!   the same address again, `4409`/`4403` end the link (a newer registration
//!   owns the address). While the stream is down the link renews and polls
//!   `receive_agent_messages` instead, so a session behind a refused handshake
//!   still receives messages.
//! - **Delivery.** A message becomes durable `send-input` for the session
//!   (`queue_message`): `queue` waits for the next idle boundary, `interrupt`
//!   steers into (or cancels) the running turn, exactly as `send-input
//!   --interrupt` does. The input id is the Source message id, so a message
//!   Source delivers again after a reconnect is applied once. Only after the
//!   input is durable is the message acknowledged.
//! - **Session messaging grants.** On a shared workstation many people's
//!   sessions run under one account, so no sign-in there may speak for all of
//!   them. A session the host opened with `_meta.router_acp.messaging_grant`,
//!   on a network with `messaging_credential_command` and in a project that
//!   chose no `mcp_accounts` account (one that did sends and receives nothing:
//!   neither identity may stand in for the other), uses only tokens that command issues for
//!   the grant (`credentials`): never the router's sign-in or the ordinary
//!   credential helper, not even when the command declines. A delegate uses
//!   its parent's grant under its own delegate id. The path is fixed when
//!   the link starts, and its addresses are saved apart. Source refuses the
//!   association and launch fields there, so they are never sent. These
//!   sessions find and message others through router tools
//!   (`call_session_tool`), on a connection that first proved to be the
//!   session's own (`receipts`); `send-input --to-agent`, whose caller names the
//!   sender, is refused for them.
//! - **Shutdown.** A session that closes, or a router that exits, closes its
//!   registration.
//!
//! Nothing here is organization-specific: the server, the repositories and
//! the stream come from config, the identity from the server's sign-in. Each
//! session owns its link; links share no lock beyond the supervisor's map.
//! A session without a network, or whose Source is unreachable, runs as
//! before.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

use crate::config::{AgentNetworkConfig, Config, TicketRule};
use crate::dispatch_authorization::{Guard, Step, check_live};
use crate::mcp_broker::{Broker, CallFailure, ToolCall};
use crate::mcp_oauth::RemoteServer;
use crate::planner_workflow::InputWithdrawal;
use crate::repo_git::{Read, Trust, read};
use crate::session::Shared;
use crate::state::StateStore;

/// The `client` every registration reports.
pub const CLIENT: &str = "kory";
/// Prefix of the `send-input` id a received message is queued under.
pub const INPUT_PREFIX: &str = "agent-network:";
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const SUPERVISE_EVERY: Duration = Duration::from_secs(2);
/// Source refuses a metadata field longer than this many characters.
const MAX_FIELD: usize = 300;
/// How often the pull request is looked up again while the branch is unchanged.
const PR_EVERY: Duration = Duration::from_secs(60);

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The link's clocks. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub tick: Duration,
    pub metadata_every: Duration,
    /// Renewal while the stream is down (Source's window is 30 s).
    pub renew_every: Duration,
    /// `receive_agent_messages` while the stream is down.
    pub poll_every: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// A refused stream handshake is tried again after this long.
    pub refused_retry: Duration,
    /// No frame (Source sends a heartbeat every 15 s) for this long: dropped.
    pub silence: Duration,
    pub close: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            metadata_every: Duration::from_secs(10),
            renew_every: Duration::from_secs(20),
            poll_every: Duration::from_secs(5),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            refused_retry: Duration::from_secs(300),
            silence: Duration::from_secs(45),
            close: Duration::from_secs(5),
        }
    }
}

// ----------------------------------------------------------------------
// Which network a checkout joins
// ----------------------------------------------------------------------

/// `owner/name` of a git remote URL (`git@host:owner/name.git`,
/// `https://host/owner/name`, `ssh://git@host/owner/name.git`).
pub fn repo_slug(remote: &str) -> Option<String> {
    let path = remote.trim().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = match path.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => path.rsplit_once(':').map_or(path, |(_, p)| p),
    };
    let mut parts = path.rsplit('/');
    let name = parts.next().filter(|s| !s.is_empty())?;
    let owner = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("{owner}/{name}"))
}

/// Case-insensitive glob with `*` matching any run of characters.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let text = text.to_ascii_lowercase();
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

pub fn participates(network: &AgentNetworkConfig, repo: &str) -> bool {
    network.repositories.iter().any(|p| glob_match(p, repo))
}

/// The network a checkout joins, its server and its repository.
pub fn resolve(
    networks: &[AgentNetworkConfig],
    cwd: &Path,
) -> Option<(AgentNetworkConfig, RemoteServer, String)> {
    resolve_as(networks, cwd, Trust::Host)
}

fn resolve_as(
    networks: &[AgentNetworkConfig],
    cwd: &Path,
    trust: Trust,
) -> Option<(AgentNetworkConfig, RemoteServer, String)> {
    if networks.is_empty() {
        return None;
    }
    let repo = repo_slug(&read(cwd, Read::OriginUrl, trust.clone())?)?;
    let legacy = std::cell::OnceCell::new();
    let project = std::cell::OnceCell::new();
    networks.iter().find_map(|network| {
        if !participates(network, &repo) {
            return None;
        }
        let server = if let Some(url) = &network.gateway_url {
            let mut server = match project
                .get_or_init(|| gateway_project_servers(cwd, trust.clone()))
                .as_ref()?
            {
                Some(servers) => servers
                    .iter()
                    .find(|server| server.name == network.server)
                    .and_then(|server| server.remote())
                    .filter(|server| &server.url == url)?,
                None => RemoteServer::new(&network.server, url),
            };
            crate::mcp_oauth::apply_project_account(cwd, &mut server).ok()?;
            server
        } else {
            legacy
                .get_or_init(|| crate::mcp_oauth::project_servers(cwd))
                .iter()
                .find(|server| server.name == network.server)?
                .remote()?
        };
        Some((network.clone(), server, repo.clone()))
    })
}

/// The inner option represents confirmed absence. Inspection and read
/// failures must never authorize a gateway fallback.
fn gateway_project_servers(
    cwd: &Path,
    trust: Trust,
) -> Option<Option<Vec<crate::mcp_oauth::ProjectServer>>> {
    let root = PathBuf::from(read(cwd, Read::Toplevel, trust)?);
    let cwd = cwd.canonicalize().ok()?;
    let root = root.canonicalize().ok()?;
    cwd.strip_prefix(&root).ok()?;
    for dir in cwd.ancestors() {
        let path = dir.join(".mcp.json");
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                if !std::fs::metadata(&path).ok()?.is_file() {
                    return None;
                }
                let text = std::fs::read_to_string(path).ok()?;
                return Some(Some(crate::mcp_oauth::parse_project_servers(&text)));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if dir == root {
            return Some(None);
        }
    }
    None
}

/// The receive stream beside an MCP endpoint: `<…>/mcp` → `<…>/mcp/agent-stream`.
pub fn default_stream_url(mcp_url: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(mcp_url).ok()?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.set_query(None);
    let path = url.path().trim_end_matches('/').to_string();
    if !path.ends_with("/mcp") {
        return None;
    }
    url.set_path(&format!("{path}/agent-stream"));
    Some(url.to_string())
}

/// Whether a stream URL is on the MCP server's own origin (`ws`≙`http`,
/// `wss`≙`https`): only there may it carry the server's bearer.
fn same_origin(stream: &str, server: &str) -> bool {
    let (Ok(stream), Ok(server)) = (reqwest::Url::parse(stream), reqwest::Url::parse(server))
    else {
        return false;
    };
    let scheme = match stream.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => return false,
    };
    scheme == server.scheme()
        && stream.host_str() == server.host_str()
        && stream.port_or_known_default() == server.port_or_known_default()
}

/// The first configured ticket id in any of `texts` (branch names are
/// matched case-insensitively).
pub fn ticket_in(rules: &[TicketRule], texts: &[&str]) -> String {
    texts
        .iter()
        .find_map(|text| {
            crate::tickets::find_ticket_refs(rules, text)
                .into_iter()
                .next()
                .or_else(|| {
                    crate::tickets::find_ticket_refs(rules, &text.to_uppercase())
                        .into_iter()
                        .next()
                })
                .map(|(_, id)| id)
        })
        .unwrap_or_default()
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname NUL-terminates
    // within it on success.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    if ok {
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    }
}

// ----------------------------------------------------------------------
// Addresses
// ----------------------------------------------------------------------

/// The address and lease of each registration this process currently
/// holds, by address-book file.
static LIVE_ADDRESSES: std::sync::LazyLock<Mutex<HashMap<PathBuf, (String, String)>>> =
    std::sync::LazyLock::new(Mutex::default);

pub(crate) mod credentials;
use credentials::{Purpose, SessionCredentials};
pub(crate) mod receipts;
use receipts::{Caller, RECEIPT_LIFE, Receipts};
mod registration;
pub(crate) use registration::query as query_registration;

fn digest_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The address-book key of sessions that use a messaging grant. Source
/// answers "may only act for its own session" to an address another identity
/// registered, which ends a link, so the two paths never share a saved one.
fn granted_key(store_key: &str) -> String {
    format!("{store_key}-granted")
}

/// The address each router session holds on one network, beside the state
/// file. Keyed by the server's sign-in key, so two networks never share one.
pub struct AddressBook {
    dir: PathBuf,
}

impl AddressBook {
    pub fn new(state_file: &Path, network_key: &str) -> Self {
        let base = state_file.parent().unwrap_or(Path::new("."));
        Self {
            dir: base.join("agent-network").join(network_key),
        }
    }

    /// A file-safe id keeps its name. Any other id (a delegate's carries
    /// its opaque downstream session id) is named `=` and the hex SHA-256 of
    /// the whole id: no file-safe id contains `=`, distinct ids never share
    /// a file, and the name stays within filesystem limits however long the
    /// id is.
    fn file(&self, sid: &str) -> PathBuf {
        let safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if sid.chars().all(safe) {
            return self.dir.join(sid);
        }
        self.dir.join(format!("={}", digest_hex(sid)))
    }

    /// The address of a lease a link in this process holds now, saved or
    /// not. A file left by an earlier process or an ended lease does not
    /// count until the session registers again.
    pub fn live(&self, sid: &str) -> Option<String> {
        LIVE_ADDRESSES
            .lock()
            .unwrap()
            .get(&self.file(sid))
            .map(|(address, _)| address.clone())
    }

    fn publish(&self, sid: &str, lease: &Lease) {
        LIVE_ADDRESSES.lock().unwrap().insert(
            self.file(sid),
            (lease.session_id.clone(), lease.lease.clone()),
        );
    }

    /// The lease ended: its address is no longer live, unless a newer
    /// lease already replaced it. The saved address stays for registering
    /// again.
    fn retire(&self, sid: &str, lease: &Lease) {
        let mut live = LIVE_ADDRESSES.lock().unwrap();
        let path = self.file(sid);
        if live
            .get(&path)
            .is_some_and(|(_, held)| *held == lease.lease)
        {
            live.remove(&path);
        }
    }

    pub fn get(&self, sid: &str) -> Option<String> {
        if let Some(address) = self.live(sid) {
            return Some(address);
        }
        let text = std::fs::read_to_string(self.file(sid)).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    pub fn put(&self, sid: &str, address: &str) {
        let path = self.file(sid);
        let saved = std::fs::read_to_string(&path).ok();
        if saved.as_deref().map(str::trim) == Some(address) {
            return;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let written = std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(&tmp, address))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(err) = written {
            tracing::warn!(%err, "agent network address not saved; a restart gets a new one");
        }
    }

    pub fn forget(&self, sid: &str) {
        let path = self.file(sid);
        LIVE_ADDRESSES.lock().unwrap().remove(&path);
        let _ = std::fs::remove_file(path);
    }
}

// ----------------------------------------------------------------------
// Source
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// A newer registration owns the address, or the token cannot act for it.
    Replaced,
    /// The session ended: register the same address again.
    Ended,
    /// Source refused the call.
    Refused(String),
    /// The tool reported success, but the router could not use its answer.
    InvalidPayload(String),
    /// Unreachable, signed out or timed out: try again later.
    Unavailable(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replaced => f.write_str("this session was replaced by a newer registration"),
            Self::Ended => f.write_str("this session ended"),
            Self::Refused(why) | Self::InvalidPayload(why) | Self::Unavailable(why) => {
                f.write_str(why)
            }
        }
    }
}

fn answer(tool: &str, outcome: Result<ToolCall, CallFailure>) -> Result<Value, SourceError> {
    match outcome {
        Ok(call) if call.is_error => Err(classify(&tool_text(&call.result))),
        Ok(call) => tool_payload(&call.result)
            .ok_or_else(|| SourceError::InvalidPayload(format!("{tool} answered no payload"))),
        Err(failure) => Err(SourceError::Unavailable(failure.message().to_string())),
    }
}

fn classify(text: &str) -> SourceError {
    if text.contains("replaced by a newer registration")
        || text.contains("may only act for its own session")
    {
        SourceError::Replaced
    } else if text.contains("session ended") {
        SourceError::Ended
    } else {
        SourceError::Refused(text.to_string())
    }
}

/// Whether a refused registration is about the held address itself: another
/// caller holds it, or it is no longer registrable (Source retired it).
fn refuses_address(why: &str) -> bool {
    why.contains("held by another caller")
        || why.contains("are issued by the server")
        || why.starts_with("session_id must be")
}

/// A metadata field as Source accepts it: trimmed and cut to `MAX_FIELD`
/// characters on a character boundary.
fn field(text: &str) -> String {
    text.trim().chars().take(MAX_FIELD).collect()
}

fn tool_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_payload(result: &Value) -> Option<Value> {
    if let Some(structured) = result.get("structuredContent").and_then(Value::as_object) {
        // FastMCP wraps the gateway's string returns in a single result field.
        match structured.get("result").and_then(Value::as_str) {
            Some(text) if structured.len() == 1 => {
                if let Ok(payload @ Value::Object(_)) = serde_json::from_str(text) {
                    return Some(payload);
                }
            }
            _ => return result.get("structuredContent").cloned(),
        }
    }
    serde_json::from_str(&tool_text(result)).ok()
}

/// One network's server, through the router's MCP sign-in.
pub struct Source {
    broker: Arc<Broker>,
    server: RemoteServer,
    configured_gateway: bool,
    stream_url: Option<String>,
    token_tool: Option<String>,
    /// The one session this source speaks for, and its only credentials.
    session: Option<SessionCredentials>,
}

enum StreamError {
    /// The handshake was refused, or there is no stream to open.
    Refused {
        token: Option<String>,
    },
    Unavailable,
}

impl Source {
    pub fn new(broker: Arc<Broker>, server: RemoteServer, network: &AgentNetworkConfig) -> Self {
        let stream_url = network
            .stream_url
            .clone()
            .or_else(|| default_stream_url(&server.url));
        Self {
            broker,
            server,
            configured_gateway: network.gateway_url.is_some(),
            stream_url,
            token_tool: network.stream_token_tool.clone(),
            session: None,
        }
    }

    /// Speak only with `credentials`: no sign-in, ordinary helper or token tool.
    fn for_session(mut self, credentials: SessionCredentials) -> Self {
        self.session = Some(credentials);
        self
    }

    /// The key that isolates this network's addresses.
    pub fn key(&self) -> String {
        let key = self.server.store_key();
        match self.session {
            Some(_) => granted_key(&key),
            None => key,
        }
    }

    /// The name the project gives the server, which sessions see on its tools.
    pub fn server_name(&self) -> &str {
        &self.server.name
    }

    async fn call_tool(&self, tool: &str, arguments: &Value) -> Result<ToolCall, CallFailure> {
        if let Some(credentials) = &self.session {
            return self
                .broker
                .call_as_session(
                    &self.server,
                    credentials,
                    tool,
                    arguments,
                    CALL_TIMEOUT,
                    None,
                )
                .await;
        }
        self.broker
            .call_server(
                &self.server,
                self.configured_gateway,
                tool,
                arguments,
                CALL_TIMEOUT,
            )
            .await
    }

    pub async fn call(&self, tool: &str, arguments: Value) -> Result<Value, SourceError> {
        answer(tool, self.call_tool(tool, &arguments).await)
    }

    /// Send a message as this session, if `guard` still stands when it leaves.
    async fn send_as_session(
        &self,
        arguments: Value,
        guard: Guard<'_>,
    ) -> Result<Value, SourceError> {
        const TOOL: &str = "send_agent_message";
        let credentials = self.session.as_ref().ok_or_else(|| {
            SourceError::Unavailable("this session has no messaging credential".into())
        })?;
        let sent = self
            .broker
            .call_as_session(
                &self.server,
                credentials,
                TOOL,
                &arguments,
                CALL_TIMEOUT,
                Some(guard),
            )
            .await;
        answer(TOOL, sent)
    }

    /// The stream URL and its bearer. `rejected` is a bearer the stream
    /// refused, to refresh.
    async fn stream_credential(
        &self,
        rejected: Option<&str>,
    ) -> Result<(String, String), StreamError> {
        if let Some(tool) = self.token_tool.as_ref().filter(|_| self.session.is_none()) {
            let answer = self.call(tool, json!({})).await.map_err(|e| match e {
                SourceError::Unavailable(_) | SourceError::InvalidPayload(_) => {
                    StreamError::Unavailable
                }
                _ => StreamError::Refused { token: None },
            })?;
            let token = answer.get("token").and_then(Value::as_str);
            let url = answer
                .get("stream_url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| self.stream_url.clone());
            return match (url, token) {
                (Some(url), Some(token)) => Ok((url, token.to_string())),
                _ => Err(StreamError::Refused { token: None }),
            };
        }
        let own_origin = self
            .stream_url
            .clone()
            .filter(|url| same_origin(url, &self.server.url))
            .ok_or(StreamError::Refused { token: None });
        if let Some(credentials) = &self.session {
            let minted = credentials
                .token(Purpose::Stream, rejected)
                .await
                .map_err(|_| StreamError::Unavailable)?;
            // Only the trusted helper may send the stream elsewhere, and only
            // with the receive-only token it issued for it.
            let url = minted.stream_url.map_or(own_origin, Ok)?;
            return Ok((url, minted.token));
        }
        let url = own_origin?;
        let token = self
            .broker
            .bearer_for(&self.server, self.configured_gateway, rejected)
            .await
            .map_err(|_| StreamError::Unavailable)?;
        Ok((url, token))
    }
}

// ----------------------------------------------------------------------
// Delivery into a session
// ----------------------------------------------------------------------

/// Why a message was not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Never deliverable: acknowledged as rejected.
    Rejected(String),
    /// Not now: left unacknowledged, so Source delivers it again.
    Later(String),
}

/// What a session reports to the directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Metadata {
    pub task: String,
    pub repo: String,
    pub workstation: String,
    pub ticket: String,
    pub pr: String,
    pub client: String,
    /// The address of the session that spawned this one (a delegate's parent).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub parent_session: String,
}

/// Where and why a session runs, as Source verifies it: credentials, so
/// never metadata, never logged and never cut to `MAX_FIELD`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Attestation {
    /// The workstation's current association token.
    pub association: Option<String>,
    /// The start request this session was launched for.
    pub launch_request: Option<String>,
}

impl Attestation {
    fn add_to(&self, args: &mut serde_json::Map<String, Value>) {
        if let Some(token) = &self.association {
            args.insert("workstation_association".into(), json!(token));
        }
        if let Some(request) = &self.launch_request {
            args.insert("launch_request".into(), json!(request));
        }
    }
}

/// The token in a workstation association file (`{"token", "expires_at"}`,
/// `expires_at` in Unix seconds or RFC 3339), while it has not expired.
pub fn association_token(path: &Path, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let file: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let token = file
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())?;
    let expires_at = match file.get("expires_at")? {
        Value::Number(secs) => chrono::DateTime::from_timestamp(secs.as_f64()? as i64, 0)?,
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text)
            .ok()?
            .with_timezone(&chrono::Utc),
        _ => return None,
    };
    (expires_at > now).then(|| token.to_string())
}

/// The session a link serves.
pub trait Inbox: Send + Sync + 'static {
    /// Current metadata; none once the session is gone.
    fn metadata(&self) -> impl Future<Output = Option<Metadata>> + Send;
    /// Take one received message, durably. Must be idempotent by message id.
    fn accept(&self, message: &Value) -> Result<(), Refusal>;
    /// Whether the session ends with the turn its host opened it for. Taking
    /// a message is then not enough to acknowledge it: `outcome` decides.
    fn one_turn(&self) -> bool {
        false
    }
    /// What to acknowledge for a message a one-turn session took; none until
    /// its agent has read it.
    fn outcome(&self, _message_id: &str) -> Option<(&'static str, String)> {
        None
    }
    /// The registration is ending: these messages are never delivered now,
    /// unless their agent read them already.
    fn end_unread(&self, _message_ids: &BTreeSet<String>) {}
    /// Hold the first registration: a delegate waits for its parent's
    /// address on the same network, so it registers with `parent_session`.
    fn awaiting_parent(&self) -> bool {
        false
    }
    /// Read fresh for every registration and attested renewal.
    fn attestation(&self) -> Attestation {
        Attestation::default()
    }
    /// The start request alone, cheap enough to check every tick.
    fn launch_request(&self) -> Option<String> {
        self.attestation().launch_request
    }
}

/// The `--from` label of a message: its owner (else agent), reduced to the
/// characters a sender may use.
fn sender_label(message: &Value) -> String {
    let sender = &message["sender"];
    let who = ["owner", "sub"]
        .iter()
        .find_map(|k| {
            sender
                .get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("unknown owner");
    let mut label = String::new();
    for c in who.replace('@', " at ").chars() {
        label.push(if c.is_ascii_alphanumeric() || " -_.".contains(c) {
            c
        } else {
            '-'
        });
    }
    let label: String = label.trim().chars().take(48).collect();
    let label = label.trim().to_string();
    if label.is_empty() {
        "agent network".into()
    } else {
        label
    }
}

/// How the receiving agent answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    /// `kory send-input --to-agent`.
    Command,
    /// The session's own router tool (sessions with a messaging grant).
    Tool,
}

/// The text the session's agent receives: who sent it, how to answer, then
/// the body.
fn agent_text(message: &Value, sid: &str, body: &str, reply: Reply) -> String {
    let sender = &message["sender"];
    let field = |k: &str| {
        sender
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let who = field("owner").unwrap_or("an unknown owner");
    let mut head = format!("Agent network message from {who}");
    let mut details = Vec::new();
    if let Some(session) = field("session") {
        details.push(format!("session {session}"));
    }
    if let Some(model) = field("model") {
        details.push(format!("model {model}"));
    }
    if let Some(client) = field("client") {
        details.push(format!("client {client}"));
    }
    if !details.is_empty() {
        head.push_str(&format!(" ({})", details.join(", ")));
    }
    head.push('.');
    if let Some(session) = field("session") {
        head.push_str(&match reply {
            Reply::Command => format!(
                " Reply with `kory send-input --session {sid} --to-agent {session} --cwd <checkout> \
                 --id <new id> --message-file -`."
            ),
            Reply::Tool => format!(
                " Reply with the router's `{SEND_TOOL_NAME}` tool, `to`: `{session}`."
            ),
        });
    }
    format!("{head}\n\n{body}")
}

/// Queue a received message as `send-input` for `sid`. The input id is the
/// message id, so a redelivery (another connection, a poll, a restarted
/// router) is a no-op: an interrupt is applied once.
pub fn queue_message(
    store: &StateStore,
    sid: &str,
    message: &Value,
    reply: Reply,
) -> Result<(), Refusal> {
    let id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::Rejected("the message has no id".into()))?;
    let body = message
        .get("body")
        .and_then(Value::as_str)
        .filter(|b| !b.trim().is_empty())
        .ok_or_else(|| Refusal::Rejected("the message has no body".into()))?;
    let input_id = format!("{INPUT_PREFIX}{id}");
    if ended_unread(store, sid, id) {
        return Err(Refusal::Rejected(SESSION_ENDED.into()));
    }
    let interrupt = message.get("mode").and_then(Value::as_str) == Some("interrupt");
    let session = store
        .get(sid)
        .ok_or_else(|| Refusal::Later("the router session has no state".into()))?;
    let text = agent_text(message, sid, body, reply);
    let sender = sender_label(message);
    let planner = crate::session_input::planner_session(store, sid).map_err(Refusal::Later)?;
    let queued = if planner {
        crate::planner_input::send_from(
            store,
            sid,
            &session.cwd,
            &input_id,
            &text,
            Some(&sender),
            interrupt,
        )
        .map(drop)
    } else {
        crate::session_input::send_from(
            store,
            sid,
            &session.cwd,
            &input_id,
            &text,
            Some(&sender),
            interrupt,
        )
        .map(drop)
    };
    queued.map_err(|error| {
        if error == crate::dispatch_receipt::RESERVED {
            Refusal::Later(error)
        } else {
            Refusal::Rejected(error)
        }
    })
}

// ----------------------------------------------------------------------
// One session's link
// ----------------------------------------------------------------------

struct Lease {
    session_id: String,
    lease: String,
}

enum Exit {
    /// The session or the router is done: close the registration.
    Stop,
    /// A newer registration owns the address: this lease may do nothing.
    Obsolete,
    /// The registration ended: register the same address again.
    Ended,
}

enum Frame {
    Json(Value),
    Closed(Option<u16>),
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn next_frame(stream: &mut Option<Ws>) -> Frame {
    let Some(ws) = stream else {
        return std::future::pending().await;
    };
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Ok(value) = serde_json::from_str(text.as_str()) {
                    return Frame::Json(value);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                return Frame::Closed(frame.map(|f| u16::from(f.code)));
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return Frame::Closed(None),
        }
    }
}

fn install_crypto() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// What Source last answered about this session's workstation.
#[derive(Default)]
struct Verification {
    verified: bool,
    /// The association token last sent.
    sent: Option<String>,
    /// The start request Source took on this lease: sent while verified.
    launch_sent: Option<String>,
}

pub struct Link<I> {
    source: Arc<Source>,
    book: AddressBook,
    sid: String,
    inbox: I,
    timing: Timing,
    verification: Mutex<Verification>,
    registration: Mutex<Option<registration::Registration>>,
    registration_cwd: Option<PathBuf>,
    held: Held,
}

/// Messages a link took whose agent has not read them, by message id. Source
/// keeps them queued.
type Held = Arc<Mutex<BTreeSet<String>>>;

impl<I: Inbox> Link<I> {
    pub fn new(source: Arc<Source>, book: AddressBook, sid: String, inbox: I) -> Self {
        Self {
            source,
            book,
            sid,
            inbox,
            timing: Timing::default(),
            verification: Mutex::default(),
            registration: Mutex::default(),
            registration_cwd: None,
            held: Held::default(),
        }
    }

    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    fn metadata_args(meta: &Metadata) -> serde_json::Map<String, Value> {
        let mut map = match serde_json::to_value(meta) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        for value in map.values_mut() {
            if let Value::String(text) = value {
                *text = field(text);
            }
        }
        map
    }

    /// Note Source's answer on a call that sent `sent`. A registration
    /// starts the lease afresh; a renewal that omits a field keeps it.
    fn verified(&self, answer: &Value, sent: &Attestation, registration: bool) {
        let mut verification = self.verification.lock().unwrap();
        if registration {
            verification.verified = false;
        }
        if let Some(workstation) = answer.get("workstation_id").and_then(Value::as_str) {
            verification.verified = !workstation.is_empty();
        }
        if registration {
            verification.sent = sent.association.clone();
            verification.launch_sent = None;
        } else if sent.association.is_some() {
            verification.sent = sent.association.clone();
        }
        if verification.verified && sent.launch_request.is_some() {
            verification.launch_sent = sent.launch_request.clone();
        }
    }

    /// What to attest now. Source refuses both fields with a messaging grant.
    fn attestation(&self) -> Attestation {
        match self.source.session {
            Some(_) => Attestation::default(),
            None => self.inbox.attestation(),
        }
    }

    /// A start request Source has not taken yet, worth a renewal now: a
    /// verified lease takes it alone, an unverified one only with a token.
    fn launch_pending(&self) -> Option<String> {
        let verification = self.verification.lock().unwrap();
        self.inbox.launch_request().filter(|request| {
            verification.verified && verification.launch_sent.as_ref() != Some(request)
        })
    }

    /// The attestation for one renewal: a token while Source has not
    /// verified the session and the workstation has issued one not yet
    /// sent; a start request Source has not taken. Omitted fields keep the
    /// association, so a late start request never replaces it.
    fn catch_up(&self) -> Option<Attestation> {
        let attestation = self.attestation();
        let verification = self.verification.lock().unwrap();
        let association = attestation
            .association
            .filter(|token| !verification.verified && verification.sent.as_ref() != Some(token));
        let launch_request = attestation.launch_request.filter(|request| {
            verification.launch_sent.as_ref() != Some(request)
                && (verification.verified || association.is_some())
        });
        (association.is_some() || launch_request.is_some()).then_some(Attestation {
            association,
            launch_request,
        })
    }

    async fn register(&self, meta: &Metadata) -> Result<Lease, SourceError> {
        let mut registration = match registration::Registration::begin(
            &self.book,
            &self.sid,
            &self.source.server.name,
            self.registration_cwd.as_deref(),
            self.source.session.is_some(),
        ) {
            Ok(registration) => Some(registration),
            Err(error) => {
                tracing::warn!(%error, "cannot track agent registration proof");
                None
            }
        };
        let checked_at = registration::checked_at();
        let attestation = self.attestation();
        let mut args = Self::metadata_args(meta);
        attestation.add_to(&mut args);
        let held = self.book.get(&self.sid);
        if let Some(address) = &held {
            args.insert("session_id".into(), json!(address));
        }
        let answer = match self
            .source
            .call("register_agent_session", args.into())
            .await
        {
            Err(SourceError::Refused(why)) if held.is_some() && refuses_address(&why) => {
                self.book.forget(&self.sid);
                let mut args = Self::metadata_args(meta);
                attestation.add_to(&mut args);
                self.source
                    .call("register_agent_session", args.into())
                    .await?
            }
            // The grant now names another identity than the saved address:
            // Source derives the address, so ask for this identity's own.
            Err(SourceError::Replaced) if held.is_some() && self.source.session.is_some() => {
                self.book.forget(&self.sid);
                self.source
                    .call("register_agent_session", Self::metadata_args(meta).into())
                    .await?
            }
            other => other?,
        };
        let field = |k: &str| {
            answer
                .get(k)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_string)
        };
        let session_id = field("session_id");
        if let Some(address) = &session_id {
            self.book.put(&self.sid, address);
        }
        match (session_id, field("lease")) {
            (Some(session_id), Some(lease)) => {
                let lease = Lease { session_id, lease };
                self.book.publish(&self.sid, &lease);
                self.verified(&answer, &attestation, true);
                if let Some(registration) = registration.as_mut() {
                    registration.observe(&lease, &answer, checked_at, true);
                }
                *self.registration.lock().unwrap() = registration;
                Ok(lease)
            }
            _ => Err(SourceError::InvalidPayload(
                "register_agent_session answered no session_id or lease".into(),
            )),
        }
    }

    async fn renew(
        &self,
        lease: &Lease,
        meta: &Metadata,
        attestation: Option<&Attestation>,
    ) -> Result<(), SourceError> {
        let mut args = Self::metadata_args(meta);
        if let Some(attestation) = attestation {
            attestation.add_to(&mut args);
        }
        args.insert("session_id".into(), json!(lease.session_id));
        args.insert("lease".into(), json!(lease.lease));
        let checked_at = registration::checked_at();
        let result = self.source.call("renew_agent_session", args.into()).await;
        if let Some(registration) = self.registration.lock().unwrap().as_mut() {
            match &result {
                Ok(answer) => registration.observe(lease, answer, checked_at, false),
                Err(_) => registration.invalidate(),
            }
        }
        let answer = result?;
        self.verified(
            &answer,
            attestation.unwrap_or(&Attestation::default()),
            false,
        );
        Ok(())
    }

    async fn close(&self, lease: &Lease) {
        let args = json!({"session_id": lease.session_id, "lease": lease.lease});
        let _ = tokio::time::timeout(
            self.timing.close,
            self.source.call("close_agent_session", args),
        )
        .await;
    }

    /// The outcome to acknowledge, or none to leave the message queued.
    fn deliver(&self, message: &Value) -> Option<(String, &'static str, String)> {
        let id = message.get("id").and_then(Value::as_str)?.to_string();
        match self.inbox.accept(message) {
            // `settle` acknowledges it, now or on the last pass.
            Ok(()) if self.inbox.one_turn() => {
                self.held.lock().unwrap().insert(id);
                None
            }
            Ok(()) => Some((id, "accepted", String::new())),
            Err(Refusal::Rejected(why)) => {
                self.held.lock().unwrap().remove(&id);
                Some((id, "rejected", why))
            }
            Err(Refusal::Later(why)) => {
                tracing::warn!(sid = self.sid, %why, "agent network message left queued");
                None
            }
        }
    }

    async fn acknowledge(
        &self,
        lease: &Lease,
        id: &str,
        outcome: &str,
        reason: &str,
    ) -> Result<(), SourceError> {
        let args = json!({"session_id": lease.session_id, "lease": lease.lease,
            "message_id": id, "outcome": outcome, "reason": reason});
        self.source.call("ack_agent_message", args).await.map(drop)
    }

    /// Acknowledge the held messages whose outcome is known now. One that
    /// fails or hangs stays held and holds up no other: this may be the last
    /// pass before the registration closes.
    async fn settle(&self, lease: &Lease) -> Result<(), SourceError> {
        let held = self.held.lock().unwrap().clone();
        let mut due: Vec<futures::future::BoxFuture<'_, _>> = Vec::new();
        for id in held {
            if let Some((outcome, reason)) = self.inbox.outcome(&id) {
                due.push(Box::pin(async move {
                    let result = self.acknowledge(lease, &id, outcome, &reason).await;
                    (id, result)
                }));
            }
        }
        let mut acknowledged = futures::stream::iter(due).buffer_unordered(8);
        let mut failed = Ok(());
        while let Some((id, result)) = acknowledged.next().await {
            match result {
                // Refused: Source no longer has the message.
                Ok(()) | Err(SourceError::Refused(_)) => {
                    self.held.lock().unwrap().remove(&id);
                }
                Err(error @ (SourceError::Replaced | SourceError::Ended)) => return Err(error),
                Err(error) => failed = Err(error),
            }
        }
        failed
    }

    fn end_unread(&self) {
        let held = self.held.lock().unwrap().clone();
        self.inbox.end_unread(&held);
    }

    async fn poll(&self, lease: &Lease) -> Result<(), SourceError> {
        let args = json!({"session_id": lease.session_id, "lease": lease.lease});
        let answer = self.source.call("receive_agent_messages", args).await?;
        for message in answer
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some((id, outcome, reason)) = self.deliver(message) {
                self.acknowledge(lease, &id, outcome, &reason).await?;
            }
        }
        Ok(())
    }

    async fn open_stream(
        &self,
        lease: &Lease,
        rejected: Option<&str>,
    ) -> Result<(Ws, String), StreamError> {
        let (url, token) = self.source.stream_credential(rejected).await?;
        let refused = || StreamError::Refused {
            token: Some(token.clone()),
        };
        let mut request = url.as_str().into_client_request().map_err(|_| refused())?;
        let headers = request.headers_mut();
        for (name, value) in [
            ("authorization", format!("Bearer {token}")),
            ("x-kory-agent-session", lease.session_id.clone()),
            ("x-kory-agent-lease", lease.lease.clone()),
        ] {
            let value = value.parse().map_err(|_| refused())?;
            headers.insert(name, value);
        }
        install_crypto();
        match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request)).await
        {
            Ok(Ok((ws, _))) => Ok((ws, token)),
            Ok(Err(tungstenite::Error::Http(response))) if response.status().is_client_error() => {
                Err(refused())
            }
            _ => Err(StreamError::Unavailable),
        }
    }

    /// Serve one lease until it ends, is replaced, or the session stops.
    async fn connected(
        &self,
        lease: &Lease,
        meta: &mut Metadata,
        stop: &mut watch::Receiver<bool>,
    ) -> Exit {
        let t = self.timing;
        let mut stream: Option<Ws> = None;
        let mut token: Option<String> = None;
        let mut rejected: Option<String> = None;
        let mut stream_due = Instant::now();
        let mut stream_backoff = t.backoff_min;
        let mut last_frame = Instant::now();
        let mut renew_due = Instant::now() + t.renew_every;
        let mut poll_due = Instant::now();
        let mut meta_due = Instant::now() + t.metadata_every;
        let mut settle_due = Instant::now();
        let mut launch_woken: Option<String> = None;
        let mut ticker = tokio::time::interval(t.tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stopped(stop) => return Exit::Stop,
                frame = next_frame(&mut stream) => {
                    last_frame = Instant::now();
                    match frame {
                        Frame::Json(value) => {
                            if value.get("type").and_then(Value::as_str) != Some("message") {
                                continue;
                            }
                            let Some((id, outcome, reason)) = self.deliver(&value["message"]) else {
                                continue;
                            };
                            let ack = json!({"type": "ack", "message_id": id,
                                "outcome": outcome, "reason": reason});
                            let sent = match stream.as_mut() {
                                Some(ws) => ws.send(Message::Text(ack.to_string().into())).await,
                                None => continue,
                            };
                            if sent.is_err() {
                                stream = None;
                                stream_due = Instant::now();
                            }
                        }
                        Frame::Closed(code) => {
                            stream = None;
                            match code {
                                Some(4401) => {
                                    rejected = token.take();
                                    stream_due = Instant::now();
                                }
                                Some(4403 | 4409) => return Exit::Obsolete,
                                Some(4410) => return Exit::Ended,
                                _ => {
                                    stream_due = Instant::now() + stream_backoff;
                                    stream_backoff = (stream_backoff * 2).min(t.backoff_max);
                                }
                            }
                        }
                    }
                }
                _ = ticker.tick() => {
                    // Once per request: a failed renewal retries on the
                    // metadata schedule.
                    if let Some(request) = self.launch_pending()
                        && launch_woken.as_ref() != Some(&request)
                    {
                        launch_woken = Some(request);
                        meta_due = Instant::now();
                    }
                    let now = Instant::now();
                    if stream.is_some() && now.duration_since(last_frame) > t.silence {
                        stream = None;
                        stream_due = now;
                    }
                    if stream.is_none() && now >= stream_due {
                        match self.open_stream(lease, rejected.as_deref()).await {
                            Ok((ws, used)) => {
                                stream = Some(ws);
                                token = Some(used);
                                rejected = None;
                                last_frame = Instant::now();
                                stream_backoff = t.backoff_min;
                            }
                            // A refused bearer is refreshed once at once,
                            // then the handshake waits while the link polls.
                            Err(StreamError::Refused { token: Some(used) }) if rejected.is_none() => {
                                rejected = Some(used);
                            }
                            Err(StreamError::Refused { .. }) => {
                                rejected = None;
                                stream_due = Instant::now() + t.refused_retry;
                            }
                            Err(StreamError::Unavailable) => {
                                stream_due = Instant::now() + stream_backoff;
                                stream_backoff = (stream_backoff * 2).min(t.backoff_max);
                            }
                        }
                    }
                    if now >= meta_due {
                        meta_due = now + t.metadata_every;
                        let Some(current) = self.inbox.metadata().await else {
                            return Exit::Stop;
                        };
                        let catch_up = self.catch_up();
                        if current != *meta || catch_up.is_some() {
                            match self.renew(lease, &current, catch_up.as_ref()).await {
                                Ok(()) => {
                                    *meta = current;
                                    renew_due = Instant::now() + t.renew_every;
                                }
                                Err(SourceError::Replaced) => return Exit::Obsolete,
                                Err(SourceError::Ended) => return Exit::Ended,
                                Err(_) => {}
                            }
                        }
                    }
                    let now = Instant::now();
                    // Stream heartbeats keep the lease alive. A renewal also
                    // confirms the lease's current workstation association, or
                    // the registration of a session with a messaging grant.
                    let confirms = self.source.session.is_some()
                        || self.verification.lock().unwrap().verified;
                    if (stream.is_none() || confirms) && now >= renew_due {
                        renew_due = now + t.renew_every;
                        match self.renew(lease, meta, None).await {
                            Err(SourceError::Replaced) => return Exit::Obsolete,
                            Err(SourceError::Ended) => return Exit::Ended,
                            _ => {}
                        }
                    }
                    if now >= settle_due {
                        match self.settle(lease).await {
                            Ok(()) => {}
                            Err(SourceError::Replaced) => return Exit::Obsolete,
                            Err(SourceError::Ended) => return Exit::Ended,
                            Err(_) => settle_due = now + t.poll_every,
                        }
                    }
                    if stream.is_none() && now >= poll_due {
                        poll_due = now + t.poll_every;
                        match self.poll(lease).await {
                            Err(SourceError::Replaced) => return Exit::Obsolete,
                            Err(SourceError::Ended) => return Exit::Ended,
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// Register, stay connected, and close on stop. Returns when the session
    /// stops or a newer registration owns its address.
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        while self.inbox.awaiting_parent() {
            tokio::select! {
                _ = stopped(&mut stop) => return,
                _ = tokio::time::sleep(self.timing.backoff_min) => {}
            }
        }
        let Some(mut meta) = self.inbox.metadata().await else {
            return;
        };
        let mut backoff = self.timing.backoff_min;
        loop {
            let registered = tokio::select! {
                _ = stopped(&mut stop) => return,
                registered = self.register(&meta) => registered,
            };
            let lease = match registered {
                Ok(lease) => {
                    backoff = self.timing.backoff_min;
                    lease
                }
                Err(SourceError::InvalidPayload(why)) if self.book.get(&self.sid).is_none() => {
                    tracing::warn!(
                        sid = self.sid,
                        %why,
                        "agent network registration may have issued an address; stopping this link"
                    );
                    return;
                }
                Err(err) => {
                    tracing::debug!(sid = self.sid, %err, "agent network registration failed");
                    tokio::select! {
                        _ = stopped(&mut stop) => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(self.timing.backoff_max);
                    continue;
                }
            };
            // A request in progress must not use up the time a one-turn
            // session has to close. Every message it took is held by then;
            // another session's link would leave one saved, unacknowledged.
            let mut ending = stop.clone();
            let exit = tokio::select! {
                _ = stopped(&mut ending), if self.inbox.one_turn() => Exit::Stop,
                exit = self.connected(&lease, &mut meta, &mut stop) => exit,
            };
            self.registration.lock().unwrap().take();
            self.book.retire(&self.sid, &lease);
            match exit {
                Exit::Stop => {
                    self.end_unread();
                    // `shutdown` allows `close` in all: keep half to close.
                    let last_pass = self.timing.close / 2;
                    let _ = tokio::time::timeout(last_pass, self.settle(&lease)).await;
                    self.close(&lease).await;
                    return;
                }
                Exit::Obsolete => {
                    tracing::warn!(
                        sid = self.sid,
                        address = lease.session_id,
                        "agent network: a newer registration owns this session's address; \
                         this router stops serving it"
                    );
                    return;
                }
                // Source expired what it still had queued.
                Exit::Ended => {
                    self.end_unread();
                    self.held.lock().unwrap().clear();
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// The router's sessions
// ----------------------------------------------------------------------

/// A delegate's parent address, last seen live: kept while the parent is
/// between leases, so a registered delegate never loses its parent.
#[derive(Default)]
pub struct ParentAddress(Mutex<String>);

impl ParentAddress {
    pub fn current(&self, book: &AddressBook, parent: Option<&str>) -> String {
        let mut known = self.0.lock().unwrap();
        if let Some(live) = parent.and_then(|p| book.live(p)) {
            *known = live;
        }
        known.clone()
    }
}

struct SessionInbox {
    shared: Arc<Shared>,
    sid: String,
    /// A delegate's parent router session.
    parent: Option<String>,
    /// The addresses on this network, for the parent's.
    book: AddressBook,
    /// The parent's checkout joins this same network.
    parent_joins: bool,
    parent_address: ParentAddress,
    repo: String,
    workstation: String,
    /// Not asked in a ticket's folder: the command runs outside its isolation,
    /// and `gh` obeys the git configuration it finds there.
    pr: PrLookup,
    association_file: Option<PathBuf>,
    reply: Reply,
    /// The host ends the session with the turn it opened it for, so a saved
    /// message may never be read: only a read one is acknowledged.
    one_turn: bool,
}

/// Why a one-turn session's unread message is withdrawn. Closing the
/// registration expires it at Source, so this is acknowledged only when a
/// close was lost and a later registration receives the message again.
const SESSION_ENDED: &str = "the session ended before its agent read this message";

/// Whether the agent of `sid` read a message `queue_message` saved, and why
/// the message was withdrawn.
fn saved_message(
    store: &StateStore,
    sid: &str,
    message_id: &str,
) -> Option<(bool, Option<InputWithdrawal>)> {
    let id = format!("{INPUT_PREFIX}{message_id}");
    if let Ok(input) = crate::session_input::status(store, sid, &id) {
        return Some((input.acknowledged, input.withdrawn));
    }
    let input = crate::planner_input::status(store, sid, &id).ok()?;
    Some((input.delivered || input.acknowledged, input.withdrawn))
}

/// Whether an earlier one-turn run of `sid` ended before its agent read this.
fn ended_unread(store: &StateStore, sid: &str, message_id: &str) -> bool {
    matches!(saved_message(store, sid, message_id),
        Some((false, Some(withdrawn))) if withdrawn.reason == SESSION_ENDED)
}

/// What became of a message `queue_message` saved for `sid`.
fn read_outcome(store: &StateStore, sid: &str, message_id: &str) -> Option<(&'static str, String)> {
    let (read, withdrawn) = saved_message(store, sid, message_id)?;
    match withdrawn {
        _ if read => Some(("accepted", String::new())),
        Some(withdrawn) if withdrawn.reason != SESSION_ENDED => {
            Some(("rejected", withdrawn.reason))
        }
        _ => None,
    }
}

/// Withdraw the messages no agent has read, so that no later resume shows a
/// message whose sender was told it expired.
fn withdraw_unread(store: &StateStore, sid: &str, message_ids: &BTreeSet<String>) {
    for message_id in message_ids {
        if read_outcome(store, sid, message_id).is_some() {
            continue;
        }
        let id = format!("{INPUT_PREFIX}{message_id}");
        let withdrawn = if crate::session_input::status(store, sid, &id).is_ok() {
            crate::session_input::withdraw_unread(store, sid, &id, SESSION_ENDED)
        } else {
            crate::planner_input::withdraw_unread(store, sid, &id, SESSION_ENDED)
        };
        if let Err(error) = withdrawn {
            tracing::warn!(sid, %error, "an unread agent network message was not withdrawn");
        }
    }
}

/// The pull request of a checkout's branch: looked up again when the branch
/// changes, and every `every` while it does not, so a pull request opened,
/// closed or replaced later is followed.
pub struct PrLookup {
    command: Vec<String>,
    every: Duration,
    /// The branch last looked up, when, and its pull request.
    last: tokio::sync::Mutex<Option<(Option<String>, Instant, String)>>,
}

impl PrLookup {
    pub fn new(command: Vec<String>, every: Duration) -> Self {
        Self {
            command,
            every,
            last: tokio::sync::Mutex::new(None),
        }
    }

    pub async fn number(&self, branch: Option<&str>, cwd: &Path) -> String {
        let mut last = self.last.lock().await;
        if let Some((seen, at, pr)) = &*last
            && seen.as_deref() == branch
            && at.elapsed() < self.every
        {
            return pr.clone();
        }
        let known = last
            .take()
            .filter(|(seen, _, _)| seen.as_deref() == branch)
            .map(|(_, _, pr)| pr);
        // A failed lookup keeps the branch's last known pull request.
        let pr = match pr_number(&self.command, cwd).await {
            Some(pr) => pr,
            None => known.unwrap_or_default(),
        };
        *last = Some((branch.map(str::to_string), Instant::now(), pr.clone()));
        pr
    }
}

/// The pull request `command` reports (empty for none); `None` when it fails.
async fn pr_number(command: &[String], cwd: &Path) -> Option<String> {
    let (program, args) = command.split_first()?;
    let run = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(COMMAND_TIMEOUT, run).await {
        Ok(Ok(output)) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let digits: String = text
                .trim()
                .trim_start_matches('#')
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            Some(digits)
        }
        _ => None,
    }
}

impl Inbox for SessionInbox {
    async fn metadata(&self) -> Option<Metadata> {
        let live = match &self.parent {
            Some(parent) => {
                crate::delegate_message::runs(&self.shared, parent, &self.sid)
                    || self.one_turn && reassigned(&self.shared, &self.sid)
            }
            None => self.shared.sessions.lock().unwrap().contains_key(&self.sid),
        };
        if !live {
            return None;
        }
        let session = self.shared.state.lock().unwrap().get(&self.sid)?;
        let task = session.title.unwrap_or_default();
        let cwd = session.cwd;
        // Asked each time: a session can adopt a ticket's run after it joined.
        let trust = Trust::of(&self.shared, &self.sid);
        let branch = {
            let (cwd, trust) = (cwd.clone(), trust.clone());
            tokio::task::spawn_blocking(move || read(&cwd, Read::Branch, trust))
                .await
                .ok()
                .flatten()
        };
        let pr = match trust {
            Trust::Host => self.pr.number(branch.as_deref(), &cwd).await,
            Trust::Ticket(_) => String::new(),
        };
        let parent_session = self
            .parent_address
            .current(&self.book, self.parent.as_deref());
        let ticket = ticket_in(
            &self.shared.cfg.ticket_context,
            &[branch.as_deref().unwrap_or_default(), &task],
        );
        Some(Metadata {
            task,
            repo: self.repo.clone(),
            workstation: self.workstation.clone(),
            ticket,
            pr,
            client: CLIENT.into(),
            parent_session,
        })
    }

    fn accept(&self, message: &Value) -> Result<(), Refusal> {
        queue_message(
            &self.shared.state.lock().unwrap(),
            &self.sid,
            message,
            self.reply,
        )
    }

    fn one_turn(&self) -> bool {
        self.one_turn
    }

    fn outcome(&self, message_id: &str) -> Option<(&'static str, String)> {
        read_outcome(&self.shared.state.lock().unwrap(), &self.sid, message_id)
    }

    fn end_unread(&self, message_ids: &BTreeSet<String>) {
        withdraw_unread(&self.shared.state.lock().unwrap(), &self.sid, message_ids);
    }

    fn attestation(&self) -> Attestation {
        Attestation {
            association: self
                .association_file
                .as_deref()
                .and_then(|path| association_token(path, chrono::Utc::now())),
            launch_request: self.launch_request(),
        }
    }

    fn launch_request(&self) -> Option<String> {
        match self.parent {
            Some(_) => None,
            None => self
                .shared
                .agent_network
                .launch_requests
                .lock()
                .unwrap()
                .get(&self.sid)
                .cloned(),
        }
    }

    fn awaiting_parent(&self) -> bool {
        self.parent_joins
            && self
                .parent
                .as_deref()
                .is_some_and(|parent| self.book.live(parent).is_none())
    }
}

enum Joined {
    /// The session joins no network.
    Skipped,
    Running {
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
        source: Arc<Source>,
        held: Held,
    },
}

/// Whether the ended delegate `sid` has input that goes to its planner
/// assignment instead, while this router still runs its parent.
fn reassigned(shared: &Shared, sid: &str) -> bool {
    crate::session_input::delegate_parent(sid)
        .is_some_and(|parent| shared.sessions.lock().unwrap().contains_key(parent))
        && crate::session_input::awaits_assignment(&shared.state.lock().unwrap(), sid)
}

/// A checkout's network, and what a messaging grant would do there.
struct Route {
    network: AgentNetworkConfig,
    server: RemoteServer,
    repo: String,
    grants: Grants,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grants {
    /// The network takes none: every session keeps the ordinary path.
    Ignored,
    Used,
    /// The project chose an account. The grant speaks for another identity,
    /// and the account must not speak for the grant's: no messaging.
    Conflict,
}

impl Route {
    /// Whether a session joins with its grant; none when it may not join.
    fn joins_with(&self, has_grant: bool) -> Option<bool> {
        match (has_grant, self.grants) {
            (true, Grants::Conflict) => None,
            (true, Grants::Used) => Some(true),
            _ => Some(false),
        }
    }
}

fn route(networks: &[AgentNetworkConfig], cwd: &Path, trust: Trust) -> Option<Route> {
    let (network, server, repo) = resolve_as(networks, cwd, trust)?;
    let grants = if network.messaging_credential_command.is_none() {
        Grants::Ignored
    } else if crate::mcp_oauth::account_chosen(cwd, &server) {
        Grants::Conflict
    } else {
        Grants::Used
    };
    Some(Route {
        network,
        server,
        repo,
        grants,
    })
}

/// The links of this router's sessions, by router session id.
#[derive(Default)]
pub struct Links {
    joined: Mutex<HashMap<String, Joined>>,
    /// Links told to stop that may still be closing their registration.
    closing: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The start request each session was launched for, held in memory
    /// only: sent on that session's registration, never another's.
    launch_requests: Mutex<HashMap<String, String>>,
    /// The messaging grant of each session, held in memory only. A session
    /// keeps the one its link started with.
    grants: Mutex<HashMap<String, Arc<str>>>,
    /// The sessions their host opened for one turn. A link keeps the rule it
    /// started with, and a delegate follows its parent.
    one_turn: Mutex<HashSet<String>>,
    receipts: Receipts,
    /// Set by `shutdown`, under the `joined` lock: no link starts after it.
    ended: std::sync::atomic::AtomicBool,
}

impl Links {
    /// Whether the session's running link uses a grant; none without a link.
    fn granted(&self, sid: &str) -> Option<bool> {
        match self.joined.lock().unwrap().get(sid) {
            Some(Joined::Running { source, .. }) => Some(source.session.is_some()),
            _ => None,
        }
    }

    fn grant(&self, sid: &str) -> Option<Arc<str>> {
        self.grants.lock().unwrap().get(sid).cloned()
    }
}

/// A `session/update` the adapter serving `sid` sent this router.
pub(crate) fn note_update(shared: &Shared, sid: &str, params: &Value) {
    let holder = crate::session_input::delegate_parent(sid).unwrap_or(sid);
    if shared.agent_network.grant(holder).is_some() {
        shared.agent_network.receipts.note(sid, &params["update"]);
    }
}

/// The mark that `sid` holds a grant, for the `send-input` command, which runs
/// outside this process. It says nothing about the grant.
pub(crate) fn grant_mark(state_file: &Path, sid: &str) -> PathBuf {
    AddressBook::new(state_file, "granted").file(sid)
}

/// Hold the host's `_meta.router_acp` messaging grant, start request and
/// `one_turn` mark of a session/new, load or resume for that session's
/// registration. Call under the `sessions` lock that
/// makes the session visible, so its first registration already carries
/// both and the supervisor's cleanup never drops them. A lease that registered
/// earlier takes the start request on its next renewal; a grant that arrives
/// after the session's link started is ignored, so its path never changes.
pub fn note_host_meta(
    shared: &Shared,
    sid: &str,
    meta: Option<&agent_client_protocol::schema::v1::Meta>,
) {
    if shared.cfg.agent_networks.is_empty() {
        return;
    }
    let field = |name: &str| {
        meta.and_then(|m| m.get("router_acp"))
            .and_then(|r| r.get(name))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    };
    let links = &shared.agent_network;
    if let Some(request) = field("launch_request") {
        links
            .launch_requests
            .lock()
            .unwrap()
            .insert(sid.to_string(), request.to_string());
    }
    let joined = links.joined.lock().unwrap();
    if joined.contains_key(sid) {
        return;
    }
    let one_turn = meta
        .and_then(|m| m.get("router_acp"))
        .and_then(|r| r.get("one_turn"))
        .and_then(Value::as_bool)
        .unwrap_or_default();
    {
        let mut marked = links.one_turn.lock().unwrap();
        if one_turn {
            marked.insert(sid.to_string());
        } else {
            marked.remove(sid);
        }
    }
    let mark = grant_mark(&shared.cfg.state_file, sid);
    let Some(grant) = field("messaging_grant") else {
        links.grants.lock().unwrap().remove(sid);
        let _ = std::fs::remove_file(mark);
        return;
    };
    let marked = std::fs::create_dir_all(mark.parent().unwrap_or(Path::new(".")))
        .and_then(|()| std::fs::write(&mark, ""));
    if let Err(error) = marked {
        tracing::warn!(sid, %error, "cannot mark a session that holds a messaging grant");
    }
    links
        .grants
        .lock()
        .unwrap()
        .insert(sid.to_string(), grant.into());
}

fn start(
    shared: &Arc<Shared>,
    sid: &str,
    Route {
        network,
        server,
        repo,
        ..
    }: Route,
    grant: Option<Arc<str>>,
    parent_joins: bool,
    cwd: PathBuf,
) -> Joined {
    let parent = crate::session_input::delegate_parent(sid);
    let mut source = Source::new(shared.mcp_broker.clone(), server.clone(), &network);
    let mut reply = Reply::Command;
    if let (Some(grant), Some(helper)) = (grant, &network.messaging_credential_command) {
        // The digest keeps the adapter's own session id out of the request.
        let delegate = parent.map(|_| digest_hex(sid));
        source = source.for_session(SessionCredentials::new(
            helper.clone(),
            server,
            grant,
            delegate,
        ));
        reply = Reply::Tool;
    }
    let source = Arc::new(source);
    let state_file = shared.state.lock().unwrap().path().to_path_buf();
    let book = AddressBook::new(&state_file, &source.key());
    let inbox = SessionInbox {
        shared: shared.clone(),
        sid: sid.to_string(),
        parent: parent.map(str::to_string),
        book: AddressBook::new(&state_file, &source.key()),
        parent_joins,
        parent_address: ParentAddress::default(),
        repo,
        workstation: network.workstation.clone().unwrap_or_else(hostname),
        pr: PrLookup::new(network.pr_command.clone(), PR_EVERY),
        association_file: network.workstation_association_file.clone(),
        reply,
        one_turn: shared
            .agent_network
            .one_turn
            .lock()
            .unwrap()
            .contains(parent.unwrap_or(sid)),
    };
    let (stop, stopped) = watch::channel(false);
    let mut link = Link::new(source.clone(), book, sid.to_string(), inbox);
    link.registration_cwd = Some(cwd);
    Joined::Running {
        stop,
        held: link.held.clone(),
        task: tokio::spawn(link.run(stopped)),
        source,
    }
}

async fn reconcile(shared: &Arc<Shared>) {
    let mut loaded: Vec<String> = shared
        .sessions
        .lock()
        .unwrap()
        .keys()
        .filter(|sid| crate::session_input::delegate_parent(sid).is_none())
        .cloned()
        .collect();
    loaded.extend(crate::delegate_message::children(shared));
    let holding: Vec<String> = shared
        .agent_network
        .joined
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, link)| {
            matches!(link, Joined::Running { held, .. } if !held.lock().unwrap().is_empty())
        })
        .map(|(sid, _)| sid.clone())
        .collect();
    loaded.extend(holding.into_iter().filter(|sid| reassigned(shared, sid)));
    let fresh: Vec<String> = {
        let mut joined = shared.agent_network.joined.lock().unwrap();
        if shared.agent_network.ended.load(Ordering::SeqCst) {
            return;
        }
        let mut closing = shared.agent_network.closing.lock().unwrap();
        closing.retain(|task| !task.is_finished());
        joined.retain(|sid, link| {
            if loaded.contains(sid) {
                return true;
            }
            if let Joined::Running { stop, task, .. } = std::mem::replace(link, Joined::Skipped) {
                let _ = stop.send(true);
                closing.push(task);
            }
            false
        });
        let fresh = loaded
            .into_iter()
            .filter(|sid| !joined.contains_key(sid))
            .collect::<Vec<_>>();
        for sid in &fresh {
            joined.insert(sid.clone(), Joined::Skipped);
        }
        fresh
    };
    for sid in fresh {
        let Some(cwd) = shared.state.lock().unwrap().get(&sid).map(|s| s.cwd) else {
            continue;
        };
        let parent = crate::session_input::delegate_parent(&sid);
        let grant = shared.agent_network.grant(parent.unwrap_or(&sid));
        let parent_granted = parent.and_then(|parent| shared.agent_network.granted(parent));
        let trust = Trust::of(shared, &sid);
        let parent_cwd = parent
            .and_then(|parent| shared.state.lock().unwrap().get(parent))
            .map(|s| s.cwd);
        let parent_checkout = parent
            .zip(parent_cwd)
            .map(|(parent, cwd)| (Trust::of(shared, parent), cwd));
        let networks = shared.cfg.agent_networks.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            let own = route(&networks, &cwd, trust)?;
            let has_grant = grant.is_some();
            let Some(granted) = own.joins_with(has_grant) else {
                tracing::warn!(
                    checkout = %cwd.display(),
                    "no agent messaging: the project's chosen MCP account conflicts with this \
                     session's messaging grant"
                );
                return None;
            };
            let grant = grant.filter(|_| granted);
            let parent_joins = parent_checkout
                .and_then(|(trust, cwd)| route(&networks, &cwd, trust))
                .is_some_and(|parent| {
                    parent.server.store_key() == own.server.store_key()
                        && parent_granted.or_else(|| parent.joins_with(has_grant)) == Some(granted)
                });
            Some((own, grant, parent_joins, cwd))
        })
        .await
        .ok()
        .flatten();
        if let Some((resolved, grant, parent_joins, cwd)) = resolved {
            let link = start(shared, &sid, resolved, grant, parent_joins, cwd);
            let mut joined = shared.agent_network.joined.lock().unwrap();
            match joined.get_mut(&sid) {
                Some(slot) => *slot = link,
                // The session closed while its network was resolved.
                None => {
                    if let Joined::Running { stop, task, .. } = link {
                        let _ = stop.send(true);
                        shared.agent_network.closing.lock().unwrap().push(task);
                    }
                }
            }
        }
    }
    // Under the sessions lock: a session loaded meanwhile notes its request
    // only after it is in `sessions`.
    let sessions = shared.sessions.lock().unwrap();
    shared
        .agent_network
        .launch_requests
        .lock()
        .unwrap()
        .retain(|sid, _| sessions.contains_key(sid));
    let joined = shared.agent_network.joined.lock().unwrap();
    shared
        .agent_network
        .grants
        .lock()
        .unwrap()
        .retain(|sid, _| sessions.contains_key(sid) || joined.contains_key(sid));
    shared
        .agent_network
        .one_turn
        .lock()
        .unwrap()
        .retain(|sid| sessions.contains_key(sid) || joined.contains_key(sid));
    shared.agent_network.receipts.retain(|sid| {
        let holder = crate::session_input::delegate_parent(sid).unwrap_or(sid);
        sessions.contains_key(holder)
    });
}

/// The supervisor `serve` runs: each loaded session gets its link, each
/// closed session's link closes. None without configured networks.
pub fn spawn(shared: &Arc<Shared>) -> Option<tokio::task::JoinHandle<()>> {
    if shared.cfg.agent_networks.is_empty() {
        return None;
    }
    let shared = shared.clone();
    Some(tokio::spawn(async move {
        loop {
            reconcile(&shared).await;
            tokio::time::sleep(SUPERVISE_EVERY).await;
        }
    }))
}

/// Close every registration this router holds, bounded by `within`.
pub async fn shutdown(shared: &Shared, within: Duration) {
    let mut tasks: Vec<_> = shared
        .agent_network
        .closing
        .lock()
        .unwrap()
        .drain(..)
        .collect();
    let running: Vec<(String, Joined)> = {
        let mut joined = shared.agent_network.joined.lock().unwrap();
        shared.agent_network.ended.store(true, Ordering::SeqCst);
        joined.drain().collect()
    };
    for (sid, link) in running {
        if let Joined::Running {
            stop, task, held, ..
        } = link
        {
            // Now, not when the link gets to it: a link busy with a slow
            // Source must not leave the wake loop an unread message to start.
            let held = held.lock().unwrap().clone();
            withdraw_unread(&shared.state.lock().unwrap(), &sid, &held);
            let _ = stop.send(true);
            tasks.push(task);
        }
    }
    if tasks.is_empty() {
        return;
    }
    let _ = tokio::time::timeout(within, futures::future::join_all(tasks)).await;
}

/// The router sessions with a live link (tests and status).
pub fn joined_sessions(shared: &Shared) -> Vec<String> {
    shared
        .agent_network
        .joined
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, link)| matches!(link, Joined::Running { .. }))
        .map(|(sid, _)| sid.clone())
        .collect()
}

// ----------------------------------------------------------------------
// Sending with a messaging grant (router tools)
// ----------------------------------------------------------------------

pub const SEND_TOOL_NAME: &str = "agent_message_send";
pub const STATUS_TOOL_NAME: &str = "agent_message_status";
pub const FIND_TOOL_NAME: &str = "agent_message_find";
pub(crate) const SESSION_TOOLS: [&str; 3] = [SEND_TOOL_NAME, STATUS_TOOL_NAME, FIND_TOOL_NAME];

/// Whether `sid`, or a delegate of it, messages with a grant when it works in
/// `cwd`: its router connection then carries the tools.
pub(crate) fn sends_with_grant(shared: &Shared, sid: &str, cwd: &Path) -> bool {
    shared.agent_network.grant(sid).is_some()
        && route(&shared.cfg.agent_networks, cwd, Trust::of(shared, sid))
            .is_some_and(|route| route.grants == Grants::Used)
}

pub(crate) fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": FIND_TOOL_NAME,
            "description": "Find running agent sessions to message. Each has its address \
                 (session_id), task, owner, repository and can_message: whether this session \
                 may message it. Every filter is optional.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "workstation": { "type": "string" },
                    "repo": { "type": "string" },
                    "ticket": { "type": "string" },
                    "query": { "type": "string" }
                }
            }
        }),
        json!({
            "name": SEND_TOOL_NAME,
            "description": "Send a message to another agent on the agent network, from this \
                 session. The recipient sees this session's address and can answer; the answer \
                 arrives as a message here. Returns a message_id for agent_message_status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "The recipient's address, from agent_message_find or a \
                             message you received."
                    },
                    "message": { "type": "string" },
                    "id": {
                        "type": "string",
                        "description": "A new id you choose for this message. Repeating the call \
                             with the same id never sends it twice."
                    },
                    "interrupt": {
                        "type": "boolean",
                        "default": false,
                        "description": "Interrupt the recipient's running turn instead of \
                             waiting until it is idle."
                    }
                },
                "required": ["to", "message", "id"]
            }
        }),
        json!({
            "name": STATUS_TOOL_NAME,
            "description": "The delivery status of a message this session sent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": {
                        "type": "string",
                        "description": "The message_id agent_message_send returned."
                    }
                },
                "required": ["message_id"]
            }
        }),
    ]
}

#[derive(serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FindArgs {
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workstation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    to: String,
    message: String,
    id: String,
    #[serde(default)]
    interrupt: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    message_id: String,
}

enum SessionCall {
    Find(FindArgs),
    Send(SendArgs),
    Status(StatusArgs),
}

impl SessionCall {
    fn parse(tool: &str, arguments: Value) -> Result<Self, String> {
        // A call without arguments may omit them.
        let arguments = match arguments {
            Value::Null => json!({}),
            given => given,
        };
        match tool {
            FIND_TOOL_NAME => serde_json::from_value(arguments).map(Self::Find),
            SEND_TOOL_NAME => serde_json::from_value(arguments).map(Self::Send),
            _ => serde_json::from_value(arguments).map(Self::Status),
        }
        .map_err(|error| format!("invalid {tool} arguments: {error}"))
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Find(_) => FIND_TOOL_NAME,
            Self::Send(_) => SEND_TOOL_NAME,
            Self::Status(_) => STATUS_TOOL_NAME,
        }
    }
}

/// Run one of `tool_definitions` for a connection that claims to be `sid`.
/// Until the connection has proved it, the answer is a receipt: a send then
/// runs once the receipt is back, the others are asked for again.
pub(crate) async fn call_session_tool(
    shared: &Arc<Shared>,
    caller: &Arc<Caller>,
    sid: &str,
    tool: &str,
    arguments: Value,
) -> Result<Value, String> {
    let source = session_source(shared, sid)?;
    let call = SessionCall::parse(tool, arguments)?;
    if caller.is_proven().await {
        return match call {
            SessionCall::Find(args) => source
                .call("find_agent_sessions", json!(args))
                .await
                .map_err(|error| error.to_string()),
            SessionCall::Send(args) => {
                let sending = caller.track_send(&args.id);
                let result = send_as(shared, sid, &args).await;
                sending.end(result.clone());
                result
            }
            SessionCall::Status(args) => {
                let id = match caller.send_result(&args.message_id).await {
                    Some(sent) => sent?["message_id"].as_str().map(str::to_string),
                    None => None,
                };
                status_via(&source, "", id.as_deref().unwrap_or(&args.message_id)).await
            }
        };
    }
    let answer = match &call {
        SessionCall::Send(args) => json!({
            "status": "sending",
            "message_id": args.id,
            "next": format!("Check with {STATUS_TOOL_NAME} that it was sent."),
        }),
        _ => json!({
            "status": "connected",
            "next": format!("Call {tool} again now for the result. If this answer repeats, this agent cannot use the tool."),
        }),
    };
    let receipts = &shared.agent_network.receipts;
    let (answer, returned) = receipts.issue(caller, sid, call.name(), answer);
    let (shared, caller, sid) = (shared.clone(), caller.clone(), sid.to_string());
    let sending = match call {
        SessionCall::Send(args) => Some((caller.track_send(&args.id), args)),
        _ => None,
    };
    tokio::spawn(async move {
        let proven = matches!(
            tokio::time::timeout(RECEIPT_LIFE, returned).await,
            Ok(Ok(()))
        );
        if proven {
            caller.prove();
        }
        if let Some((sending, args)) = sending {
            let result = if proven {
                send_as(&shared, &sid, &args).await
            } else {
                Err("not sent: this session's agent never reported the call's result".into())
            };
            if let Err(error) = &result {
                tracing::warn!(sid, error, "an agent message was not sent");
            }
            sending.end(result);
        }
    });
    Ok(answer)
}

fn session_source(shared: &Shared, sid: &str) -> Result<Arc<Source>, String> {
    match shared.agent_network.joined.lock().unwrap().get(sid) {
        Some(Joined::Running { source, .. }) if source.session.is_some() => Ok(source.clone()),
        _ => Err("this session is not on the agent network yet; try again shortly".into()),
    }
}

async fn send_as(shared: &Shared, sid: &str, args: &SendArgs) -> Result<Value, String> {
    let source = session_source(shared, sid)?;
    let state_file = shared.state.lock().unwrap().path().to_path_buf();
    let from = AddressBook::new(&state_file, &source.key())
        .live(sid)
        .ok_or("this session is not registered on the agent network yet; try again shortly")?;
    // A delegate acts under its parent's claim. Each send asks for itself, so
    // one that waited for its receipt is asked about after that wait.
    let owner = crate::session_input::delegate_parent(sid).unwrap_or(sid);
    let proof = check_live(shared, owner, Step::Message)
        .await
        .map_err(|refusal| refusal.to_string())?
        .proof();
    let guard = Guard {
        shared,
        owner,
        proof,
    };
    let message = message_args(
        Some(&from),
        &args.to,
        &args.id,
        &args.message,
        args.interrupt,
    );
    let sent = source
        .send_as_session(message, guard)
        .await
        .map_err(|error| error.to_string())?;
    Ok(report(&args.to, &sent))
}

// ----------------------------------------------------------------------
// Sending (`send-input --to-agent`)
// ----------------------------------------------------------------------

/// Whether `sid`, or the session it is a delegate of, holds a messaging grant
/// on the network of `cwd`: the workstation's sign-in then never speaks for it.
pub fn holds_grant(cfg: &Config, state_file: &Path, sid: &str, cwd: &Path) -> bool {
    let holder = crate::session_input::delegate_parent(sid).unwrap_or(sid);
    if !grant_mark(state_file, holder).exists() {
        return false;
    }
    let trust = Trust::saved(cfg, state_file, sid);
    // Its agent can make a ticket's folder unreadable, which proves nothing.
    let unknown = trust != Trust::Host;
    route(&cfg.agent_networks, cwd, trust).map_or(unknown, |route| route.grants != Grants::Ignored)
}

/// This command's caller names the sender, so it never speaks for a session
/// with a messaging grant, or its delegate, on a network that takes grants.
fn refuse_granted_sender(
    cfg: &Config,
    state_file: &Path,
    sid: &str,
    cwd: &Path,
) -> Result<(), String> {
    if holds_grant(cfg, state_file, sid, cwd) {
        return Err(format!(
            "session {sid} sends agent messages only through its own router tools \
             `{SEND_TOOL_NAME}` and `{STATUS_TOOL_NAME}`"
        ));
    }
    Ok(())
}

/// This command never speaks for a ticket session or its delegate: a separate
/// process has no live session to bind the grant owner's answer to. Nor for one
/// that holds a ticket's history, which only a person continues.
fn refuse_ticket_sender(cfg: &Config, state_file: &Path, sid: &str) -> Result<(), String> {
    if StateStore::state_absent(state_file) {
        return Ok(());
    }
    // A delegate that was opened as a session has marks of its own, and still
    // belongs to its parent.
    let marks = StateStore::open_readonly(state_file, cfg.retention())
        .and_then(|store| {
            std::iter::once(sid)
                .chain(crate::session_input::delegate_parent(sid))
                .map(|id| store.ticket_marks(id))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| format!("cannot tell whether {sid} is a ticket session: {error}"))?;
    if marks.iter().any(|marks| marks.is_held(cfg)) {
        return Err(format!(
            "session {sid} holds a ticket's history (ticket-history): a person must continue it \
             before it sends agent messages"
        ));
    }
    if marks.iter().any(|marks| marks.is_ticket(cfg)) {
        return Err(format!(
            "session {sid} is a ticket session: it sends agent messages only through its own \
             router tool `{SEND_TOOL_NAME}`"
        ));
    }
    Ok(())
}

/// The Source a checkout's agent network names, reached with the sign-in the
/// router already holds. No decision evidence travels on this path.
pub fn remote_source(cfg: &Config, cwd: &Path) -> Result<Source, String> {
    source_as(cfg, cwd, Trust::saved_folder(cfg, &cfg.state_file, cwd))
}

fn source_as(cfg: &Config, cwd: &Path, trust: Trust) -> Result<Source, String> {
    let (network, server, _) = resolve_as(&cfg.agent_networks, cwd, trust)
        .ok_or("this checkout joins no agent network under the router's `agent_networks` policy")?;
    let broker = Broker::new(
        crate::mcp_oauth::store_root(),
        cfg.mcp_credential_command.clone(),
        None,
    );
    Ok(Source::new(broker, server, &network))
}

fn report(to: &str, message: &Value) -> Value {
    json!({
        "remote": true,
        "to": message.get("to").and_then(Value::as_str).unwrap_or(to),
        "message_id": message.get("id"),
        "client_message_id": message.get("client_message_id"),
        "mode": message.get("mode"),
        "status": message.get("status"),
        "status_reason": message.get("status_reason"),
    })
}

/// Send `message` to the agent at address `to` on the network of `cwd`,
/// from router session `sid` (its address, when it holds one, lets the
/// recipient answer). `id` makes a retry return the first message.
#[allow(clippy::too_many_arguments)]
pub async fn send_remote(
    cfg: &Config,
    state_file: &Path,
    sid: &str,
    cwd: &Path,
    to: &str,
    id: &str,
    message: &str,
    interrupt: bool,
) -> Result<Value, String> {
    refuse_granted_sender(cfg, state_file, sid, cwd)?;
    refuse_ticket_sender(cfg, state_file, sid)?;
    let source = source_as(cfg, cwd, Trust::saved(cfg, state_file, sid))?;
    let from = AddressBook::new(state_file, &source.key()).get(sid);
    send_via(&source, from.as_deref(), to, id, message, interrupt).await
}

fn message_args(from: Option<&str>, to: &str, id: &str, message: &str, interrupt: bool) -> Value {
    let mut args = json!({
        "to": to,
        "body": message,
        "mode": if interrupt { "interrupt" } else { "queue" },
        "message_id": id,
    });
    if let Some(from) = from {
        args["from_session"] = json!(from);
    }
    args
}

pub async fn send_via(
    source: &Source,
    from: Option<&str>,
    to: &str,
    id: &str,
    message: &str,
    interrupt: bool,
) -> Result<Value, String> {
    let args = message_args(from, to, id, message, interrupt);
    let sent = source
        .call("send_agent_message", args)
        .await
        .map_err(|e| e.to_string())?;
    Ok(report(to, &sent))
}

/// The delivery status of a message this caller sent (`message_id` as
/// `send_remote` reported it).
pub async fn remote_status(
    cfg: &Config,
    state_file: &Path,
    sid: &str,
    cwd: &Path,
    to: &str,
    message_id: &str,
) -> Result<Value, String> {
    refuse_granted_sender(cfg, state_file, sid, cwd)?;
    let source = source_as(cfg, cwd, Trust::saved(cfg, state_file, sid))?;
    status_via(&source, to, message_id).await
}

pub async fn status_via(source: &Source, to: &str, message_id: &str) -> Result<Value, String> {
    let answer = source
        .call(
            "get_agent_message_status",
            json!({"message_ids": [message_id]}),
        )
        .await
        .map_err(|e| e.to_string())?;
    answer
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|message| report(to, message))
        .ok_or_else(|| format!("no message {message_id} sent by this caller"))
}

#[cfg(test)]
mod tests;
