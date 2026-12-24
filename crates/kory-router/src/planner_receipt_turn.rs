//! Deliver queued originals after a finished owner has lost its delegate.
//! The only ledger writes are receipts for inputs actually served.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agent_client_protocol::schema::v1::ContentBlock;

use crate::candidate::CandidateId;
use crate::config::PlannerPhase;
use crate::planner_workflow::{self, InputReceipt, PlannerRun, RunStatus, WorkStatus};
use crate::session::Shared;

#[derive(PartialEq, Eq)]
struct Owner {
    work_id: String,
    child_id: String,
    attempt_id: String,
    legacy_candidate: Option<String>,
}

impl Owner {
    fn closed(run: &PlannerRun, delegate: &str) -> Result<Self, String> {
        if run.status != RunStatus::Running
            || run.phase != PlannerPhase::Implementation
            || run.owner != Some(planner_workflow::RunOwner::current())
            || run.superseded_by.is_some()
        {
            return Err("planner run is not accepting receipt turns".into());
        }
        let mut matches = run.works.iter().filter_map(|(id, work)| {
            let attempt = work.attempt.as_ref()?;
            (attempt.delegate_id.as_deref() == Some(delegate)).then_some((id, work, attempt))
        });
        let (id, work, attempt) = matches.next().ok_or("unknown durable delegate owner")?;
        if matches.next().is_some()
            || work.status != WorkStatus::Finished
            || !attempt.ended
            || work.reconciliation.required
        {
            return Err("receipt turn requires one finished owner with an ended attempt".into());
        }
        Ok(Self {
            work_id: id.clone(),
            child_id: work.child_id.clone(),
            attempt_id: attempt.id.clone(),
            // Older rows did not persist the attempt id. The router-generated
            // result header binds the last result to this exact closed handle.
            legacy_candidate: work.last_output.as_deref().and_then(|output| {
                let header = output.strip_prefix("[delegated to ")?;
                let (candidate, rest) = header.split_once(", worker ")?;
                rest.starts_with(&format!("{}] [delegate_id: {delegate} —", work.child_id))
                    .then(|| candidate.to_string())
            }),
        })
    }

    fn candidate(&self, shared: &Shared, sid: &str) -> Result<CandidateId, String> {
        let mut exact = BTreeSet::new();
        let mut legacy = BTreeSet::new();
        for (_, row) in shared.state.lock().unwrap().all() {
            let Some(routing) = row.routing else { continue };
            if row.kind != "delegate"
                || row.parent_session_id.as_deref() != Some(sid)
                || routing["worker_id"].as_str() != Some(self.child_id.as_str())
            {
                continue;
            }
            let candidate = CandidateId::new(row.agent, row.model);
            match routing["planner_attempt_id"].as_str() {
                Some(attempt) if attempt == self.attempt_id => {
                    exact.insert(candidate);
                }
                // Old sessions lack an attempt tag. Only an unambiguous durable
                // child account is usable; never use the parent's or guess.
                None => {
                    if self.legacy_candidate.as_deref() == Some(candidate.to_string().as_str()) {
                        legacy.insert(candidate);
                    }
                }
                Some(_) => {}
            }
        }
        let candidates = if exact.is_empty() { legacy } else { exact };
        match candidates.len() {
            1 => Ok(candidates.into_iter().next().unwrap()),
            _ => Err("finished owner's recorded account is missing or ambiguous".into()),
        }
    }

    fn original<'a>(&self, run: &'a PlannerRun, id: &str) -> Result<&'a InputReceipt, String> {
        let input = run.inputs.get(id).ok_or("unknown original input receipt")?;
        if input.owner.as_deref() != Some(self.work_id.as_str())
            || input.replayed_from.is_some()
            || run.commands.contains(id)
            || crate::planner_input::withdrawal(run, id).is_some()
        {
            return Err(
                "receipt turn requires queued originals already assigned to this owner".into(),
            );
        }
        Ok(input)
    }
}

struct Claim<'a> {
    shared: &'a Shared,
    key: (String, String),
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.shared
            .planner_receipt_turns
            .lock()
            .unwrap()
            .remove(&self.key);
    }
}

