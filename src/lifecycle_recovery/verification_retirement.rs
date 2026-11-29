//! Retire canceled native verification Writers during explicit Attempt resume.

use super::*;
use crate::{
    execution::{self, AttemptExecutionOwner, ExecutionRecord},
    verification_assessment::{self, AcceptedVerificationFinding, bound_recovery_artifact},
    work_model::{
        ArtifactRef, AttemptCancellation, AttemptStatus, BoundRecheckArtifact,
        DurableTransitionMetadata, DurableTransitionOrigin, DurableWorkTransition,
        ManagedWorkItemFile, RecoveryOperationRequest, Task, TaskKind, TaskStatus, now_iso8601,
        work_artifact_path,
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const PRODUCER: &str = "verification-writer-retirement";
const TRANSITION_REASON: &str = "retire resolved canceled verification Writers";

pub(crate) fn is_audit_path(path: &str) -> bool {
    matches!(
        path.split('/').collect::<Vec<_>>().as_slice(),
        [
            ".fluent",
            "work",
            "artifacts",
            _,
            _,
            "verification-writer-retirements",
            _,
            "retirement.json"
        ]
    )
}

pub(crate) fn is_retirement_transition(transition: &DurableWorkTransition) -> bool {
    transition.reason.as_deref() == Some(TRANSITION_REASON)
        || transition
            .evidence_ref
            .as_deref()
            .is_some_and(is_audit_path)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RetiredWriter {
    before: Task,
    after: Task,
    execution: BoundRecheckArtifact,
    cancellation_transition: u64,
    settlement_transition: u64,
    predecessor_resume_transition: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RetirementAudit {
    schema_version: u32,
    work_item_id: String,
    attempt_id: String,
    source_writer_id: String,
    candidate_commit: String,
    stop: AttemptCancellation,
    stop_transition: u64,
    stop_resume_transition: Option<u64>,
    resumed_at: String,
    recorded_at: String,
    writers: Vec<RetiredWriter>,
    obligations: Vec<AcceptedVerificationFinding>,
}

impl RetirementAudit {
    fn artifact(&self) -> ArtifactRef {
        ArtifactRef {
            producer_id: PRODUCER.into(),
            path: work_artifact_path(
                &self.work_item_id,
                &self.attempt_id,
                &format!(
                    "verification-writer-retirements/{}/retirement.json",
                    self.writers[0].before.id
                ),
            ),
        }
    }

    fn request(&self, digest: &str) -> RecoveryOperationRequest {
        RecoveryOperationRequest::new(
            PRODUCER,
            &self.work_item_id,
            &self.attempt_id,
            Some(self.candidate_commit.clone()),
            Some(self.source_writer_id.clone()),
            None,
            None,
            Some(self.stop.requested_at.clone()),
            Some(digest.into()),
        )
    }
}

fn attempt_in<'a>(item: &'a WorkItem, id: &str) -> Result<&'a Attempt> {
    item.attempts
        .iter()
        .find(|attempt| attempt.id == id)
        .with_context(|| format!("Attempt {id:?} not found"))
}

fn timestamp(value: &str) -> Result<chrono::DateTime<chrono::FixedOffset>> {
    Ok(chrono::DateTime::parse_from_rfc3339(value)?)
}

fn transitions_for<'a>(
    item: &'a WorkItem,
    kind: &'a str,
    id: &'a str,
) -> impl DoubleEndedIterator<Item = &'a DurableWorkTransition> {
    item.transitions
        .iter()
        .filter(move |transition| transition.object_kind == kind && transition.object_id == id)
}

