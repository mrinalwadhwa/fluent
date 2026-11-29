//! Read-only recognition of narrowly supported lifecycle recovery frontiers.
//!
//! Queue admission and Attempt execution share these predicates so an explicit
//! resume cannot authorize a broader state than execution knows how to repair.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::work_model::{
    ArtifactRef, Attempt, AttemptLearning, AttemptReviewState, AttemptStatus,
    DurableTransitionMetadata, DurableTransitionOrigin, LearningFailureKind, LearningFailureStage,
    MergeCandidate, MergeCandidateMergeStatus, MergeReviewState, PauseKind, Task, TaskKind,
    TaskStatus, WorkItem, WorkModelError, WorkModelStore, resolve_managed_sibling_workspace_path,
    work_artifact_path,
};

pub(crate) mod verification_retirement;

use crate::recovery_contracts::learner::{
    invocation_number as learner_invocation_number, learner_expertise_refs,
    verify_expertise_successor, verify_retired_correction_sources,
};

/// Reopen the canceled Tasks while retaining Verification retries' earlier
/// artifacts. The caller must consume the typed stop under the model lock.
pub(crate) fn reopen_canceled_tasks(attempt: &mut Attempt) {
    let stopped_at = attempt
        .cancellation
        .as_ref()
        .unwrap()
        .requested_at
        .replace(':', "-");
    for task in &mut attempt.tasks {
        if task.kind == TaskKind::Verification
            && task.status == TaskStatus::NeedsUser
            && let Some(area) = &mut task.artifact_area
        {
            area.path = format!(
                "{}/retries/{stopped_at}",
                work_artifact_path(&attempt.work_item_id, &attempt.id, &task.id)
            );
        }
    }
    crate::work_model::reopen_attempt(attempt);
}

// Keep foreground and queued resume on the same immutable inspection boundary.
pub(crate) use crate::usage_limit_contracts::resume_ready as usage_limit_writer_resume_ready;

const LEGACY_LEARNER_GATE_SCHEMA_VERSION: u32 = 2;
const RETIRED_COMMIT_STYLE_RECLASSIFICATION_PRODUCER: &str = "commit-style-policy";
const RETIRED_COMMIT_STYLE_RECLASSIFICATION_FILE: &str = "reclassification.json";
const RETIRED_COMMIT_STYLE_RECLASSIFICATION_SCHEMA_VERSION: u32 = 1;
const RETIRED_COMMIT_STYLE_RECLASSIFICATION_MAX_BYTES: u64 = 256 * 1024;

/// Publish a verified legacy Writer assignment during an explicit resume.
/// Recognition and all evidence checks remain read-only in
/// `recovery_contracts`; this function owns the lifecycle mutation and repeats
/// the inspection under the aggregate's fresh model lock.
pub(crate) fn recover_legacy_writer_correction_assignment(
    project_root: &Path,
    store: &WorkModelStore,
    work_item_id: &str,
    attempt_id: &str,
) -> Result<bool> {
    let transition = DurableTransitionMetadata {
        origin: DurableTransitionOrigin::Fluent,
        reason: Some("publish verified legacy Writer correction assignment".into()),
        evidence_ref: None,
    };
    Ok(
        store.mutate_work_item_with_transition(work_item_id, &transition, |item| {
            let Some(assignment) =
                crate::recovery_contracts::inspect_legacy_writer_correction_assignment(
                    project_root,
                    item,
                    attempt_id,
                )
                .map_err(|error| WorkModelError::AttemptResumeIneligible {
                    attempt_id: attempt_id.to_string(),
                    reason: format!("legacy Writer assignment is not safe to recover: {error:#}"),
                })?
            else {
                return Ok(false);
            };
            let attempt = item
                .attempts
                .iter_mut()
                .find(|attempt| attempt.id == attempt_id)
                .ok_or_else(|| WorkModelError::AttemptNotFound {
                    id: attempt_id.to_string(),
                })?;
            let task = attempt
                .tasks
                .iter_mut()
                .find(|task| task.id == assignment.writer_task_id)
                .ok_or_else(|| WorkModelError::TaskNotFound {
                    id: assignment.writer_task_id.clone(),
                })?;
            if task.writer_correction_assignment.is_some() {
                return Err(WorkModelError::InvalidWriterCorrectionAssignment {
                    task_id: task.id.clone(),
                    reason: "legacy assignment appeared after fresh inspection".into(),
                });
            }
            task.writer_correction_assignment = Some(assignment);
            Ok(true)
        })?,
    )
}

/// The immutable paused frontier that may reuse a candidate after Factory
/// retires only the stored commit-message presentation findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetiredCommitStyleRecovery {
    pub source_writer_task_id: String,
    pub correction_writer_task_id: String,
    pub base_commit: String,
    pub candidate_commit: String,
    pub candidate_tree: String,
    pub workspace_path: String,
    pub gate_artifact: ArtifactRef,
    pub gate_was_indexed: bool,
    pub gate_digest: String,
    pub hook_log_path: String,
    pub hook_log_digest: String,
    pub findings: Vec<String>,
    pub policy_commit: String,
}

/// Separate evidence that preserves the rejected gate while recording why the
/// same candidate may continue through the ordinary review lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct RetiredCommitStyleReclassification {
    pub schema_version: u32,
    pub work_item_id: String,
    pub attempt_id: String,
    pub source_writer_task_id: String,
    pub superseded_writer_task_id: String,
    pub base_commit: String,
    pub candidate_commit: String,
    pub candidate_tree: String,
    pub workspace_path: String,
    pub gate_path: String,
    pub gate_digest: String,
    pub hook_log_path: String,
    pub hook_log_digest: String,
    pub findings: Vec<String>,
    pub policy_commit: String,
    pub recorded_at: String,
}

impl RetiredCommitStyleReclassification {
    pub(crate) fn from_recovery(
        item: &WorkItem,
        attempt_id: &str,
        recovery: &RetiredCommitStyleRecovery,
    ) -> Self {
        Self {
            schema_version: RETIRED_COMMIT_STYLE_RECLASSIFICATION_SCHEMA_VERSION,
            work_item_id: item.id.clone(),
            attempt_id: attempt_id.to_string(),
            source_writer_task_id: recovery.source_writer_task_id.clone(),
            superseded_writer_task_id: recovery.correction_writer_task_id.clone(),
            base_commit: recovery.base_commit.clone(),
            candidate_commit: recovery.candidate_commit.clone(),
            candidate_tree: recovery.candidate_tree.clone(),
            workspace_path: recovery.workspace_path.clone(),
            gate_path: recovery.gate_artifact.path.clone(),
            gate_digest: recovery.gate_digest.clone(),
            hook_log_path: recovery.hook_log_path.clone(),
            hook_log_digest: recovery.hook_log_digest.clone(),
            findings: recovery.findings.clone(),
            policy_commit: recovery.policy_commit.clone(),
            recorded_at: crate::work_model::now_iso8601(),
        }
    }
}

pub(crate) fn retired_commit_style_reclassification_artifact(
    work_item_id: &str,
    attempt_id: &str,
    source_writer_task_id: &str,
) -> ArtifactRef {
    ArtifactRef {
        producer_id: RETIRED_COMMIT_STYLE_RECLASSIFICATION_PRODUCER.to_string(),
        path: work_artifact_path(
            work_item_id,
            attempt_id,
            &format!(
                "retired-commit-style-recovery/{source_writer_task_id}/{RETIRED_COMMIT_STYLE_RECLASSIFICATION_FILE}"
            ),
        ),
    }
}

