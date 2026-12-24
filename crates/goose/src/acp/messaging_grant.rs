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

    pub(crate) fn session_meta(&self) -> Meta {
        let mut meta = Meta::new();
        meta.insert(
            "router_acp".to_string(),
            serde_json::json!({ "messaging_grant": &*self.0 }),
        );
        meta
    }
}

impl fmt::Debug for MessagingGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MessagingGrant(<redacted>)")
    }
}
