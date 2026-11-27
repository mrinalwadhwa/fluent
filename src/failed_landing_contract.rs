use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::work_model;

/// Select at most one accepted proof for each check in the Merge Candidate's
/// current retained failed run. Earlier completed recoveries remain history.
pub(crate) fn accepted_recoveries_for_current_context<'a>(
    project_root: &Path,
    item: &'a work_model::WorkItem,
    candidate: &work_model::MergeCandidate,
) -> Result<Vec<&'a work_model::EvidenceRecovery>> {
    if candidate.merge_state.status != work_model::MergeCandidateMergeStatus::Failed
        || candidate.merge_state.landing_intent.is_some()
    {
        return Ok(Vec::new());
    }
    // Some retryable landing failures occur before a canonical Tester run is
    // retained (for example, a settled rebase whose provenance publication
    // failed). They have no failed-run evidence context to select from.
    if [
        "merge-tester",
        "merge-tester-manifest",
        "merge-target-baseline",
    ]
    .iter()
    .any(|producer| {
        !candidate
            .merge_state
            .check_artifacts
            .iter()
            .any(|artifact| artifact.producer_id == *producer)
    }) {
        return Ok(Vec::new());
    }
    let checks = required_checks(project_root, item, &candidate.id)?;
    let attempt = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == candidate.attempt_id)
        .context("Merge Candidate Attempt is missing")?;
    Ok(checks
        .iter()
        .filter_map(|check| {
            attempt.evidence_recoveries.iter().rev().find(|recovery| {
                recovery.state == work_model::EvidenceRecoveryState::Complete
                    && recovery.required_check.as_ref() == Some(check)
            })
        })
        .collect())
}