/// Recognize a stopped output-free Writer whose only candidate-gate failure is
/// exact, candidate-bound output from Factory's retired presentation policy.
/// A source base that already contains the advisory policy remains on the
/// ordinary corrective-Writer path. Once a pre-policy source base establishes
/// the legacy boundary, every mismatch fails closed.
pub(crate) fn inspect_retired_commit_style_recovery(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
) -> Result<Option<RetiredCommitStyleRecovery>> {
    let Some(attempt) = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
    else {
        anyhow::bail!("Attempt {attempt_id:?} not found");
    };
    if attempt.status != AttemptStatus::NeedsUser
        || attempt.pause_kind != Some(PauseKind::WriterCompletion)
    {
        return Ok(None);
    }
    let Some((correction_index, correction)) = attempt.tasks.iter().enumerate().next_back() else {
        return Ok(None);
    };
    if correction.kind != TaskKind::Write {
        return Ok(None);
    }
    let gate_inputs = correction
        .input_artifacts
        .iter()
        .filter(|artifact| {
            artifact
                .path
                .ends_with(crate::candidate_gate::CANDIDATE_GATE_FILE)
        })
        .cloned()
        .collect::<Vec<_>>();
    if correction_index == 0 {
        if gate_inputs.is_empty() {
            return Ok(None);
        }
        anyhow::bail!("retired commit-style Writer has no preceding candidate Writer");
    }
    let source = &attempt.tasks[correction_index - 1];
    if source.kind != TaskKind::Write || source.status != TaskStatus::Complete {
        if gate_inputs.is_empty() {
            return Ok(None);
        }
        anyhow::bail!(
            "retired commit-style correction does not immediately follow a completed Writer"
        );
    }
    if attempt.tasks[..correction_index - 1]
        .iter()
        .any(|task| !matches!(task.status, TaskStatus::Complete | TaskStatus::Superseded))
    {
        anyhow::bail!("retired commit-style Attempt contains another unresolved Task");
    }
    let Some(output) = source.output.as_ref() else {
        if gate_inputs.is_empty() {
            return Ok(None);
        }
        anyhow::bail!("retired commit-style source Writer has no candidate");
    };
    let Some(base_commit) = output.base_commit.as_ref() else {
        if gate_inputs.is_empty() {
            return Ok(None);
        }
        anyhow::bail!("retired commit-style source Writer has no base commit");
    };
    let source_policy_spec = format!("{base_commit}:scripts/check-commit-message-policy.sh");
    let source_policy = crate::git::run_raw(project_root, &["show", &source_policy_spec])?;
    if source_policy.status.success()
        && String::from_utf8_lossy(&source_policy.stdout)
            .lines()
            .any(|line| line == crate::candidate_gate::COMMIT_PRESENTATION_ADVISORY_MARKER)
    {
        return Ok(None);
    }
    if correction.status != TaskStatus::NeedsUser || correction.output.is_some() {
        if gate_inputs.is_empty() {
            return Ok(None);
        }
        anyhow::bail!("retired commit-style Writer is live or produced output");
    }
    if crate::lease::is_leased(&crate::lease::task_lock_path(
        project_root,
        &item.id,
        &correction.id,
    )) || task_execution_is_live(project_root, correction)?
    {
        anyhow::bail!("retired commit-style Writer still has a live execution");
    }
    if item.attempts.last().map(|attempt| attempt.id.as_str()) != Some(attempt_id) {
        anyhow::bail!("retired commit-style Attempt is no longer current");
    }
    if item
        .merge_candidates
        .iter()
        .any(|candidate| candidate.attempt_id == attempt_id)
    {
        anyhow::bail!("a Merge Candidate already owns the retired commit-style candidate");
    }
    if gate_inputs.is_empty() {
        anyhow::bail!("retired commit-style Writer does not name a candidate gate");
    }
    if gate_inputs.len() != 1 {
        anyhow::bail!("retired commit-style Writer names multiple candidate gates");
    }
    let expected_gate = ArtifactRef {
        producer_id: source.id.clone(),
        path: format!(
            "{}/{}/{}",
            work_artifact_path(&item.id, attempt_id, "candidate-gates"),
            source.id,
            crate::candidate_gate::CANDIDATE_GATE_FILE
        ),
    };
    let gate_artifact = gate_inputs[0].clone();
    if gate_artifact != expected_gate {
        anyhow::bail!("retired commit-style gate is not bound to the source Writer");
    }
    let indexed_gate_count = attempt
        .artifacts
        .iter()
        .filter(|artifact| **artifact == expected_gate)
        .count();
    if indexed_gate_count > 1
        || attempt.artifacts.iter().any(|artifact| {
            *artifact != expected_gate
                && (artifact.path == expected_gate.path
                    || (artifact.producer_id == source.id
                        && artifact
                            .path
                            .ends_with(crate::candidate_gate::CANDIDATE_GATE_FILE)))
        })
    {
        anyhow::bail!("retired commit-style gate index is ambiguous");
    }
    let mut expected_inputs = item
        .input_artifacts
        .iter()
        .map(|input| ArtifactRef {
            producer_id: "work-item".to_string(),
            path: input.snapshot_path.clone(),
        })
        .collect::<Vec<_>>();
    if !expected_inputs.contains(&expected_gate) {
        expected_inputs.push(expected_gate.clone());
    }
    let inputs_match = correction.input_artifacts.len() == expected_inputs.len()
        && expected_inputs.iter().all(|expected| {
            correction
                .input_artifacts
                .iter()
                .filter(|actual| *actual == expected)
                .count()
                == expected_inputs
                    .iter()
                    .filter(|candidate| *candidate == expected)
                    .count()
        });
    if !inputs_match {
        anyhow::bail!(
            "retired commit-style Writer inputs do not match the exact Work Item inputs and candidate gate"
        );
    }
    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &output.workspace_path,
        "retired commit-style candidate workspace",
    )?;
    if !crate::recovery_contracts::candidate_workspace_is_clean_at_managed(
        project_root,
        output,
        &output.commit,
    ) {
        anyhow::bail!("retired commit-style candidate workspace is not clean and unchanged");
    }
    let gate_path =
        crate::recovery_contracts::resolve_input_artifact_path(project_root, &gate_artifact.path)?;
    let classified = crate::candidate_gate::classify_retired_commit_style_gate(
        project_root,
        &workspace,
        &gate_path,
        base_commit,
        &output.commit,
    )?;
    Ok(Some(RetiredCommitStyleRecovery {
        source_writer_task_id: source.id.clone(),
        correction_writer_task_id: correction.id.clone(),
        base_commit: base_commit.clone(),
        candidate_commit: output.commit.clone(),
        candidate_tree: classified.candidate_tree,
        workspace_path: output.workspace_path.clone(),
        gate_artifact,
        gate_was_indexed: indexed_gate_count == 1,
        gate_digest: classified.gate_digest,
        hook_log_path: classified.hook_log_path,
        hook_log_digest: classified.hook_log_digest,
        findings: classified.findings,
        policy_commit: classified.policy_commit,
    }))
}

/// Validate the recorded admission before the Attempt loop skips the rejected
/// gate. The original gate and hook bytes remain the authority, so later drift
/// blocks instead of silently trusting the receipt.
pub(crate) fn inspect_retired_commit_style_admission(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
    source_writer: &Task,
) -> Result<Option<ArtifactRef>> {
    let artifact =
        retired_commit_style_reclassification_artifact(&item.id, attempt_id, &source_writer.id);
    let matches = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
        .into_iter()
        .flat_map(|attempt| attempt.artifacts.iter())
        .filter(|candidate| **candidate == artifact)
        .count();
    if matches == 0 {
        return Ok(None);
    }
    if matches != 1 {
        anyhow::bail!("retired commit-style reclassification artifact is duplicated");
    }
    let path =
        crate::recovery_contracts::resolve_input_artifact_path(project_root, &artifact.path)?;
    let receipt = read_retired_commit_style_reclassification(&path)?;
    let attempt = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
        .ok_or_else(|| anyhow::anyhow!("Attempt {attempt_id:?} not found"))?;
    let correction = attempt
        .tasks
        .iter()
        .find(|task| task.id == receipt.superseded_writer_task_id)
        .ok_or_else(|| anyhow::anyhow!("retired commit-style superseded Writer is missing"))?;
    if correction.status != TaskStatus::Superseded || correction.output.is_some() {
        anyhow::bail!(
            "retired commit-style corrective Writer is no longer superseded and output-free"
        );
    }
    let output = source_writer
        .output
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("retired commit-style source Writer has no candidate"))?;
    let gate_path =
        crate::recovery_contracts::resolve_input_artifact_path(project_root, &receipt.gate_path)?;
    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &output.workspace_path,
        "retired commit-style admitted candidate workspace",
    )?;
    if !crate::recovery_contracts::candidate_workspace_is_clean_at_managed(
        project_root,
        output,
        &output.commit,
    ) {
        anyhow::bail!("retired commit-style admitted candidate is no longer clean and unchanged");
    }
    let classified = crate::candidate_gate::classify_retired_commit_style_gate(
        project_root,
        &workspace,
        &gate_path,
        output
            .base_commit
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("retired commit-style source Writer has no base"))?,
        &output.commit,
    )?;
    crate::candidate_gate::validate_retired_commit_style_policy_replay(
        project_root,
        &receipt.policy_commit,
        &classified.policy_commit,
    )?;
    let expected = RetiredCommitStyleReclassification {
        schema_version: RETIRED_COMMIT_STYLE_RECLASSIFICATION_SCHEMA_VERSION,
        work_item_id: item.id.clone(),
        attempt_id: attempt_id.to_string(),
        source_writer_task_id: source_writer.id.clone(),
        superseded_writer_task_id: correction.id.clone(),
        base_commit: output.base_commit.clone().unwrap(),
        candidate_commit: output.commit.clone(),
        candidate_tree: classified.candidate_tree,
        workspace_path: output.workspace_path.clone(),
        gate_path: receipt.gate_path.clone(),
        gate_digest: classified.gate_digest,
        hook_log_path: classified.hook_log_path,
        hook_log_digest: classified.hook_log_digest,
        findings: classified.findings,
        policy_commit: receipt.policy_commit.clone(),
        recorded_at: receipt.recorded_at.clone(),
    };
    if receipt.recorded_at.trim().is_empty() || receipt != expected {
        anyhow::bail!(
            "retired commit-style reclassification no longer matches its candidate evidence"
        );
    }
    if !correction.input_artifacts.contains(&ArtifactRef {
        producer_id: source_writer.id.clone(),
        path: receipt.gate_path.clone(),
    }) {
        anyhow::bail!("retired commit-style corrective Writer lost its source gate binding");
    }
    Ok(Some(artifact))
}

fn task_execution_is_live(project_root: &Path, task: &Task) -> Result<bool> {
    let Some(area) = task.artifact_area.as_ref() else {
        return Ok(false);
    };
    let path = crate::execution::record_path_for_artifact(project_root, &area.path);
    if !path.exists() {
        return Ok(false);
    }
    crate::execution::execution_is_live(&path)
}

pub(crate) fn read_retired_commit_style_reclassification(
    path: &Path,
) -> Result<RetiredCommitStyleReclassification> {
    serde_json::from_slice(&read_reclassification_bytes(path)?)
        .context("parse retired commit-style reclassification")
}

