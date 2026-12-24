//! Proof that a tool connection belongs to a session's own agent, and that
//! its call was allowed to run.
//!
//! A router tool connection names its session with a token from the helper's
//! arguments, which every process of the same user can read, and one adapter
//! process may serve many sessions. An adapter's report of an open call is no
//! better: it appears before anyone approves the call. So an unproven
//! connection's call is answered with a one-time receipt and nothing else
//! happens. An agent gets a tool's result only from its own connection, only
//! for a call that was allowed to run, and its adapter reports that result
//! over the session's ACP connection to this router. The receipt coming back
//! there, as the result of this router's own tool in that session, proves the
//! connection; until then no request leaves for it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use crate::delegate_mcp::{DELEGATE_SERVER_NAME, WORKER_SERVER_NAME};

/// How long a receipt may take to come back.
pub(super) const RECEIPT_LIFE: Duration = Duration::from_secs(60);
/// An adapter reports a result about when the agent acts on it, so a next
/// call can overtake the receipt.
const OVERTAKE_WAIT: Duration = Duration::from_secs(3);

/// How a send ended: Source's answer, or why nothing was sent.
type Ended = Result<Value, String>;

/// The calls that sent one message id, which share one result.
#[derive(Default)]
struct Sends {
    running: usize,
    ended: Option<Ended>,
}

impl Sends {
    /// A message that went stays sent. A failure stands once no call is left
    /// that may still send it.
    fn settled(&self) -> bool {
        matches!(self.ended, Some(Ok(_))) || self.running == 0
    }
}

/// One call that may send a tracked message. Dropped early, it was interrupted.
pub(super) struct Sending {
    sends: watch::Sender<Sends>,
    ended: Ended,
}

impl Sending {
    fn start(sends: &watch::Sender<Sends>) -> Self {
        sends.send_modify(|sends| sends.running += 1);
        Self {
            sends: sends.clone(),
            ended: Err("the send was interrupted".into()),
        }
    }

    pub(super) fn end(mut self, ended: Ended) {
        self.ended = ended;
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.sends.send_modify(|sends| {
            sends.running -= 1;
            if !matches!(sends.ended, Some(Ok(_))) {
                sends.ended = Some(self.ended.clone());
            }
        });
    }
}

/// One tool connection.
#[derive(Default)]
pub(crate) struct Caller {
    proven: watch::Sender<bool>,
    /// A receipt is out, so proof may be about to arrive.
    challenged: AtomicBool,
    /// The sends that waited for a receipt, by message id.
    sends: Mutex<HashMap<String, watch::Sender<Sends>>>,
}

impl Caller {
    pub(super) fn prove(&self) {
        self.proven.send_replace(true);
    }

    pub(super) async fn is_proven(&self) -> bool {
        let mut proven = self.proven.subscribe();
        if self.challenged.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(OVERTAKE_WAIT, proven.wait_for(|proven| *proven)).await;
        }
        *proven.borrow()
    }

    pub(super) fn track_send(&self, id: &str) -> Sending {
        Sending::start(self.sends.lock().unwrap().entry(id.into()).or_default())
    }

    /// Track a send that waits for no receipt, if one of its id did here.
    pub(super) fn track_retry(&self, id: &str) -> Option<Sending> {
        self.sends.lock().unwrap().get(id).map(Sending::start)
    }

    /// How the send `id` ended, if it waited for a receipt here.
    pub(super) async fn send_result(&self, id: &str) -> Option<Ended> {
        let mut sends = self.sends.lock().unwrap().get(id)?.subscribe();
        sends.wait_for(Sends::settled).await.ok()?.ended.clone()
    }
}

struct Challenge {
    sid: String,
    tool: &'static str,
    returned: oneshot::Sender<()>,
}

#[derive(Default)]
pub(crate) struct Receipts {
    /// Open calls of this router's agent-message tools, by session and id.
    calls: Mutex<HashMap<String, HashMap<String, &'static str>>>,
    /// By the exact text the connection was answered with.
    out: Mutex<HashMap<String, Challenge>>,
}

/// The agent-message tool of this router's own server that a frame is about,
/// from the fields the adapter fills in itself: Claude's `_meta`, Codex's
/// `rawInput`. Titles are display text and prove nothing.
fn router_tool(sid: &str, update: &Value) -> Option<&'static str> {
    let server = match crate::session_input::delegate_parent(sid) {
        Some(_) => WORKER_SERVER_NAME,
        None => DELEGATE_SERVER_NAME,
    };
    let claude = update.pointer("/_meta/claudeCode/toolName");
    super::SESSION_TOOLS.into_iter().find(|tool| match claude {
        Some(name) => *name == format!("mcp__{server}__{tool}"),
        None => {
            let input = &update["rawInput"];
            input["server"] == server && input["tool"] == *tool
        }
    })
}

/// The texts of a finished call's result: Claude lists them in `rawOutput`,
/// Codex under `rawOutput.result.content`.
fn result_texts(update: &Value) -> impl Iterator<Item = &str> {
    let output = &update["rawOutput"];
    [Some(output), output.pointer("/result/content")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|part| part["text"].as_str())
}

