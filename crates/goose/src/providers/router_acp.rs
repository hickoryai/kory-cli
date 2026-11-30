use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::acp::{
    configured_model_for_provider, extension_configs_to_mcp_servers, AcpProvider,
    AcpProviderConfig, ACP_CURRENT_MODEL,
};
use crate::config::search_path::SearchPaths;
use crate::config::{Config, ConfigError};
use crate::providers::base::{
    current_working_dir, ProviderDef, ProviderDescriptor, ProviderMetadata,
};
use crate::providers::catalog::ProviderSetupMetadata;

pub(crate) const ROUTER_ACP_PROVIDER_NAME: &str = "router-acp";
pub(crate) const ROUTER_ACP_BINARY: &str = "router-acp";
const ROUTER_ACP_DOC_URL: &str = "https://github.com/zaneclaes/router-acp";
const ROUTER_ACP_CONFIG_KEY: &str = "ROUTER_ACP_CONFIG";

pub struct RouterAcpProvider;

impl goose_providers::base::ProviderDescriptor for RouterAcpProvider {
    fn metadata() -> ProviderMetadata {
        ProviderMetadata::new(
            ROUTER_ACP_PROVIDER_NAME,
            "Router",
            "Route each session across agents and models with router-acp.",
            ACP_CURRENT_MODEL,
            vec![],
            ROUTER_ACP_DOC_URL,
            vec![],
        )
        .with_setup_steps(vec![
            "Install router-acp and connect its provider accounts",
            "Use .router-acp/router.yaml for project overrides, or set ROUTER_ACP_CONFIG to select a specific file",
        ])
        .with_setup(
            ProviderSetupMetadata::cli_agent(ROUTER_ACP_BINARY, &["router-acp"])
                .with_acp()
                .with_docs_url(ROUTER_ACP_DOC_URL)
                .show_only_when_installed(),
        )
    }
}

/// The router owns project discovery, precedence and environment expansion.
/// Hosts use its selected path for both ACP startup and read-only state queries.
fn router_config_path(config: &Config, binary: &Path, cwd: &Path) -> Result<PathBuf> {
    let explicit = match config.get_param::<String>(ROUTER_ACP_CONFIG_KEY) {
        Ok(value) => Some(value),
        Err(ConfigError::NotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    let mut command = std::process::Command::new(binary);
    command
        .args(["config-path", "--cwd"])
        .arg(cwd)
        .stdin(Stdio::null());
    if let Some(path) = explicit {
        command.arg("--config").arg(path);
    }
    let output = command.output()?;
    anyhow::ensure!(output.status.success(),
        "router-acp could not resolve its configuration; install a version supporting config-path and check ROUTER_ACP_CONFIG");
    let selected = String::from_utf8(output.stdout)?;
    let selected = PathBuf::from(selected.trim());
    anyhow::ensure!(
        selected.is_absolute(),
        "router-acp returned a non-absolute configuration path"
    );
    Ok(selected)
}

pub fn is_router_acp(provider_name: &str) -> bool {
    provider_name == ROUTER_ACP_PROVIDER_NAME
}

/// Where router-acp keeps the state a router session's delegates live in: the binary the
/// provider spawns and the config it spawns it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterStateSource {
    pub binary: PathBuf,
    pub config: PathBuf,
}

impl RouterStateSource {
    pub fn configured() -> Result<Self> {
        Self::configured_for(&current_working_dir())
    }

    fn configured_for(cwd: &Path) -> Result<Self> {
        let binary = router_binary()?;
        let config = router_config_path(Config::global(), &binary, cwd)?;
        Ok(Self { binary, config })
    }

    /// Delegate panels of every given router session, from router-acp's read-only
    /// `state-query v1 delegates` boundary. [`DelegateLogs`] bounds what each panel carries: a long run
    /// has thousands of delegates, and their whole logs are hundreds of megabytes.
    pub async fn delegates(
        &self,
        parent_session_ids: &[String],
        logs: &DelegateLogs,
        timeout: Duration,
    ) -> Result<Vec<RouterDelegate>> {
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .arg("state-query")
            .arg("--config")
            .arg(&self.config)
            .args(["v1", "delegates"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for id in parent_session_ids {
            command.arg("--session").arg(id);
        }
        command.arg("--log-limit").arg(logs.recent.to_string());
        for id in &logs.whole {
            command.arg("--whole-log").arg(id);
        }
        if logs.live_only {
            command.arg("--live-only");
        }
        crate::subprocess::configure_subprocess(&mut command);
        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| anyhow::anyhow!("router-acp state-query timed out"))??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.trim().lines().last().unwrap_or("no error output");
            anyhow::bail!("router-acp state-query failed: {reason}");
        }
        // Decoding has no yield points; keep it off the tasks that draw and take keys.
        tokio::task::spawn_blocking(move || parse_delegates(&output.stdout)).await?
    }

    /// Every account router-acp routes to, from its sanitized `account-status` reader (labels,
    /// providers and availability only; it never prints a credential).
    pub async fn accounts(&self, timeout: Duration) -> Result<Vec<RouterAccount>> {
        parse_accounts(&self.run(&["account-status"], &[], timeout).await?)
    }

    /// The account (router agent, e.g. `claude@<id>`) a router session is routed to now.
    pub async fn session_agent(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Option<String>> {
        let output = self
            .run(
                &["state-query"],
                &["v1", "session", "--session", session_id],
                timeout,
            )
            .await?;
        parse_session_agent(&output)
    }

    /// `router-acp <command> --config <config> <rest>`, its stdout when it succeeds.
    async fn run(
        &self,
        command_args: &[&str],
        rest: &[&str],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(command_args)
            .arg("--config")
            .arg(&self.config)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::subprocess::configure_subprocess(&mut command);
        let name = command_args.first().copied().unwrap_or("command");
        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| anyhow::anyhow!("router-acp {name} timed out"))??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.trim().lines().last().unwrap_or("no error output");
            anyhow::bail!("router-acp {name} failed: {reason}");
        }
        Ok(output.stdout)
    }
}