fn read_reclassification_bytes(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "inspect retired commit-style reclassification {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("retired commit-style reclassification is not a regular file");
    }
    if metadata.len() > RETIRED_COMMIT_STYLE_RECLASSIFICATION_MAX_BYTES {
        anyhow::bail!("retired commit-style reclassification is too large");
    }
    fs::read(path).with_context(|| {
        format!(
            "read retired commit-style reclassification {}",
            path.display()
        )
    })
}

/// Recognize only the canceled output-free continuation after a completed
/// candidate. Filesystem and owner checks remain in recovery_contracts.
pub(crate) fn interrupted_plan_host_writer(attempt: &Attempt) -> Option<&crate::work_model::Task> {
    if attempt.status != AttemptStatus::NeedsUser
        || attempt.pause_kind != Some(crate::work_model::PauseKind::Interrupted)
    {
        return None;
    }
    let latest = attempt.tasks.iter().rposition(|task| {
        task.kind == TaskKind::Write && task.status == TaskStatus::Complete && task.output.is_some()
    })?;
    let [writer] = &attempt.tasks[latest + 1..] else {
        return None;
    };
    (writer.kind == TaskKind::Write
        && writer.status == TaskStatus::NeedsUser
        && writer.output.is_none()
        && writer.completed_at.is_some())
    .then_some(writer)
}

/// Recognize the stopped continuation before validating its bound host action.
pub(crate) fn inspect_interrupted_plan_host_recovery(
    project_root: &Path,
    attempt: &Attempt,
    row_id: &str,
) -> Result<Option<String>> {
    if attempt.status != AttemptStatus::NeedsUser
        || attempt.pause_kind != Some(crate::work_model::PauseKind::Interrupted)
    {
        return Ok(None);
    }
    let canceled = interrupted_plan_host_writer(attempt)
        .context("interruption is not one output-free Writer continuation")?;
    crate::recovery_contracts::validate_interrupted_plan_host_recovery(
        project_root,
        attempt,
        row_id,
        canceled,
    )?;
    Ok(Some(canceled.id.clone()))
}

/// The immutable frontier that authorizes a targeted uncertain-review retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UncertainReviewRecovery {
    pub writer_task_id: String,
    pub candidate_commit: String,
    pub latest_review_task_ids: Vec<String>,
    pub uncertain_roles: Vec<String>,
}

/// Return whether this Attempt has the durable lifecycle shape of a failed
/// pre-land Learner. Callers use this coarse check only to select the detailed
/// inspector below; it grants no recovery authority by itself.
pub(crate) fn is_learner_retry_recovery(item: &WorkItem, attempt_id: &str) -> bool {
    let Some(attempt) = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
    else {
        return false;
    };
    attempt.status == AttemptStatus::Complete
        && attempt.review_state == Some(AttemptReviewState::Passed)
        && attempt
            .learning
            .as_ref()
            .is_some_and(|learning| learning.is_failed())
}

/// Verify that a completed passing Attempt still exposes exactly one safe,
/// relaunchable Learner frontier. Queue admission and claim both call this
/// function; the Attempt loop repeats its own candidate and Learning gates
/// immediately before launch.
pub(crate) fn inspect_learner_retry_recovery(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
) -> Result<()> {
    if crate::lease::is_leased(&crate::lease::learner_lock_path(
        project_root,
        &item.id,
        attempt_id,
    )) {
        anyhow::bail!("Attempt {attempt_id:?} already has a live Learner run");
    }
    inspect_learner_retry_launch(project_root, item, attempt_id).map(|_| ())
}

#[derive(Default)]
pub(crate) struct LearnerRetryAdmission {
    pub(crate) settled_interruption: Option<ArtifactRef>,
    pub(crate) verified_tester_commit: Option<String>,
}

fn learner_run_execution_references(
    attempt: &Attempt,
) -> impl Iterator<Item = (&ArtifactRef, &str)> {
    let run_prefix = format!(
        "{}/runs/",
        crate::learner::handoff_dir_rel(&attempt.work_item_id, &attempt.id)
    );
    attempt.artifacts.iter().filter_map(move |reference| {
        if reference.producer_id != "local-execution" {
            return None;
        }
        let relative = reference.path.strip_prefix(&run_prefix)?;
        Some((reference, relative))
    })
}

pub(crate) fn has_native_learner_history(attempt: &Attempt) -> bool {
    // Native reservations still require validation when their Learn Tasks are missing.
    attempt
        .tasks
        .iter()
        .any(|task| task.kind == TaskKind::Learn)
        || (attempt.terminal_mode == crate::work_model::TerminalMode::Native
            && (learner_run_execution_references(attempt).next().is_some()
                || attempt
                    .artifacts
                    .iter()
                    .any(|reference| reference.producer_id == "learner-settled-interruption")))
}

/// Recheck the same admission conditions when the caller already owns the
/// Learner lease and is about to reserve the next run.
pub(crate) fn inspect_learner_retry_launch(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
) -> Result<LearnerRetryAdmission> {
    let attempt = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
        .ok_or_else(|| anyhow::anyhow!("Attempt {attempt_id:?} not found"))?;
    if attempt.kind.is_review_only_like()
        || attempt.status != AttemptStatus::Complete
        || attempt.review_state != Some(AttemptReviewState::Passed)
    {
        anyhow::bail!("Attempt {attempt_id:?} is not a completed, review-passed Learner retry");
    }
    let learning = attempt
        .learning
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Attempt {attempt_id:?} has no failed Learner record"))?;
    let has_learn_history = has_native_learner_history(attempt);
    let interrupted = learning.is_in_progress() && has_learn_history;
    if !(learning.is_failed() || interrupted) {
        anyhow::bail!("Attempt {attempt_id:?} has no failed or interrupted Learner run");
    }
    if !learning.is_relaunchable() {
        anyhow::bail!("Attempt {attempt_id:?} Learner failure is not relaunchable");
    }
    let mut candidates = item.merge_candidates.iter().filter(|candidate| {
        candidate.attempt_id == attempt_id
            && candidate.merge_state.status == MergeCandidateMergeStatus::Pending
    });
    let candidate = candidates
        .next()
        .ok_or_else(|| anyhow::anyhow!("Attempt {attempt_id:?} has no pending Merge Candidate"))?;
    if candidates.next().is_some() {
        anyhow::bail!("Attempt {attempt_id:?} has multiple pending Merge Candidates");
    }
    if candidate.merge_review_state != MergeReviewState::Pending {
        anyhow::bail!("Learner retry candidate is no longer pending review");
    }
    candidate.validate(item)?;

    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &candidate.source_workspace.path,
        "Learner retry candidate workspace",
    )?;
    let head = crate::git::run_stdout(
        &workspace,
        &["rev-parse", "HEAD"],
        "resolve Learner retry candidate HEAD",
    )?;
    if head != candidate.candidate_commit {
        if inspect_retained_learner_capture(project_root, item, attempt, candidate)?.is_some() {
            // Foreground completes the retained invocation under the Learner
            // lease before any provider preparation or new reservation.
            return Ok(LearnerRetryAdmission::default());
        }
        anyhow::bail!(
            "Learner retry candidate HEAD no longer matches {}",
            candidate.candidate_commit
        );
    }
    let status = crate::git::run_stdout(
        &workspace,
        &["status", "--porcelain", "--untracked-files=all", "--", "."],
        "check Learner retry candidate cleanliness",
    )?;
    if !status.is_empty() {
        anyhow::bail!("Learner retry candidate workspace is dirty");
    }

    if has_learn_history {
        anyhow::ensure!(
            attempt
                .tasks
                .iter()
                .any(|task| task.kind == TaskKind::Learn),
            "Learner retry native execution history has no Learn Task"
        );
        let proof = learner_retry_proof_attempt(project_root, item, attempt)?;
        let settled_interruption =
            inspect_native_learner_history(project_root, attempt, &proof, learning, false)?;
        crate::recovery_contracts::review_coverage::ensure_landing_review_bindings(
            project_root,
            item,
            candidate,
        )?;
        let canonical = crate::recovery_contracts::assess_canonical_checks(project_root, &proof)
            .context("validate retained canonical Tester evidence")?;
        anyhow::ensure!(
            canonical.is_satisfied(),
            "Learner retry candidate has unresolved canonical Tester checks"
        );
        let verified_tester_commit = match proof {
            Cow::Owned(proof) => {
                crate::candidate_gate::verify_learner_tester_binding(
                    &attempt.artifacts,
                    canonical.tester_evidence().0,
                )?;
                proof
                    .latest_materialized_write_index()
                    .and_then(|index| proof.tasks[index].output.as_ref())
                    .map(|output| output.commit.clone())
            }
            Cow::Borrowed(_) => None,
        };
        return Ok(LearnerRetryAdmission {
            settled_interruption,
            verified_tester_commit,
        });
    }
    inspect_learner_terminal_history(Some(project_root), attempt, &item.id)?;
    Ok(LearnerRetryAdmission::default())
}

pub(crate) struct RetainedLearnerCapture {
    pub(crate) writer_index: usize,
    pub(crate) task_id: Option<String>,
    pub(crate) commit: String,
    pub(crate) bindings: Vec<ArtifactRef>,
    pub(crate) handoff: crate::follow_up::LearnerHandoffV1,
}