fn execution_binding(
    project: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    task: &Task,
    settlement: &DurableWorkTransition,
) -> Result<BoundRecheckArtifact> {
    let area = task
        .artifact_area
        .as_ref()
        .context("verification Writer has no artifacts")?;
    ensure!(
        area.path == work_artifact_path(&item.id, &attempt.id, &task.id),
        "verification Writer does not own its artifact area"
    );
    let path = format!("{}/execution.json", area.path);
    let (binding, bytes) = bound_recovery_artifact(project, &path)?;
    let record: ExecutionRecord = serde_json::from_slice(&bytes)?;
    let owner = AttemptExecutionOwner {
        project_root: project.to_path_buf(),
        work_item_id: item.id.clone(),
        attempt_id: attempt.id.clone(),
    };
    execution::verify_settled_task_execution(
        &project.join(&path),
        &record,
        &owner,
        task.started_at.as_deref().context("missing Writer start")?,
        &settlement.occurred_at,
    )?;
    ensure!(
        bound_recovery_artifact(project, &path)?.0 == binding,
        "verification Writer execution changed while validating settlement"
    );
    Ok(binding)
}

fn names_evidence_resume(transition: &DurableWorkTransition, check: &str, path: &str) -> bool {
    transition.origin == DurableTransitionOrigin::External
        && transition.old_state.as_deref() == Some("needs-user")
        && transition.new_state == "reviewing"
        && transition.reason.as_deref()
            == Some(&format!("attach evidence for required check {check}"))
        && transition.evidence_ref.as_deref() == Some(path)
}

fn is_recorded_evidence_resume(attempt: &Attempt, transition: &DurableWorkTransition) -> bool {
    // The recorded attachment proves that it consumed the stop. Its check
    // may be independent of the Writer assignment or still await Review.
    attempt.evidence_recoveries.iter().any(|recovery| {
        let Some(check) = &recovery.required_check else {
            return false;
        };
        if !matches!(
            check.source,
            crate::work_model::RequiredCheckSource::CanonicalTester { .. }
        ) || recovery.candidate_commit != check.candidate_commit
            || attempt.current_candidate_commit() != Some(check.candidate_commit.as_str())
            || !verification_assessment::snapshot_path(
                &attempt.work_item_id,
                &attempt.id,
                &recovery.attachment.digest,
            )
            .is_ok_and(|path| path == recovery.attachment.snapshot_path)
            || !names_evidence_resume(transition, &check.id, &recovery.attachment.snapshot_path)
        {
            return false;
        }
        let request = RecoveryOperationRequest::new(
            "host-evidence-required-check-attachment",
            &attempt.work_item_id,
            &attempt.id,
            Some(check.candidate_commit.clone()),
            None,
            Some(recovery.attachment.digest.clone()),
            None,
            None,
            Some(crate::verification_policy::digest(check.id.as_bytes())),
        );
        attempt
            .recovery_operation(&request.operation_id())
            .is_some_and(|operation| operation.matches_request(&request))
    })
}

fn stop_transition(transition: &DurableWorkTransition, attempt_id: &str) -> bool {
    transition.object_id == attempt_id
        && ((transition.object_kind == crate::work_model::CANCELLATION_TRANSITION_KIND
            && transition.new_state == "requested")
            || (transition.object_kind == "attempt" && transition.new_state == "needs-user"))
}