/// One account from `router-acp account-status`.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterAccount {
    /// The router agent name, e.g. `claude@<id>`.
    pub id: String,
    pub provider: String,
    /// The account's sign-in label (its email), or its id when it has none.
    pub label: String,
    pub state: AccountState,
    pub usage: Option<AccountUsage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub percent: i64,
    /// The selected window's consumption ceiling when capacity is reserved.
    pub max_percent: Option<f64>,
}

/// Whether an account is signed in, and whether the router can use it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    /// Signed in and routable.
    Available,
    /// Signed in (`authState` "authenticated"), but the router is not routing to it now: a
    /// usage limit, a reserve or a cordon.
    Paused,
    /// Authentication failed, or neither authentication nor routability is confirmed.
    SignedOut,
}

impl AccountState {
    pub fn signed_in(self) -> bool {
        self != AccountState::SignedOut
    }
}

pub fn parse_accounts(json: &[u8]) -> Result<Vec<RouterAccount>> {
    #[derive(Deserialize)]
    struct Status {
        accounts: Vec<Account>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Account {
        id: String,
        provider: Option<String>,
        label: Option<String>,
        auth_state: Option<String>,
        routing: Option<Routing>,
        usage: Option<Usage>,
        reserve_capacity: Option<ReserveCapacity>,
    }
    #[derive(Deserialize)]
    struct Routing {
        available: Option<bool>,
        reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct Usage {
        #[serde(default)]
        windows: Vec<Window>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Window {
        id: Option<String>,
        percent: Option<i64>,
        scope: Option<String>,
        reserve_kind: Option<String>,
    }
    #[derive(Deserialize)]
    struct ReserveCapacity {
        session: Option<f64>,
        weekly: Option<f64>,
    }
    let status: Status = serde_json::from_slice(json)?;
    Ok(status
        .accounts
        .into_iter()
        .map(|account| {
            let routing = account.routing.as_ref();
            let state = if routing.and_then(|r| r.reason.as_deref()) == Some("authentication") {
                AccountState::SignedOut
            } else if routing.and_then(|r| r.available) == Some(true) {
                AccountState::Available
            } else if account.auth_state.as_deref() != Some("authenticated") {
                AccountState::SignedOut
            } else {
                AccountState::Paused
            };
            // Use the router's normalized windows, excluding model-scoped and spend caps.
            // For multiple pools, show the most consumed window of the preferred kind.
            let usage = account.usage.as_ref().and_then(|usage| {
                let window = usage
                    .windows
                    .iter()
                    .filter(|window| {
                        window.scope.is_none()
                            && window.id.as_deref() != Some("weekly_scoped")
                            && window.percent.is_some_and(|percent| percent >= 0)
                            && matches!(window.reserve_kind.as_deref(), Some("session" | "weekly"))
                    })
                    .max_by_key(|window| {
                        (
                            window.reserve_kind.as_deref() == Some("session"),
                            window.percent,
                        )
                    })?;
                let reserve = account.reserve_capacity.as_ref().and_then(|reserve| {
                    if window.reserve_kind.as_deref() == Some("session") {
                        reserve.session
                    } else {
                        reserve.weekly
                    }
                });
                Some(AccountUsage {
                    percent: window.percent?,
                    max_percent: reserve
                        .filter(|reserve| {
                            reserve.is_finite() && *reserve > 0.0 && *reserve <= 100.0
                        })
                        .map(|reserve| 100.0 - reserve),
                })
            });
            let provider = account
                .provider
                .unwrap_or_else(|| account.id.split('@').next().unwrap_or_default().to_string());
            RouterAccount {
                // Older router-acp builds name the Gemini provider `antigravity`; the id keeps
                // the router's spelling so it still matches the session's routed agent.
                provider: if provider == "antigravity" {
                    "gemini".to_string()
                } else {
                    provider
                },
                label: account
                    .label
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| account.id.clone()),
                state,
                usage,
                id: account.id,
            }
        })
        .collect())
}

pub fn parse_session_agent(json: &[u8]) -> Result<Option<String>> {
    let value: serde_json::Value = serde_json::from_slice(json)?;
    if value.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        anyhow::bail!("unexpected router-acp state-query session reply");
    }
    Ok(value
        .pointer("/data/session/agent")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string))
}

