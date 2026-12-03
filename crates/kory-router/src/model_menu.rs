//! `/model` and `/effort`: interactive and shorthand model/effort controls
//! owned by the router across all ACP clients.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_client_protocol::Error as AcpError;

use crate::accounts::{ask, emit};
use crate::candidate::{CandidateId, EffortLevel, RequiredCaps, TaskClass};
use crate::config::{AgentConfig, PlannerDifficulty, PlannerPhase};
use crate::session::{
    HandoffStyle, Shared, SwitchRequest, persist_runtime_context, refresh_pinned_effort,
    resolve_candidate_ref, select_planner_target, switch_pin,
};
use crate::strategies::{CandidateView, OverrideSource};

const AUTOMATIC: &str = "Automatic (let kory choose)";
const BACK: &str = "Back";
const CANCEL: &str = "Cancel";

#[derive(Clone, Debug)]
pub enum ModelMenu {
    Accounts,
    Families { agent_name: String },
    Versions { agent_name: String, family: String },
    Effort,
}

pub type ModelMenus = Mutex<HashMap<String, ModelMenu>>;

#[derive(Clone, Debug)]
struct VersionChoice {
    label: String,
    candidate: CandidateId,
    version_request: Option<String>,
}

pub fn intercepts(shared: &Arc<Shared>, sid: &str, text: &str) -> bool {
    if text == "/model"
        || text.starts_with("/model ")
        || text == "/effort"
        || text.starts_with("/effort ")
    {
        return true;
    }
    let mut menus = shared.model_menus.lock().unwrap();
    if menus.contains_key(sid) {
        if text.parse::<usize>().is_ok() || text == "/back" || text == "/cancel" {
            return true;
        }
        menus.remove(sid);
    }
    false
}

pub fn cancel(shared: &Arc<Shared>, sid: &str) {
    shared.model_menus.lock().unwrap().remove(sid);
}

pub async fn handle(
    shared: &Arc<Shared>,
    sid: &str,
    command: &str,
    structured: bool,
) -> Result<(), AcpError> {
    let result = dispatch(shared, sid, command, structured).await;
    run_queued_switch(shared, sid).await;
    result
}

async fn run_queued_switch(shared: &Arc<Shared>, sid: &str) {
    let Some(sw) = shared
        .with_session(sid, |s| s.pending_switch.take())
        .flatten()
    else {
        return;
    };
    match switch_pin(
        shared,
        sid,
        &sw.target,
        &sw.reason,
        sw.handoff,
        sw.user_pick,
    )
    .await
    {
        Ok(lines) => {
            for line in lines {
                emit(shared, sid, &line);
            }
        }
        Err(e) => emit(shared, sid, &format!("Switch to {} failed: {e}", sw.target)),
    }
}