/// Recover the exact host-approved commit that preceded a failed publication.
/// A moved HEAD only selects the inspector; the invocation and gate authorize it.
pub(crate) fn inspect_retained_learner_capture(
    project_root: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    candidate: &MergeCandidate,
) -> Result<Option<RetainedLearnerCapture>> {
    let Some(learning) = attempt
        .learning
        .as_ref()
        .filter(|learning| learning.is_in_progress())
    else {
        return Ok(None);
    };
    let Some(writer_index) = attempt.latest_materialized_write_index() else {
        return Ok(None);
    };
    let writer = &attempt.tasks[writer_index];
    let Some(output) = writer.output.as_ref() else {
        return Ok(None);
    };
    if !item.learner_mode.is_capture() || attempt.corrections_bound_to(writer).next().is_none() {
        return Ok(None);
    }
    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &candidate.source_workspace.path,
        "retained Learner workspace",
    )?;
    let head = crate::git::run_stdout(
        &workspace,
        &["rev-parse", "HEAD"],
        "read retained Learner HEAD",
    )?;
    if head == candidate.candidate_commit {
        return Ok(None);
    }

    attempt.ensure_not_canceled()?;
    candidate.validate(item)?;
    anyhow::ensure!(
        item.latest_attempt_id() == Some(attempt.id.as_str())
            && !attempt.kind.is_review_only_like()
            && attempt.status == AttemptStatus::Complete
            && attempt.review_state == Some(AttemptReviewState::Passed)
            && candidate.merge_state.status == MergeCandidateMergeStatus::Pending
            && candidate.merge_review_state == MergeReviewState::Pending
            && candidate.ready_at.is_none()
            && output.learner_canonicalization.is_none(),
        "retained Learner capture no longer matches its pending reviewed candidate"
    );
    anyhow::ensure!(
        crate::recovery_contracts::candidate_workspace_is_clean_at_managed(
            project_root,
            output,
            &head,
        ),
        "retained Learner capture requires the exact clean managed successor"
    );
    verify_expertise_successor(&workspace, &output.commit, &head)?;
    verify_retired_correction_sources(project_root, item, attempt, writer)?;
    crate::recovery_contracts::review_coverage::ensure_landing_review_bindings(
        project_root,
        item,
        candidate,
    )?;
    let canonical = crate::recovery_contracts::assess_canonical_checks(project_root, attempt)?;
    anyhow::ensure!(
        canonical.is_satisfied(),
        "retained Learner has unresolved canonical Tester checks"
    );
    let (tester, _) = canonical.tester_evidence();

    let legacy = !attempt.artifacts.iter().any(|artifact| {
        crate::recovery_contracts::learner::is_capture_proof_binding(artifact)
            || crate::recovery_contracts::learner::is_headless_reservation(artifact)
    });
    let owner = crate::execution::AttemptExecutionOwner {
        project_root: project_root.to_path_buf(),
        work_item_id: item.id.clone(),
        attempt_id: attempt.id.clone(),
    };
    let (run, task_id, legacy_window) = if attempt.terminal_mode
        == crate::work_model::TerminalMode::Native
    {
        inspect_native_learner_history(project_root, attempt, attempt, learning, true)?;
        let task = attempt
            .tasks
            .iter()
            .rfind(|task| task.kind == TaskKind::Learn)
            .context("retained native Learner has no Task")?;
        let run = task
            .id
            .strip_prefix(&format!("{}-learn-", attempt.id))
            .and_then(learner_invocation_number)
            .context("retained native Learner has an invalid invocation identity")?;
        let window = if legacy {
            let area = task
                .artifact_area
                .as_ref()
                .context("legacy Learn Task has no artifact area")?;
            let record = read_learner_execution(
                project_root,
                &format!("{}/execution.json", area.path),
                &owner,
            )?;
            Some((
                settlement_time(&record)?,
                ExecutionTime::parse_from_rfc3339(
                    task.completed_at
                        .as_deref()
                        .context("legacy Learn Task was not published as complete")?,
                )?,
            ))
        } else {
            None
        };
        (run, Some(task.id.clone()), window)
    } else {
        anyhow::ensure!(
            !attempt
                .tasks
                .iter()
                .any(|task| task.kind == TaskKind::Learn),
            "retained headless Learner has ambiguous logical run history"
        );
        if legacy {
            let (run, window) =
                inspect_legacy_headless_capture(project_root, attempt, &owner, learning.runs)?;
            (run, None, Some(window))
        } else {
            (
                inspect_retained_headless_invocation(project_root, attempt, &owner, learning.runs)?,
                None,
                None,
            )
        }
    };
    let run_dir = format!(
        "{}/runs/run-{run}",
        crate::learner::handoff_dir_rel(&item.id, &attempt.id)
    );
    match fs::symlink_metadata(project_root.join(&run_dir).join("error.txt")) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => anyhow::bail!("retained Learner invocation was rejected"),
    }
    let gate_path = format!("{run_dir}/{}", crate::candidate_gate::CANDIDATE_GATE_FILE);
    let (gate_binding, gate_bytes) =
        crate::managed_artifact::bound_recovery_artifact(project_root, &gate_path)
            .context("read the settled Learner invocation's gate")?;
    let gate =
        crate::candidate_gate::decode_candidate_gate(&gate_bytes).map_err(anyhow::Error::msg)?;
    crate::candidate_gate::validate_retained_learner_gate(&gate)?;
    anyhow::ensure!(
        gate.base_commit == output.commit
            && gate.candidate_commit == head
            && gate.tester_results_path.as_deref() == Some(tester.path.as_str()),
        "retained Learner gate does not match the reviewed Writer, exact successor, and Tester"
    );
    let (draft, bindings) = if let Some((lower, upper)) = legacy_window {
        verify_legacy_capture_reflog(&workspace, &output.commit, &head, lower, upper)?;
        let bindings = crate::candidate_gate::authenticate_legacy_learner_gate(
            crate::candidate_gate::CandidateGateRequest {
                project_root,
                workspace: &workspace,
                work_item_id: &item.id,
                attempt_id: &attempt.id,
                task_id: Some(&writer.id),
                phase: crate::candidate_gate::CandidateGatePhase::Learner,
                base_commit: &output.commit,
                candidate_commit: &head,
                completion_contract: attempt.writer_completion_contract.as_ref(),
                allow_tree_identical_metadata_rewrite: false,
                metadata_rewrite_authorization: None,
                tester_results_path: Some(&project_root.join(&tester.path)),
                accepted_tester_commands: &[],
                artifact_path: &project_root.join(&gate_path),
            },
            &gate_binding,
            &gate_bytes,
        )?;
        let (draft, draft_binding) = crate::recovery_contracts::learner::authenticate_legacy_draft(
            project_root,
            &item.id,
            &attempt.id,
            &run_dir,
        )?;
        (draft, bindings.into_iter().chain([draft_binding]).collect())
    } else {
        crate::candidate_gate::verify_retained_learner_gate_binding(
            &attempt.artifacts,
            &gate_binding,
        )?;
        crate::candidate_gate::verify_learner_tester_binding(&attempt.artifacts, tester)?;
        (
            crate::recovery_contracts::learner::verified_capture_draft(
                project_root,
                attempt,
                &run_dir,
            )?,
            Vec::new(),
        )
    };
    let handoff = crate::learner::stamp_handoff(
        draft,
        &item.id,
        &attempt.id,
        &candidate.id,
        learner_expertise_refs(&workspace, &output.commit, &head)?,
    )?;
    Ok(Some(RetainedLearnerCapture {
        writer_index,
        task_id,
        commit: head,
        bindings,
        handoff,
    }))
}

type ExecutionTime = chrono::DateTime<chrono::FixedOffset>;

fn read_learner_execution(
    project_root: &Path,
    relative: &str,
    owner: &crate::execution::AttemptExecutionOwner,
) -> Result<crate::execution::ExecutionRecord> {
    let path = crate::managed_artifact::validate_managed_file_path(project_root, relative)?;
    crate::execution::verify_settled(&path, owner)
}

fn settlement_time(record: &crate::execution::ExecutionRecord) -> Result<ExecutionTime> {
    Ok(ExecutionTime::parse_from_rfc3339(
        record
            .settled_at
            .as_deref()
            .context("Learner has no settlement time")?,
    )?)
}

fn verify_headless_learner_allocations(
    project_root: &Path,
    attempt: &Attempt,
    referenced: impl IntoIterator<Item = u64>,
) -> Result<()> {
    let referenced: std::collections::BTreeSet<_> = referenced.into_iter().collect();
    let last = *referenced
        .last()
        .context("Learner has no execution history")?;
    // Each settled execution reference has already validated its managed path.
    let root = project_root
        .join(crate::learner::handoff_dir_rel(
            &attempt.work_item_id,
            &attempt.id,
        ))
        .join("runs");
    let mut slots = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(learner_invocation_number) else {
            continue;
        };
        // The allocator creates an empty directory before reserving execution.
        // A populated slot without a Work reference cannot establish history.
        if !referenced.contains(&number) {
            anyhow::ensure!(
                entry.file_type()?.is_dir() && fs::read_dir(entry.path())?.next().is_none(),
                "unreferenced Learner execution at {name:?}"
            );
        }
        if number <= last {
            slots += 1;
        }
    }
    anyhow::ensure!(
        slots == last,
        "Learner invocation allocation history is incomplete"
    );
    Ok(())
}