fn canceled_writer(
    project: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    task: &Task,
    current_stop: &DurableWorkTransition,
    resumed_at: &str,
    recorded_at: &str,
) -> Result<RetiredWriter> {
    let mut history = transitions_for(item, "task", &task.id).rev();
    let latest = history
        .next()
        .context("verification Writer has no transition history")?;
    let (settlement, resume) = if task.status == TaskStatus::Planned {
        ensure!(
            latest.origin == DurableTransitionOrigin::AttemptExecutor
                && latest.old_state.as_deref() == Some("needsuser")
                && latest.new_state == "planned",
            "verification Writer has no canceled predecessor resume"
        );
        (
            history
                .next()
                .context("missing predecessor Writer settlement")?,
            Some(latest),
        )
    } else {
        (latest, None)
    };
    ensure!(
        is_canceled_writer_settlement(settlement),
        "verification Writer did not settle from canceled execution"
    );
    let cancellation = item
        .transitions
        .iter()
        .rev()
        .find(|transition| {
            transition.sequence < settlement.sequence && stop_transition(transition, &attempt.id)
        })
        .context("verification Writer settlement has no preceding Attempt stop")?;
    let predecessor_resume = resume
        .filter(|resume| resume.sequence < current_stop.sequence)
        .or_else(|| {
            transitions_for(item, "attempt", &attempt.id).find(|transition| {
                settlement.sequence < transition.sequence
                    && transition.sequence < current_stop.sequence
                    && is_recorded_evidence_resume(attempt, transition)
            })
        });
    ensure!(
        cancellation.origin == DurableTransitionOrigin::AttemptExecutor
            && cancellation.sequence <= current_stop.sequence
            && (cancellation.sequence == current_stop.sequence || predecessor_resume.is_some())
            && timestamp(&cancellation.occurred_at)? <= timestamp(&settlement.occurred_at)?
            && timestamp(&settlement.occurred_at)? <= timestamp(resumed_at)?,
        "verification Writer settlement does not belong to the current or a resumed predecessor stop"
    );
    let after = superseded(task, recorded_at);
    Ok(RetiredWriter {
        before: task.clone(),
        after,
        cancellation_transition: cancellation.sequence,
        settlement_transition: settlement.sequence,
        predecessor_resume_transition: resume
            .or(predecessor_resume)
            .map(|transition| transition.sequence),
        execution: execution_binding(project, item, attempt, task, settlement)?,
    })
}

fn superseded(task: &Task, resumed_at: &str) -> Task {
    let mut after = task.clone();
    after.status = TaskStatus::Superseded;
    after.completed_at.get_or_insert_with(|| resumed_at.into());
    after
}

fn is_native_verification_writer(task: &Task) -> bool {
    task.kind == TaskKind::Write
        && task.role == "author"
        && task.output.is_none()
        && task.started_at.is_some()
        && has_native_verification_assignment(task)
}

fn has_native_verification_assignment(task: &Task) -> bool {
    task.writer_correction_assignment
        .as_ref()
        .is_some_and(|assignment| {
            !assignment.findings.is_empty()
                && assignment.findings.iter().all(|finding| {
                    finding.role == "verification"
                        && finding
                            .id
                            .starts_with("finding:verification:tester-failure:")
                })
        })
}

fn is_canceled_writer_settlement(transition: &DurableWorkTransition) -> bool {
    transition.origin == DurableTransitionOrigin::AttemptExecutor
        && transition.old_state.as_deref() == Some("executing")
        && transition.new_state == "needsuser"
}

/// Require a new verification Writer supersession to enter audited replay.
pub(crate) fn validate_known_writer_supersessions(
    published: &WorkItem,
    target: &WorkItem,
) -> Result<()> {
    // A child may already contain the superseded state. Its assignment is
    // preserved across publication, and the root ledger supplies its predecessor.
    for attempt in &published.attempts {
        for task in attempt
            .tasks
            .iter()
            .filter(|task| has_native_verification_assignment(task))
        {
            let mut history = transitions_for(published, "task", &task.id).rev();
            let Some(prior) = history.next() else {
                continue;
            };
            let settlement = match prior.new_state.as_str() {
                "needsuser" => Some(prior),
                "planned"
                    if prior.origin == DurableTransitionOrigin::AttemptExecutor
                        && prior.old_state.as_deref() == Some("needsuser") =>
                {
                    history.next()
                }
                _ => None,
            };
            if !settlement.is_some_and(|settlement| {
                is_canceled_writer_settlement(settlement)
                    && published.transitions.iter().any(|transition| {
                        transition.sequence < settlement.sequence
                            && transition.origin == DurableTransitionOrigin::AttemptExecutor
                            && stop_transition(transition, &attempt.id)
                    })
            }) {
                continue;
            }
            let proposed = transitions_for(target, "task", &task.id).next_back();
            let target_supersedes = target.attempts.iter().any(|target_attempt| {
                target_attempt.id == attempt.id
                    && target_attempt.tasks.iter().any(|target_task| {
                        target_task.id == task.id && target_task.status == TaskStatus::Superseded
                    })
            });
            if task.status != TaskStatus::Superseded
                && !target_supersedes
                && !proposed.is_some_and(|transition| transition.new_state == "superseded")
            {
                continue;
            }
            ensure!(
                proposed.is_some_and(|transition| {
                    transition.sequence > prior.sequence
                        && transition.new_state == "superseded"
                        && is_retirement_transition(transition)
                }),
                "pending verification Writer supersession has no retirement transition"
            );
        }
    }
    Ok(())
}

