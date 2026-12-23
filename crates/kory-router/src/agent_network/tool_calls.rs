//! Proof that a session's own agent made an agent-message tool call.
//!
//! A router tool connection names its session with a token from the helper's
//! arguments, which every process of the same user can read, and one adapter
//! process may serve many sessions. Neither says who is calling. The adapter
//! does: it reports each tool call of a session over its ACP connection to
//! this router. A call runs only when the session's adapter reports that very
//! call, still open, and each report admits one call.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The adapter's report may arrive just after the call itself.
const REPORT_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Reported {
    tool: &'static str,
    arguments: Value,
    /// It admitted its one call. Later frames must not reopen it.
    used: bool,
}

#[derive(Default)]
pub(crate) struct ToolCalls {
    /// Open calls by session, then tool call id.
    open: Mutex<HashMap<String, HashMap<String, Reported>>>,
    changed: Notify,
}

/// A call without arguments may omit them.
pub(super) fn object(arguments: Value) -> Value {
    match arguments {
        Value::Null => Value::Object(Default::default()),
        given => given,
    }
}

/// The agent-message tool a frame is about: Claude names it in `_meta`,
/// Codex in `rawInput`, others only in the title.
fn named_tool(update: &Value) -> Option<&'static str> {
    let names = [
        update.pointer("/_meta/claudeCode/toolName"),
        update.pointer("/rawInput/tool"),
        update.get("title"),
    ];
    super::SESSION_TOOLS.into_iter().find(|tool| {
        names.iter().any(|name| {
            name.and_then(Value::as_str)
                .and_then(|name| name.strip_suffix(tool))
                .is_some_and(|before| {
                    before
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_ascii_alphanumeric())
                })
        })
    })
}

impl ToolCalls {
    /// Take one `session/update` from the adapter that serves `sid`.
    pub(super) fn note(&self, sid: &str, update: &Value) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        let (Some("tool_call" | "tool_call_update"), Some(id)) =
            (kind, update.get("toolCallId").and_then(Value::as_str))
        else {
            return;
        };
        let mut open = self.open.lock().unwrap();
        let ended = matches!(
            update.get("status").and_then(Value::as_str),
            Some("completed" | "failed")
        );
        if ended {
            if let Some(calls) = open.get_mut(sid) {
                calls.remove(id);
            }
            return;
        }
        let tool = named_tool(update);
        // Only a new call opens a report: a late frame of an ended one must not.
        let call = match kind {
            Some("tool_call") => {
                let Some(tool) = tool else { return };
                let call = open
                    .entry(sid.to_string())
                    .or_default()
                    .entry(id.to_string())
                    .or_default();
                call.tool = tool;
                call
            }
            _ => match open.get_mut(sid).and_then(|calls| calls.get_mut(id)) {
                Some(call) => call,
                None => return,
            },
        };
        if let Some(input) = update.get("rawInput").filter(|input| input.is_object()) {
            // Codex wraps the arguments in `{server, tool, arguments}`.
            let wrapped = input.get("server").is_some() && input.get("tool").is_some();
            call.arguments = if wrapped {
                object(input["arguments"].clone())
            } else {
                input.clone()
            };
        }
        self.changed.notify_waiters();
    }

    fn take(&self, sid: &str, tool: &str, arguments: &Value) -> bool {
        let mut open = self.open.lock().unwrap();
        let Some(calls) = open.get_mut(sid) else {
            return false;
        };
        let matching = calls
            .values_mut()
            .find(|call| !call.used && call.tool == tool && call.arguments == *arguments);
        match matching {
            Some(call) => {
                call.used = true;
                true
            }
            None => false,
        }
    }

    /// Whether `sid`'s adapter reports this call open, waiting for its report.
    pub(super) async fn admit(&self, sid: &str, tool: &str, arguments: &Value) -> bool {
        let deadline = Instant::now() + REPORT_WAIT;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.take(sid, tool, arguments) {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return false;
            }
        }
    }

    pub(super) fn retain(&self, keep: impl Fn(&str) -> bool) {
        self.open.lock().unwrap().retain(|sid, _| keep(sid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claude(kind: &str, id: &str, input: Value) -> Value {
        json!({"sessionUpdate": kind, "toolCallId": id, "rawInput": input,
            "_meta": {"claudeCode": {"toolName": "mcp__router-delegate__agent_message_send"}}})
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_reporting_sessions_exact_call_is_admitted_and_only_once() {
        let calls = ToolCalls::default();
        let args = json!({"to": "s-1", "message": "hi", "id": "n-1"});
        let send = "agent_message_send";
        // Claude streams the arguments; Codex reports them once.
        calls.note("ada", &claude("tool_call", "t-1", json!({})));
        assert!(!calls.take("ada", send, &args), "still incomplete");
        calls.note("ada", &claude("tool_call_update", "t-1", args.clone()));
        assert!(!calls.admit("bob", send, &args).await, "another session");
        assert!(
            !calls.admit("ada::delegate-1", send, &args).await,
            "its delegate is another session"
        );
        assert!(!calls.take("ada", "agent_message_status", &args));
        assert!(!calls.take(
            "ada",
            send,
            &json!({"to": "s-2", "message": "hi", "id": "n-1"})
        ));
        assert!(calls.admit("ada", send, &args).await);
        calls.note("ada", &claude("tool_call_update", "t-1", args.clone()));
        assert!(!calls.take("ada", send, &args), "one report, one call");

        let codex = |status: &str| {
            json!({"sessionUpdate": "tool_call", "toolCallId": "t-2", "status": status,
                "title": "router-delegate: agent_message_send", "rawInput":
                {"server": "router-delegate", "tool": send, "arguments": args}})
        };
        calls.note("bob", &codex("in_progress"));
        calls.note("bob", &codex("completed"));
        assert!(!calls.take("bob", send, &args), "the call already ended");
        calls.note("bob", &claude("tool_call_update", "t-2", args.clone()));
        assert!(!calls.take("bob", send, &args), "and stays ended");
        calls.note("bob", &codex("in_progress"));
        assert!(calls.take("bob", send, &args));
    }

    #[tokio::test]
    async fn a_report_that_follows_the_call_still_admits_it() {
        let calls = std::sync::Arc::new(ToolCalls::default());
        let args = json!({"message_id": "m-1"});
        let waiting = {
            let (calls, args) = (calls.clone(), args.clone());
            tokio::spawn(async move { calls.admit("ada", "agent_message_status", &args).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        calls.note(
            "ada",
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t", "rawInput": args,
                "title": "router-delegate: agent_message_status"}),
        );
        assert!(waiting.await.unwrap());
    }
}
