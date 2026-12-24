//! Live owner authorization for workstation ticket sessions.
//!
//! The host that owns the grant answers for one exact claim and router session
//! before each step the router takes on that session without a person: the
//! ticket kickoff, an agent-origin message, and a turn the router starts
//! itself. It also answers for each tool call the session makes through the
//! MCP broker, including inside a running turn. The router enforces the answer
//! and never stores or caches a grant.
//! Unlike the router's usual fail-open reads, every unknown answer refuses.

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol::schema::v1::{Error as AcpError, PromptRequest};
use serde_json::{Value, json};

use crate::config::PlannerHostConfig;
use crate::session::{RouterSession, Shared};
use crate::state::{LogEntry, StateStore};

const LOG_KIND: &str = "dispatch_authorization";
const MAX_REASON: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Kickoff,
    Message,
    Continuation,
    ToolCall,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Kickoff => "kickoff",
            Self::Message => "message",
            Self::Continuation => "continuation",
            Self::ToolCall => "tool_call",
        }
    }
}

/// What stays with admitted work until it is sent: the attachment and cancel
/// count its answer was given for. Test it at the send itself, after the last
/// await. Work nobody has to ask about carries `Proof::NONE`, which always holds.
#[derive(Debug, Clone, Copy)]
pub struct Proof(Option<Asked>);

impl Proof {
    pub(crate) const NONE: Self = Self(None);

    pub(crate) fn stands(&self, session: &RouterSession) -> bool {
        self.0.is_none_or(|before| asked(session) == before)
    }

    /// Whether no Stop, close or resume happened since the host was asked.
    pub(crate) fn current(&self, shared: &Shared, sid: &str) -> bool {
        self.0.is_none() || shared.with_session(sid, |s| self.stands(s)) == Some(true)
    }

    pub(crate) fn require(&self, shared: &Shared, sid: &str) -> Result<(), String> {
        self.current(shared, sid)
            .then_some(())
            .ok_or_else(|| Refusal::new("stopped").to_string())
    }
}

/// Proof that one router-started step may proceed. Each step consumes its own.
pub(crate) struct Authorized(Basis);

enum Basis {
    Exempt,
    Human,
    /// The host's yes, for this step of this attachment only, voided by a later
    /// client cancel.
    Checked {
        step: Step,
        asked: Asked,
    },
}

/// The attachment and its cancel count when the host was asked. A session that
/// was closed and resumed has the same ID but is another attachment.
type Asked = (u64, u64);