fn inspect(
    project: &Path,
    item: &WorkItem,
    id: &str,
    authorized_stop: Option<&str>,
    recorded_at: &str,
) -> Result<Option<RetirementAudit>> {
    let attempt = attempt_in(item, id)?;
    let Some((source_index, source)) = attempt
        .tasks
        .iter()
        .enumerate()
        .rev()
        .find(|(_, task)| task.kind == TaskKind::Write && task.status == TaskStatus::Complete)
    else {
        return Ok(None);
    };
    let tasks = attempt.tasks[source_index + 1..]
        .iter()
        .filter(|task| {
            is_native_verification_writer(task)
                && matches!(task.status, TaskStatus::NeedsUser | TaskStatus::Planned)
        })
        .collect::<Vec<_>>();
    if tasks.is_empty() {
        return Ok(None);
    }
    let Some(stop) = &attempt.cancellation else {
        return Ok(None);
    };
    if !matches!(
        attempt.status,
        AttemptStatus::NeedsUser | AttemptStatus::Planned | AttemptStatus::Reviewing
    ) {
        return Ok(None);
    }
    let findings = tasks
        .iter()
        .flat_map(|task| &task.writer_correction_assignment.as_ref().unwrap().findings)
        .collect::<Vec<_>>();
    let obligations =
        verification_assessment::accepted_writer_retirement_findings(project, attempt, &findings)?;
    let tasks = tasks
        .into_iter()
        .filter(|task| {
            task.writer_correction_assignment
                .as_ref()
                .unwrap()
                .findings
                .iter()
                .all(|finding| {
                    obligations
                        .iter()
                        .any(|accepted| accepted.finding_id == finding.id)
                })
        })
        .collect::<Vec<_>>();
    if tasks.is_empty() {
        return Ok(None);
    }
    let obligations = obligations
        .into_iter()
        .filter(|accepted| {
            tasks.iter().any(|task| {
                task.writer_correction_assignment
                    .as_ref()
                    .unwrap()
                    .findings
                    .iter()
                    .any(|finding| finding.id == accepted.finding_id)
            })
        })
        .collect::<Vec<_>>();

    item.ensure_not_abandoned()?;
    item.ensure_execution_ready()?;
    ensure!(
        item.latest_attempt_id() == Some(id)
            && !item
                .merge_candidates
                .iter()
                .any(|candidate| candidate.attempt_id == id)
            && !attempt
                .tasks
                .iter()
                .any(|task| task.status == TaskStatus::Executing),
        "verification retirement Attempt has changed or has another execution owner"
    );
    let settled = timestamp(
        stop.settled_at
            .as_deref()
            .context("current stop is unsettled")?,
    )?;
    let requested = timestamp(&stop.requested_at)?;
    let resumed_at = stop.resumed_at.as_deref().unwrap_or(recorded_at);
    let resumed = timestamp(resumed_at)?;
    ensure!(
        requested <= settled && settled <= resumed && resumed <= timestamp(recorded_at)?,
        "invalid cancellation times"
    );
    if stop.resumed_at.is_none() {
        ensure!(
            authorized_stop == Some(stop.requested_at.as_str())
                && attempt.status == AttemptStatus::NeedsUser
                && attempt.pause_kind == Some(PauseKind::Interrupted),
            "verification retirement is not authorized to resume the current cancellation"
        );
    }
    let current_stop = item
        .transitions
        .iter()
        .rev()
        .find(|transition| {
            stop_transition(transition, id)
                && timestamp(&transition.occurred_at)
                    .is_ok_and(|at| requested <= at && at <= settled)
        })
        .context("current verification cancellation transition is missing")?;
    ensure!(
        current_stop.origin == DurableTransitionOrigin::AttemptExecutor
            && (current_stop.object_kind == "attempt"
                || current_stop.reason.as_deref()
                    == Some(
                        crate::work_model::cancellation_transition_reason(&stop.requested_at)
                            .as_str()
                    )),
        "verification cancellation has the wrong origin or request identity"
    );
    let stop_resume_transition = if stop.resumed_at.is_some() {
        let resume = transitions_for(item, "attempt", id)
            .find(|transition| {
                transition.sequence > current_stop.sequence
                    && timestamp(&transition.occurred_at).is_ok_and(|at| resumed <= at)
                    && (is_recorded_evidence_resume(attempt, transition)
                        || (attempt.status == AttemptStatus::Planned
                            && transition.origin == DurableTransitionOrigin::AttemptExecutor
                            && transition.old_state.as_deref() == Some("needs-user")
                            && transition.new_state == "planned"))
            })
            .context("verification retirement predecessor has no matching Attempt resume")?;
        Some(resume.sequence)
    } else {
        None
    };
    ensure!(
        attempt.tasks.iter().all(
            |task| !crate::lease::is_leased(&crate::lease::task_lock_path(
                project, &item.id, &task.id
            ))
        ) && !crate::lease::is_leased(&crate::lease::learner_lock_path(project, &item.id, id)),
        "verification retirement has a live Task owner"
    );
    let output = source
        .output
        .as_ref()
        .context("source Writer has no candidate")?;
    ensure!(
        crate::recovery_contracts::candidate_workspace_is_clean_at_managed(
            project,
            output,
            &output.commit
        ),
        "verification retirement requires an unchanged clean candidate"
    );
    let mut writers = Vec::new();
    for task in tasks {
        let assignment = task.writer_correction_assignment.as_ref().unwrap();
        crate::recovery_contracts::validate_writer_correction_assignment(
            project, item, task, assignment,
        )?;
        ensure!(
            assignment.origin == crate::work_model::WriterCorrectionAssignmentOrigin::Captured
                && assignment.source_candidate_commit == output.commit
                && assignment
                    .findings
                    .iter()
                    .all(|finding| assignment.evidence.iter().any(|input| {
                        input.artifact.path == finding.source
                            && obligations.iter().any(|obligation| {
                                obligation.finding_id == finding.id
                                    && obligation.proof.iter().any(|proof| {
                                        proof.path == input.artifact.path
                                            && proof.digest == input.digest
                                    })
                            })
                    })),
            "verification Writer assignment lost its exact candidate or failure binding"
        );
        writers.push(canceled_writer(
            project,
            item,
            attempt,
            task,
            current_stop,
            resumed_at,
            recorded_at,
        )?);
    }
    Ok(Some(RetirementAudit {
        schema_version: 1,
        work_item_id: item.id.clone(),
        attempt_id: id.into(),
        source_writer_id: source.id.clone(),
        candidate_commit: output.commit.clone(),
        stop: stop.clone(),
        stop_transition: current_stop.sequence,
        stop_resume_transition,
        resumed_at: resumed_at.into(),
        recorded_at: recorded_at.into(),
        writers,
        obligations,
    }))
}

