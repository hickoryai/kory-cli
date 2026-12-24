//! `_router/delegate_message`: the operator types a message into a child session's input box
//! in the client (kory shows a child the way it shows the session itself).
//!
//! Request params: `{sessionId, delegateSessionId, text}`, where `sessionId` is the parent
//! router session and `delegateSessionId` the child's state row (`<parent>::delegate-<id>`,
//! the id `state-query delegates` reports). The answer says how it was delivered:
//!
//! - `steered`: the child was working and its agent took the message into the running turn
//!   (`_session/steering`).
//! - `input`: an idle planner worker. The message becomes durable human input owned by the
//!   worker's assignment, through the same path a client's planner-child prompt takes, so the
//!   parent reconciles it under the run's own rules.
//! - `turn`: any other idle delegate gets a follow-up turn, run in the background like a
//!   parent's `delegate_followup` with `background: true`.
//!
//! A child this router does not run (ended, or another router's) takes no messages.
//!
//! `send-input` to a delegate (`crate::session_input`) delivers through the same targets,
//! steering and delivery (`steer_into`, `deliver_text`, `worker_input`), and cancels a running
//! child turn with `cancel_turn` when `--interrupt` cannot be steered.

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::v1::CancelNotification;
use serde_json::{Value, json};

use crate::dispatch_authorization::{Proof, Sent};
use crate::session::Shared;

pub const METHOD: &str = "_router/delegate_message";
/// How long a child's agent gets to accept a steer.
const STEER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BYTES: usize = 64 * 1024;

/// The live delegate a client names: its router delegate id (absent while a delegate's first
/// turn runs: `live_delegates` holds it only between turns), connection key, downstream
/// session and planner assignment.
struct Target {
    delegate_id: Option<String>,
    process_key: crate::downstream::ProcessKey,
    downstream_sid: String,
    work_id: Option<String>,
}

fn target(shared: &Shared, parent: &str, child: &str) -> Option<Target> {
    if shared.dispatch_reserved(parent) {
        return None;
    }
    let live = shared
        .live_delegates
        .lock()
        .unwrap()
        .iter()
        .find(|(_, delegate)| delegate.parent_sid == parent && delegate.sub_sid == child)
        .map(|(id, delegate)| Target {
            delegate_id: Some(id.clone()),
            process_key: delegate.process_key.clone(),
            downstream_sid: delegate.downstream_sid.clone(),
            work_id: delegate.planner.as_ref().map(|p| p.work_id.clone()),
        });
    if live.is_some() {
        return live;
    }
    // A delegate in its first turn: the parent's open delegate sessions name it.
    let down = child.strip_prefix(&format!("{parent}::delegate-"))?;
    let process_key = shared
        .with_session(parent, |s| {
            s.delegates
                .iter()
                .find(|handle| handle.downstream_sid == down)
                .map(|handle| handle.process_key.clone())
        })
        .flatten()?;
    let work_id = shared
        .planner_child_routes
        .lock()
        .unwrap()
        .get(&(process_key.clone(), down.to_string()))
        .filter(|route| route.parent_sid == parent)
        .map(|route| route.work_id.clone());
    Some(Target {
        delegate_id: None,
        process_key,
        downstream_sid: down.to_string(),
        work_id,
    })
}

/// Every delegate this router runs, as `<parent>::delegate-<id>`: the kept-open
/// ones, and each loaded session's open delegate sessions.
pub(crate) fn children(shared: &Shared) -> Vec<String> {
    let mut children: Vec<String> = shared
        .live_delegates
        .lock()
        .unwrap()
        .values()
        .map(|delegate| delegate.sub_sid.clone())
        .collect();
    children.extend(
        shared
            .sessions
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(parent, s)| {
                s.delegates
                    .iter()
                    .map(move |handle| format!("{parent}::delegate-{}", handle.downstream_sid))
            }),
    );
    children.sort();
    children.dedup();
    children
}

/// Whether this router runs the child `child` of `parent`.
pub(crate) fn runs(shared: &Shared, parent: &str, child: &str) -> bool {
    target(shared, parent, child).is_some()
}

/// The planner assignment (`work_id`) the child works on, if it is a planner worker.
pub(crate) fn work_id(shared: &Shared, parent: &str, child: &str) -> Option<String> {
    target(shared, parent, child)?.work_id
}

/// The request's text, checked: present, not blank, at most 64 KiB.
fn text(params: &Value) -> Result<&str, String> {
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .ok_or("text required")?;
    if text.trim().is_empty() || text.len() > MAX_BYTES {
        return Err("message must contain 1–65536 bytes of text".into());
    }
    Ok(text)
}