fn inspect_legacy_headless_capture(
    project_root: &Path,
    attempt: &Attempt,
    owner: &crate::execution::AttemptExecutionOwner,
    logical_runs: u32,
) -> Result<(u64, (ExecutionTime, ExecutionTime))> {
    anyhow::ensure!(
        logical_runs == 1,
        "legacy headless capture has ambiguous logical runs"
    );
    let mut records = std::collections::BTreeMap::new();
    let mut generations = std::collections::BTreeSet::new();
    for (reference, relative) in learner_run_execution_references(attempt) {
        let run = relative
            .strip_suffix("/execution.json")
            .and_then(learner_invocation_number)
            .context("invalid legacy Learner invocation reference")?;
        let record = read_learner_execution(project_root, &reference.path, owner)?;
        let start = ExecutionTime::parse_from_rfc3339(&record.started_at)?;
        let end = settlement_time(&record)?;
        anyhow::ensure!(
            record.state == crate::execution::ExecutionState::Settled
                && start <= end
                && record
                    .launch_generation
                    .as_ref()
                    .is_some_and(|generation| generations.insert(generation.clone()))
                && records
                    .insert(run, (reference, record, start, end))
                    .is_none(),
            "legacy headless Learner has ambiguous settled execution"
        );
    }
    let (&run, (reference, record, launched, lower)) = records
        .iter()
        .rev()
        .find(|(_, (_, record, _, _))| record.leader_pid > 0)
        .context("legacy headless Learner did not settle a child invocation")?;
    let upper = records
        .iter()
        .filter(|(number, (_, record, start, end))| {
            **number > run && record.leader_pid == 0 && *start <= *lower && *lower < *end
        })
        .map(|(_, (_, _, _, end))| *end)
        .min()
        .context(
            "legacy headless Learner has no settled repair reservation to bound publication",
        )?;
    verify_headless_learner_allocations(project_root, attempt, records.keys().copied())?;
    anyhow::ensure!(
        records.iter().all(|(number, (_, record, start, end))| {
            if record.leader_pid == 0 {
                start <= launched && end > lower
            } else {
                *number == run || (*number < run && end <= launched)
            }
        }),
        "legacy headless Learner execution falls outside its single retained run"
    );
    verify_headless_learner_child(project_root, reference, record, owner)?;
    Ok((run, (*lower, upper)))
}

fn verify_legacy_capture_reflog(
    workspace: &Path,
    reviewed: &str,
    successor: &str,
    lower: ExecutionTime,
    upper: ExecutionTime,
) -> Result<()> {
    anyhow::ensure!(
        lower <= upper,
        "legacy Learner publication predates child settlement"
    );
    let entries = crate::git::run_stdout(
        workspace,
        &[
            "reflog",
            "show",
            "--format=%H%x09%gs%x09%gD",
            "--date=unix",
            "HEAD",
        ],
        "read legacy Learner checkout provenance",
    )?;
    let expected_reset = format!("reset: moving to {reviewed}");
    let mut records = entries.lines().peekable();
    let mut commits = Vec::new();
    while let Some(line) = records.next() {
        let fields: Vec<_> = line.split('\t').collect();
        if let [commit, "commit: Update expertise", selector] = fields.as_slice()
            && let Some(timestamp) = selector
                .strip_prefix("HEAD@{")
                .and_then(|value| value.strip_suffix('}'))
                .and_then(|value| value.parse::<i64>().ok())
            && (lower.timestamp()..=upper.timestamp()).contains(&timestamp)
            && records.peek().is_some_and(|previous| {
                let mut previous = previous.split('\t');
                previous.next() == Some(reviewed)
                    && previous.next() == Some(expected_reset.as_str())
            })
        {
            commits.push(*commit);
        }
    }
    anyhow::ensure!(
        commits == [successor],
        "legacy Learner reflog does not identify the exact successor within settled execution"
    );
    Ok(())
}

struct RunBatch {
    last_start: ExecutionTime,
    first_settlement: ExecutionTime,
    last_settlement: ExecutionTime,
}

/// Map reserved invocation numbers to their logical Learning runs.
fn group_learner_reservations(
    reservations: std::collections::BTreeMap<u64, (ExecutionTime, ExecutionTime)>,
    runs: u32,
) -> Result<(Vec<RunBatch>, std::collections::BTreeMap<u64, usize>)> {
    // Fluent reserves the initial invocation and all repair slots before any
    // launch, and settles every slot before releasing the Learner lease. A
    // batch therefore shares an overlap, and successive batches are disjoint.
    // Counting slots would let unused repairs stand in for a missing later run.
    let mut batches: Vec<RunBatch> = Vec::new();
    let mut invocation_batches = std::collections::BTreeMap::new();
    for (number, (started, settled)) in reservations {
        if let Some(batch) = batches.last_mut()
            && started <= batch.last_settlement
        {
            anyhow::ensure!(
                started >= batch.last_start && started < batch.first_settlement,
                "Learner retry has ambiguous logical run execution history"
            );
            batch.last_start = started;
            batch.first_settlement = batch.first_settlement.min(settled);
            batch.last_settlement = batch.last_settlement.max(settled);
        } else {
            batches.push(RunBatch {
                last_start: started,
                first_settlement: settled,
                last_settlement: settled,
            });
        }
        invocation_batches.insert(number, batches.len());
    }
    anyhow::ensure!(
        batches.len() == runs as usize,
        "Learner retry execution history does not match the logical run count"
    );
    Ok((batches, invocation_batches))
}

fn inspect_retained_headless_invocation(
    project_root: &Path,
    attempt: &Attempt,
    owner: &crate::execution::AttemptExecutionOwner,
    logical_runs: u32,
) -> Result<u64> {
    let mut runs = std::collections::BTreeMap::new();
    let mut predecessor = std::collections::BTreeMap::new();
    let mut windows = std::collections::BTreeMap::new();
    let mut generations = std::collections::BTreeSet::new();
    for (reference, relative) in learner_run_execution_references(attempt) {
        let run = relative
            .strip_suffix("/execution.json")
            .and_then(learner_invocation_number)
            .context("retained Learner has an invalid execution reference")?;
        let execution = read_learner_execution(project_root, &reference.path, owner)?;
        let started = ExecutionTime::parse_from_rfc3339(&execution.started_at)?;
        let settled = settlement_time(&execution)?;
        anyhow::ensure!(
            started <= settled
                && execution
                    .launch_generation
                    .as_ref()
                    .is_some_and(|generation| generations.insert(generation.clone())),
            "retained Learner invocation has invalid or duplicate execution history"
        );
        if let Some(reserved) =
            crate::recovery_contracts::learner::headless_reserved_at(attempt, &reference.path)?
        {
            let reserved = ExecutionTime::parse_from_rfc3339(reserved)?;
            anyhow::ensure!(
                reserved <= started
                    && reserved < settled
                    && windows.insert(run, (reserved, settled)).is_none(),
                "retained Learner invocation has invalid or duplicate reservation history"
            );
            runs.insert(run, (reference, execution));
        } else {
            anyhow::ensure!(
                predecessor
                    .insert(run, (reference, execution, started, settled))
                    .is_none(),
                "predecessor Learner has duplicate execution history"
            );
        }
    }
    let (first, (first_reserved, _)) = windows
        .first_key_value()
        .context("latest headless Learner run has no host-recorded reservation")?;
    anyhow::ensure!(
        runs.len()
            == attempt
                .artifacts
                .iter()
                .filter(
                    |artifact| crate::recovery_contracts::learner::is_headless_reservation(
                        artifact
                    )
                )
                .count(),
        "retained headless Learner has incomplete reservation history"
    );

    // Earlier releases replaced the reservation timestamp when a child started.
    // Admit a single settled predecessor run as history only when its complete
    // prefix is disjoint from the newer reservation windows.
    let reserved_runs = if let Some((_, (_, first_execution, ..))) = predecessor.first_key_value() {
        verify_headless_learner_allocations(
            project_root,
            attempt,
            predecessor.keys().chain(runs.keys()).copied(),
        )?;
        let mut first_child = None;
        let mut last_child = None;
        let mut last_unused_start = None;
        let mut first_unused_settlement = None;
        for (run, (reference, record, started, settled)) in &predecessor {
            anyhow::ensure!(
                run < first
                    && settled < first_reserved
                    && record.owner_pid == first_execution.owner_pid
                    && record.state == crate::execution::ExecutionState::Settled,
                "predecessor Learner history is not a disjoint settled prefix"
            );
            if record.leader_pid > 0 {
                anyhow::ensure!(
                    last_child.is_none_or(|previous| previous <= *started),
                    "predecessor Learner children overlap"
                );
                verify_headless_learner_child(project_root, reference, record, owner)?;
                first_child.get_or_insert(*started);
                last_child = Some(*settled);
            } else {
                anyhow::ensure!(
                    record.process_group_id == 0,
                    "invalid unused predecessor reservation"
                );
                last_unused_start = Some(
                    last_unused_start.map_or(*started, |time: ExecutionTime| time.max(*started)),
                );
                first_unused_settlement = Some(
                    first_unused_settlement
                        .map_or(*settled, |time: ExecutionTime| time.min(*settled)),
                );
            }
        }
        if let (Some(start), Some(end)) = (last_unused_start, first_unused_settlement) {
            anyhow::ensure!(
                start < end
                    && first_child.is_none_or(|first| start <= first)
                    && last_child.is_none_or(|last| last <= end),
                "predecessor Learner reservations do not describe one logical run"
            );
        }
        logical_runs
            .checked_sub(1)
            .context("predecessor Learner has no logical run")?
    } else {
        logical_runs
    };

    let (_, batches) = group_learner_reservations(windows, reserved_runs)?;
    let (run, (reference, execution)) = runs
        .iter()
        .rev()
        .find(|(run, (_, execution))| {
            batches.get(run) == Some(&(reserved_runs as usize)) && execution.leader_pid > 0
        })
        .context("latest headless Learner run has no settled child invocation")?;
    verify_headless_learner_child(project_root, reference, execution, owner)?;
    Ok(*run)
}