pub(crate) fn resume_ready(project: &Path, item: &WorkItem, id: &str) -> Result<bool> {
    let attempt = attempt_in(item, id)?;
    terminal_tasks(project, attempt)?;
    let requested_at = attempt
        .cancellation
        .as_ref()
        .map(|stop| stop.requested_at.as_str());
    Ok(inspect(project, item, id, requested_at, &now_iso8601())?.is_some())
}

fn transition_metadata(audit: &ArtifactRef) -> DurableTransitionMetadata {
    DurableTransitionMetadata {
        origin: DurableTransitionOrigin::AttemptExecutor,
        reason: Some(TRANSITION_REASON.into()),
        evidence_ref: Some(audit.path.clone()),
    }
}

pub(crate) fn resume(
    project: &Path,
    store: &WorkModelStore,
    work: &str,
    id: &str,
    authorized_stop: Option<&str>,
) -> Result<bool> {
    let item = store.read_work_item(work)?;
    let attempt = attempt_in(&item, id)?;
    terminal_tasks(project, attempt)?;
    let recorded_at = now_iso8601();
    let Some(audit) = inspect(project, &item, id, authorized_stop, &recorded_at)? else {
        return Ok(false);
    };
    let artifact = audit.artifact();
    let file = ManagedWorkItemFile::new(&artifact.path, serde_json::to_vec_pretty(&audit)?);
    let request = audit.request(&file.digest);
    let metadata = transition_metadata(&artifact);
    store.mutate_work_item_with_transition_and_files(work, &metadata, &[file], |fresh| {
        let invalid = |reason| WorkModelError::AttemptResumeIneligible {
            attempt_id: id.into(),
            reason,
        };
        let current = inspect(project, fresh, id, authorized_stop, &recorded_at)
            .map_err(|error| invalid(format!("{error:#}")))?;
        if current.as_ref() != Some(&audit) {
            return Err(invalid(
                "verification retirement authority changed before publication".into(),
            ));
        }
        let attempt = fresh
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == id)
            .unwrap();
        apply(&audit, attempt);
        attempt.record_recovery_operation(&request, None)?;
        Ok(())
    })?;
    Ok(true)
}

