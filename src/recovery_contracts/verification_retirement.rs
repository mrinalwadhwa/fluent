//! Read and authenticate published verification retirement history.

use crate::verification_assessment::{AcceptedVerificationFinding, bound_recovery_artifact};
use crate::work_model::{
    ArtifactRef, Attempt, AttemptCancellation, BoundRecheckArtifact, DurableWorkTransition,
    RecoveryOperationRequest, Task, TaskKind, TaskStatus, WorkItem, work_artifact_path,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub(crate) const PRODUCER: &str = "verification-writer-retirement";
pub(crate) const TRANSITION_REASON: &str = "retire resolved canceled verification Writers";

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
pub(crate) struct RetiredWriter {
    pub(crate) before: Task,
    pub(crate) after: Task,
    pub(crate) execution: BoundRecheckArtifact,
    pub(crate) cancellation_transition: u64,
    pub(crate) settlement_transition: u64,
    pub(crate) predecessor_resume_transition: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct RetirementAudit {
    pub(crate) schema_version: u32,
    pub(crate) work_item_id: String,
    pub(crate) attempt_id: String,
    pub(crate) source_writer_id: String,
    pub(crate) candidate_commit: String,
    pub(crate) stop: AttemptCancellation,
    pub(crate) stop_transition: u64,
    pub(crate) stop_resume_transition: Option<u64>,
    pub(crate) resumed_at: String,
    pub(crate) recorded_at: String,
    pub(crate) writers: Vec<RetiredWriter>,
    pub(crate) obligations: Vec<AcceptedVerificationFinding>,
}

impl RetirementAudit {
    pub(crate) fn artifact(&self) -> ArtifactRef {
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

    pub(crate) fn request(&self, digest: &str) -> RecoveryOperationRequest {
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

pub(crate) fn superseded(task: &Task, resumed_at: &str) -> Task {
    let mut after = task.clone();
    after.status = TaskStatus::Superseded;
    after.completed_at.get_or_insert_with(|| resumed_at.into());
    after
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
        let (binding, bytes) = bound_recovery_artifact(project, &reference.path)
            .with_context(|| format!("read verification retirement audit {}", reference.path))?;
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
