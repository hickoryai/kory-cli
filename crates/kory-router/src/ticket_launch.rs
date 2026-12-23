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

/// How one ticket adapter must be started. Kept in its target, so a restart of
/// the process goes through the launcher too.
#[derive(Debug, Clone)]
pub struct TicketLaunch {
    pub(crate) launcher: PlannerHostConfig,
    /// `{claim_id, session, checkout, cwd}`, from the router's own state.
    binding: Value,
}

/// The launch a downstream session of `owner` needs: none for an ordinary
/// session, an error for a ticket session that cannot be protected.
pub(crate) fn required(
    shared: &Shared,
    owner: &str,
    cwd: &Path,
) -> Result<Option<TicketLaunch>, AcpError> {
    if !crate::dispatch_authorization::required(shared, owner) {
        // Closed while this open was under way: only its saved state still
        // says that it is a ticket.
        let saved = shared.with_session(owner, |_| ()).is_none()
            && shared.state.lock().unwrap().get(owner).is_some_and(|s| {
                s.session_config
                    .is_some_and(|config| config["dispatch_claim_id"].is_string())
            });
        return if saved {
            Err(refused("the session is closed"))
        } else {
            Ok(None)
        };
    }
    let (_, launcher) = crate::dispatch_authorization::hosts(shared)
        .ok_or_else(|| refused("no grant command and launcher are configured"))?;
    let binding = shared
        .with_session(owner, |s| {
            json!({"claim_id": s.dispatch_claim_id, "session": owner, "checkout": s.cwd, "cwd": cwd})
        })
        .ok_or_else(|| refused("the session is closed"))?;
    Ok(Some(TicketLaunch {
        launcher: launcher.clone(),
        binding,
    }))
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
            start_gate: Arc::default(),
            stop: Default::default(),
            stopped: Arc::default(),
        },
    );
}

/// Stop a dedicated process. Nothing for a shared one.
pub(crate) fn retire(shared: &Shared, key: &ProcessKey) {
    if shared.dedicated_targets.lock().unwrap().remove(key)
        && let Some(target) = shared.targets.lock().unwrap().remove(key)
    {
        target.stop.cancel();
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
        spec.launch = Some(launch);
        dedicate(shared, spec);
        Ok(Self {
            shared: shared.clone(),
            key,
            opened: false,
        })
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if !self.opened {
            retire(&self.shared, &self.key);
        }
    }
}