async fn dispatch(
    shared: &Arc<Shared>,
    sid: &str,
    command: &str,
    structured: bool,
) -> Result<(), AcpError> {
    if command == "/cancel" {
        cancel(shared, sid);
        emit(shared, sid, "Selection cancelled.");
        return Ok(());
    }

    if let Some(arg) = command.strip_prefix("/model ") {
        let arg = arg.trim();
        if !arg.is_empty() {
            cancel(shared, sid);
            return apply_direct_model(shared, sid, arg);
        }
    }

    if let Some(arg) = command.strip_prefix("/effort ") {
        let arg = arg.trim();
        if !arg.is_empty() {
            cancel(shared, sid);
            return apply_direct_effort(shared, sid, arg);
        }
    }

    let mut state = if command == "/model" || command.starts_with("/model ") {
        ModelMenu::Accounts
    } else if command == "/effort" || command.starts_with("/effort ") {
        ModelMenu::Effort
    } else {
        shared
            .model_menus
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or(ModelMenu::Accounts)
    };

    let mut typed_choice = command.parse::<usize>().ok();
    if command == "/back" {
        state = match state {
            ModelMenu::Versions { agent_name, .. } => ModelMenu::Families { agent_name },
            ModelMenu::Families { .. } | ModelMenu::Accounts => ModelMenu::Accounts,
            ModelMenu::Effort => {
                cancel(shared, sid);
                emit(shared, sid, "Selection cancelled.");
                return Ok(());
            }
        };
    }

    loop {
        let (title, options) = render_menu(shared, sid, &state);
        if options.is_empty() {
            cancel(shared, sid);
            emit(shared, sid, &title);
            return Ok(());
        }

        let choice = match typed_choice.take() {
            Some(c) => c,
            None if structured => {
                let Some(value) = ask(shared, sid, &title, &options).await? else {
                    cancel(shared, sid);
                    return Ok(());
                };
                value.parse().unwrap_or(0)
            }
            None => {
                let numbered = options
                    .iter()
                    .enumerate()
                    .map(|(i, s)| format!("{}. {s}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                emit(
                    shared,
                    sid,
                    &format!("{title}\n{numbered}\nReply with a number. /cancel closes this menu."),
                );
                shared
                    .model_menus
                    .lock()
                    .unwrap()
                    .insert(sid.to_string(), state);
                return Ok(());
            }
        };

        match state.clone() {
            ModelMenu::Accounts => {
                let accounts = ordered_accounts(shared);
                if choice >= 1 && choice <= accounts.len() {
                    state = ModelMenu::Families {
                        agent_name: accounts[choice - 1].name.clone(),
                    };
                } else if choice == accounts.len() + 1 {
                    cancel(shared, sid);
                    return apply_automatic_model(shared, sid);
                } else {
                    cancel(shared, sid);
                    return Ok(());
                }
            }
            ModelMenu::Families { agent_name } => {
                let Some(agent) = shared
                    .agent_configs()
                    .into_iter()
                    .find(|a| a.name == agent_name)
                else {
                    state = ModelMenu::Accounts;
                    continue;
                };
                let families = families_for_agent(&agent);
                if choice >= 1 && choice <= families.len() {
                    state = ModelMenu::Versions {
                        agent_name,
                        family: families[choice - 1].clone(),
                    };
                } else {
                    state = ModelMenu::Accounts;
                }
            }
            ModelMenu::Versions { agent_name, family } => {
                let Some(agent) = shared
                    .agent_configs()
                    .into_iter()
                    .find(|a| a.name == agent_name)
                else {
                    state = ModelMenu::Accounts;
                    continue;
                };
                let versions = versions_for_family(&agent, &family);
                if choice >= 1 && choice <= versions.len() {
                    cancel(shared, sid);
                    let picked = &versions[choice - 1];
                    return apply_candidate_selection(
                        shared,
                        sid,
                        picked.candidate.clone(),
                        picked.version_request.clone(),
                        "selected via /model",
                    );
                } else {
                    state = ModelMenu::Families { agent_name };
                }
            }
            ModelMenu::Effort => {
                let levels = effort_choices_for_session(shared, sid);
                cancel(shared, sid);
                if choice >= 1 && choice <= levels.len() {
                    return apply_effort_level(shared, sid, levels[choice - 1]);
                }
                return Ok(());
            }
        }
    }
}

fn render_menu(shared: &Arc<Shared>, sid: &str, state: &ModelMenu) -> (String, Vec<String>) {
    let (active_cand, active_ver, active_effort) = active_selection(shared, sid);
    match state {
        ModelMenu::Accounts => {
            let accounts = ordered_accounts(shared);
            if accounts.is_empty() {
                return (
                    "No provider accounts configured yet. Run `/login` or `kory configure` to add one."
                        .to_string(),
                    Vec::new(),
                );
            }
            let current_summary = match &active_cand {
                Some(cand) => describe_candidate(shared, cand, active_ver.as_deref()),
                None => "automatic".to_string(),
            };
            let mut options: Vec<String> = accounts
                .iter()
                .map(|agent| {
                    let base = account_display(agent);
                    if active_cand.as_ref().is_some_and(|c| c.agent == agent.name) {
                        format!("{base} · active")
                    } else {
                        base
                    }
                })
                .collect();
            options.push(AUTOMATIC.to_string());
            options.push(CANCEL.to_string());
            (
                format!("Select an account (current: {current_summary})"),
                options,
            )
        }
        ModelMenu::Families { agent_name } => {
            let Some(agent) = shared
                .agent_configs()
                .into_iter()
                .find(|a| &a.name == agent_name)
            else {
                return ("Account is no longer available.".to_string(), Vec::new());
            };
            let families = families_for_agent(&agent);
            if families.is_empty() {
                return (
                    format!("No models declared for {}.", account_display(&agent)),
                    vec![BACK.to_string()],
                );
            }
            let active_family = active_cand.as_ref().and_then(|c| {
                (c.agent == agent.name).then(|| {
                    agent
                        .models
                        .iter()
                        .find(|m| m.id == c.model)
                        .and_then(|m| m.family.clone())
                        .unwrap_or_else(|| c.model.clone())
                })
            });
            let mut options: Vec<String> = families
                .iter()
                .map(|fam| {
                    if active_family
                        .as_deref()
                        .is_some_and(|af| af.eq_ignore_ascii_case(fam))
                    {
                        format!("{fam} (current)")
                    } else {
                        fam.clone()
                    }
                })
                .collect();
            options.push(BACK.to_string());
            (
                format!("Select model family on {}", account_display(&agent)),
                options,
            )
        }
        ModelMenu::Versions { agent_name, family } => {
            let Some(agent) = shared
                .agent_configs()
                .into_iter()
                .find(|a| &a.name == agent_name)
            else {
                return ("Account is no longer available.".to_string(), Vec::new());
            };
            let versions = versions_for_family(&agent, family);
            let mut options: Vec<String> = versions
                .iter()
                .map(|v| {
                    let is_current = active_cand.as_ref() == Some(&v.candidate)
                        && active_ver.as_deref() == v.version_request.as_deref();
                    if is_current {
                        format!("{} (current)", v.label)
                    } else {
                        v.label.clone()
                    }
                })
                .collect();
            options.push(BACK.to_string());
            (
                format!("Select {family} version on {}", account_display(&agent)),
                options,
            )
        }
        ModelMenu::Effort => {
            let effective_model = effective_session_model(shared, sid);
            let model_label = match (&active_cand, &effective_model) {
                (Some(cand), _) => describe_candidate(shared, cand, active_ver.as_deref()),
                (None, Some(cand)) => {
                    format!("automatic ({})", describe_candidate(shared, cand, None))
                }
                (None, None) => "automatic".to_string(),
            };
            let current_level = active_effort.unwrap_or(EffortLevel::Auto);
            let levels = effort_choices_for_session(shared, sid);
            let mut options: Vec<String> = levels
                .iter()
                .map(|level| {
                    let base = match level {
                        EffortLevel::Auto => "auto (automatic)".to_string(),
                        other => other.as_str().to_string(),
                    };
                    if *level == current_level {
                        format!("{base} · current")
                    } else {
                        base
                    }
                })
                .collect();
            options.push(CANCEL.to_string());
            (
                format!(
                    "Select effort for {model_label} (current: {})",
                    current_level.as_str()
                ),
                options,
            )
        }
    }
}

fn apply_direct_model(shared: &Arc<Shared>, sid: &str, raw_arg: &str) -> Result<(), AcpError> {
    let arg = raw_arg.trim().trim_end_matches(':').trim();
    let lower = arg.to_ascii_lowercase();
    if matches!(lower.as_str(), "auto" | "automatic" | "default") {
        return apply_automatic_model(shared, sid);
    }
    if let Some(diff) = match lower.as_str() {
        "hard" => Some(PlannerDifficulty::Hard),
        "easy" => Some(PlannerDifficulty::Easy),
        _ => None,
    } {
        return apply_planner_difficulty(shared, sid, diff, &lower);
    }

    if let Some((candidate, version_request)) = resolve_model_query(shared, sid, arg) {
        return apply_candidate_selection(
            shared,
            sid,
            candidate,
            version_request,
            &format!("requested via `/model {arg}`"),
        );
    }

    emit(
        shared,
        sid,
        &format!(
            "Unknown model `{arg}`. Run `/model` to browse accounts and versions, `/model auto` for automatic routing, or a shorthand like `/model opus` or `/model fable 5.2`."
        ),
    );
    Ok(())
}

fn apply_automatic_model(shared: &Arc<Shared>, sid: &str) -> Result<(), AcpError> {
    shared.with_session(sid, |s| {
        s.candidate_override = None;
        s.candidate_override_source = None;
        s.pending_switch = None;
        s.pin_user_pick = false;
        s.version_request = None;
        s.planner_difficulty = None;
        refresh_pinned_effort(&shared.runtime_config(), &shared.scores, s);
    });
    let _ = persist_runtime_context(shared, sid);
    crate::restoration::checkpoint(shared, sid)?;
    emit(shared, sid, "Model reset to automatic routing.");
    Ok(())
}

fn apply_planner_difficulty(
    shared: &Arc<Shared>,
    sid: &str,
    diff: PlannerDifficulty,
    label: &str,
) -> Result<(), AcpError> {
    let (pinned, phase, class, excluded, current) = shared
        .with_session(sid, |s| {
            s.planner_difficulty = Some(diff);
            (
                s.pin.is_some() || s.pinning,
                s.planner_phase,
                s.task_class.unwrap_or(TaskClass::CodingGeneral),
                s.excluded.clone(),
                s.pin.as_ref().map(|p| p.candidate.clone()),
            )
        })
        .unwrap_or((false, None, TaskClass::CodingGeneral, Vec::new(), None));
    if pinned
        && phase != Some(PlannerPhase::Implementation)
        && let Some(target) =
            select_planner_target(shared, PlannerPhase::Planning, class, &excluded, Some(diff))
        && current.as_ref() != Some(&target)
    {
        shared.with_session(sid, |s| {
            s.pending_switch = Some(SwitchRequest {
                target,
                reason: format!("requested via `/model {label}`"),
                handoff: HandoffStyle::Full,
                user_pick: false,
            });
        });
    }
    let _ = persist_runtime_context(shared, sid);
    crate::restoration::checkpoint(shared, sid)?;
    let pool = match diff {
        PlannerDifficulty::Hard => "astra / fable",
        PlannerDifficulty::Easy => "opus / sol",
    };
    emit(
        shared,
        sid,
        &format!("Planner pool set to `{label}` ({pool})."),
    );
    Ok(())
}

fn apply_candidate_selection(
    shared: &Arc<Shared>,
    sid: &str,
    target: CandidateId,
    version_request: Option<String>,
    reason: &str,
) -> Result<(), AcpError> {
    let reason = reason.to_string();
    let version_for_label = version_request.clone();
    shared.with_session(sid, |s| {
        s.version_request = version_request;
        s.usage_recovery_target = None;
        let pinned_same = s.pin.as_ref().map(|p| &p.candidate) == Some(&target);
        if pinned_same {
            s.pending_switch = None;
            s.pin_user_pick = true;
            refresh_pinned_effort(&shared.runtime_config(), &shared.scores, s);
        } else if s.pin.is_some() || s.pinning {
            s.pending_switch = Some(SwitchRequest {
                target: target.clone(),
                reason,
                handoff: HandoffStyle::Full,
                user_pick: true,
            });
        } else {
            s.candidate_override = Some(target.clone());
            s.candidate_override_source = Some(OverrideSource::UserPick);
            s.pin_user_pick = true;
        }
    });
    let _ = persist_runtime_context(shared, sid);
    crate::restoration::checkpoint(shared, sid)?;
    let summary = describe_candidate(shared, &target, version_for_label.as_deref());
    emit(shared, sid, &format!("Model set to {summary}."));
    Ok(())
}

fn apply_direct_effort(shared: &Arc<Shared>, sid: &str, raw_arg: &str) -> Result<(), AcpError> {
    let arg = raw_arg.trim();
    let Some(level) = EffortLevel::parse(arg) else {
        let valid = EffortLevel::ALL
            .iter()
            .map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        emit(
            shared,
            sid,
            &format!("Unknown effort level `{arg}`. Available levels: {valid}."),
        );
        return Ok(());
    };
    apply_effort_level(shared, sid, level)
}

fn apply_effort_level(shared: &Arc<Shared>, sid: &str, level: EffortLevel) -> Result<(), AcpError> {
    let supported = effort_choices_for_session(shared, sid);
    shared.with_session(sid, |s| {
        s.effort_request = (level != EffortLevel::Auto).then_some(level);
        refresh_pinned_effort(&shared.runtime_config(), &shared.scores, s);
    });
    let _ = persist_runtime_context(shared, sid);
    crate::restoration::checkpoint(shared, sid)?;

    let (active_cand, active_ver, _) = active_selection(shared, sid);
    let effective = effective_session_model(shared, sid);
    let model_label = match (&active_cand, &effective) {
        (Some(cand), _) => describe_candidate(shared, cand, active_ver.as_deref()),
        (None, Some(cand)) => format!("automatic ({})", describe_candidate(shared, cand, None)),
        (None, None) => "automatic".to_string(),
    };
    if level != EffortLevel::Auto && !supported.contains(&level) {
        emit(
            shared,
            sid,
            &format!(
                "Effort preference saved as `{}` (note: {model_label} will clamp to its closest supported effort level).",
                level.as_str()
            ),
        );
    } else {
        emit(
            shared,
            sid,
            &format!("Effort set to `{}` for {model_label}.", level.as_str()),
        );
    }
    Ok(())
}

fn resolve_model_query(
    shared: &Arc<Shared>,
    sid: &str,
    query: &str,
) -> Option<(CandidateId, Option<String>)> {
    let (class, excluded) = shared
        .with_session(sid, |s| {
            (
                s.task_class.unwrap_or(TaskClass::CodingGeneral),
                s.excluded.clone(),
            )
        })
        .unwrap_or((TaskClass::CodingGeneral, Vec::new()));

    let parts: Vec<&str> = query.split_whitespace().collect();
    if parts.len() == 1 {
        return resolve_candidate_ref(shared, parts[0], class, &excluded).map(|id| (id, None));
    }

    if parts.len() == 2 {
        let (head, ver) = (parts[0], parts[1]);
        let (scope, fam) = match head.split_once('/') {
            Some((s, f)) => (Some(s), f),
            None => (None, head),
        };
        let dashed_ver = ver.to_ascii_lowercase().replace('.', "-");
        let agents = ordered_accounts(shared);
        let all_agents = if agents.is_empty() {
            shared.agent_configs()
        } else {
            agents
        };

        let mut matches: Vec<(CandidateId, Option<String>)> = Vec::new();
        for agent in &all_agents {
            if let Some(scope) = scope
                && !crate::presets::same_agent_name(scope, &agent.name)
                && Some(crate::presets::canonical_provider(scope))
                    != crate::accounts::provider(agent)
            {
                continue;
            }
            for model in &agent.models {
                let model_fam = model.family.as_deref().unwrap_or(model.id.as_str());
                if !model_fam.eq_ignore_ascii_case(fam) {
                    continue;
                }
                let direct_match = model
                    .version
                    .as_deref()
                    .is_some_and(|mv| mv.eq_ignore_ascii_case(ver))
                    || model.id.to_ascii_lowercase().ends_with(&dashed_ver);
                if direct_match {
                    matches.push((CandidateId::new(&agent.name, &model.id), None));
                } else if let Some(mv) = model.versions.iter().find(|mv| {
                    mv.api_model.eq_ignore_ascii_case(ver)
                        || mv.api_model.to_ascii_lowercase().ends_with(&dashed_ver)
                }) {
                    matches.push((
                        CandidateId::new(&agent.name, &model.id),
                        Some(mv.api_model.clone()),
                    ));
                }
            }
        }

        let views = shared.eligible_views_revivable(&RequiredCaps::default(), class);
        let seat_order = |v: &CandidateView| {
            let priority = all_agents
                .iter()
                .find(|a| a.name == v.id.agent)
                .and_then(|a| a.account_priority)
                .unwrap_or(u32::MAX);
            (priority, v.config_index)
        };
        if let Some(best_view) = views
            .iter()
            .filter(|v| matches.iter().any(|(cid, _)| cid == &v.id))
            .max_by(|a, b| {
                a.quality
                    .partial_cmp(&b.quality)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| seat_order(b).cmp(&seat_order(a)))
            })
            && let Some(found) = matches.iter().find(|(cid, _)| cid == &best_view.id)
        {
            return Some(found.clone());
        }
        return matches
            .into_iter()
            .find(|(cid, _)| shared.candidate_runtime(cid).is_some());
    }

    None
}

