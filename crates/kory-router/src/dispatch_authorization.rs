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
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::v1::{Error as AcpError, PromptRequest};
use futures::FutureExt;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::config::{Config, PlannerHostConfig};
use crate::session::{RouterSession, Shared};
use crate::state::{LogEntry, StateStore, TicketMarks};

const LOG_KIND: &str = "dispatch_authorization";
const MAX_REASON: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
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

/// What stays with admitted work until it is sent: the step that was asked about,
/// and the attachment and cancel count its answer was given for. Every prompt and
/// `session/new` goes out through `send`, or repeats its test under the same lock.
/// The default is `NONE`, for work nobody has to ask about: it always holds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Proof(Option<(Step, Asked)>);

impl Proof {
    pub(crate) const NONE: Self = Self(None);

    pub(crate) fn stands(&self, session: &RouterSession) -> bool {
        self.0.is_none_or(|(_, before)| asked(session) == before)
    }

    /// Whether no Stop, close or resume happened since the host was asked.
    pub(crate) fn current(&self, shared: &Shared, sid: &str) -> bool {
        self.0.is_none() || shared.with_session(sid, |s| self.stands(s)) == Some(true)
    }

    pub(crate) fn require(&self, shared: &Shared, sid: &str) -> Result<(), Refusal> {
        self.current(shared, sid)
            .then_some(())
            .ok_or(Refusal::STOPPED)
    }

    /// Send while the proof stands. Stop, close and resume take the same lock, so
    /// none of them can come between the test and the send.
    pub(crate) fn send<T>(
        &self,
        shared: &Shared,
        sid: &str,
        send: impl FnOnce() -> T,
    ) -> Option<T> {
        if self.0.is_none() {
            return Some(send());
        }
        let sessions = shared.sessions.lock().unwrap();
        sessions
            .get(sid)
            .is_some_and(|session| self.stands(session))
            .then(send)
    }

    /// Ask again about the same step: before a fallback, and after a wait for an
    /// account or the network, which can outlive the grant. Never after a Stop.
    pub(crate) async fn renew(self, shared: &Shared, sid: &str) -> Result<Self, Refusal> {
        let Some((step, _)) = self.0 else {
            return Ok(self);
        };
        self.require(shared, sid)?;
        let proof = self.renewed_by(check(shared, sid, step).await?.proof())?;
        proof.require(shared, sid).map(|()| proof)
    }

    /// The new answer must be for the attachment and cancel count of the old one.
    /// Both are read again when the host is asked, and a session that has closed by
    /// then is not asked about at all.
    fn renewed_by(self, answer: Self) -> Result<Self, Refusal> {
        let same = answer.0.is_some() && answer.0 == self.0;
        same.then_some(answer).ok_or(Refusal::STOPPED)
    }
}

/// The proof of one request to a server, tested as the request starts.
#[derive(Clone, Copy)]
pub(crate) struct Guard<'a> {
    pub(crate) shared: &'a Shared,
    pub(crate) owner: &'a str,
    pub(crate) proof: Proof,
}

impl Guard<'_> {
    /// Start `request` while the proof stands, then wait for it without the lock.
    pub(crate) async fn run<T>(
        self,
        request: impl Future<Output = T> + Send,
    ) -> Result<T, Refusal> {
        let mut request = request.boxed();
        let started = self
            .proof
            .send(self.shared, self.owner, || (&mut request).now_or_never())
            .ok_or(Refusal::STOPPED)?;
        match started {
            Some(finished) => Ok(finished),
            None => Ok(request.await),
        }
    }
}

/// Tells whoever queued a piece of work that its prompt left for the agent. If the
/// turn ends in any other way, this is dropped and the work is still pending.
#[derive(Debug, Clone, Default)]
pub struct Sent(Option<Arc<Mutex<Option<oneshot::Sender<()>>>>>);

impl Sent {
    pub(crate) fn watch() -> (Self, oneshot::Receiver<()>) {
        let (sent, left) = oneshot::channel();
        (Self(Some(Arc::new(Mutex::new(Some(sent))))), left)
    }

    pub(crate) fn fire(&self) {
        if let Some(sent) = self.0.as_ref().and_then(|sent| sent.lock().unwrap().take()) {
            let _ = sent.send(());
        }
    }
}

/// The error of a send that found its proof void. Nothing was sent.
pub(crate) fn is_stopped(error: &AcpError) -> bool {
    error.data.as_ref().and_then(Value::as_str) == Some(&Refusal::STOPPED.to_string())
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
            Basis::Checked { step, asked } => Proof(Some((step, asked))),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    outcome: &'static str,
    reason: Option<String>,
}

impl Refusal {
    pub(crate) const STOPPED: Self = Self {
        outcome: "stopped",
        reason: None,
    };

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
    marks(session).is_ticket(&shared.cfg)
}

