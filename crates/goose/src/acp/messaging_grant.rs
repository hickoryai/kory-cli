use std::fmt;
use std::sync::Arc;

use agent_client_protocol::schema::v1::Meta;

/// The host's messaging grant for one session, sent as
/// `_meta.router_acp.messaging_grant`. It is a secret: `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct MessagingGrant(Arc<str>);

impl MessagingGrant {
    pub fn new(grant: &str) -> Self {
        Self(grant.into())
    }

    /// A grant every credential helper declines. The session then runs without
    /// messaging; without any grant it would use a personal sign-in.
    pub fn unavailable() -> Self {
        Self::new("unavailable")
    }
}

/// `_meta.router_acp` for a session this host opens; none with nothing to say.
pub(crate) fn session_meta(grant: Option<&MessagingGrant>, one_turn: bool) -> Option<Meta> {
    let mut router = serde_json::Map::new();
    if let Some(grant) = grant {
        router.insert("messaging_grant".into(), (*grant.0).into());
    }
    if one_turn {
        router.insert("one_turn".into(), true.into());
    }
    (!router.is_empty()).then(|| Meta::from_iter([("router_acp".to_string(), router.into())]))
}

impl fmt::Debug for MessagingGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MessagingGrant(<redacted>)")
    }
}
