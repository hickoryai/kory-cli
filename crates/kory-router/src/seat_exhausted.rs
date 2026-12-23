//! The typed error for a turn no account can serve because of usage limits.
//!
//! `message` is the readable sentence and `data` is the machine-readable form:
//! `{state: "seat_exhausted", retry_at, accounts: [{account, models, reason, retry_at}]}`.
//! A caller that turned waiting off (`failover.pause: false`, `max_wait_secs: 0`)
//! schedules its own retry from it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use agent_client_protocol::Error as AcpError;
use serde_json::{Value, json};

use crate::candidate::CandidateId;
use crate::notice::Reason;
use crate::session::{
    CandidateRuntime, CandidateStatus, Shared, candidate_unavailable_reason, cordon_end,
};

pub const STATE: &str = "seat_exhausted";

/// `None` unless a usage limit is what keeps at least one candidate `admits`
/// allows from serving.
pub(crate) fn error(
    shared: &Arc<Shared>,
    headline: &str,
    admits: impl Fn(&CandidateRuntime) -> bool,
) -> Option<AcpError> {
    let candidates: Vec<CandidateRuntime> = shared
        .candidates
        .lock()
        .unwrap()
        .iter()
        .filter(|candidate| admits(candidate))
        .cloned()
        .collect();
    let mut capped = false;
    let mut accounts: BTreeMap<(String, String), (Vec<CandidateId>, Option<SystemTime>)> =
        BTreeMap::new();
    for candidate in candidates {
        let id = candidate.id;
        // Never "not signed in": callers read that phrase as an auth failure.
        let reason = match candidate_unavailable_reason(shared, &id, false) {
            _ if candidate.status == CandidateStatus::AuthPending => "signed out".to_string(),
            Some((Reason::SignIn, _)) => "signed out".to_string(),
            Some((_, reason)) => reason,
            None => continue,
        };
        capped |= crate::pause::recoverable(shared, &id) == Some(crate::pause::Reason::UsageCap);
        let retry_at = cordon_end(shared, &id, true);
        let row = accounts.entry((id.agent.clone(), reason)).or_default();
        row.0.push(id);
        row.1 = [row.1, retry_at].into_iter().flatten().min();
    }
    if !capped {
        return None;
    }
    let retry_at = accounts
        .values()
        .filter_map(|(_, at)| *at)
        .min()
        .map(rfc3339);
    let reasons: Vec<String> = accounts
        .iter()
        .map(|((account, reason), (ids, _))| format!("{account}: {reason} [{}]", models(ids)))
        .collect();
    let rows: Vec<Value> = accounts
        .iter()
        .map(|((account, reason), (ids, at))| {
            json!({
                "account": account,
                "models": ids.iter().map(|id| &id.model).collect::<Vec<_>>(),
                "reason": reason,
                "retry_at": at.map(rfc3339),
            })
        })
        .collect();
    let retry = retry_at
        .as_ref()
        .map(|at| format!("earliest retry {at}"))
        .unwrap_or_else(|| "no reset time is known".to_string());
    Some(
        AcpError::new(
            AcpError::internal_error().code.into(),
            format!(
                "seat exhausted: {headline}; {retry} — {}",
                reasons.join("; ")
            ),
        )
        .data(json!({"state": STATE, "retry_at": retry_at, "accounts": rows})),
    )
}

pub(crate) fn is_typed(error: &AcpError) -> bool {
    error
        .data
        .as_ref()
        .is_some_and(|data| data["state"] == STATE)
}

/// One line for notices and logs. The typed `data` repeats the message.
pub(crate) fn describe(error: &AcpError) -> String {
    if is_typed(error) {
        error.message.clone()
    } else {
        error.to_string()
    }
}

fn models(ids: &[CandidateId]) -> String {
    ids.iter()
        .map(|id| id.model.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn rfc3339(at: SystemTime) -> String {
    crate::usage::epoch_to_rfc3339(
        at.duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or(0),
    )
}