pub(crate) fn introduces_operation(base: &WorkItem, target: &WorkItem) -> bool {
    target.attempts.iter().any(|attempt| {
        let prior = base.attempts.iter().find(|prior| prior.id == attempt.id);
        attempt.recovery_operations.iter().any(|operation| {
            operation.operation_kind == PRODUCER
                && prior
                    .and_then(|record| record.recovery_operation(&operation.operation_id))
                    .is_none()
        })
    })
}

/// Compare a retirement publication with its immutable audit. Recompute live
/// eligibility only while the root is unpublished.
pub(crate) fn validate_publication(
    project: &Path,
    base: &WorkItem,
    target: &WorkItem,
    files: &[ManagedWorkItemFile],
    root_committed: bool,
) -> Result<bool> {
    let mut publication = false;
    for attempt in &target.attempts {
        for operation in attempt.recovery_operations.iter().filter(|operation| {
            operation.operation_kind == PRODUCER
                && !base.attempts.iter().any(|prior| {
                    prior.id == attempt.id
                        && prior.recovery_operation(&operation.operation_id).is_some()
                })
        }) {
            ensure!(
                !publication,
                "multiple verification retirements in one publication"
            );
            publication = true;
            let digest = operation
                .input_digest
                .as_deref()
                .context("retirement has no audit digest")?;
            let [file] = files else {
                anyhow::bail!("retirement journal must publish only its audit");
            };
            ensure!(
                file.digest == digest,
                "retirement journal lost its audit bytes"
            );
            let audit: RetirementAudit = serde_json::from_slice(&file.bytes)?;
            ensure!(
                audit.schema_version == 1
                    && !audit.writers.is_empty()
                    && audit.work_item_id == target.id
                    && audit.attempt_id == attempt.id,
                "retirement journal audit names a different Work, Attempt, or cohort"
            );
            if !root_committed {
                let expected = inspect(
                    project,
                    base,
                    &attempt.id,
                    operation.authorization.as_deref(),
                    &audit.recorded_at,
                )?
                .context("retirement journal has no eligible predecessor")?;
                ensure!(
                    audit == expected,
                    "retirement journal no longer matches live authority"
                );
            }
            let reference = audit.artifact();
            ensure!(
                file.path == reference.path
                    && attempt.artifacts.contains(&reference)
                    && operation.matches_request(&audit.request(digest))
                    && attempt.cancellation.as_ref().is_some_and(|stop| {
                        stop.requested_at == audit.stop.requested_at
                            && stop.settled_at == audit.stop.settled_at
                            && stop.resumed_at.as_ref() == Some(&audit.resumed_at)
                    }),
                "retirement journal no longer matches authorized inputs"
            );
            let mut expected = base.clone();
            let expected_attempt = expected
                .attempts
                .iter_mut()
                .find(|record| record.id == attempt.id)
                .context("retirement predecessor Attempt is missing")?;
            ensure!(
                expected_attempt.cancellation.as_ref() == Some(&audit.stop)
                    && audit
                        .writers
                        .iter()
                        .all(|writer| expected_attempt.tasks.contains(&writer.before)),
                "retirement audit no longer matches the recorded predecessor"
            );
            apply(&audit, expected_attempt);
            // Replay the reducer. The journal supplies only the timestamps
            // that the operation recorder originally generated.
            let mut recorded = crate::work_model::RecoveryOperationRecord::from_request(
                &audit.request(digest),
                expected_attempt,
                None,
            );
            ensure!(
                timestamp(&operation.created_at)? >= timestamp(&audit.recorded_at)?
                    && operation.completed_at == operation.created_at,
                "retirement journal recovery operation has invalid timestamps"
            );
            recorded.created_at.clone_from(&operation.created_at);
            recorded.completed_at.clone_from(&operation.completed_at);
            expected_attempt.recovery_operations.push(recorded);
            WorkModelStore::plan_work_artifact_migrations(&mut expected);
            for (derived, saved) in expected.attempts.iter_mut().zip(&target.attempts) {
                if root_committed {
                    // The store verifies these projections against the
                    // committed children without deriving live guidance.
                    derived.pause_record.clone_from(&saved.pause_record);
                    continue;
                }
                let previous_pause = derived.pause_record.clone();
                derived.synchronize_pause_record(project);
                if derived.pause_record != previous_pause
                    && let (Some(projection), Some(persisted)) =
                        (&mut derived.pause_record, &saved.pause_record)
                {
                    if previous_pause.is_none() {
                        projection.created_at.clone_from(&persisted.created_at);
                    }
                    projection.updated_at.clone_from(&persisted.updated_at);
                }
            }
            let occurred_at = &target
                .transitions
                .get(base.transitions.len())
                .context("retirement journal lost its audited Superseded transitions")?
                .occurred_at;
            ensure!(
                timestamp(occurred_at)? >= timestamp(&operation.completed_at)?,
                "retirement journal transition precedes the operation"
            );
            crate::work_model::append_transition_ledger_at(
                base,
                &mut expected,
                &transition_metadata(&reference),
                occurred_at,
            );
            ensure!(
                crate::work_model::aggregate_snapshot_matches(&expected, target)?,
                "retirement journal changed unrelated Work, Task, or recovery history"
            );
        }
    }
    Ok(publication)
}