impl Receipts {
    /// Answer an unproven connection that claims to be `sid`. The receiver
    /// resolves once the answer comes back from that session.
    pub(super) fn issue(
        &self,
        caller: &Caller,
        sid: &str,
        tool: &'static str,
        mut answer: Value,
    ) -> (Value, oneshot::Receiver<()>) {
        answer["receipt"] = json!(uuid::Uuid::new_v4().simple().to_string());
        let (returned, receiver) = oneshot::channel();
        caller.challenged.store(true, Ordering::SeqCst);
        let challenge = Challenge {
            sid: sid.to_string(),
            tool,
            returned,
        };
        let mut out = self.out.lock().unwrap();
        out.retain(|_, challenge| !challenge.returned.is_closed());
        out.insert(answer.to_string(), challenge);
        (answer, receiver)
    }

    /// Take one `session/update` from the adapter that serves `sid`.
    pub(super) fn note(&self, sid: &str, update: &Value) {
        let (Some(kind), Some(id)) = (
            update["sessionUpdate"].as_str(),
            update["toolCallId"].as_str(),
        ) else {
            return;
        };
        let mut calls = self.calls.lock().unwrap();
        if kind == "tool_call"
            && let Some(tool) = router_tool(sid, update)
        {
            calls
                .entry(sid.to_string())
                .or_default()
                .insert(id.to_string(), tool);
        }
        let status = update["status"].as_str();
        if !matches!(status, Some("completed" | "failed")) {
            return;
        }
        let Some(tool) = calls.get_mut(sid).and_then(|calls| calls.remove(id)) else {
            return;
        };
        if status != Some("completed") {
            return;
        }
        let mut out = self.out.lock().unwrap();
        for text in result_texts(update) {
            if out
                .get(text)
                .is_some_and(|challenge| challenge.sid == sid && challenge.tool == tool)
                && let Some(challenge) = out.remove(text)
            {
                let _ = challenge.returned.send(());
            }
        }
    }

    pub(super) fn retain(&self, keep: impl Fn(&str) -> bool) {
        self.calls.lock().unwrap().retain(|sid, _| keep(sid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEND: &str = "agent_message_send";

    fn claude(kind: &str, id: &str, name: &str, status: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "toolCallId": id, "status": status,
            "title": "router-delegate: agent_message_send",
            "_meta": {"claudeCode": {"toolName": name}},
            "rawOutput": [{"type": "text", "text": text}]})
    }

    fn codex(kind: &str, server: &str, status: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "toolCallId": "c", "status": status,
            "title": format!("{server}: {SEND}"),
            "rawInput": {"server": server, "tool": SEND, "arguments": {}},
            "rawOutput": {"result": {"content": [{"type": "text", "text": text}]}, "error": null}})
    }

    fn issue(receipts: &Receipts, sid: &str) -> (String, oneshot::Receiver<()>) {
        let (answer, returned) =
            receipts.issue(&Caller::default(), sid, SEND, json!({"status": "sending"}));
        (answer.to_string(), returned)
    }

    #[test]
    fn only_the_sessions_own_finished_router_call_returns_a_receipt() {
        let own = "mcp__router-delegate__agent_message_send";
        let receipts = Receipts::default();
        let (text, mut returned) = issue(&receipts, "ada");
        let ends = |sid: &str, name: &str, status: &str, text: &str| {
            receipts.note(sid, &claude("tool_call", "t", name, "pending", text));
            receipts.note(sid, &claude("tool_call_update", "t", name, status, text));
        };
        ends("bob", own, "completed", &text);
        ends("ada", own, "failed", &text);
        ends("ada", own, "in_progress", &text);
        receipts.note("ada", &claude("tool_call_update", "t", own, "failed", ""));
        for other in [
            "Bash",
            "mcp__other__agent_message_send",
            "mcp__router-delegate__agent_message_find",
            "mcp__router-worker__agent_message_send",
            "mcp__x-router-delegate__agent_message_send",
        ] {
            ends("ada", other, "completed", &text);
        }
        ends("ada", own, "completed", &format!("[{text}]"));
        assert!(returned.try_recv().is_err(), "nothing proved the caller");
        ends("ada", own, "completed", &text);
        assert!(returned.try_recv().is_ok());
    }

    #[test]
    fn codex_results_count_only_from_this_routers_server() {
        let receipts = Receipts::default();
        for (sid, server) in [
            ("ada", DELEGATE_SERVER_NAME),
            ("ada::delegate-1", WORKER_SERVER_NAME),
        ] {
            let (text, mut returned) = issue(&receipts, sid);
            for server in ["other", server] {
                assert!(returned.try_recv().is_err());
                receipts.note(sid, &codex("tool_call", server, "in_progress", ""));
                receipts.note(sid, &codex("tool_call_update", server, "completed", &text));
            }
            assert!(returned.try_recv().is_ok());
        }
    }
}