pub async fn send(shared: &Arc<Shared>, params: &Value) -> Result<Value, String> {
    let parent = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("exact parent sessionId required")?;
    let child = params
        .get("delegateSessionId")
        .and_then(Value::as_str)
        .ok_or("exact delegateSessionId required")?;
    let text = text(params)?;
    deliver_text(shared, parent, child, text, Sender::Person).await
}

fn log(shared: &Shared, child: &str, text: &str, delivery: &str) {
    shared.state.lock().unwrap().log(
        child,
        &crate::state::LogEntry {
            kind: "operator_message".into(),
            role: "user".into(),
            summary: text.chars().take(200).collect(),
            detail: Some(json!({"text": text, "delivery": delivery})),
            tokens_estimated: true,
            ..Default::default()
        },
    );
}

/// Who sends a child its text: a person, who may steer its running turn, or
/// `tick_delegates` with a pending `send-input` and why it may be delivered.
#[derive(Clone, Copy)]
pub(crate) enum Sender<'a> {
    Person,
    Queue(&'a str, Proof),
}

impl Sender<'_> {
    fn proof(self) -> Proof {
        match self {
            Self::Person => Proof::NONE,
            Self::Queue(_, proof) => proof,
        }
    }
}

/// Deliver `text` as durable planner input or a background follow-up turn.
/// Only a person's message may first steer the running adapter.
pub(crate) async fn deliver_text(
    shared: &Arc<Shared>,
    parent: &str,
    child: &str,
    text: &str,
    sender: Sender<'_>,
) -> Result<Value, String> {
    let target = target(shared, parent, child)
        .ok_or("this child is not running in this router, so it takes no messages")?;
    if matches!(sender, Sender::Person)
        && steer(shared, parent, child, &target, text, Proof::NONE).await
    {
        log(shared, child, text, "steered");
        return Ok(json!({"delivery": "steered"}));
    }
    if let Some(work_id) = &target.work_id {
        let reply = worker_input(shared, parent, child, work_id, text, sender).await?;
        log(shared, child, text, "input");
        return Ok(json!({"delivery": "input", "reply": reply}));
    }
    let delegate_id = target
        .delegate_id
        .ok_or("this child is in its first turn and declined the message")?;
    let (sent, left) = match sender {
        Sender::Person => (Sent::default(), None),
        Sender::Queue(..) => {
            let (sent, left) = Sent::watch();
            (sent, Some(left))
        }
    };
    let args = crate::delegate_mcp::DelegateFollowupArgs {
        delegate_id,
        message: text.to_string(),
        background: true,
        proof: Some(sender.proof()),
        sent,
        ..Default::default()
    };
    let job = crate::delegate_mcp::start_background_followup(shared, parent, args)?;
    // A queued input counts as delivered once it has left, however long the job
    // waits for its turn. Otherwise it is still pending.
    if let Some(left) = left
        && left.await.is_err()
    {
        return Err("the delegate's turn ended before this input was sent".into());
    }
    log(shared, child, text, "turn");
    Ok(json!({"delivery": "turn", "job": job}))
}

/// Durable input for the planner assignment `work_id`, through the same path a client's
/// planner-child prompt takes. It also reaches an assignment whose delegate session ended
/// (an interrupted first turn): the run resumes the same durable child with it.
pub(crate) async fn worker_input(
    shared: &Arc<Shared>,
    parent: &str,
    child: &str,
    work_id: &str,
    text: &str,
    sender: Sender<'_>,
) -> Result<Value, String> {
    // A retry of a queued input is the same input to the planner run.
    let input_id = match sender {
        Sender::Person => uuid::Uuid::new_v4().to_string(),
        Sender::Queue(id, _) => {
            let hash = crate::planner_skills::content_hash(&format!("{child}\0{id}"));
            format!("send-input:{hash}")
        }
    };
    let run =
        crate::planner_workflow::load(shared, parent)?.ok_or("planner parent is not loaded")?;
    let child_id = run
        .works
        .get(work_id)
        .map(|work| work.child_id.clone())
        .ok_or("assignment disappeared")?;
    crate::planner_client::act(
        shared,
        json!({
            "sessionId": parent,
            "child_id": child_id,
            "action": "prompt",
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"router_acp": {"input_id": input_id}},
        }),
        Some(sender.proof()),
    )
    .await
}

/// Steer `text` into the child's running turn; false when it is idle, not ours, or its agent
/// declined.
pub(crate) async fn steer_into(
    shared: &Shared,
    parent: &str,
    child: &str,
    text: &str,
    proof: Proof,
) -> bool {
    match target(shared, parent, child) {
        Some(target) => steer(shared, parent, child, &target, text, proof).await,
        None => false,
    }
}