fn apply(audit: &RetirementAudit, attempt: &mut Attempt) {
    attempt.cancellation.as_mut().unwrap().resumed_at = Some(audit.resumed_at.clone());
    for task in &mut attempt.tasks {
        if let Some(writer) = audit
            .writers
            .iter()
            .find(|writer| writer.before.id == task.id)
        {
            *task = writer.after.clone();
        }
    }
    if audit.stop.resumed_at.is_none() {
        super::reopen_canceled_tasks(attempt);
    }
    attempt.artifacts.push(audit.artifact());
}

pub(crate) fn has_authority(attempt: &Attempt) -> bool {
    attempt
        .artifacts
        .iter()
        .any(|reference| reference.producer_id == PRODUCER)
        || attempt
            .recovery_operations
            .iter()
            .any(|operation| operation.operation_kind == PRODUCER)
}

/// Recheck the immutable audit and resulting Tasks before using retirement as
/// terminal history. Historical proof can age after the candidate qualifies.
pub(crate) fn terminal_tasks(project: &Path, attempt: &Attempt) -> Result<BTreeSet<String>> {
    Ok(retirement_task_audits(project, attempt)?
        .into_keys()
        .collect())
}

/// Reconcile immutable retirement history before an ordinary transaction replays.
pub(crate) fn validate_published_history(
    project: &Path,
    target: &WorkItem,
    published: &[&DurableWorkTransition],
) -> Result<()> {
    let mut bindings = BTreeSet::new();
    for transition in published {
        let path = transition
            .evidence_ref
            .as_deref()
            .filter(|path| is_audit_path(path))
            .context("published retirement transition lost its audit path")?;
        if transition.object_kind == "task" && transition.new_state == "superseded" {
            ensure!(
                bindings.insert((transition.object_id.clone(), path)),
                "published verification retirement Task transition is duplicated"
            );
        }
    }

    for attempt in &target.attempts {
        for (task_id, audit) in retirement_task_audits(project, attempt)? {
            ensure!(
                bindings.remove(&(task_id, audit)),
                "retirement audit has no published Superseded transition"
            );
        }
    }
    ensure!(
        bindings.is_empty(),
        "published Superseded transition lost its retirement audit"
    );
    Ok(())
}