fn asked(session: &RouterSession) -> Asked {
    (session.instance, session.cancels)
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

    /// Whether no Stop, close or resume happened since the host was asked.
    pub(crate) fn current(&self, shared: &Shared, sid: &str) -> bool {
        self.proof().current(shared, sid)
    }

    pub(crate) fn proof(&self) -> Proof {
        match self.0 {
            Basis::Exempt | Basis::Human => Proof::NONE,
            Basis::Checked { asked, .. } => Proof(Some(asked)),
        }
    }

    #[cfg(test)]
    pub(crate) fn checked(shared: &Shared, sid: &str, step: Step) -> Self {
        let asked = shared.with_session(sid, |s| asked(s)).unwrap();
        Self(Basis::Checked { step, asked })
    }

    /// Sessions without a workstation ticket, or without a claim on a router
    /// that has no `ticket_dispatch`.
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

/// Whose pending input a background check is for. Each has its own backoff, so
/// a refused message to a delegate does not hold the session's own steps.
#[derive(Clone, Copy)]
pub(crate) enum Queue {
    Session,
    Delegates,
}

/// One outstanding background check per queue, and when a refused one may
/// be repeated.
#[derive(Default)]
pub(crate) struct Deferred {
    in_flight: bool,
    refusals: u32,
    retry_at: i64,
}

/// A claim is protected whatever this router's configuration says, so a missing
/// one holds the session. An input ID alone only reserves the first prompt.
pub(crate) fn protected(shared: &Shared, session: &RouterSession) -> bool {
    session.dispatch_claim_id.is_some()
        || (session.dispatch_input_id.is_some() && shared.cfg.ticket_dispatch.is_some())
}

/// False for a session that is not live. Anything that starts or serves an
/// agent must refuse that case itself.
pub(crate) fn required(shared: &Shared, sid: &str) -> bool {
    shared
        .with_session(sid, |s| protected(shared, s))
        .unwrap_or(false)
}

pub(crate) const UNCONFIGURED: &str = "a session with dispatch_claim_id needs \
     ticket_dispatch.authorization and ticket_dispatch.launcher on this router";

/// The grant command and the launcher. A ticket session needs both.
pub(crate) fn hosts(shared: &Shared) -> Option<(&PlannerHostConfig, &PlannerHostConfig)> {
    let dispatch = shared.cfg.ticket_dispatch.as_ref()?;
    Some((&dispatch.authorization, dispatch.launcher.as_ref()?))
}

/// Typed, so an answer that repeats a field with another value is malformed
/// instead of read as its last value.
#[derive(serde::Deserialize)]
struct Answer {
    authorized: bool,
    claim_id: String,
    session: String,
    action_id: Option<String>,
    reason: Option<String>,
}

fn judge(stdout: &[u8], claim: &str, sid: &str, action: Option<&str>) -> Result<(), Refusal> {
    let answer: Answer = Some(stdout)
        // serde also reads a struct from an array.
        .filter(|stdout| stdout.trim_ascii_start().starts_with(b"{"))
        .and_then(|stdout| serde_json::from_slice(stdout).ok())
        .ok_or_else(|| Refusal::new("malformed-answer"))?;
    if answer.claim_id != claim {
        return Err(Refusal::new("claim-mismatch"));
    }
    if answer.session != sid {
        return Err(Refusal::new("session-mismatch"));
    }
    if answer.authorized {
        // A host that knows only claims cannot approve an action by accident.
        if action.is_some() && answer.action_id.as_deref() != action {
            return Err(Refusal::new("action-mismatch"));
        }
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

async fn ask(
    shared: &Shared,
    sid: &str,
    step: Step,
    action: Option<Action>,
) -> Result<(), Refusal> {
    let (host, _) = hosts(shared).ok_or_else(|| Refusal::new("not-configured"))?;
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
    let mut request = json!({
        "event": "ticket_dispatch_authorization",
        "claim_id": claim,
        "session": sid,
        "input_id": input_id,
        "checkout": checkout,
        "step": step.name(),
    });
    let action_id = action.map(|action| {
        request["action_id"] = json!(action.id);
        request["action"] = action.request;
        action.id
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
    judge(&output.stdout, &claim, sid, action_id.as_deref())
}

/// Ask the grant's owner about this one step.
pub(crate) async fn check(shared: &Shared, sid: &str, step: Step) -> Result<Authorized, Refusal> {
    if let Some(exempt) = Authorized::exempt(shared, sid) {
        return Ok(exempt);
    }
    ask_and_record(shared, sid, step, None).await
}

async fn ask_and_record(
    shared: &Shared,
    sid: &str,
    step: Step,
    action: Option<Action>,
) -> Result<Authorized, Refusal> {
    let asked = shared
        .with_session(sid, |s| asked(s))
        .ok_or_else(|| Refusal::new("session-missing"))?;
    // Which tool, never its arguments: they may hold private content.
    let mut detail = json!({"step": step.name()});
    if let Some(action) = &action {
        detail["action_id"] = json!(action.id);
        detail["server"] = action.request["server"].clone();
        detail["tool"] = action.request["tool"].clone();
    }
    let answer = ask(shared, sid, step, action).await;
    let (outcome, reason) = match &answer {
        Ok(()) => ("authorized", None),
        Err(refusal) => (refusal.outcome, refusal.reason.as_deref()),
    };
    detail["outcome"] = json!(outcome);
    detail["reason"] = json!(reason);
    let recorded = shared.state.lock().unwrap().log_checked(
        sid,
        &LogEntry {
            kind: LOG_KIND.into(),
            role: "router".into(),
            summary: format!("{}: {outcome}", step.name()),
            detail: Some(detail),
            ..Default::default()
        },
    );
    if let Err(error) = recorded {
        tracing::warn!(session = sid, %error, "ticket authorization outcome not recorded");
    }
    answer.map(|()| Authorized(Basis::Checked { step, asked }))
}

/// Ask before the router starts a delegate of `sid` or hands one an agent's
/// message: a delegate acts for the ticket session under the same claim.
pub(crate) async fn check_delegate(shared: &Shared, sid: &str) -> Result<Proof, String> {
    let answer = check(shared, sid, Step::Message).await;
    let proof = answer.map_err(|refusal| refusal.to_string())?.proof();
    proof.require(shared, sid).map(|()| proof)
}

/// One exact brokered tool call: `mcp_broker::ticket_request` builds it.
/// The ID is new for every question, so an answer cannot serve a second call.
struct Action {
    id: String,
    request: Value,
}

/// Decides one brokered tool call, just before it is sent.
pub(crate) type ToolGate =
    Arc<dyn Fn(Value) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The gate for a ticket session's broker entries and those of its delegates.
/// None for every other live session. One that is not live may be a ticket, so
/// its calls are decided when they are made.
pub(crate) fn tool_gate(shared: &Arc<Shared>, sid: &str) -> Option<ToolGate> {
    let ordinary = |shared: &Shared, sid: &str| {
        shared.with_session(sid, |s| !protected(shared, s)) == Some(true)
    };
    if ordinary(shared, sid) {
        return None;
    }
    let (owner, sid) = (Arc::downgrade(shared), sid.to_owned());
    Some(Arc::new(move |request| {
        let (owner, sid) = (owner.clone(), sid.clone());
        Box::pin(async move {
            let refused = |refusal: Refusal| Err(refusal.to_string());
            let Some(shared) = owner.upgrade() else {
                return refused(Refusal::new("session-missing"));
            };
            if ordinary(&shared, &sid) {
                return Ok(());
            }
            let action = Action {
                id: uuid::Uuid::new_v4().to_string(),
                request,
            };
            match ask_and_record(&shared, &sid, Step::ToolCall, Some(action)).await {
                Ok(authorized) if authorized.current(&shared, &sid) => Ok(()),
                Ok(_) => refused(Refusal::new("stopped")),
                Err(refusal) => refused(refusal),
            }
        })
    }))
}

/// Check outside the wake loop, then `resume` the step at once with the
/// answer. A refused step stays pending and is asked about again on the wake
/// backoff.
pub(crate) fn defer(
    shared: &Arc<Shared>,
    sid: &str,
    queue: Queue,
    step: Step,
    resume: fn(&Arc<Shared>, &str, Authorized),
) {
    let now = chrono::Utc::now().timestamp();
    let claimed = shared.with_session(sid, |s| {
        let deferred = &mut s.dispatch_checks[queue as usize];
        if deferred.in_flight || deferred.retry_at > now {
            return None;
        }
        deferred.in_flight = true;
        Some(s.instance)
    });
    let Some(Some(instance)) = claimed else {
        return;
    };
    let shared = shared.clone();
    let sid = sid.to_string();
    crate::planner_wake::spawn_task(async move {
        // Queued by an attachment that has closed since: nothing to ask.
        if shared.with_session(&sid, |s| s.instance) != Some(instance) {
            return;
        }
        let answer = check(&shared, &sid, step).await;
        let first_refusal = shared
            .with_session(&sid, |s| {
                // A resumed session has checks and a backoff of its own.
                if s.instance != instance {
                    return false;
                }
                let deferred = &mut s.dispatch_checks[queue as usize];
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
        judge(answer.to_string().as_bytes(), "claim-1", "rtr-1", None)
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
            (judge(b"", "claim-1", "rtr-1", None), "malformed-answer"),
            (
                outcome(json!([true, "claim-1", "rtr-1", null, null])),
                "malformed-answer",
            ),
        ] {
            assert_eq!(refused, Err(Refusal::new(expected)));
        }
    }

    #[test]
    fn an_answer_that_repeats_a_field_is_malformed() {
        let action = Some("a-1");
        let fields = [
            ("authorized", "true", "false"),
            ("claim_id", "\"claim-1\"", "\"claim-2\""),
            ("session", "\"rtr-1\"", "\"rtr-2\""),
            ("action_id", "\"a-1\"", "\"a-2\""),
        ];
        let valid = fields
            .map(|(key, value, _)| format!("\"{key}\":{value}"))
            .join(",");
        let judged = |body: String| judge(body.as_bytes(), "claim-1", "rtr-1", action);
        assert_eq!(judged(format!("{{{valid}}}")), Ok(()));
        for (key, _, other) in fields {
            for body in [
                format!("{{{valid},\"{key}\":{other}}}"),
                format!("{{\"{key}\":{other},{valid}}}"),
            ] {
                assert_eq!(judged(body), Err(Refusal::new("malformed-answer")), "{key}");
            }
        }
    }

    #[tokio::test]
    async fn a_check_queued_before_a_close_asks_nothing_for_the_resumed_session() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().display();
        let yaml = format!(
            "state_file: {at}/state.db\nticket_dispatch:\n  \
             authorization: {{ command: /bin/sh, args: ['-c', 'echo asked >> {at}/asked'] }}\n  \
             launcher: {{ command: /bin/true }}\nagents:\n  - name: a\n    \
             command: {{ type: stdio, command: /bin/true }}\n    \
             model_selection: {{ type: config-option }}\n    \
             models: [{{ id: m, cost_rank: 1 }}]\n"
        );
        let cfg = crate::config::Config::from_yaml(&yaml).unwrap();
        let shared = Shared::new(cfg).unwrap();
        let attach = || {
            let saved = crate::state::PersistedSession::default();
            let mut session = RouterSession::rehydrated(&shared.cfg, &saved, vec![]);
            session.dispatch_claim_id = Some("claim-1".into());
            shared
                .sessions
                .lock()
                .unwrap()
                .insert("rtr-1".into(), session);
        };
        let asked = || std::fs::read_to_string(dir.path().join("asked")).unwrap_or_default();
        let queue = || {
            defer(
                &shared,
                "rtr-1",
                Queue::Session,
                Step::Message,
                |_, _, _| {},
            )
        };
        let settle = || tokio::time::sleep(std::time::Duration::from_millis(500));
        attach();
        queue();
        // Not run yet: this test has one thread and has not awaited.
        attach();
        settle().await;
        assert_eq!(asked(), "");
        queue();
        settle().await;
        assert_eq!(asked(), "asked\n", "the resumed session asks for itself");
    }

    #[tokio::test]
    async fn a_claim_needs_configuration_and_every_open_needs_a_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "state_file: {}/state.db\nagents:\n  - name: a\n    \
             command: {{ type: stdio, command: /bin/true }}\n    \
             model_selection: {{ type: config-option }}\n    \
             models: [{{ id: m, cost_rank: 1 }}]\n",
            dir.path().display()
        );
        let cfg = crate::config::Config::from_yaml(&yaml).unwrap();
        let shared = Shared::new(cfg).unwrap();
        let launch = |sid: &str| crate::ticket_launch::required(&shared, sid, Path::new("/"));
        for (input, claim, protected) in [
            (None, None, false),
            (Some("kickoff-1"), None, false),
            (Some("kickoff-1"), Some("claim-1"), true),
        ] {
            let request = agent_client_protocol::schema::v1::NewSessionRequest::new(dir.path());
            let sid = shared
                .state
                .lock()
                .unwrap()
                .new_session_id(dir.path())
                .unwrap();
            let mut session = crate::session::RouterSession::new(&shared.cfg, &request);
            session.dispatch_input_id = input.map(String::from);
            session.dispatch_claim_id = claim.map(String::from);
            let config = crate::restoration::SessionConfig::capture(&shared, &session);
            let saved = crate::state::PersistedSession {
                cwd: dir.path().into(),
                session_config: Some(serde_json::to_value(config).unwrap()),
                ..Default::default()
            };
            let stored = shared
                .state
                .lock()
                .unwrap()
                .upsert_checked(sid.clone(), saved);
            stored.unwrap();
            shared.sessions.lock().unwrap().insert(sid.clone(), session);

            let answer = check(&shared, &sid, Step::Continuation).await.err();
            assert_eq!(
                answer,
                protected.then(|| Refusal::new("not-configured")),
                "{claim:?}"
            );
            assert_eq!(tool_gate(&shared, &sid).is_some(), protected);
            assert_eq!(launch(&sid).is_err(), protected);
            shared.sessions.lock().unwrap().remove(&sid);
            assert!(launch(&sid).is_err(), "closed: {claim:?}");
            shared.state.lock().unwrap().remove(&sid);
            assert!(launch(&sid).is_err(), "deleted: {claim:?}");
            assert!(tool_gate(&shared, &sid).is_some(), "deleted: {claim:?}");
        }
    }

    #[test]
    fn a_tool_call_needs_an_answer_that_names_it() {
        let judged = |extra: Value| {
            let mut answer = json!({"authorized": true, "claim_id": "claim-1", "session": "rtr-1"});
            answer["action_id"] = extra;
            judge(
                answer.to_string().as_bytes(),
                "claim-1",
                "rtr-1",
                Some("call-1"),
            )
        };
        assert_eq!(judged(json!("call-1")), Ok(()));
        for other in [json!("call-2"), Value::Null] {
            assert_eq!(judged(other), Err(Refusal::new("action-mismatch")));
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