/// How much of each delegate's log a `delegates` read returns.
#[derive(Debug, Clone, Default)]
pub struct DelegateLogs {
    /// Newest entries per delegate; its task is always included.
    pub recent: usize,
    /// Delegates whose log is returned whole.
    pub whole: Vec<String>,
    /// Leaves out delegates a later session replaced.
    pub live_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouterDelegate {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub has_response: bool,
    /// The planner work this delegate runs, when router-acp's planner started it.
    #[serde(default)]
    pub work_id: Option<String>,
    /// A planner worker's lifecycle from router-acp's durable work record: `running`
    /// while its attempt is open, else the work's status (`review-pending`, `finished`,
    /// `interrupted`, ...), or `ended` for a session a later one replaced.
    #[serde(default)]
    pub state: Option<String>,
    pub routing: Option<serde_json::Value>,
    #[serde(default)]
    pub log: Vec<RouterDelegateLog>,
}

impl RouterDelegate {
    /// The router session that delegated this one.
    pub fn parent_id(&self) -> Option<&str> {
        self.routing
            .as_ref()
            .and_then(|routing| routing.get("parent"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| self.id.rsplit_once(DELEGATE_ID_SEPARATOR).map(|(p, _)| p))
    }
}

/// router-acp names a delegate session `<parent router id>::delegate-<downstream id>`.
pub const DELEGATE_ID_SEPARATOR: &str = "::delegate-";

#[derive(Debug, Clone, Deserialize)]
pub struct RouterDelegateLog {
    pub ts: Option<DateTime<Utc>>,
    pub kind: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub summary: String,
    pub detail: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct StateQueryEnvelope {
    version: u32,
    command: String,
    data: DelegatesData,
}

#[derive(Deserialize)]
struct DelegatesData {
    children: Vec<RouterDelegate>,
}

pub fn parse_delegates(json: &[u8]) -> Result<Vec<RouterDelegate>> {
    let envelope: StateQueryEnvelope = serde_json::from_slice(json)?;
    if envelope.version != 1 || envelope.command != "delegates" {
        anyhow::bail!(
            "unexpected router-acp state-query reply: version {} {}",
            envelope.version,
            envelope.command
        );
    }
    Ok(envelope.data.children)
}

/// The router-acp binary goose would serve, or why it cannot be found.
pub fn router_binary() -> Result<PathBuf> {
    SearchPaths::builder().with_npm().resolve(ROUTER_ACP_BINARY)
}

/// A one-prompt router session for a completion the host runs on the user's seats rather
/// than as an agent turn. `config` is served as-is, so a project overlay
/// (`.router-acp/router.yaml`) still layers onto the user's accounts. Chat mode rejects every
/// tool permission request, and a `candidate` pins `router.candidate` before the prompt.
pub async fn connect_completion_session(
    work_dir: PathBuf,
    config: PathBuf,
    candidate: Option<String>,
) -> Result<AcpProvider> {
    let provider_config = AcpProviderConfig {
        command: router_binary()?,
        args: vec![
            "serve".to_string(),
            "--config".to_string(),
            config.display().to_string(),
        ],
        env: vec![],
        env_remove: vec![],
        work_dir,
        mcp_servers: vec![],
        session_mode_id: None,
        session_config_options: candidate
            .map(|candidate| vec![("router.candidate".to_string(), candidate)])
            .unwrap_or_default(),
        model_config_option_id: None,
        mode_mapping: HashMap::new(),
        // A one-shot completion runs no commands.
        terminal: false,
        notification_callback: None,
    };
    AcpProvider::connect(
        ROUTER_ACP_PROVIDER_NAME.to_string(),
        crate::config::GooseMode::Chat,
        provider_config,
    )
    .await
}

impl RouterAcpProvider {
    fn create(
        extensions: Vec<crate::config::ExtensionConfig>,
        working_dir: PathBuf,
        use_default_model: bool,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Box::pin(async move {
            let config = Config::global();
            let RouterStateSource {
                binary: resolved_command,
                config: router_config,
            } = RouterStateSource::configured_for(&working_dir)?;
            let goose_mode = config.resolve_goose_mode()?;
            let model = if use_default_model {
                ACP_CURRENT_MODEL.to_string()
            } else {
                configured_model_for_provider(config, ROUTER_ACP_PROVIDER_NAME)
            };

            let session_config_options = if model == ACP_CURRENT_MODEL {
                vec![]
            } else {
                vec![("model".to_string(), model)]
            };

            let provider_config = AcpProviderConfig {
                command: resolved_command,
                args: vec![
                    "serve".to_string(),
                    "--config".to_string(),
                    router_config.display().to_string(),
                ],
                env: vec![],
                env_remove: vec![],
                work_dir: working_dir,
                mcp_servers: extension_configs_to_mcp_servers(&extensions),
                session_mode_id: None,
                session_config_options,
                model_config_option_id: Some("model".to_string()),
                mode_mapping: HashMap::new(),
                // The session hosts the agent's terminals, so router-acp offers its
                // `background_start` and every background command has a visible lifecycle.
                terminal: true,
                notification_callback: None,
            };

            let metadata = Self::metadata();
            AcpProvider::connect(metadata.name, goose_mode, provider_config).await
        })
    }
}

impl ProviderDef for RouterAcpProvider {
    type Provider = AcpProvider;
    const SESSION_BOUND: bool = true;
    const RUNS_OWN_TOOL_LOOP: bool = true;