fn retirement_task_audits<'a>(
    project: &Path,
    attempt: &'a Attempt,
) -> Result<BTreeMap<String, &'a str>> {
    let mut tasks = BTreeMap::new();
    let mut operations = BTreeSet::new();
    for reference in attempt
        .artifacts
        .iter()
        .filter(|reference| reference.producer_id == PRODUCER)
    {
        let (binding, bytes) = bound_recovery_artifact(project, &reference.path)?;
        let audit: RetirementAudit = serde_json::from_slice(&bytes)?;
        ensure!(
            audit.schema_version == 1
                && !audit.writers.is_empty()
                && audit.work_item_id == attempt.work_item_id
                && audit.attempt_id == attempt.id
                && audit.artifact() == *reference,
            "verification retirement audit names a different Work Item, Attempt, or cohort"
        );
        let request = audit.request(&binding.digest);
        let operation = attempt
            .recovery_operation(&request.operation_id())
            .context("verification retirement audit has no matching recorded operation")?;
        ensure!(
            operation.matches_request(&request) && operations.insert(&operation.operation_id),
            "verification retirement operation changed or was recorded twice"
        );
        for writer in &audit.writers {
            ensure!(
                writer.before.kind == TaskKind::Write
                    && matches!(
                        writer.before.status,
                        TaskStatus::NeedsUser | TaskStatus::Planned
                    )
                    && writer.before.output.is_none()
                    && writer.before.writer_correction_assignment.as_ref().is_some_and(|assignment| {
                        assignment.source_task_id == audit.source_writer_id
                            && assignment.source_candidate_commit == audit.candidate_commit
                    })
                    && writer.after == superseded(&writer.before, &audit.recorded_at)
                    && attempt.tasks.contains(&writer.after)
                    && tasks
                        .insert(writer.after.id.clone(), reference.path.as_str())
                        .is_none(),
                "verification retirement Task changed or was retired twice"
            );
        }
    }
    ensure!(
        operations.len()
            == attempt
                .recovery_operations
                .iter()
                .filter(|operation| operation.operation_kind == PRODUCER)
                .count(),
        "verification retirement operation lost its audit"
    );
    Ok(tasks)
}