fn verify_headless_learner_child(
    project_root: &Path,
    reference: &ArtifactRef,
    execution: &crate::execution::ExecutionRecord,
    owner: &crate::execution::AttemptExecutionOwner,
) -> Result<()> {
    let receipt_dir = reference.path.strip_suffix("execution.json").unwrap();
    let receipt_path = format!("{receipt_dir}execution-receipt");
    let (_, receipt) =
        crate::managed_artifact::bound_recovery_artifact(project_root, &receipt_path)
            .with_context(|| format!("read retained Learner child receipt {receipt_path}"))?;
    crate::execution::verify_settled_child(execution, &receipt, owner)
        .with_context(|| format!("verify retained Learner child receipt {receipt_path}"))
}

/// Recover the original tested identity for a typed capture publication failure.
pub(crate) fn learner_retry_proof_attempt<'a>(
    project_root: &Path,
    item: &WorkItem,
    attempt: &'a Attempt,
) -> Result<Cow<'a, Attempt>> {
    if !attempt.learning.as_ref().is_some_and(|learning| {
        learning.is_failed()
            && learning.is_relaunchable()
            && learning.failure_stage == Some(LearningFailureStage::HandoffPublication)
    }) {
        return Ok(Cow::Borrowed(attempt));
    }
    learner_candidate_proof_attempt(project_root, item, attempt, None)
}

fn learner_candidate_proof_attempt<'a>(
    project_root: &Path,
    item: &WorkItem,
    attempt: &'a Attempt,
    landing_origin: Option<&str>,
) -> Result<Cow<'a, Attempt>> {
    if !item.learner_mode.is_capture()
        || attempt.terminal_mode != crate::work_model::TerminalMode::Native
        || !attempt
            .tasks
            .iter()
            .any(|task| task.kind == TaskKind::Learn)
    {
        return Ok(Cow::Borrowed(attempt));
    }
    let writer_index = attempt
        .latest_materialized_write_index()
        .context("Learner retry has no materialized Writer")?;
    let output = attempt.tasks[writer_index]
        .output
        .as_ref()
        .context("Learner retry Writer has no candidate output")?;
    let (tester_index, tester) = attempt
        .tasks
        .iter()
        .enumerate()
        .skip(writer_index + 1)
        .rfind(|(_, task)| {
            task.kind == TaskKind::Tester
                && task.status == TaskStatus::Complete
                && !task.is_failed_command_recheck()
        })
        .context("Learner retry has no completed canonical Tester after the Writer")?;
    let tested = &tester
        .review_context
        .as_ref()
        .context("Learner retry Tester has no candidate context")?
        .candidate_commit;
    let learned = landing_origin.unwrap_or(&output.commit);
    if tested == learned && landing_origin.is_none() {
        return Ok(Cow::Borrowed(attempt));
    }

    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &output.workspace_path,
        "Learner publication recovery workspace",
    )?;
    let tester_results = format!(
        "{}/tester-results.json",
        work_artifact_path(&item.id, &attempt.id, &tester.id)
    );
    let run_root = crate::learner::handoff_dir_rel(&item.id, &attempt.id);
    let task_prefix = format!("{}-learn-", attempt.id);
    let mut successor = learned.to_owned();
    // Every accepted transition comes from the matching completed invocation.
    // A later publication retry can leave the same commit or add another
    // expertise-only successor, so follow the recorded gates back to the Tester.
    for task in attempt.tasks[tester_index + 1..]
        .iter()
        .rev()
        .filter(|task| task.kind == TaskKind::Learn && task.status == TaskStatus::Complete)
    {
        let run = task
            .id
            .strip_prefix(&task_prefix)
            .filter(|name| learner_invocation_number(name).is_some())
            .context("Learner candidate gate has no matching invocation")?;
        let relative_gate = format!(
            "{run_root}/runs/{run}/{}",
            crate::candidate_gate::CANDIDATE_GATE_FILE
        );
        let (binding, bytes) =
            crate::managed_artifact::bound_recovery_artifact(project_root, &relative_gate)
                .context("read retained Learner candidate gate")?;
        let gate =
            crate::candidate_gate::decode_candidate_gate(&bytes).map_err(anyhow::Error::msg)?;
        crate::candidate_gate::validate_retained_learner_gate(&gate)?;
        anyhow::ensure!(
            gate.candidate_commit == successor,
            "Learner candidate gate names a different successor"
        );
        anyhow::ensure!(
            gate.tester_results_path.as_deref() == Some(tester_results.as_str()),
            "Learner candidate gate names different Tester evidence"
        );
        if gate.base_commit != successor {
            verify_expertise_successor(&workspace, &gate.base_commit, &successor)?;
        }
        // A capture that neither changed the candidate nor reused an earlier
        // Tester identity does not record a gate digest.
        if tested != learned
            || attempt.artifacts.iter().any(|artifact| {
                artifact.path == binding.path
                    && crate::candidate_gate::is_learner_gate_binding(artifact)
            })
        {
            crate::candidate_gate::verify_retained_learner_gate_binding(
                &attempt.artifacts,
                &binding,
            )?;
        }
        successor = gate.base_commit;
        if successor == *tested {
            break;
        }
    }
    anyhow::ensure!(
        successor == *tested,
        "Learner candidate gates do not lead back to the tested Writer"
    );
    if tested == learned && *tested == output.commit {
        return Ok(Cow::Borrowed(attempt));
    }
    // A published landing rebase can also move the saved canonicalization
    // pointers. The retained gates already proved the original transition.
    if learned == output.commit
        && let Some(transition) = &output.learner_canonicalization
    {
        anyhow::ensure!(
            transition.from_commit == *tested && transition.to_commit == output.commit,
            "Learner canonicalization disagrees with the retained candidate gates"
        );
    }
    // Assess only the original proof against its original Git identity.
    // The caller retains the real Writer, Tasks and pending candidate.
    let mut proof = attempt.clone();
    let output = proof.tasks[writer_index].output.as_mut().unwrap();
    output.commit = successor;
    output.learner_canonicalization = None;
    Ok(Cow::Owned(proof))
}

/// Prove that a completed native Learner superseded the failed invocations
/// before a failed landing retries the same candidate.
pub(crate) fn inspect_succeeded_learner_history(
    project_root: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    candidate: &MergeCandidate,
    learned_commit: &str,
) -> Result<()> {
    let learning = attempt
        .learning
        .as_ref()
        .filter(|learning| learning.is_succeeded())
        .context("failed Learn Tasks require succeeded Learning")?;
    let reference = learning
        .handoff
        .as_ref()
        .context("succeeded Learning has no handoff")?;
    anyhow::ensure!(
        reference.path == crate::learner::handoff_path_rel(&item.id, &attempt.id),
        "succeeded Learning does not reference its managed handoff"
    );
    crate::managed_artifact::validate_managed_file_path(project_root, &reference.path)?;
    let handoff = crate::learner::load_verified_handoff(project_root, reference)?;
    anyhow::ensure!(
        handoff.schema_version == crate::follow_up::LearnerHandoffV1::SCHEMA_VERSION
            && handoff.source_work_item_id == item.id
            && handoff.source_attempt_id == attempt.id
            && handoff.source_merge_candidate_id.as_deref() == Some(candidate.id.as_str()),
        "Learner handoff does not match the landing candidate"
    );
    let proof = learner_candidate_proof_attempt(project_root, item, attempt, Some(learned_commit))?;
    inspect_native_learner_history(project_root, attempt, &proof, learning, false)?;
    if let Cow::Owned(proof) = proof
        && proof
            .latest_materialized_write_index()
            .and_then(|index| proof.tasks[index].output.as_ref())
            .is_some_and(|output| output.commit != learned_commit)
    {
        let canonical = crate::recovery_contracts::assess_canonical_checks(project_root, &proof)
            .context("validate retained canonical Tester evidence")?;
        anyhow::ensure!(
            canonical.is_satisfied(),
            "Learner candidate has unresolved canonical Tester checks"
        );
        crate::candidate_gate::verify_learner_tester_binding(
            &attempt.artifacts,
            canonical.tester_evidence().0,
        )?;
    }
    Ok(())
}