/// Whether the session holds a ticket's history no person has continued yet.
pub(crate) fn held(shared: &Shared, session: &RouterSession) -> bool {
    marks(session).is_held(&shared.cfg)
}

fn marks(session: &RouterSession) -> TicketMarks {
    TicketMarks {
        input: session.dispatch_input_id.is_some(),
        claim: session.dispatch_claim_id.is_some(),
        history_hold: session.history_hold,
        unclaimed_history: session.unclaimed_history,
    }
}

/// One rule for live and saved sessions.
impl TicketMarks {
    pub(crate) fn is_ticket(self, cfg: &Config) -> bool {
        self.claim || (self.input && cfg.ticket_dispatch.is_some())
    }

    pub(crate) fn is_held(self, cfg: &Config) -> bool {
        self.history_hold || (self.unclaimed_history && cfg.ticket_dispatch.is_some())
    }
}

/// Whether a step without a person needs an answer first: a ticket session, or
/// one that holds a ticket's history no person has continued yet. False for a
/// session that is not live. Anything that starts or serves an agent must
/// refuse that case itself.
pub(crate) fn required(shared: &Shared, sid: &str) -> bool {
    shared
        .with_session(sid, |s| held(shared, s) || protected(shared, s))
        .unwrap_or(false)
}

/// Whether agents of this session may use the terminals its client runs. Those
/// run outside the launcher's isolation, so a ticket session has none.
pub(crate) fn client_terminals(shared: &Shared, sid: &str) -> bool {
    shared.upstream_client_capabilities().terminal
        && shared.with_session(sid, |s| protected(shared, s)) == Some(false)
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
    check_live(shared, sid, step).await
}

/// `check`, refusing a session that is not live: nothing says then whether it
/// was a ticket.
pub(crate) async fn check_live(
    shared: &Shared,
    sid: &str,
    step: Step,
) -> Result<Authorized, Refusal> {
    let (held, protected) = shared
        .with_session(sid, |s| (held(shared, s), protected(shared, s)))
        .ok_or_else(|| Refusal::new("session-missing"))?;
    if held {
        // No claim, so there is no host to ask. Only a person's prompt releases it.
        return Err(Refusal::new("ticket-history"));
    }
    if !protected {
        return Ok(Authorized(Basis::Exempt));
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
pub async fn check_delegate(shared: &Shared, sid: &str) -> Result<Proof, Refusal> {
    let proof = check(shared, sid, Step::Message).await?.proof();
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
                Ok(_) => refused(Refusal::STOPPED),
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
    async fn a_send_is_tested_under_the_lock_that_stop_and_close_take() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "state_file: {}/state.db\nagents:\n  - name: a\n    \
             command: {{ type: stdio, command: /bin/true }}\n    \
             model_selection: {{ type: config-option }}\n    \
             models: [{{ id: m, cost_rank: 1 }}]\n",
            dir.path().display()
        );
        let shared = Shared::new(crate::config::Config::from_yaml(&yaml).unwrap()).unwrap();
        let attach = || {
            let saved = crate::state::PersistedSession::default();
            let session = RouterSession::rehydrated(&shared.cfg, &saved, vec![]);
            shared
                .sessions
                .lock()
                .unwrap()
                .insert("rtr-1".into(), session);
            Authorized::checked(&shared, "rtr-1", Step::Message).proof()
        };
        let sends = |proof: Proof| {
            let held = proof.send(&shared, "rtr-1", || shared.sessions.try_lock().is_err());
            assert_ne!(held, Some(false), "a Stop could come in between");
            held.is_some()
        };
        let proof = attach();
        assert!(sends(proof));
        shared.with_session("rtr-1", |s| s.cancels += 1);
        assert!(!sends(proof), "stopped");
        let proof = attach();
        attach();
        assert!(!sends(proof), "resumed");
        let proof = attach();
        shared.sessions.lock().unwrap().remove("rtr-1");
        assert!(!sends(proof), "closed");
        assert_eq!(Proof::NONE.send(&shared, "rtr-1", || 1), Some(1));
    }

    #[test]
    fn a_renewed_answer_is_for_the_attachment_and_cancel_count_of_the_old_one() {
        let proof = |asked| Proof(Some((Step::Message, asked)));
        let old = proof((1, 0));
        assert!(old.renewed_by(proof((1, 0))).is_ok());
        for (why, answer) in [
            ("a Stop", proof((1, 1))),
            ("a close and resume", proof((2, 0))),
            ("a close, after which nothing is asked", Proof::NONE),
        ] {
            assert_eq!(
                old.renewed_by(answer).err(),
                Some(Refusal::STOPPED),
                "{why}"
            );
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