fn active_selection(
    shared: &Arc<Shared>,
    sid: &str,
) -> (Option<CandidateId>, Option<String>, Option<EffortLevel>) {
    shared
        .with_session(sid, |s| {
            let cand = s
                .pending_switch
                .as_ref()
                .map(|sw| sw.target.clone())
                .or_else(|| s.pin.as_ref().map(|p| p.candidate.clone()))
                .or_else(|| s.candidate_override.clone());
            (cand, s.version_request.clone(), s.effort_request)
        })
        .unwrap_or((None, None, None))
}

fn effective_session_model(shared: &Arc<Shared>, sid: &str) -> Option<CandidateId> {
    let (active, _, _) = active_selection(shared, sid);
    if active.is_some() {
        return active;
    }
    let class = shared
        .with_session(sid, |s| s.task_class.unwrap_or(TaskClass::CodingGeneral))
        .unwrap_or(TaskClass::CodingGeneral);
    shared
        .eligible_views_revivable(&RequiredCaps::default(), class)
        .into_iter()
        .max_by(|a, b| {
            a.quality
                .partial_cmp(&b.quality)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|v| v.id)
}

fn effort_choices_for_session(shared: &Arc<Shared>, sid: &str) -> Vec<EffortLevel> {
    let mut out = vec![EffortLevel::Auto];
    if let Some(cand) = effective_session_model(shared, sid) {
        let scores = shared.scores_for(sid, &cand);
        for level in &scores.effort_levels {
            if *level != EffortLevel::Auto && !out.contains(level) {
                out.push(*level);
            }
        }
    }
    if out.len() == 1 {
        out.extend(
            EffortLevel::ALL
                .into_iter()
                .filter(|l| *l != EffortLevel::Auto),
        );
    }
    out
}

fn ordered_accounts(shared: &Arc<Shared>) -> Vec<AgentConfig> {
    let mut list: Vec<(usize, AgentConfig, String)> = shared
        .agent_configs()
        .into_iter()
        .filter(|a| !a.account_disabled && crate::accounts::is_registered(a))
        .enumerate()
        .map(|(idx, agent)| {
            let p = crate::accounts::provider(&agent)
                .unwrap_or("other")
                .to_string();
            (idx, agent, p)
        })
        .collect();
    list.sort_by(|(li, la, lp), (ri, ra, rp)| {
        provider_rank(lp)
            .cmp(&provider_rank(rp))
            .then_with(|| lp.cmp(rp))
            .then_with(|| {
                la.account_priority
                    .unwrap_or(u32::MAX)
                    .cmp(&ra.account_priority.unwrap_or(u32::MAX))
            })
            .then_with(|| la.name.cmp(&ra.name))
            .then_with(|| li.cmp(ri))
    });
    list.into_iter().map(|(_, a, _)| a).collect()
}

fn provider_rank(provider: &str) -> u8 {
    match provider {
        "claude" => 0,
        "codex" => 1,
        "grok" => 2,
        "kimi" => 3,
        "gemini" => 4,
        _ => 5,
    }
}

fn account_display(agent: &AgentConfig) -> String {
    let provider = crate::accounts::provider(agent).unwrap_or("account");
    let label = crate::accounts::account_label(agent);
    format!("{provider}: {label}")
}

fn families_for_agent(agent: &AgentConfig) -> Vec<String> {
    let mut seen: Vec<(String, u32, usize)> = Vec::new();
    for (idx, model) in agent.models.iter().enumerate() {
        let fam = model.family.clone().unwrap_or_else(|| model.id.clone());
        if let Some(entry) = seen
            .iter_mut()
            .find(|(f, _, _)| f.eq_ignore_ascii_case(&fam))
        {
            entry.1 = entry.1.max(model.cost_rank);
        } else {
            seen.push((fam, model.cost_rank, idx));
        }
    }
    seen.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
    seen.into_iter().map(|(f, _, _)| f).collect()
}

fn versions_for_family(agent: &AgentConfig, family: &str) -> Vec<VersionChoice> {
    let mut choices = Vec::new();
    for model in &agent.models {
        let model_fam = model.family.as_deref().unwrap_or(model.id.as_str());
        if !model_fam.eq_ignore_ascii_case(family) {
            continue;
        }
        let label = match model.version.as_deref().filter(|v| !v.is_empty()) {
            Some(ver) => format!("{family} {ver}"),
            None => model
                .display_name
                .clone()
                .unwrap_or_else(|| model.id.clone()),
        };
        let candidate = CandidateId::new(&agent.name, &model.id);
        choices.push(VersionChoice {
            label,
            candidate: candidate.clone(),
            version_request: None,
        });
        for extra in &model.versions {
            if agent.models.iter().any(|m| m.id == extra.api_model) {
                continue;
            }
            choices.push(VersionChoice {
                label: format!("{family} ({})", extra.api_model),
                candidate: candidate.clone(),
                version_request: Some(extra.api_model.clone()),
            });
        }
    }
    choices
}

fn describe_candidate(
    shared: &Arc<Shared>,
    candidate: &CandidateId,
    version_request: Option<&str>,
) -> String {
    let agents = shared.agent_configs();
    let Some(agent) = agents.iter().find(|a| a.name == candidate.agent) else {
        return candidate.to_string();
    };
    let account = account_display(agent);
    let Some(model) = agent.models.iter().find(|m| m.id == candidate.model) else {
        return format!("{account} · {}", candidate.model);
    };
    let model_part = if let Some(req_ver) = version_request {
        let fam = model.family.as_deref().unwrap_or(model.id.as_str());
        format!("{fam} ({req_ver})")
    } else if let (Some(fam), Some(ver)) = (
        model.family.as_deref(),
        model.version.as_deref().filter(|v| !v.is_empty()),
    ) {
        format!("{fam} {ver}")
    } else {
        model
            .display_name
            .clone()
            .unwrap_or_else(|| model.id.clone())
    };
    format!("{account} · {model_part}")
}