/// Associate native Learn Tasks with the logical runs that reserved them.
fn inspect_native_learner_history(
    project_root: &Path,
    attempt: &Attempt,
    proof: &Attempt,
    learning: &AttemptLearning,
    recovering_capture: bool,
) -> Result<Option<ArtifactRef>> {
    let runs = learning.runs;
    let interrupted = learning.is_in_progress();
    let succeeded = learning.is_succeeded();
    // Handoff publication occurs after Fluent accepts the learner result and
    // completes its native Task. Only the host's typed failure can match that
    // status; an unexplained Complete Task cannot authorize another run.
    let expected_latest_status = if succeeded
        || recovering_capture
        || learning.failure_stage == Some(LearningFailureStage::HandoffPublication)
    {
        TaskStatus::Complete
    } else {
        TaskStatus::Failed
    };
    attempt.validate(&attempt.work_item_id)?;
    let writer_index = attempt
        .latest_materialized_write_index()
        .context("Learner retry has no materialized Writer")?;
    let candidate_commit = &proof.tasks[writer_index]
        .output
        .as_ref()
        .context("Learner retry Writer has no candidate output")?
        .commit;
    let tester_index = attempt
        .tasks
        .iter()
        .enumerate()
        .skip(writer_index + 1)
        .rfind(|(_, task)| {
            task.kind == TaskKind::Tester
                && task.status == TaskStatus::Complete
                && !task.is_failed_command_recheck()
                && task
                    .review_context
                    .as_ref()
                    .is_some_and(|context| context.candidate_commit == *candidate_commit)
        })
        .map(|(index, _)| index)
        .context("Learner retry has no completed canonical Tester after the Writer")?;
    anyhow::ensure!(
        attempt.terminal_mode == crate::work_model::TerminalMode::Native && runs > 0,
        "Learner retry Tasks do not match native Learning history"
    );
    let owner = crate::execution::AttemptExecutionOwner {
        project_root: project_root.to_path_buf(),
        work_item_id: attempt.work_item_id.clone(),
        attempt_id: attempt.id.clone(),
    };
    let mut reservations = std::collections::BTreeMap::new();
    for (reference, relative) in learner_run_execution_references(attempt) {
        let number = relative
            .strip_suffix("/execution.json")
            .and_then(learner_invocation_number)
            .context("Learner retry has an invalid run execution reference")?;
        let path =
            crate::managed_artifact::validate_managed_file_path(project_root, &reference.path)?;
        let record = crate::execution::verify_settled(&path, &owner)?;
        let started = chrono::DateTime::parse_from_rfc3339(&record.started_at)?;
        let settled = chrono::DateTime::parse_from_rfc3339(
            record
                .settled_at
                .as_deref()
                .context("Learner execution has no settlement time")?,
        )?;
        anyhow::ensure!(
            started < settled && reservations.insert(number, (started, settled)).is_none(),
            "Learner retry has invalid or duplicate run execution history"
        );
    }

    let (batches, invocation_batches) = group_learner_reservations(reservations, runs)?;

    let latest_learner = attempt
        .tasks
        .iter()
        .rposition(|task| task.kind == TaskKind::Learn);
    let mut settled_interruption = None;
    let mut matched_latest = false;
    let mut last_invocation = 0;
    for (index, task) in attempt.tasks.iter().enumerate() {
        // Landing owns Rebase settlement and has its own retry rules.
        if succeeded && task.kind == TaskKind::Rebase {
            continue;
        }
        if task.kind != TaskKind::Learn || (!succeeded && task.status == TaskStatus::Superseded) {
            anyhow::ensure!(
                matches!(task.status, TaskStatus::Complete | TaskStatus::Superseded),
                "Attempt {:?} still has an active or incomplete Task {:?}",
                attempt.id,
                task.id
            );
            continue;
        }
        let area = work_artifact_path(&attempt.work_item_id, &attempt.id, &task.id);
        let number = task
            .id
            .strip_prefix(&format!("{}-learn-", attempt.id))
            .and_then(learner_invocation_number)
            .context("Learn Task has an invalid invocation identity")?;
        let batch = *invocation_batches
            .get(&number)
            .with_context(|| format!("Learn Task {:?} has no matching run execution", task.id))?;
        let task_started = chrono::DateTime::parse_from_rfc3339(
            task.started_at
                .as_deref()
                .context("Learn Task has no start time")?,
        )?;
        let latest = batch == runs as usize && latest_learner == Some(index);
        let window = &batches[batch - 1];
        let native_record = ArtifactRef {
            producer_id: "learner-settled-interruption".into(),
            path: format!("{area}/execution.json"),
        };
        let interrupted_task = interrupted && latest && task.status == TaskStatus::Executing;
        // A replacement reservation records its predecessor's proven
        // settlement. Revalidate that execution on every subsequent retry.
        let retained_interruption = task.status == TaskStatus::Executing
            && batch < runs as usize
            && attempt.artifacts.contains(&native_record);
        anyhow::ensure!(
            index > tester_index
                && number > last_invocation
                && task_started >= window.last_start
                && task_started < window.first_settlement
                && (interrupted_task
                    || retained_interruption
                    || (matches!(task.status, TaskStatus::Complete | TaskStatus::Failed)
                        && task.completed_at.is_some()))
                && task.role == "learner"
                && task.workspace_access.reads.is_empty()
                && task.workspace_access.writes.is_empty()
                && task
                    .artifact_area
                    .as_ref()
                    .is_some_and(|record| record.path == area),
            "Learner retry Task {:?} does not match a settled Learning invocation",
            task.id
        );
        last_invocation = number;
        matched_latest = latest && task.status == expected_latest_status;
        let lock = crate::lease::task_lock_path(project_root, &attempt.work_item_id, &task.id);
        anyhow::ensure!(
            !crate::lease::is_leased(&lock),
            "Learn Task {:?} has a live owner",
            task.id
        );
        let path =
            crate::managed_artifact::validate_managed_file_path(project_root, &native_record.path)
                .with_context(|| {
                    format!("read settled native execution for Learn Task {:?}", task.id)
                })?;
        let execution = crate::execution::verify_settled(&path, &owner)?;
        crate::terminal_sessions::verify_retired_execution(
            &owner, &task.id, &task.role, &path, &execution,
        )?;
        if (succeeded || recovering_capture) && latest {
            let receipt = fs::read(path.with_file_name("execution-receipt"))
                .context("read successful Learn Task child receipt")?;
            crate::execution::verify_settled_child(&execution, &receipt, &owner)
                .context("verify successful Learn Task execution")?;
        }
        let native_started = chrono::DateTime::parse_from_rfc3339(&execution.started_at)?;
        let native_settled = chrono::DateTime::parse_from_rfc3339(
            execution
                .settled_at
                .as_deref()
                .context("Native Learner execution has no settlement time")?,
        )?;
        let task_completed = task
            .completed_at
            .as_deref()
            .map(chrono::DateTime::parse_from_rfc3339)
            .transpose()?;
        anyhow::ensure!(
            native_started >= task_started
                && native_started <= native_settled
                && native_settled <= window.last_settlement
                && task_completed.is_none_or(|completed| native_settled <= completed),
            "Native execution does not match Learn Task {:?}",
            task.id
        );
        if interrupted_task {
            settled_interruption = Some(native_record);
        }
    }
    if succeeded || recovering_capture {
        anyhow::ensure!(
            matched_latest || (recovering_capture && settled_interruption.is_some()),
            "Learner capture requires a settled Learn Task from the latest logical run"
        );
    } else if !interrupted && !matched_latest {
        if expected_latest_status == TaskStatus::Complete {
            anyhow::bail!(
                "Learner retry requires a completed Learn Task for the latest handoff publication failure"
            );
        }
        anyhow::bail!("Learner retry requires a failed Learn Task from the latest logical run");
    }
    if !succeeded {
        validate_superseded_learner_history(Some(project_root), attempt, &attempt.work_item_id)?;
    }
    Ok(settled_interruption)
}

/// A completed Attempt may retain superseded Tasks from supported recovery.
/// Validate the Work-model structure before treating that history as terminal.
pub(crate) fn inspect_learner_terminal_history(
    project_root: Option<&Path>,
    attempt: &Attempt,
    work_item_id: &str,
) -> Result<()> {
    attempt.validate(work_item_id)?;
    if attempt
        .tasks
        .iter()
        .any(|task| !matches!(task.status, TaskStatus::Complete | TaskStatus::Superseded))
    {
        anyhow::bail!(
            "Attempt {:?} still has an active or incomplete Task",
            attempt.id
        );
    }
    validate_superseded_learner_history(project_root, attempt, work_item_id)
}

fn validate_superseded_learner_history(
    project_root: Option<&Path>,
    attempt: &Attempt,
    work_item_id: &str,
) -> Result<()> {
    if attempt
        .tasks
        .iter()
        .any(|task| task.status == TaskStatus::Superseded)
    {
        let project_root = project_root.ok_or_else(|| {
            anyhow::anyhow!("Superseded Task history requires its recovery authority")
        })?;
        let retired = verification_retirement::terminal_tasks(project_root, attempt)?;
        crate::recovery_contracts::writer_completion::validate_terminal_superseded_history(
            project_root,
            attempt,
            work_item_id,
            retired,
        )?;
    }
    Ok(())
}

