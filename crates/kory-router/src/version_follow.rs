//! Pins follow their model family forward.
//!
//! Discovery adds a newer version and its predecessor leaves the automatic pool, so a pin saved
//! or requested on the predecessor would be refused as explicit-only. Such a pin moves to the
//! family's current version on the same account. An older version a human picks while a newer one
//! exists stays: `RouterSession::older_picks` records it when it is picked.

use crate::candidate::CandidateId;
use crate::config::Config;
use crate::session::{RouterSession, Shared};
use crate::state::PersistedSession;

/// Who named a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chooser {
    Human,
    /// A client setting or a row saved before picks were recorded. It can hold an old default as
    /// easily as a choice, so only the current version's immediate predecessor moves.
    Unrecorded,
    Agent,
}

/// The model a request naming `id` runs. Moving it is disclosed; keeping an older one is recorded.
pub(crate) fn request(
    cfg: &Config,
    s: &mut RouterSession,
    id: CandidateId,
    chooser: Chooser,
) -> CandidateId {
    let current = cfg.current_version(&id);
    if current == id {
        return id;
    }
    let keep = cfg.is_older_version(&id, &current)
        && match chooser {
            Chooser::Human => true,
            Chooser::Unrecorded => !cfg.is_previous_version(&id),
            Chooser::Agent => false,
        };
    if keep {
        s.older_picks.insert(id.model.clone());
        return id;
    }
    s.pending_disclosure.push(moved(&id, &current));
    current
}

/// `id` as this session runs it now: itself when a human kept that older version.
pub(crate) fn follow(cfg: &Config, s: &RouterSession, id: &CandidateId) -> CandidateId {
    if s.older_picks.contains(&id.model) {
        id.clone()
    } else {
        cfg.current_version(id)
    }
}

/// Move the session's standing choices to their current versions, for a version discovered after
/// they were made.
pub(crate) fn follow_session(cfg: &Config, s: &mut RouterSession) {
    if let Some(pick) = s.candidate_override.clone() {
        let current = follow(cfg, s, &pick);
        if current != pick {
            s.pending_disclosure.push(moved(&pick, &current));
            s.candidate_override = Some(current);
        }
    }
    if let Some(preferred) = s.preferred_candidate.clone() {
        s.preferred_candidate = Some(follow(cfg, s, &preferred));
    }
}

/// Point restored candidate references at the seats that hold them now (saved ids predate any
/// later rename of their seat into an account) and at their family's current version.
pub(crate) fn migrate_restored(
    shared: &Shared,
    s: &mut RouterSession,
    persisted: &PersistedSession,
) {
    s.candidate_override = s
        .candidate_override
        .take()
        .map(|id| shared.restored_seat(&id));
    s.preferred_candidate = s
        .preferred_candidate
        .take()
        .map(|id| shared.restored_seat(&id));
    let cfg = shared.runtime_config();
    let recorded = persisted
        .session_config
        .as_ref()
        .is_some_and(|saved| saved.get("older_picks").is_some());
    if !recorded
        && s.pin_user_pick
        && !s.external_worker
        && let Some(pick) = s.candidate_override.take()
    {
        s.candidate_override = Some(request(&cfg, s, pick, Chooser::Unrecorded));
    }
    follow_session(&cfg, s);
}

fn moved(from: &CandidateId, to: &CandidateId) -> String {
    format!("kory · {from} → {to}: this account's current version of the model")
}