    fn from_env(
        extensions: Vec<crate::config::ExtensionConfig>,
        tls_config: Option<crate::providers::api_client::TlsConfig>,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Self::from_env_with_working_dir(extensions, current_working_dir(), tls_config)
    }

    fn from_env_with_working_dir(
        extensions: Vec<crate::config::ExtensionConfig>,
        working_dir: PathBuf,
        _tls_config: Option<crate::providers::api_client::TlsConfig>,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Self::create(extensions, working_dir, false)
    }

    fn from_env_with_default_model(
        extensions: Vec<crate::config::ExtensionConfig>,
        _tls_config: Option<crate::providers::api_client::TlsConfig>,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Self::create(extensions, current_working_dir(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_status_preserves_authentication_and_routing_evidence() {
        // The shape `router-acp account-status` printed on 2026-11-19 (labels replaced).
        let reply = br#"{"revision":"r","accounts":[
            {"id":"claude@a","provider":"claude","label":"a@example.com","plan":"Personal Max","authState":"authenticated","credentialPresent":true,"priority":1,"routing":{"available":true,"reason":null,"resetsAt":null}},
            {"id":"claude@w","provider":"claude","label":"w@example.com","authState":"authenticated","routing":{"available":false,"reason":"capacity","resetsAt":"2026-11-25T04:00:00.377938+00:00"}},
            {"id":"claude@b","provider":"claude","label":"b@example.com","authState":"rejected","routing":{"available":false,"reason":"authentication","resetsAt":null}},
            {"id":"grok@c","label":"","routing":null}]}"#;
        let accounts = parse_accounts(reply).unwrap();
        assert_eq!(accounts.len(), 4);
        assert_eq!(accounts[0].state, AccountState::Available);
        assert_eq!(accounts[0].label, "a@example.com");
        assert_eq!(
            accounts[1].state,
            AccountState::Paused,
            "authenticated but at a limit is still signed in"
        );
        assert!(accounts[1].state.signed_in());
        assert_eq!(accounts[2].state, AccountState::SignedOut);
        assert_eq!(
            (
                accounts[3].provider.as_str(),
                accounts[3].label.as_str(),
                accounts[3].state
            ),
            ("grok", "grok@c", AccountState::SignedOut),
            "a missing provider, label or sign-in falls back without guessing it signed in"
        );
        let sparse = parse_accounts(br#"{"accounts":[
            {"id":"codex@a","routing":{"available":true}},
            {"id":"codex@b","authState":"refreshing","routing":{"available":true}},
            {"id":"codex@c","authState":"authenticated","routing":{"available":true,"reason":"authentication"}},
            {"id":"grok@d"}]}"#).unwrap();
        assert_eq!(
            sparse.iter().map(|a| a.state).collect::<Vec<_>>(),
            [
                AccountState::Available,
                AccountState::Available,
                AccountState::SignedOut,
                AccountState::SignedOut
            ]
        );
    }

