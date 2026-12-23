//! Live owner authorization for workstation ticket sessions.
//!
//! The host that owns the grant answers for one exact claim and router session
//! before each step the router takes on that session without a person: the
//! ticket kickoff, an agent-origin message, and a turn the router starts
//! itself. The router enforces the answer and never stores or caches a grant.
//! Unlike the router's usual fail-open reads, every unknown answer refuses.

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol::schema::v1::{Error as AcpError, PromptRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session::Shared;
use crate::state::{LogEntry, StateStore};

const LOG_KIND: &str = "dispatch_authorization";
const MAX_REASON: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Kickoff,
    Message,
    Continuation,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Kickoff => "kickoff",
            Self::Message => "message",
            Self::Continuation => "continuation",
        }
    }
}

/// Proof that one router-started step may proceed. Each step consumes its own.
pub(crate) struct Authorized(Basis);

enum Basis {
    Exempt,
    Human,
    /// The host's yes, for this step only, voided by a later client cancel.
    Checked {
        step: Step,
        cancels: u64,
    },
}

fn cancels(shared: &Shared, sid: &str) -> Option<u64> {
    shared.with_session(sid, |s| s.cancels)
}

impl Authorized {
    /// Whether this may start `step` now. The pending work can change while
    /// the host answers, so callers ask again for what they actually send.
    pub(crate) fn covers(&self, shared: &Shared, sid: &str, step: Step) -> bool {
        match self.0 {
            Basis::Exempt => true,
            Basis::Human => false,
            Basis::Checked { step: checked, .. } => checked == step && self.current(shared, sid),
        }
    }

    /// Whether no Stop arrived since the host was asked.
    pub(crate) fn current(&self, shared: &Shared, sid: &str) -> bool {
        match self.0 {
            Basis::Exempt | Basis::Human => true,
            Basis::Checked {
                cancels: before, ..
            } => cancels(shared, sid) == Some(before),
        }
    }

    #[cfg(test)]
    pub(crate) fn checked(shared: &Shared, sid: &str, step: Step) -> Self {
        let cancels = cancels(shared, sid).unwrap();
        Self(Basis::Checked { step, cancels })
    }

    /// Sessions without a workstation ticket, or a router without a grant host.
    pub(crate) fn exempt(shared: &Shared, sid: &str) -> Option<Self> {
        (!required(shared, sid)).then_some(Self(Basis::Exempt))
    }

