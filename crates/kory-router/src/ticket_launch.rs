//! Admission of the adapters that serve a workstation ticket session.
//!
//! Every downstream session of a ticket session (its pin, a failover, a
//! delegate, an evaluator, a title) gets an adapter process of its own, started
//! only by the operator's `ticket_dispatch.launcher`. The launcher reads one
//! JSON line naming the launch and the adapter command, isolates, confirms that
//! exact launch with one line, and only then runs the adapter on the same
//! stdio. Until it confirms, the router sends the process nothing else, and
//! there is no other way to start one. Isolation is never taken from the agent,
//! its `command`, or the session request.

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol::schema::v1::Error as AcpError;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};

use crate::config::PlannerHostConfig;
use crate::downstream::{ProcessKey, ProcessTargetSpec};
use crate::session::{Shared, TargetRuntime};

const MAX_CONFIRMATION: usize = 4096;
pub(crate) const NO_TERMINALS: &str = "a ticket session has no client-run terminals, because they \
     run outside its isolation; run the command in the agent's own shell";
const CLOSED: &str = "the session is closed";

/// How one ticket adapter must be started. Kept in its target, so a restart of
/// the process goes through the launcher too.
#[derive(Debug, Clone)]
pub struct TicketLaunch {
    pub(crate) launcher: PlannerHostConfig,
    /// `{claim_id, session, checkout, cwd}`, from the router's own state.
    binding: Value,
}

/// The launch a downstream session of `owner` needs: none for a live ordinary
/// session, an error for a ticket session that cannot be protected. Also an
/// error without a live owner: once a session is closed or deleted, nothing
/// says whether it was a ticket.
pub(crate) fn required(
    shared: &Shared,
    owner: &str,
    cwd: &Path,
) -> Result<Option<TicketLaunch>, AcpError> {
    let binding = shared
        .with_session(owner, |s| {
            crate::dispatch_authorization::protected(shared, s).then(|| {
                json!({"claim_id": s.dispatch_claim_id, "session": owner, "checkout": s.cwd, "cwd": cwd})
            })
        })
        .ok_or_else(closed)?;
    let Some(binding) = binding else {
        return Ok(None);
    };
    let (_, launcher) = crate::dispatch_authorization::hosts(shared)
        .ok_or_else(|| refused("no grant command and launcher are configured"))?;
    Ok(Some(TicketLaunch {
        launcher: launcher.clone(),
        binding,
    }))
}

pub(crate) fn closed() -> AcpError {
    AcpError::invalid_request().data(CLOSED)
}

/// A fixed text without outage or limit wording: a launcher failure must not
/// cordon the model for ordinary sessions.
pub(crate) fn refused(cause: impl std::fmt::Display) -> AcpError {
    tracing::warn!("protected ticket launch refused: {cause}");
    AcpError::internal_error().data("the protected ticket launch was refused")
}

impl TicketLaunch {
    /// Hand over the launch and wait for the launcher's exact confirmation.
    pub(crate) async fn confirm(
        &self,
        command: &str,
        args: &[String],
        stdin: &mut ChildStdin,
        stdout: &mut ChildStdout,
    ) -> Result<(), AcpError> {
        let mut expected = self.binding.clone();
        expected["launch_id"] = json!(uuid::Uuid::new_v4().to_string());
        let mut request = expected.clone();
        request["event"] = json!("ticket_launch");
        request["command"] = json!(command);
        request["args"] = json!(args);
        expected["isolated"] = json!(true);
        let exchange = async {
            stdin.write_all(format!("{request}\n").as_bytes()).await?;
            stdin.flush().await?;
            // By byte: anything after the line belongs to the adapter.
            let mut line = Vec::new();
            while line.last() != Some(&b'\n') && line.len() < MAX_CONFIRMATION {
                line.push(stdout.read_u8().await?);
            }
            Ok::<_, std::io::Error>(line)
        };
        let timeout = std::time::Duration::from_millis(self.launcher.timeout_ms);
        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(line)) if serde_json::from_slice::<Value>(&line).ok() == Some(expected) => Ok(()),
            _ => Err(refused("the launcher did not confirm isolation")),
        }
    }
}

/// Register a process target that serves one downstream session and ends with it.
pub(crate) fn dedicate(shared: &Shared, spec: ProcessTargetSpec) {
    let key = spec.key.clone();
    if let Some(agent) = shared
        .agent_configs()
        .iter()
        .find(|a| a.name == spec.agent_name)
    {
        shared
            .llm_proxy
            .register_agent(agent, std::slice::from_ref(&spec));
    }
    shared.dedicated_targets.lock().unwrap().insert(key.clone());
    shared.targets.lock().unwrap().insert(
        key,
        TargetRuntime {
            spec,
            conn: None,
            init: None,
            model_config_id: None,
            auth_pending: false,
            credential_generation: None,
            dead: None,
            last_respawn: None,
            held_for_limit: false,
            waits_for_pick: false,
            start_gate: Arc::default(),
            stop: Default::default(),
            stopped: Arc::default(),
        },
    );
}

/// Whether a request from the adapter at `key` asks the client to run a terminal
/// for a ticket. A target that is already gone may have been a ticket's.
pub(crate) fn refuses_terminal(shared: &Shared, key: &ProcessKey, method: &str) -> bool {
    method.starts_with("terminal/")
        && shared
            .target_spec(key)
            .is_none_or(|spec| spec.launch.is_some())
}

/// Stop a dedicated process. Nothing for a shared one.
pub(crate) fn retire(shared: &Shared, key: &ProcessKey) {
    if shared.dedicated_targets.lock().unwrap().remove(key)
        && let Some(target) = shared.targets.lock().unwrap().remove(key)
    {
        target.stop.cancel();
    }
}

/// End every process of a closed ticket session, also one still launching. The
/// caller has already removed the session, so `Opening::new` starts no more.
pub(crate) fn end(shared: &Shared, sid: &str) {
    let keys: Vec<ProcessKey> = shared
        .targets
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, target)| {
            let launch = target.spec.launch.as_ref();
            launch.is_some_and(|launch| launch.binding["session"] == sid)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        retire(shared, &key);
    }
}

/// Retires the process unless its session opened, also when the open is
/// cancelled.
pub(crate) struct Opening {
    shared: Arc<Shared>,
    pub(crate) key: ProcessKey,
    pub(crate) opened: bool,
}

impl Opening {
    /// Give this session its own copy of the target at `key`. One that is
    /// already dedicated (a planner child's) keeps its key.
    pub(crate) fn new(
        shared: &Arc<Shared>,
        mut key: ProcessKey,
        launch: TicketLaunch,
    ) -> Result<Self, AcpError> {
        let mut spec = shared
            .target_spec(&key)
            .ok_or_else(|| refused("unknown target"))?;
        if !shared.dedicated_targets.lock().unwrap().contains(&key) {
            key = ProcessKey(format!("ticket-{}", uuid::Uuid::new_v4()));
        }
        spec.key = key.clone();
        let owner = launch.binding["session"].as_str().unwrap_or_default();
        let owner = owner.to_owned();
        spec.launch = Some(launch);
        dedicate(shared, spec);
        let opening = Self {
            shared: shared.clone(),
            key,
            opened: false,
        };
        // Registered first: a close from here on finds it in `end`.
        if shared.with_session(&owner, |_| ()).is_none() {
            return Err(refused(CLOSED));
        }
        Ok(opening)
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if !self.opened {
            retire(&self.shared, &self.key);
        }
    }
}
