//! Normalize adapter steering without ending the upstream turn. Antigravity
//! accepts another `session/prompt`, answers the previous request immediately,
//! and streams the rest of the turn under the newest request.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::v1::{Error, PromptRequest, PromptResponse, StopReason};
use agent_client_protocol::{Agent, ConnectionTo, RequestCancellation, UntypedMessage};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared as SharedFuture};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::dispatch_authorization::Proof;
use crate::downstream::ProcessKey;
use crate::session::Shared;

type Reply = SharedFuture<BoxFuture<'static, Result<PromptResponse, Error>>>;

struct Replacement {
    id: Arc<()>,
    reply: Reply,
    accepted: oneshot::Sender<()>,
}

struct Active {
    id: Arc<()>,
    downstream_sid: String,
    pending: VecDeque<Replacement>,
}

#[derive(Default)]
pub(crate) struct Turns(Mutex<HashMap<String, Active>>);

struct Turn<'a> {
    turns: &'a Turns,
    sid: &'a str,
    id: Arc<()>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = self.turns.0.lock().unwrap();
        if turns
            .get(self.sid)
            .is_some_and(|turn| Arc::ptr_eq(&turn.id, &self.id))
        {
            turns.remove(self.sid);
        }
    }
}

struct Pending<'a> {
    turns: &'a Turns,
    sid: &'a str,
    id: Arc<()>,
    accepted: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.accepted {
            return;
        }
        if let Some(turn) = self.turns.0.lock().unwrap().get_mut(self.sid) {
            turn.pending.retain(|next| !Arc::ptr_eq(&next.id, &self.id));
        }
    }
}

pub(crate) async fn prompt(
    shared: &Shared,
    sid: &str,
    conn: &ConnectionTo<Agent>,
    request: PromptRequest,
    cancellation: Option<RequestCancellation>,
    admission: crate::session::Admission,
    // The router session the prompt works for: a delegate's parent.
    owner: &str,
) -> Result<PromptResponse, Error> {
    let id = Arc::new(());
    let registered = {
        let mut turns = shared.steering_turns.0.lock().unwrap();
        if let std::collections::hash_map::Entry::Vacant(entry) = turns.entry(sid.to_string()) {
            entry.insert(Active {
                id: id.clone(),
                downstream_sid: request.session_id.to_string(),
                pending: VecDeque::new(),
            });
            true
        } else {
            false
        }
    };
    let _turn = registered.then(|| Turn {
        turns: &shared.steering_turns,
        sid,
        id,
    });
    let crate::session::Admission {
        proof,
        kickoff,
        sent,
    } = admission;
    let Some(mut reply) = proof.send(shared, owner, || conn.send_request(request)) else {
        return Err(crate::dispatch_authorization::Refusal::STOPPED.into());
    };
    if let Some(cancellation) = cancellation {
        reply = reply.forward_cancellation_from(cancellation);
    }
    let mut reply = reply.block_task().boxed();
    // A closed connection refuses the request at once: it never left. Past that
    // point nobody can tell, and an uncertain handoff is never sent twice.
    let refused = (&mut reply).now_or_never();
    if !matches!(&refused, Some(Err(_))) {
        sent.fire();
    }
    let mut result = match refused {
        Some(result) => result,
        None => reply.await,
    };
    // Only a reply to this request confirms delivery. Enqueue and session
    // notifications cannot establish that the adapter handled this prompt.
    if let Some(kickoff) = kickoff
        && result.as_ref().is_ok_and(|reply| {
            matches!(
                reply.stop_reason,
                StopReason::EndTurn | StopReason::MaxTokens | StopReason::MaxTurnRequests
            )
        })
    {
        kickoff.confirm_delivery(shared, sid).await?;
    }
    if !registered {
        return result;
    }
    loop {
        if !result
            .as_ref()
            .is_ok_and(|reply| reply.stop_reason != StopReason::Cancelled)
        {
            return result;
        }
        let next = {
            let mut turns = shared.steering_turns.0.lock().unwrap();
            let next = turns.get_mut(sid).and_then(|turn| turn.pending.pop_front());
            if next.is_none() {
                turns.remove(sid);
            }
            next
        };
        let Some(next) = next else { return result };
        // A rejected second prompt did not replace the original request.
        if next.reply.peek().is_some_and(Result::is_err) {
            continue;
        }
        let _ = next.accepted.send(());
        result = next.reply.await;
    }
}

