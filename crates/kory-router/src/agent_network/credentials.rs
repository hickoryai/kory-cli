//! Messaging credentials bound to one router session.
//!
//! The host hands the router a grant for a session it started
//! (`_meta.router_acp.messaging_grant`). The network's
//! `messaging_credential_command` exchanges that grant for two short-lived
//! tokens: one for the agent-network tools, one for the receive stream. The
//! identity comes from the grant, so the session's agent cannot choose it.
//! Grants and tokens stay in this process's memory and the helper's pipes.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::config::McpCredentialCommand;
use crate::mcp_oauth::{RemoteServer, now_ms, resource_indicator, run_credential_helper};

/// Source accepts no longer lifetime for these tokens.
const MAX_LIFETIME_MS: i64 = 300_000;
/// A token is replaced this long before it expires.
const HEADROOM_MS: i64 = 60_000;
/// A helper that declined is asked again after this long.
const RETRY_MS: i64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// The eight session and messaging tools.
    Tools,
    /// The receive stream.
    Stream,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "agent-messaging",
            Self::Stream => "agent-messaging-stream",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Minted {
    pub(crate) token: String,
    /// Where the helper says this stream token goes. Never set for the tools.
    pub(crate) stream_url: Option<String>,
    expires_at: i64,
}

#[derive(Default)]
struct Slot {
    minted: Option<Minted>,
    /// When the helper is next asked, unless the server refuses the token.
    due: i64,
}

/// One link's token pair. Links never share one.
pub(crate) struct SessionCredentials {
    helper: McpCredentialCommand,
    server: RemoteServer,
    grant: Arc<str>,
    /// Which of the session's delegates this is.
    delegate: Option<String>,
    tools: Mutex<Slot>,
    stream: Mutex<Slot>,
}

impl SessionCredentials {
    pub(crate) fn new(
        helper: McpCredentialCommand,
        server: RemoteServer,
        grant: Arc<str>,
        delegate: Option<String>,
    ) -> Self {
        Self {
            helper,
            server,
            grant,
            delegate,
            tools: Mutex::default(),
            stream: Mutex::default(),
        }
    }

    /// The token for `purpose`. `rejected` is one the server just refused: it
    /// is never returned again.
    pub(crate) async fn token(
        &self,
        purpose: Purpose,
        rejected: Option<&str>,
    ) -> Result<Minted, String> {
        let slot = match purpose {
            Purpose::Tools => &self.tools,
            Purpose::Stream => &self.stream,
        };
        let mut slot = slot.lock().await;
        let refused = rejected.is_some()
            && slot.minted.as_ref().map(|minted| minted.token.as_str()) == rejected;
        if refused {
            slot.minted = None;
        }
        if refused || slot.due <= now_ms() {
            match self.mint(purpose, rejected).await {
                Some(minted) => {
                    let left = minted.expires_at - now_ms();
                    slot.due = minted.expires_at - HEADROOM_MS.min(left / 2);
                    slot.minted = Some(minted);
                }
                None => slot.due = now_ms() + RETRY_MS,
            }
        }
        slot.minted
            .as_ref()
            .filter(|minted| minted.expires_at > now_ms())
            .cloned()
            .ok_or_else(|| "the messaging credential helper supplied no usable token".into())
    }

    async fn mint(&self, purpose: Purpose, rejected: Option<&str>) -> Option<Minted> {
        let mut request = json!({
            "version": 1,
            "purpose": purpose.as_str(),
            "grant": &*self.grant,
            "name": self.server.name,
            "url": self.server.url,
            "resource": resource_indicator(&self.server.url),
            "rejected": rejected.is_some(),
        });
        if let Some(delegate) = &self.delegate {
            request["delegate"] = json!(delegate);
        }
        let answer = run_credential_helper(&self.helper, &request).await?;
        let minted = accept(&answer, purpose, now_ms());
        match minted {
            Ok(minted) if rejected == Some(minted.token.as_str()) => None,
            Ok(minted) => Some(minted),
            Err(why) => {
                tracing::warn!(
                    server = self.server.name,
                    purpose = purpose.as_str(),
                    "messaging credential refused: {why}"
                );
                None
            }
        }
    }
}

fn accept(answer: &Value, purpose: Purpose, now: i64) -> Result<Minted, &'static str> {
    let token = answer
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or("no token")?;
    if answer.get("purpose").and_then(Value::as_str) != Some(purpose.as_str()) {
        return Err("it is for another purpose");
    }
    let expires_at = answer
        .get("expiresAt")
        .and_then(Value::as_i64)
        .ok_or("no expiresAt")?;
    if expires_at <= now {
        return Err("it already expired");
    }
    if expires_at - now > MAX_LIFETIME_MS {
        return Err("it lasts longer than 300 seconds");
    }
    let stream_url = match answer.get("stream_url") {
        None | Some(Value::Null) => None,
        Some(_) if purpose != Purpose::Stream => return Err("only a stream has a stream_url"),
        Some(url) => Some(
            url.as_str()
                .filter(|url| valid_stream_url(url))
                .ok_or("stream_url is not a plain wss:// URL")?
                .to_string(),
        ),
    };
    Ok(Minted {
        token: token.to_string(),
        stream_url,
        expires_at,
    })
}