pub(crate) async fn deliver(
    shared: &Arc<Shared>,
    sid: &str,
    delegate: &str,
    ids: &[String],
    proof: crate::dispatch_authorization::Proof,
) -> Result<String, String> {
    let _permit = shared
        .delegate_semaphore
        .try_acquire()
        .map_err(|_| "router has no free delegate slot")?;
    if shared.live_delegates.lock().unwrap().contains_key(delegate) {
        return Err("receipt turn is only for a closed delegate".into());
    }
    let run = planner_workflow::load(shared, sid)?.ok_or("planner state missing")?;
    let owner = Owner::closed(&run, delegate)?;
    let key = (sid.to_string(), owner.work_id.clone());
    if !shared
        .planner_receipt_turns
        .lock()
        .unwrap()
        .insert(key.clone())
    {
        return Err("this owner already has a receipt turn in flight".into());
    }
    let _claim = Claim { shared, key };
    let mut blocks = vec![ContentBlock::from(format!(
        "[Router receipt-only turn for work {}, child {}, closed attempt {}]\n\
         Receive the originals below as evidence only. Do not act on them or use tools. Reply to confirm receipt.",
        owner.work_id, owner.child_id, owner.attempt_id,
    ))];
    let mut originals = BTreeMap::new();
    for id in ids {
        let input = owner.original(&run, id)?;
        if input.delivered_to.contains(&owner.work_id) || originals.contains_key(id) {
            continue;
        }
        if input.resolved() {
            return Err("resolved input is missing original owner delivery".into());
        }
        blocks.push(ContentBlock::from(format!(
            "[Original input: {id}, origin: {}]\n{}",
            input.origin, input.text
        )));
        for attachment in &input.attachments {
            blocks.push(
                serde_json::from_value(attachment.clone())
                    .map_err(|e| format!("invalid original attachment: {e}"))?,
            );
        }
        originals.insert(id.clone(), input.clone());
    }
    if originals.is_empty() {
        return Ok("All requested originals were already delivered to their owner.".into());
    }

    let candidate = owner.candidate(shared, sid)?;
    let work_before =
        serde_json::to_value(&run.works[&owner.work_id]).map_err(|e| e.to_string())?;
    let releases_before = run.releases.clone();
    drop(run);
    let receipt_sid =
        crate::pre_classifier::receive_originals(shared, sid, &candidate, blocks, proof).await?;

    planner_workflow::mutate(shared, sid, |run| {
        if Owner::closed(run, delegate)? != owner {
            return Err("closed owner changed during receipt turn".into());
        }
        if serde_json::to_value(&run.works[&owner.work_id]).map_err(|e| e.to_string())?
            != work_before
            || run.releases != releases_before
        {
            return Err("finished work or release custody changed during receipt turn".into());
        }
        for (id, sent) in &originals {
            let current = owner.original(run, id)?;
            if current.text != sent.text
                || current.attachments != sent.attachments
                || current.origin != sent.origin
            {
                return Err("original input changed during receipt turn".into());
            }
        }
        for id in originals.keys() {
            run.inputs
                .get_mut(id)
                .unwrap()
                .delivered_to
                .insert(owner.work_id.clone());
        }
        let native = planner_workflow::RunOwner::current();
        let work = &run.works[&owner.work_id];
        run.receipts.insert(format!("closed-owner-delivery:{}", uuid::Uuid::new_v4()),
            serde_json::json!({
                "work_id": owner.work_id, "child_id": owner.child_id,
                "attempt_id": owner.attempt_id, "delegate_id": delegate,
                "work_status": "finished", "attempt_ended": true, "session_id": receipt_sid,
                "input_ids": originals.keys().collect::<Vec<_>>(),
                "candidate": candidate.to_string(),
                "router_pid": native.pid, "router_started_at_ms": native.started_at_ms,
                "artifact_revision": work.artifact.as_ref().map(|artifact| &artifact.revision),
                "finish_revision": work.finish.as_ref().map(|finish| &finish.revision),
                "release_revisions": run.releases.iter().filter_map(|(id, release)|
                    release.works.get(&owner.work_id).map(|revision| (id, revision))).collect::<BTreeMap<_,_>>()
            }).to_string());
        Ok(())
    })?;
    Ok(format!(
        "Delivered {} original input(s) and their attachments to {}. Acknowledge by input_id with this owner after reconciling.",
        originals.len(),
        owner.work_id
    ))
}
