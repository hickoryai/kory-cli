//! The typed error for a turn no account can serve because of usage limits.
//!
//! `message` is the readable sentence and `data` is the machine-readable form:
//! `{state: "seat_exhausted", retry_at, accounts: [{account, models, cause, reason, retry_at}]}`.
//! `cause` is a `pause::Reason` slug, or null when waiting does not cure it.
//! A caller that does not wait (`failover.on_usage_limit: fail`, or `pause: false`
//! with `max_wait_secs: 0`) schedules its own retry from it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use agent_client_protocol::Error as AcpError;
use serde_json::{Value, json};

use crate::candidate::CandidateId;
use crate::notice::Reason;
use crate::session::{CandidateRuntime, Shared, candidate_unavailable_reason, cordon_end};

pub const STATE: &str = "seat_exhausted";

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct AccountRow {
    account: String,
    reason: String,
    cause: Option<&'static str>,
}

pub(crate) fn is(error: &AcpError) -> bool {
    error
        .data
        .as_ref()
        .is_some_and(|data| data["state"] == STATE)
}

/// `None` unless a usage limit is what keeps at least one candidate `admits`
/// allows from serving.
pub(crate) fn error(
    shared: &Arc<Shared>,
    headline: &str,
    admits: impl Fn(&CandidateRuntime) -> bool,
) -> Option<AcpError> {
    // Copied first: `admits` takes other `Shared` locks.
    let candidates = shared.candidates.lock().unwrap().clone();
    let mut capped = false;
    let mut accounts: BTreeMap<AccountRow, (Vec<CandidateId>, Option<SystemTime>)> =
        BTreeMap::new();
    for candidate in candidates.into_iter().filter(admits) {
        let cause = crate::pause::cause(shared, &candidate);
        let id = candidate.id;
        // Never "not signed in": callers read that phrase as an auth failure.
        let reason = match candidate_unavailable_reason(shared, &id, false) {
            _ if cause == Some(crate::pause::Reason::SignedOut) => "signed out".to_string(),
            Some((Reason::SignIn, _)) => "signed out".to_string(),
            Some((_, reason)) => reason,
            None => continue,
        };
        capped |= crate::pause::recoverable(shared, &id) == Some(crate::pause::Reason::UsageCap);
        let retry_at = cordon_end(shared, &id, true);
        let row = accounts
            .entry(AccountRow {
                account: id.agent.clone(),
                reason,
                cause: cause.map(crate::pause::Reason::slug),
            })
            .or_default();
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
        .map(|(row, (ids, _))| format!("{}: {} [{}]", row.account, row.reason, models(ids)))
        .collect();
    let rows: Vec<Value> = accounts
        .iter()
        .map(|(row, (ids, at))| {
            json!({
                "account": row.account,
                "models": ids.iter().map(|id| &id.model).collect::<Vec<_>>(),
                "cause": row.cause,
                "reason": row.reason,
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
