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
        keep_only(cfg, s, &id);
        return id;
    }
    let keep = cfg.is_older_version(&id, &current)
        && match chooser {
            Chooser::Human => true,
            Chooser::Unrecorded => {
                s.older_picks.contains(&id.model) || !cfg.is_previous_version(&id)
            }
            Chooser::Agent => false,
        };
    if keep {
        keep_only(cfg, s, &id);
        s.older_picks.insert(id.model.clone());
        return id;
    }
    keep_only(cfg, s, &current);
    s.pending_disclosure.push(moved(&id, &current));
    current
}

/// Forget the older picks of `id`'s family that the session leaves by running `id`, so failover
/// and usage recovery do not return to them.
fn keep_only(cfg: &Config, s: &mut RouterSession, id: &CandidateId) {
    let Some(family) = cfg.model_config(id).and_then(|m| m.family.as_ref()) else {
        return;
    };
    s.older_picks.retain(|pick| {
        *pick == id.model
            || !cfg
                .agents
                .iter()
                .flat_map(|agent| &agent.models)
                .any(|m| m.id == *pick && m.family.as_ref() == Some(family))
    });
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

pub(crate) fn moved(from: &CandidateId, to: &CandidateId) -> String {
    format!("kory · {from} → {to}: this account's current version of the model")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODELS: &str = "agents:\n- name: a\n  command: { type: stdio, command: mock }\n  model_selection: { type: config-option }\n  models:\n  - { id: sol-1, family: sol, version: 1, display_name: S, cost_rank: 1 }\n  - { id: sol-2, family: sol, version: 2, display_name: S, cost_rank: 1 }\n  - { id: sol-3, family: sol, version: 3, display_name: S, cost_rank: 1 }\n  - { id: sol-bare, family: sol, display_name: S, cost_rank: 1 }\n  - { id: luna-1, family: luna, version: 1, display_name: L, cost_rank: 1 }\n  - { id: luna-2, family: luna, version: 2, display_name: L, cost_rank: 1 }\n";

    fn setup(unoffered: &str) -> (Config, RouterSession) {
        let mut cfg = Config::from_yaml(MODELS).unwrap();
        for model in &mut cfg.agents[0].models {
            model.unoffered = model.id == unoffered;
            model.auto_eligible = false;
        }
        for family in ["sol", "luna"] {
            let newest = cfg.agents[0]
                .models
                .iter_mut()
                .rfind(|m| {
                    m.family.as_deref() == Some(family) && !m.unoffered && m.version.is_some()
                })
                .unwrap();
            newest.auto_eligible = true;
        }
        let session = RouterSession::rehydrated(&cfg, &PersistedSession::default(), Vec::new());
        (cfg, session)
    }

    fn id(model: &str) -> CandidateId {
        CandidateId::new("a", model)
    }

    #[test]
    fn leaving_an_older_pick_forgets_it_for_its_family_only() {
        let (cfg, mut s) = setup("");
        let mut human = |model: &str| request(&cfg, &mut s, id(model), Chooser::Human).model;
        assert_eq!(human("sol-1"), "sol-1");
        assert_eq!(human("luna-1"), "luna-1");
        assert_eq!(human("sol-2"), "sol-2");
        assert_eq!(follow(&cfg, &s, &id("sol-1")), id("sol-3"));
        assert_eq!(follow(&cfg, &s, &id("sol-2")), id("sol-2"));
        request(&cfg, &mut s, id("sol-3"), Chooser::Human);
        assert_eq!(follow(&cfg, &s, &id("sol-2")), id("sol-3"));
        assert_eq!(follow(&cfg, &s, &id("luna-1")), id("luna-1"));
    }

    #[test]
    fn a_host_restating_a_recorded_pick_keeps_it() {
        let (cfg, mut s) = setup("");
        request(&cfg, &mut s, id("sol-2"), Chooser::Human);
        assert_eq!(
            request(&cfg, &mut s, id("sol-2"), Chooser::Unrecorded),
            id("sol-2")
        );
    }

    #[test]
    fn the_previous_version_is_counted_among_the_offered_ones() {
        let (cfg, mut s) = setup("sol-3");
        assert_eq!(
            request(&cfg, &mut s, id("sol-1"), Chooser::Unrecorded),
            id("sol-2")
        );
    }

    #[test]
    fn a_model_without_a_version_is_not_an_older_one() {
        let (cfg, mut s) = setup("");
        assert_eq!(
            request(&cfg, &mut s, id("sol-bare"), Chooser::Human),
            id("sol-3")
        );
        assert!(s.older_picks.is_empty());
    }
}