/// `wss` with a host and no credentials or fragment. Plain `ws` only to this
/// machine.
fn valid_stream_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        (url.scheme() == "wss" || url.scheme() == "ws" && loopback)
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_short_lived_token_for_the_asked_purpose_is_accepted() {
        let now = 1_000_000;
        let answer = |purpose: &str, expires_at: Value| json!({"token": "t", "purpose": purpose, "expiresAt": expires_at});
        let ok = answer("agent-messaging", json!(now + 300_000));
        assert_eq!(
            accept(&ok, Purpose::Tools, now).ok().unwrap().expires_at,
            now + 300_000
        );
        for (bad, purpose) in [
            (ok.clone(), Purpose::Stream),
            (
                answer("agent-messaging-stream", json!(now + 1)),
                Purpose::Tools,
            ),
            (answer("agent-messaging", json!(now)), Purpose::Tools),
            (
                answer("agent-messaging", json!(now + 300_001)),
                Purpose::Tools,
            ),
            (answer("agent-messaging", Value::Null), Purpose::Tools),
            (json!({"token": "t", "expiresAt": now + 1}), Purpose::Tools),
            (
                json!({"token": " ", "purpose": "agent-messaging", "expiresAt": now + 1}),
                Purpose::Tools,
            ),
        ] {
            assert!(accept(&bad, purpose, now).is_err(), "{bad}");
        }
    }

    fn credentials(script: &str, log: &std::path::Path) -> SessionCredentials {
        SessionCredentials::new(
            McpCredentialCommand {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "helper".into(),
                    log.display().to_string(),
                ],
                timeout_ms: 5_000,
                servers: Vec::new(),
            },
            RemoteServer::new("source", "https://gateway.example/mcp"),
            "grant-1".into(),
            Some("d-1".into()),
        )
    }

    #[test]
    fn a_stream_token_may_name_only_a_secure_destination() {
        let accepts = |purpose: Purpose, url: &str| {
            let answer = json!({"token": "t", "purpose": purpose.as_str(), "expiresAt": 2,
                "stream_url": url});
            accept(&answer, purpose, 1).is_ok()
        };
        let url = "wss://source.example/mcp/agent-stream";
        assert!(accepts(Purpose::Stream, url));
        assert!(accepts(Purpose::Stream, "ws://127.0.0.1:9/stream"));
        assert!(!accepts(Purpose::Tools, url));
        for bad in [
            "ws://source.example/mcp/agent-stream",
            "https://source.example/mcp/agent-stream",
            "wss://user:pass@source.example/stream",
            "wss://source.example/stream#x",
            "/mcp/agent-stream",
            "",
        ] {
            assert!(!accepts(Purpose::Stream, bad), "{bad}");
        }
    }

    async fn token(
        credentials: &SessionCredentials,
        rejected: Option<&str>,
    ) -> Result<String, String> {
        credentials
            .token(Purpose::Tools, rejected)
            .await
            .map(|minted| minted.token)
    }

    #[tokio::test]
    async fn a_live_token_is_reused_and_a_refused_one_is_never_returned_again() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests");
        let credentials = credentials(
            r#"cat >> "$1"; echo >> "$1"
            n=$(wc -l < "$1"); at=$(( ($(date +%s) + 200) * 1000 ))
            [ "$n" -ge 3 ] && exit 1
            printf '{"token":"t-%s","purpose":"agent-messaging","expiresAt":%s}' "$((n))" "$at""#,
            &log,
        );
        let first = token(&credentials, None).await.unwrap();
        assert_eq!(token(&credentials, None).await.unwrap(), first);
        let second = token(&credentials, Some(&first)).await.unwrap();
        assert_ne!(first, second);
        assert_eq!(
            token(&credentials, Some(&first)).await.unwrap(),
            second,
            "another caller already replaced the refused token"
        );
        assert!(token(&credentials, Some(&second)).await.is_err());
        assert!(token(&credentials, None).await.is_err());
        let requests: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(requests.len(), 3, "a decline is not asked again at once");
        assert_eq!(
            requests[0],
            json!({"version": 1, "purpose": "agent-messaging", "grant": "grant-1",
                "delegate": "d-1", "name": "source", "url": "https://gateway.example/mcp",
                "resource": "https://gateway.example/mcp", "rejected": false})
        );
        assert_eq!(requests[1]["rejected"], true);
    }
}