/// Verify that an uncertain review pause still points at one clean candidate and
/// readable latest verdicts. Callers may reopen only the returned roles.
pub(crate) fn inspect_uncertain_review_recovery(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
) -> Result<UncertainReviewRecovery> {
    let attempt = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
        .ok_or_else(|| anyhow::anyhow!("Attempt {attempt_id:?} not found"))?;
    attempt.ensure_resume_ready()?;
    if !attempt.is_uncertain_review_pause() {
        anyhow::bail!("Attempt {attempt_id:?} is not paused on uncertain reviews");
    }
    if item
        .merge_candidates
        .iter()
        .any(|candidate| candidate.attempt_id == attempt_id)
    {
        anyhow::bail!("uncertain-review recovery cannot reopen an existing Merge Candidate");
    }

    let write_index = attempt
        .tasks
        .iter()
        .rposition(|task| task.kind == TaskKind::Write && task.status == TaskStatus::Complete)
        .ok_or_else(|| anyhow::anyhow!("uncertain-review pause has no completed Writer Task"))?;
    let writer = &attempt.tasks[write_index];
    let output = writer
        .output
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("uncertain-review Writer has no candidate output"))?;
    let workspace = resolve_managed_sibling_workspace_path(
        project_root,
        &output.workspace_path,
        "uncertain-review candidate workspace",
    )?;
    let head = crate::git::run_stdout(
        &workspace,
        &["rev-parse", "HEAD"],
        "resolve uncertain-review candidate HEAD",
    )?;
    if head != output.commit {
        anyhow::bail!(
            "uncertain-review candidate HEAD no longer matches {}",
            output.commit
        );
    }
    let status = crate::git::run_stdout(
        &workspace,
        &["status", "--porcelain", "--untracked-files=all", "--", "."],
        "check uncertain-review candidate cleanliness",
    )?;
    if !status.is_empty() {
        anyhow::bail!("uncertain-review candidate workspace is dirty");
    }

    let mut latest: Vec<(String, &crate::work_model::Task)> = Vec::new();
    for task in attempt.tasks[write_index + 1..].iter().filter(|task| {
        task.kind == TaskKind::Review
            && task.status == TaskStatus::Complete
            && crate::review::REVIEWERS.contains(&task.role.as_str())
    }) {
        if let Some((_, prior)) = latest.iter_mut().find(|(role, _)| role == &task.role) {
            *prior = task;
        } else {
            latest.push((task.role.clone(), task));
        }
    }
    if latest.is_empty() {
        anyhow::bail!("uncertain-review pause has no completed reviewer evidence");
    }

    let mut latest_review_task_ids = Vec::new();
    let mut uncertain_roles = Vec::new();
    for (role, task) in latest {
        let context = task
            .review_context
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("review Task {:?} has no candidate context", task.id))?;
        if context.candidate_commit != output.commit
            || context.candidate_workspace_id != output.workspace_id
            || context.candidate_workspace_path != output.workspace_path
            || context.source_branch != output.source_branch
        {
            anyhow::bail!(
                "review Task {:?} does not match the current candidate",
                task.id
            );
        }
        let area = task
            .artifact_area
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("review Task {:?} has no artifact area", task.id))?;
        let artifact_dir = crate::work_task_executor::resolve_managed_artifact_area_path(
            project_root,
            &area.path,
        )?;
        let review_path = artifact_dir.join("review.md");
        let content = fs::read_to_string(&review_path)
            .with_context(|| format!("read review evidence {}", review_path.display()))?;
        match crate::review::extract_verdict(&content) {
            crate::review::Verdict::Pass => {}
            crate::review::Verdict::Uncertain => uncertain_roles.push(role),
            crate::review::Verdict::Fail => {
                anyhow::bail!("review Task {:?} now reports fail, not uncertain", task.id)
            }
        }
        latest_review_task_ids.push(task.id.clone());
    }
    if uncertain_roles.is_empty() {
        anyhow::bail!("uncertain-review pause has no uncertain latest verdict");
    }

    Ok(UncertainReviewRecovery {
        writer_task_id: writer.id.clone(),
        candidate_commit: output.commit.clone(),
        latest_review_task_ids,
        uncertain_roles,
    })
}

fn latest_tester_results_path(project_root: &Path, attempt: &Attempt) -> Option<PathBuf> {
    let start = attempt
        .tasks
        .iter()
        .rposition(|task| task.kind == TaskKind::Write)
        .map(|index| index + 1)
        .unwrap_or(0);
    attempt.tasks[start..]
        .iter()
        .rev()
        .find(|task| task.kind == TaskKind::Tester && task.status == TaskStatus::Complete)
        .and_then(|task| task.artifact_area.as_ref())
        .and_then(|area| {
            crate::work_task_executor::resolve_managed_artifact_area_path(project_root, &area.path)
                .ok()
        })
        .map(|directory| directory.join("tester-results.json"))
        .filter(|path| path.is_file())
}

/// Recognize the exact pre-final-Tester-gate failure produced by Fluent 0.1.5.
/// A generic diagnostic alone is never enough to rewrite lifecycle state.
pub(crate) fn is_legacy_learner_tester_evidence_failure(
    project_root: &Path,
    item: &WorkItem,
    attempt_id: &str,
) -> Result<bool> {
    let Some(attempt) = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
    else {
        return Ok(false);
    };
    let Some(learning) = attempt.learning.as_ref() else {
        return Ok(false);
    };
    let tester_results = latest_tester_results_path(project_root, attempt);
    if attempt.kind.is_review_only_like()
        || attempt.status != AttemptStatus::Complete
        || attempt.review_state != Some(AttemptReviewState::Passed)
        || attempt.writer_completion_contract.is_none()
        || !learning.is_failed()
        || learning.failure_kind != Some(LearningFailureKind::Generic)
        || learning.failure_stage.is_some()
        || !learning
            .last_failure
            .as_deref()
            .is_some_and(|failure| failure.contains("Learner candidate gate rejected"))
        || tester_results.is_none()
    {
        return Ok(false);
    }
    let Some(writer_output) = attempt
        .tasks
        .iter()
        .rev()
        .find(|task| task.kind == TaskKind::Write && task.status == TaskStatus::Complete)
        .and_then(|task| task.output.as_ref())
    else {
        return Ok(false);
    };
    let Some(candidate) = item
        .merge_candidates
        .iter()
        .find(|candidate| candidate.attempt_id == attempt_id)
    else {
        return Ok(false);
    };
    if candidate.merge_state.status != MergeCandidateMergeStatus::Pending
        || candidate.merge_review_state != MergeReviewState::Pending
        || candidate.candidate_commit != writer_output.commit
    {
        return Ok(false);
    }

    let runs_dir = project_root
        .join(crate::learner::handoff_dir_rel(&item.id, attempt_id))
        .join("runs");
    let entries = match fs::read_dir(&runs_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Learner run directory {}", runs_dir.display()));
        }
    };
    if learning.runs == 0 {
        return Ok(false);
    }
    for entry in entries {
        let entry = entry
            .with_context(|| format!("read a Learner run entry beneath {}", runs_dir.display()))?;
        let name = entry.file_name();
        let Some(run) = name
            .to_str()
            .and_then(|name| name.strip_prefix("run-"))
            .and_then(|run| run.parse::<u32>().ok())
        else {
            continue;
        };
        if run > learning.runs {
            let mut contents = fs::read_dir(entry.path()).with_context(|| {
                format!(
                    "inspect unrecorded Learner run directory {}",
                    entry.path().display()
                )
            })?;
            if contents.next().transpose()?.is_some() {
                return Ok(false);
            }
        }
    }
    // Capture mode may preallocate empty bounded-retry directories. The durable
    // run counter, not the highest directory name, identifies the completed run.
    // A non-empty later directory is possible newer evidence and fails closed.
    let gate_path = runs_dir
        .join(format!("run-{}", learning.runs))
        .join(crate::candidate_gate::CANDIDATE_GATE_FILE);
    if !gate_path.is_file() {
        return Ok(false);
    }
    let evidence = crate::candidate_gate::read_prior_writer_gate(&gate_path)
        .map_err(|reason| anyhow::anyhow!(reason))?;
    let missing_tester_evidence = evidence.checks.iter().filter(|check| {
        check.name == "tester-reference-evidence"
            && check.status == crate::candidate_gate::CandidateCheckStatus::Failed
            && !check.diagnostics.is_empty()
    });
    let expected_checks = [
        "candidate-identity",
        "whitespace",
        "commit-metadata",
        "behavior-references",
        "tester-reference-evidence",
        "project-check",
    ];
    let checks_are_complete = evidence.checks.len() == expected_checks.len()
        && expected_checks.iter().all(|name| {
            evidence
                .checks
                .iter()
                .filter(|check| check.name == *name)
                .count()
                == 1
        });
    let check_status = |name: &str| {
        evidence
            .checks
            .iter()
            .find(|check| check.name == name)
            .map(|check| check.status)
    };
    let statuses_match_legacy_gate = check_status("candidate-identity")
        == Some(crate::candidate_gate::CandidateCheckStatus::Passed)
        && matches!(
            check_status("whitespace"),
            Some(
                crate::candidate_gate::CandidateCheckStatus::Passed
                    | crate::candidate_gate::CandidateCheckStatus::Failed
            )
        )
        && check_status("commit-metadata")
            == Some(crate::candidate_gate::CandidateCheckStatus::Passed)
        && check_status("behavior-references")
            == Some(crate::candidate_gate::CandidateCheckStatus::Passed)
        && check_status("tester-reference-evidence")
            == Some(crate::candidate_gate::CandidateCheckStatus::Failed)
        && matches!(
            check_status("project-check"),
            Some(
                crate::candidate_gate::CandidateCheckStatus::Passed
                    | crate::candidate_gate::CandidateCheckStatus::Skipped
            )
        );
    let tester_results = tester_results.expect("checked above");
    let expected_tester_path = tester_results
        .strip_prefix(project_root)
        .unwrap_or(&tester_results)
        .to_string_lossy();
    Ok(
        evidence.schema_version == LEGACY_LEARNER_GATE_SCHEMA_VERSION
            && evidence.phase == crate::candidate_gate::CandidateGatePhase::Learner
            && evidence.disposition == crate::candidate_gate::CandidateGateDisposition::Rejected
            && evidence.base_commit == writer_output.commit
            && evidence.tester_results_path.as_deref() == Some(expected_tester_path.as_ref())
            && evidence.metadata_rewrite.is_none()
            && checks_are_complete
            && statuses_match_legacy_gate
            && missing_tester_evidence.count() == 1,
    )
}