    #[test]
    fn legacy_antigravity_provider_displays_as_gemini_and_keeps_its_id() {
        let legacy = parse_accounts(br#"{"accounts":[
            {"id":"antigravity@a","provider":"antigravity","label":"a@example.com","routing":{"available":true}},
            {"id":"antigravity@b","routing":{"available":true}}]}"#).unwrap();
        let canonical = parse_accounts(
            br#"{"accounts":[{"id":"gemini@a","provider":"gemini","routing":{"available":true}}]}"#,
        )
        .unwrap();
        assert_eq!(
            legacy
                .iter()
                .chain(&canonical)
                .map(|a| (a.provider.as_str(), a.id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("gemini", "antigravity@a"),
                ("gemini", "antigravity@b"),
                ("gemini", "gemini@a")
            ]
        );
    }

    #[test]
    fn session_agent_comes_from_a_v1_session_envelope() {
        // The shape `router-acp state-query v1 session --session <id>` printed for a live
        // planner parent on 2026-11-19 (trimmed).
        let reply = br#"{"version":1,"command":"session","data":{"session":{"router_session_id":"rtr-1","agent":"claude@a","model":"claude-opus-5-5","routing":{"candidate":"claude@a/claude-opus-5-5"}}}}"#;
        assert_eq!(
            parse_session_agent(reply).unwrap().as_deref(),
            Some("claude@a")
        );
        assert!(parse_session_agent(br#"{"version":2}"#).is_err());
    }

    #[test]
    fn delegates_reply_is_read_only_from_a_v1_delegates_envelope() {
        let reply = br#"{"version":1,"command":"delegates","data":{"children":[{
            "id":"rtr-1::delegate-d1","title":"t","agent":null,"model":"opus",
            "createdAt":"2026-10-13T20:32:10Z","updatedAt":"2026-10-13T20:40:19Z",
            "tokensTotal":1,"contextUsed":2,"routing":null,"hasResponse":false,
            "log":[{"ts":"2026-10-13T20:32:10Z","kind":"delegate_task","role":"user",
                    "summary":"task","detail":{"work_id":"w"}}]}]}}"#;
        let delegates = parse_delegates(reply).unwrap();
        assert_eq!(delegates[0].parent_id(), Some("rtr-1"));
        assert_eq!(delegates[0].log[0].kind, "delegate_task");

        let other = br#"{"version":2,"command":"delegates","data":{"children":[]}}"#;
        assert!(parse_delegates(other).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn router_config_uses_native_discovery_and_forwards_explicit_overrides() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = env_lock::lock_env([(ROUTER_ACP_CONFIG_KEY, None::<&str>)]);
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new(directory.path().join("config.yaml"), "test").unwrap();
        let binary = directory.path().join("router-acp");
        let cwd = directory.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(&binary, "#!/bin/sh\n[ \"$1\" = config-path ] && [ \"$2\" = --cwd ] || exit 1\nif [ \"$4\" = --config ]; then printf '%s/explicit.yaml\\n' \"$3\"; else printf '%s/.router-acp/router.yaml\\n' \"$3\"; fi\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            router_config_path(&config, &binary, &cwd).unwrap(),
            cwd.join(".router-acp/router.yaml")
        );

        config
            .set_param(ROUTER_ACP_CONFIG_KEY, "~/routers/kory.yaml")
            .unwrap();
        assert_eq!(
            router_config_path(&config, &binary, &cwd).unwrap(),
            cwd.join("explicit.yaml")
        );
        std::fs::write(&binary, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(router_config_path(&config, &binary, &cwd).is_err());
    }
}