/// End the child's running turn, the way a parent's cancel ends its delegates' turns
/// (`session/cancel` to the child's downstream session). False when this router does not
/// run the child or its agent connection is gone.
pub(crate) fn cancel_turn(shared: &Shared, parent: &str, child: &str) -> bool {
    let Some(target) = target(shared, parent, child) else {
        return false;
    };
    let Some(conn) = shared.target_conn(&target.process_key) else {
        return false;
    };
    conn.send_notification(CancelNotification::new(target.downstream_sid))
        .is_ok()
}

/// Into the child's running turn; false when it is idle or its agent declined.
async fn steer(
    shared: &Shared,
    parent: &str,
    child: &str,
    target: &Target,
    text: &str,
    proof: Proof,
) -> bool {
    let Some(conn) = shared.target_conn(&target.process_key) else {
        return false;
    };
    let reply = tokio::time::timeout(
        STEER_TIMEOUT,
        crate::steering::send(
            shared,
            child,
            &target.process_key,
            &conn,
            json!({"sessionId": target.downstream_sid, "prompt": [{"type": "text", "text": text}]}),
            (proof, parent),
        ),
    )
    .await;
    let outcome = match &reply {
        Ok(Ok(value)) => value.get("outcome").and_then(Value::as_str),
        _ => None,
    };
    matches!(outcome, Some("injected" | "startedNewTurn"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_retried_queue_item_is_one_planner_input_and_a_persons_words_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "router: planner\nstate_file: {}/state.db\nagents:\n  - name: a\n    \
             command: {{ type: stdio, command: /bin/true }}\n    \
             model_selection: {{ type: config-option }}\n    \
             models: [{{ id: m, cost_rank: 1 }}]\n",
            dir.path().display()
        );
        let cfg = crate::config::Config::from_yaml(&yaml).unwrap();
        let shared = Shared::new(cfg).unwrap();
        let saved = crate::state::PersistedSession {
            cwd: dir.path().into(),
            ..Default::default()
        };
        let parent = "rtr-parent";
        shared
            .state
            .lock()
            .unwrap()
            .upsert(parent.into(), saved.clone());
        let session = crate::session::RouterSession::rehydrated(&shared.cfg, &saved, vec![]);
        shared
            .sessions
            .lock()
            .unwrap()
            .insert(parent.into(), session);
        crate::planner_workflow::ensure(&shared, parent).unwrap();
        crate::planner_workflow::mutate(&shared, parent, |run| {
            for (id, child) in [("w-1", "c-1"), ("w-2", "c-2")] {
                let work = serde_json::from_value(json!({
                    "spec": {"work_id": id, "plan_id": "p", "scope": "s", "external_id": null},
                    "child_id": child, "status": "running", "workspace": null,
                    "attempt": {"id": "a", "router_pid": 1, "router_started_at_ms": 1,
                        "delegate_id": null, "ended": false},
                    "artifact": null, "review": null, "finish": null, "integration": null,
                    "reason": null, "last_output": null
                }));
                run.works.insert(id.into(), work.unwrap());
            }
            Ok(())
        })
        .unwrap();
        let send = async |child: &str, work: &str, sender: Sender<'_>| {
            worker_input(&shared, parent, child, work, "the same words", sender)
                .await
                .unwrap();
            let run = crate::planner_workflow::load(&shared, parent)
                .unwrap()
                .unwrap();
            run.inputs.len()
        };
        let queued = |id| Sender::Queue(id, Proof::NONE);
        assert_eq!(
            send("rtr-parent::delegate-1", "w-1", queued("i-1")).await,
            1
        );
        assert_eq!(
            send("rtr-parent::delegate-1", "w-1", queued("i-1")).await,
            1
        );
        assert_eq!(
            send("rtr-parent::delegate-1", "w-1", queued("i-2")).await,
            2
        );
        assert_eq!(
            send("rtr-parent::delegate-2", "w-2", queued("i-1")).await,
            3
        );
        assert_eq!(
            send("rtr-parent::delegate-1", "w-1", Sender::Person).await,
            4
        );
        assert_eq!(
            send("rtr-parent::delegate-1", "w-1", Sender::Person).await,
            5
        );
    }

    #[test]
    fn a_message_must_have_text_within_the_limit() {
        assert!(text(&json!({})).is_err());
        assert!(text(&json!({"text": "  \n"})).is_err());
        assert!(text(&json!({"text": "x".repeat(MAX_BYTES + 1)})).is_err());
        assert_eq!(text(&json!({"text": "keep going"})).unwrap(), "keep going");
    }
}
