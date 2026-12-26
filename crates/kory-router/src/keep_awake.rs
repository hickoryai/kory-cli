//! Keeps a Mac from idle-sleeping while a planner run is live.
//!
//! Live failure (2026-12-25): an unattended implementation run on a laptop with
//! `sleep 1` slept for 53 minutes of one hour. The router, its workers and every
//! wake froze together and ran only in short maintenance wakes, which looked
//! like slow tools and stalled adapters.
//!
//! The router holds one `caffeinate -i` for its own process. It changes no
//! system setting, never overrides an explicit or lid sleep, and `-w` ends it
//! even when the router is killed. Other systems need no hold and get none.
//! `routers.planner.keep_awake: false` turns it off.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::PlannerPhase;
use crate::planner_workflow::{PlannerRun, RunStatus};

/// Between attempts while the helper cannot be started.
const RETRY: Duration = Duration::from_secs(60);

/// Whether unattended work continues in this run.
pub(crate) fn wanted(run: &PlannerRun) -> bool {
    let worker_live = run
        .works
        .values()
        .any(|work| work.attempt.as_ref().is_some_and(|attempt| !attempt.ended));
    let needs_person = run.stopped_by_client() || !run.approval_waits.is_empty();
    needed(run.status, run.phase, needs_person, worker_live)
}

/// An implementation parent waits on CI and timers with no live worker, so an
/// idle one still needs the machine. One that only a person can move (a client
/// Stop, an unanswered permission) does not, but admitted workers carry on.
fn needed(status: RunStatus, phase: PlannerPhase, needs_person: bool, worker_live: bool) -> bool {
    match status {
        RunStatus::Running => {
            worker_live || (phase == PlannerPhase::Implementation && !needs_person)
        }
        RunStatus::Draining => worker_live,
        RunStatus::Paused | RunStatus::Cancelled | RunStatus::Complete | RunStatus::Superseded => {
            false
        }
    }
}

pub(crate) struct KeepAwake {
    command: Option<Vec<String>>,
    child: Option<Child>,
    retry_at: Option<Instant>,
}

impl KeepAwake {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::with((enabled && cfg!(target_os = "macos")).then(|| {
            vec![
                "/usr/bin/caffeinate".into(),
                "-i".into(),
                "-w".into(),
                std::process::id().to_string(),
            ]
        }))
    }

    fn with(command: Option<Vec<String>>) -> Self {
        Self {
            command,
            child: None,
            retry_at: None,
        }
    }

    /// Start, retain or release the hold. Called on every wake-loop tick.
    pub(crate) fn set(&mut self, wanted: bool, now: Instant) {
        if !wanted {
            self.release();
            return;
        }
        if let Some(child) = &mut self.child
            && matches!(child.try_wait(), Ok(None))
        {
            return;
        }
        self.child = None;
        let Some((program, args)) = self.command.as_ref().and_then(|c| c.split_first()) else {
            return;
        };
        if self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        // Also spaces out a helper that starts and exits at once.
        self.retry_at = Some(now + RETRY);
        match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => self.child = Some(child),
            Err(error) => {
                tracing::warn!(%error, "cannot keep this machine awake; a run may stall while it sleeps");
            }
        }
    }

    fn release(&mut self) {
        self.retry_at = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_run_that_can_still_advance_holds_the_machine() {
        use PlannerPhase::{Implementation, Planning};
        assert!(needed(RunStatus::Running, Implementation, false, false));
        assert!(needed(RunStatus::Running, Implementation, true, true));
        assert!(needed(RunStatus::Draining, Implementation, false, true));
        assert!(!needed(RunStatus::Running, Implementation, true, false));
        assert!(!needed(RunStatus::Running, Planning, false, false));
        assert!(!needed(RunStatus::Draining, Implementation, false, false));
        for ended in [
            RunStatus::Paused,
            RunStatus::Cancelled,
            RunStatus::Complete,
            RunStatus::Superseded,
        ] {
            assert!(!needed(ended, Implementation, false, true));
        }
    }

    #[cfg(unix)]
    #[test]
    fn one_hold_is_kept_replaced_when_it_dies_and_ended_on_release() {
        let start = Instant::now();
        let mut awake = KeepAwake::with(Some(vec!["/bin/sleep".into(), "600".into()]));
        awake.set(true, start);
        let first = awake.child.as_ref().unwrap().id();
        awake.set(true, start + RETRY);
        assert_eq!(awake.child.as_ref().unwrap().id(), first);

        let child = awake.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        awake.set(true, start + RETRY);
        let second = awake.child.as_ref().unwrap().id();
        assert_ne!(second, first);

        awake.set(false, start + RETRY);
        assert!(awake.child.is_none());
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(second as i32, 0) }, -1);

        awake.set(true, start + RETRY);
        assert!(awake.child.is_some(), "a new run is held at once");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_start_is_retried_later_and_not_every_tick() {
        let start = Instant::now();
        let mut awake = KeepAwake::with(Some(vec!["/nonexistent/keep-awake".into()]));
        awake.set(true, start);
        assert!(awake.child.is_none());

        awake.command = Some(vec!["/bin/sleep".into(), "600".into()]);
        awake.set(true, start + RETRY / 2);
        assert!(awake.child.is_none());
        awake.set(true, start + RETRY);
        assert!(awake.child.is_some());
    }

    #[test]
    fn the_switch_turns_the_hold_off() {
        let mut awake = KeepAwake::new(false);
        awake.set(true, Instant::now());
        assert!(awake.child.is_none());
    }
}