/// Reconstruct host-recoverable checks from one exact retained failed landing.
/// This lifecycle contract is shared by attachment, targeted review settlement,
/// and landing consumption; none of those callers owns the authority.
pub(crate) fn required_checks(
    project_root: &Path,
    item: &work_model::WorkItem,
    merge_candidate_id: &str,
) -> Result<Vec<work_model::RequiredCheck>> {
    let candidate = item
        .merge_candidates
        .iter()
        .find(|candidate| candidate.id == merge_candidate_id)
        .context("Merge Candidate is missing")?;
    anyhow::ensure!(
        candidate.merge_state.status == work_model::MergeCandidateMergeStatus::Failed
            && candidate.merge_state.merged_commit.is_none()
            && candidate.merge_state.landing_intent.is_none(),
        "Merge Candidate does not retain a failed, unapplied landing"
    );
    let attempt = item
        .attempts
        .iter()
        .find(|attempt| attempt.id == candidate.attempt_id)
        .context("Merge Candidate Attempt is missing")?;
    attempt.ensure_not_canceled()?;
    anyhow::ensure!(
        attempt.review_state == Some(work_model::AttemptReviewState::Passed)
            && attempt
                .learning
                .as_ref()
                .is_some_and(|learning| learning.is_succeeded()),
        "failed landing no longer has its ordinary review and Learning gates"
    );
    crate::recovery_contracts::review_coverage::ensure_landing_review_bindings(
        project_root,
        item,
        candidate,
    )?;

    let unique = |producer: &str| -> Result<&work_model::ArtifactRef> {
        let mut matches = candidate
            .merge_state
            .check_artifacts
            .iter()
            .filter(|artifact| artifact.producer_id == producer);
        let artifact = matches
            .next()
            .with_context(|| format!("{producer} artifact is missing"))?;
        anyhow::ensure!(matches.next().is_none(), "{producer} artifact is ambiguous");
        Ok(artifact)
    };
    let results_artifact = unique("merge-tester")?;
    let manifest_artifact = unique("merge-tester-manifest")?;
    let baseline_artifact = unique("merge-target-baseline")?;
    let expected_prefix = format!(
        "{}/{}/{}/{}/merge/verification-",
        work_model::WORK_ARTIFACTS_DIR,
        item.id,
        attempt.id,
        candidate.id
    );
    let verification = results_artifact
        .path
        .strip_prefix(&expected_prefix)
        .and_then(|path| path.strip_suffix("/tester/tester-results.json"))
        .filter(|part| !part.is_empty() && !part.contains('/'))
        .context("merge Tester artifact is not in the candidate's retained verification run")?;
    anyhow::ensure!(
        manifest_artifact.path
            == format!("{expected_prefix}{verification}/tester/canonical-run.json")
            && baseline_artifact.path
                == format!("{expected_prefix}{verification}/target-baseline/tester-results.json"),
        "failed landing artifacts do not describe one exact retained run"
    );
    let (results_ref, results_bytes) = crate::verification_assessment::bound_recovery_artifact(
        project_root,
        &results_artifact.path,
    )?;
    let (manifest_ref, manifest_bytes) = crate::verification_assessment::bound_recovery_artifact(
        project_root,
        &manifest_artifact.path,
    )?;
    let (_, baseline_bytes) = crate::verification_assessment::bound_recovery_artifact(
        project_root,
        &baseline_artifact.path,
    )?;
    let results: crate::tester::TesterResults = serde_json::from_slice(&results_bytes)?;
    let manifest: crate::tester::CanonicalRunManifest = serde_json::from_slice(&manifest_bytes)?;
    let baseline: crate::tester::TesterResults = serde_json::from_slice(&baseline_bytes)?;
    anyhow::ensure!(
        results.candidate_commit.as_deref() == Some(candidate.candidate_commit.as_str())
            && results.error.is_none()
            && manifest.schema_version == 1
            && manifest.full_run
            && manifest.commands.len() == results.commands.len(),
        "failed landing does not retain a complete candidate-bound canonical run"
    );
    anyhow::ensure!(
        results.commands.iter().all(|command| command
            .process_settlement
            .as_ref()
            .is_none_or(|settlement| settlement.leaks.is_empty())),
        "failed landing has unresolved command process leaks"
    );
    anyhow::ensure!(
        results.summary.total == results.tests.len()
            && results.summary.pass
                == results
                    .tests
                    .iter()
                    .filter(|test| test.status == "pass")
                    .count()
            && results.summary.fail
                == results
                    .tests
                    .iter()
                    .filter(|test| test.status == "fail")
                    .count()
            && results.summary.skipped
                == results
                    .tests
                    .iter()
                    .filter(|test| matches!(test.status.as_str(), "skipped" | "not_run"))
                    .count(),
        "failed landing Tester summary is incomplete"
    );
    let source_workspace = work_model::resolve_managed_sibling_workspace_path(
        project_root,
        &candidate.source_workspace.path,
        "failed landing candidate workspace",
    )?;
    anyhow::ensure!(
        crate::git::run_stdout(
            &source_workspace,
            &["rev-parse", "HEAD"],
            "read failed landing candidate"
        )? == candidate.candidate_commit
            && crate::git::run_stdout(
                &source_workspace,
                &["status", "--porcelain=v1", "--untracked-files=all"],
                "check failed landing candidate cleanliness"
            )?
            .is_empty(),
        "failed landing candidate changed after Tester execution"
    );
    let repository = crate::verification_assessment::committed_object_repository(
        project_root,
        &candidate.source_workspace.path,
        &[&candidate.candidate_commit],
    )?;
    let config_bytes = crate::git::run_raw(
        &repository,
        &[
            "show",
            &format!("{}:.fluent/tester.yaml", candidate.candidate_commit),
        ],
    )?;
    let extractor_bytes = crate::git::run_raw(
        &repository,
        &[
            "show",
            &format!(
                "{}:.fluent/extract-tester-results",
                candidate.candidate_commit
            ),
        ],
    )?;
    anyhow::ensure!(
        config_bytes.status.success()
            && extractor_bytes.status.success()
            && manifest.config_digest
                == format!("sha256:{:x}", Sha256::digest(&config_bytes.stdout))
            && manifest.extractor_digest
                == format!("sha256:{:x}", Sha256::digest(&extractor_bytes.stdout)),
        "failed landing Tester configuration differs from the candidate"
    );
    let config: crate::tester::TesterConfig = serde_yaml::from_slice(&config_bytes.stdout)?;
    anyhow::ensure!(
        config.commands == manifest.commands,
        "failed landing manifest differs from the candidate Tester configuration"
    );
    let target_workspace = project_root.join(&candidate.target_workspace.path);
    let target_head = crate::git::run_stdout(
        &target_workspace,
        &["rev-parse", &candidate.target_branch],
        "read failed landing target",
    )?;
    let target_status = crate::git::run_stdout(
        &target_workspace,
        &["status", "--porcelain=v1", "--untracked-files=all"],
        "check failed landing target cleanliness",
    )?;
    let target_is_clean = target_status.lines().all(|line| {
        line.starts_with("?? ")
            && line.get(3..).is_some_and(|path| {
                path.starts_with(".fluent/work/") || path.starts_with(".fluent/build-output-locks/")
            })
    });
    anyhow::ensure!(
        baseline.error.is_none()
            && baseline.candidate_commit.as_deref() == Some(target_head.as_str())
            && baseline.commands.iter().all(|command| command
                .process_settlement
                .as_ref()
                .is_none_or(|settlement| settlement.leaks.is_empty()))
            && target_is_clean,
        "failed landing target or baseline changed"
    );

    let area = results_artifact
        .path
        .strip_suffix("/tester-results.json")
        .context("invalid merge Tester results path")?;
    let mut logs = Vec::new();
    for (index, result) in results.commands.iter().enumerate() {
        let definition = manifest
            .commands
            .get(index)
            .context("failed landing command is missing from its manifest")?;
        anyhow::ensure!(
            result.command == definition.command
                && result.test_harness == definition.test_harness
                && result.stdout_log == format!("commands/{index}-stdout.log")
                && result.stderr_log == format!("commands/{index}-stderr.log"),
            "failed landing command differs from its canonical occurrence"
        );
        for path in [&result.stdout_log, &result.stderr_log] {
            logs.push(
                crate::verification_assessment::bound_recovery_artifact(
                    project_root,
                    &format!("{area}/{path}"),
                )?
                .0,
            );
        }
    }
    manifest
        .commands
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            results
                .commands
                .get(*index)
                .is_some_and(|result| result.exit_code != 0)
        })
        .map(|(index, definition)| {
            anyhow::ensure!(
                definition.permissions.is_empty(),
                "host evidence cannot replace a command with protected permissions"
            );
            let applicability = match manifest.applicability.get(index) {
                Some(binding) => binding.clone(),
                None if definition.applicability.is_default() => Default::default(),
                None => anyhow::bail!("failed landing applicability binding is missing"),
            };
            anyhow::ensure!(
                applicability.definition == definition.applicability
                    && crate::check_applicability::resolve_check_applicability(
                        &source_workspace,
                        &definition.applicability,
                    )? == applicability,
                "failed landing check applicability changed"
            );
            Ok(work_model::RequiredCheck {
                applicability,
                id: format!(
                    "landing:{}:{}:{index}",
                    candidate.id,
                    manifest
                        .config_digest
                        .strip_prefix("sha256:")
                        .context("invalid Tester configuration digest")?
                ),
                work_item_id: item.id.clone(),
                attempt_id: attempt.id.clone(),
                candidate_commit: candidate.candidate_commit.clone(),
                command: definition.command.clone(),
                working_directory: ".".into(),
                source: work_model::RequiredCheckSource::FailedLandingTester {
                    merge_candidate_id: candidate.id.clone(),
                    command_index: index,
                    results: results_ref.clone(),
                    manifest: manifest_ref.clone(),
                    logs: logs.clone(),
                    comparison_commit: baseline.candidate_commit.clone(),
                },
            })
        })
        .collect()
}