    pub(crate) fn human(request: &PromptRequest) -> Option<Self> {
        crate::planner_workflow::human_prompt(request).then_some(Self(Basis::Human))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    outcome: &'static str,
    reason: Option<String>,
}

impl Refusal {
    fn new(outcome: &'static str) -> Self {
        Self {
            outcome,
            reason: None,
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ticket step is not authorized: {}", self.outcome)?;
        match &self.reason {
            Some(reason) => write!(f, " ({reason})"),
            None => Ok(()),
        }
    }
}

impl From<Refusal> for AcpError {
    fn from(refusal: Refusal) -> Self {
        AcpError::invalid_request().data(refusal.to_string())
    }
}

/// One outstanding background check per session, and when a refused one may
/// be repeated.
#[derive(Default)]
pub(crate) struct Deferred {
    in_flight: bool,
    refusals: u32,
    retry_at: i64,
}

pub(crate) fn required(shared: &Shared, sid: &str) -> bool {
    shared.cfg.ticket_dispatch.is_some()
        && shared
            .with_session(sid, |s| s.dispatch_input_id.is_some())
            .unwrap_or(false)
}

#[derive(Deserialize)]
struct Answer {
    authorized: bool,
    claim_id: String,
    session: String,
    #[serde(default)]
    reason: Option<String>,
}

fn judge(stdout: &[u8], claim: &str, sid: &str) -> Result<(), Refusal> {
    let answer: Answer =
        serde_json::from_slice(stdout).map_err(|_| Refusal::new("malformed-answer"))?;
    if answer.claim_id != claim {
        return Err(Refusal::new("claim-mismatch"));
    }
    if answer.session != sid {
        return Err(Refusal::new("session-mismatch"));
    }
    if answer.authorized {
        return Ok(());
    }
    Err(Refusal {
        outcome: "denied",
        // A code, never free text: the reason reaches logs and the client.
        reason: answer.reason.filter(|reason| {
            !reason.is_empty()
                && reason.len() <= MAX_REASON
                && reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }),
    })
}

async fn ask(shared: &Shared, sid: &str, step: Step) -> Result<(), Refusal> {
    let Some(host) = shared
        .cfg
        .ticket_dispatch
        .as_ref()
        .map(|dispatch| &dispatch.authorization)
    else {
        return Ok(());
    };
    let (input_id, claim, checkout) = shared
        .with_session(sid, |s| {
            (
                s.dispatch_input_id.clone(),
                s.dispatch_claim_id.clone(),
                s.cwd.clone(),
            )
        })
        .ok_or_else(|| Refusal::new("session-missing"))?;
    let claim = claim.ok_or_else(|| Refusal::new("claim-missing"))?;
    let request = json!({
        "event": "ticket_dispatch_authorization",
        "claim_id": claim,
        "session": sid,
        "input_id": input_id,
        "checkout": checkout,
        "step": step.name(),
    });
    // Never the checkout: the ticket agent can write there.
    let cwd = shared
        .cfg
        .state_file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("/"));
    let output = crate::planner_guard::run_host(
        "ticket authorization host",
        &host.command,
        &host.args,
        host.timeout_ms,
        cwd,
        &request,
    )
    .await
    .map_err(|error| {
        tracing::error!(session = sid, %error, "ticket authorization host gave no answer");
        Refusal::new("host-unavailable")
    })?;
    if output.code != Some(0) {
        return Err(Refusal::new("host-failed"));
    }
    judge(&output.stdout, &claim, sid)
}

/// Ask the grant's owner about this one step.
pub(crate) async fn check(shared: &Shared, sid: &str, step: Step) -> Result<Authorized, Refusal> {
    if let Some(exempt) = Authorized::exempt(shared, sid) {
        return Ok(exempt);
    }
    let cancels = cancels(shared, sid).ok_or_else(|| Refusal::new("session-missing"))?;
    let answer = ask(shared, sid, step).await;
    let (outcome, reason) = match &answer {
        Ok(()) => ("authorized", None),
        Err(refusal) => (refusal.outcome, refusal.reason.as_deref()),
    };
    let recorded = shared.state.lock().unwrap().log_checked(
        sid,
        &LogEntry {
            kind: LOG_KIND.into(),
            role: "router".into(),
            summary: format!("{}: {outcome}", step.name()),
            detail: Some(json!({"step": step.name(), "outcome": outcome, "reason": reason})),
            ..Default::default()
        },
    );
    if let Err(error) = recorded {
        tracing::warn!(session = sid, %error, "ticket authorization outcome not recorded");
    }
    answer.map(|()| Authorized(Basis::Checked { step, cancels }))
}

/// Check outside the wake loop, then `resume` the step at once with the
/// answer. A refused step stays pending and is asked about again on the wake
/// backoff.
pub(crate) fn defer(
    shared: &Arc<Shared>,
    sid: &str,
    step: Step,
    resume: fn(&Arc<Shared>, &str, Authorized),
) {
    let now = chrono::Utc::now().timestamp();
    let claimed = shared.with_session(sid, |s| {
        let deferred = &mut s.dispatch_check;
        if deferred.in_flight || deferred.retry_at > now {
            return false;
        }
        deferred.in_flight = true;
        true
    });
    if claimed != Some(true) {
        return;
    }
    let shared = shared.clone();
    let sid = sid.to_string();
    crate::planner_wake::spawn_task(async move {
        let answer = check(&shared, &sid, step).await;
        let first_refusal = shared
            .with_session(&sid, |s| {
                let deferred = &mut s.dispatch_check;
                deferred.in_flight = false;
                if answer.is_ok() {
                    *deferred = Deferred::default();
                    return false;
                }
                deferred.refusals += 1;
                deferred.retry_at = chrono::Utc::now().timestamp()
                    + crate::planner_guard::wake_retry_secs(deferred.refusals);
                deferred.refusals == 1
            })
            .unwrap_or(false);
        match answer {
            Ok(authorized) => resume(&shared, &sid, authorized),
            Err(refusal) if first_refusal => {
                crate::session::notify_user(
                    &shared,
                    &sid,
                    format!("kory · {refusal}; pending agent input is held"),
                );
                crate::session::flush_pending_disclosure(&shared, &sid);
            }
            Err(_) => {}
        }
    });
}

/// The last check of a session, for hosts. Evidence only: it grants nothing.
pub(crate) fn last(store: &StateStore, sid: &str) -> Value {
    let entry = store
        .try_log_for(sid, 1, &[LOG_KIND])
        .ok()
        .flatten()
        .and_then(|mut entries| entries.pop());
    let Some((at, detail)) = entry.and_then(|entry| Some((entry.ts?, entry.detail?))) else {
        return json!({"status": "unknown"});
    };
    let claim = store
        .get(sid)
        .and_then(|session| session.session_config)
        .map(|config| config["dispatch_claim_id"].clone());
    json!({
        "status": "checked",
        "claim_id": claim,
        "step": detail["step"],
        "outcome": detail["outcome"],
        "reason": detail["reason"],
        "checked_at": at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(answer: Value) -> Result<(), Refusal> {
        judge(answer.to_string().as_bytes(), "claim-1", "rtr-1")
    }

    #[test]
    fn only_an_affirmative_answer_for_the_same_claim_and_session_authorizes() {
        let answer = |authorized: Value, claim: &str, session: &str| {
            outcome(json!({"authorized": authorized, "claim_id": claim, "session": session}))
        };
        assert_eq!(answer(json!(true), "claim-1", "rtr-1"), Ok(()));
        for (refused, expected) in [
            (answer(json!(false), "claim-1", "rtr-1"), "denied"),
            (answer(json!(true), "claim-2", "rtr-1"), "claim-mismatch"),
            (answer(json!(true), "claim-1", "rtr-2"), "session-mismatch"),
            (
                answer(json!("true"), "claim-1", "rtr-1"),
                "malformed-answer",
            ),
            (outcome(json!({"authorized": true})), "malformed-answer"),
            (judge(b"", "claim-1", "rtr-1"), "malformed-answer"),
        ] {
            assert_eq!(refused, Err(Refusal::new(expected)));
        }
    }

    #[test]
    fn a_refusal_reason_is_a_short_code_or_dropped() {
        let reason = |text: &str| {
            outcome(
                json!({"authorized": false, "claim_id": "claim-1", "session": "rtr-1",
                "reason": text}),
            )
            .unwrap_err()
            .reason
        };
        assert_eq!(reason("revoked").as_deref(), Some("revoked"));
        assert_eq!(reason("Bearer SECRET.token"), None);
        assert_eq!(reason(&"a".repeat(MAX_REASON + 1)), None);
    }
}