fn uses_prompt(shared: &Shared, key: &ProcessKey) -> bool {
    shared
        .target_init(key)
        .and_then(|init| init.agent_info)
        .is_some_and(|info| info.name == "Antigravity ACP Server")
}

pub(crate) async fn send(
    shared: &Shared,
    sid: &str,
    key: &ProcessKey,
    conn: &ConnectionTo<Agent>,
    mut params: Value,
    // Why it may be sent, and the router session it works for.
    (proof, owner): (Proof, &str),
) -> Result<Value, Error> {
    let request: PromptRequest = serde_json::from_value(params.clone())
        .map_err(|error| Error::invalid_params().data(error.to_string()))?;
    if !uses_prompt(shared, key) {
        // An idle adapter must leave custody with the caller instead of starting
        // an untracked turn. Preserve any other extension metadata.
        let mut meta = request.meta.unwrap_or_default();
        meta.entry("steering")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| Error::invalid_params().data("steering metadata must be an object"))?
            .insert("idleBehavior".into(), json!("promptRequired"));
        params["_meta"] = json!(meta);
        let request = UntypedMessage::new("_session/steering", params)?;
        let Some(reply) = proof.send(shared, owner, || conn.send_request(request)) else {
            return Ok(json!({"outcome": "declined"}));
        };
        return match reply.block_task().await {
            Err(error) if error.code == agent_client_protocol::ErrorCode::MethodNotFound => {
                Ok(json!({"outcome": "declined"}))
            }
            result => result,
        };
    }
    let (accepted, ack) = oneshot::channel();
    let id = Arc::new(());
    let reply = {
        let mut turns = shared.steering_turns.0.lock().unwrap();
        let Some(turn) = turns.get_mut(sid) else {
            return Ok(json!({"outcome": "declined"}));
        };
        if turn.downstream_sid != request.session_id.to_string() {
            return Ok(json!({"outcome": "declined"}));
        }
        let Some(reply) = proof.send(shared, owner, || conn.send_request(request)) else {
            return Ok(json!({"outcome": "declined"}));
        };
        let reply = reply.block_task().boxed().shared();
        turn.pending.push_back(Replacement {
            id: id.clone(),
            reply: reply.clone(),
            accepted,
        });
        reply
    };
    let mut pending = Pending {
        turns: &shared.steering_turns,
        sid,
        id,
        accepted: false,
    };
    let result = tokio::select! {
        result = reply => result.map(|_| json!({"outcome": "injected"})),
        result = ack => Ok(json!({"outcome": if result.is_ok() { "injected" } else { "declined" }})),
    };
    pending.accepted = result.as_ref().is_ok_and(|v| v["outcome"] == "injected");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_authorization::Sent;

    /// A request that the connection refuses has not left, unlike one it took.
    #[tokio::test]
    async fn input_counts_as_sent_only_if_the_connection_took_it() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "state_file: {}/state.db\nagents:\n  - name: a\n    \
             command: {{ type: stdio, command: /bin/true }}\n    \
             model_selection: {{ type: config-option }}\n    \
             models: [{{ id: m, cost_rank: 1 }}]\n",
            dir.path().display()
        );
        let shared = Shared::new(crate::config::Config::from_yaml(&yaml).unwrap()).unwrap();
        let send = async |conn: &ConnectionTo<Agent>| {
            let (sent, mut left) = Sent::watch();
            let admission = crate::session::Admission {
                sent,
                ..Default::default()
            };
            let request = PromptRequest::new("down", vec!["hello".into()]);
            let turn = prompt(&shared, "s", conn, request, None, admission, "s");
            let _ = tokio::time::timeout(std::time::Duration::from_millis(200), turn).await;
            left.try_recv().is_ok()
        };
        let (ours, _theirs) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(ours);
        let transport = crate::transport::lines_transport(write, read);
        let closed = agent_client_protocol::Client
            .builder()
            .connect_with(transport, async |conn| {
                assert!(send(&conn).await, "the connection took it");
                Ok(conn)
            })
            .await
            .unwrap();
        assert!(!send(&closed).await, "the connection was closed");
    }
}
