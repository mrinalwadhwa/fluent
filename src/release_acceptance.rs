//! Verify an exact release candidate using retained production evidence.
use crate::work_model::{AttemptStatus, MergeCandidateMergeStatus, TaskStatus, WorkModelStore};
use crate::{git, recovery_contracts, verification_assessment};
use anyhow::{Context, Result, ensure};
use std::path::Path;

// Pin release requirements independently of candidate-controlled declarations.
const REQUIRED_HOST_CHECKS: [(&str, &str); 7] = [
    (
        "bash tests/host/check-native-codex-first-turn.sh",
        "shell-harness",
    ),
    (
        "bash tests/host/check-native-codex-display-backpressure.sh",
        "shell-harness",
    ),
    (
        "bash tests/host/check-ssh-agent-terminal.sh",
        "shell-harness",
    ),
    (
        "bash tests/host/check-node-worker-upgrade.sh",
        "shell-harness",
    ),
    (
        "bash tests/host/check-completion-repair-admission.sh",
        "shell-harness",
    ),
    (
        "bash tests/host/check-dashboard-terminal.sh",
        "cargo-nextest",
    ),
    (
        "bash tests/host/check-ssh-fullscreen-backpressure.sh",
        "shell-harness",
    ),
];

/// Read acceptance without running checks, providers, or lifecycle mutations.
pub fn verify(root: &Path, work: &str, attempt_id: &str, commit: &str) -> Result<()> {
    ensure!(
        commit.len() == 40
            && commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "release candidate must be a full lowercase commit SHA"
    );
    ensure!(
        git::run_stdout(root, &["rev-parse", "HEAD"], "resolve release HEAD")? == commit,
        "release candidate differs from current HEAD"
    );
    ensure!(
        git::run_stdout(
            root,
            &["status", "--porcelain", "--untracked-files=all"],
            "inspect release checkout"
        )?
        .is_empty(),
        "release checkout must be clean"
    );
    // Snapshot reads never migrate records or recover pending transactions.
    let item = WorkModelStore::new(root).read_work_item_snapshot(work)?;
    item.validate()?;
    let attempt = item
        .attempts
        .iter()
        .find(|a| a.id == attempt_id)
        .context("release Attempt is missing")?;
    ensure!(
        attempt.status == AttemptStatus::Complete && attempt.completed_at.is_some(),
        "release Attempt has not completed successfully"
    );
    attempt.ensure_not_canceled()?;
    ensure!(
        attempt.current_candidate_commit() == Some(commit),
        "release commit is not the exact reviewed Writer candidate"
    );
    let candidates = item
        .merge_candidates
        .iter()
        .filter(|c| c.attempt_id == attempt_id && c.candidate_commit == commit)
        .collect::<Vec<_>>();
    ensure!(
        candidates.len() == 1,
        "release requires one exact Merge Candidate"
    );
    let candidate = candidates[0];
    candidate.validate(&item)?;
    ensure!(
        candidate.ready_at.is_some()
            && matches!(
                candidate.merge_state.status,
                MergeCandidateMergeStatus::Pending | MergeCandidateMergeStatus::Merged
            ),
        "release Merge Candidate is neither ready nor landed"
    );
    if candidate.merge_state.status == MergeCandidateMergeStatus::Merged {
        ensure!(
            candidate.merge_state.merged_commit.as_deref() == Some(commit),
            "landed release commit differs from the reviewed candidate"
        );
        // Authenticate retained landing artifacts and their digest as well as
        // the stricter original full-run assessment below.
        verification_assessment::assess_landed_tester_history(
            root,
            attempt,
            candidate,
            commit,
            if candidate
                .merge_state
                .check_artifacts
                .iter()
                .any(|a| a.producer_id == "merge-tester")
            {
                verification_assessment::LandedTesterSource::MergeCandidate
            } else {
                verification_assessment::LandedTesterSource::Attempt
            },
        )?;
    }
    ensure!(
        attempt.tasks.iter().all(|task| !matches!(
            task.status,
            TaskStatus::Planned | TaskStatus::Executing | TaskStatus::NeedsUser
        )),
        "release Attempt has unsettled Tasks"
    );
    recovery_contracts::writer_completion::ensure_settled_ownership(root, attempt, None)?;
    // Task areas locate normal worker records; registered local executions
    // also include Learner runs and retries that have no separate Task.
    let mut records = attempt
        .artifacts
        .iter()
        .filter(|artifact| artifact.producer_id == "local-execution")
        .map(|artifact| artifact.path.clone())
        .collect::<std::collections::BTreeSet<_>>();
    for task in &attempt.tasks {
        if let Some(area) = &task.artifact_area {
            let path = format!("{}/execution.json", area.path);
            match std::fs::symlink_metadata(root.join(&path)) {
                Ok(_) => {
                    records.insert(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    let owner = crate::execution::AttemptExecutionOwner {
        project_root: root.canonicalize()?,
        work_item_id: work.into(),
        attempt_id: attempt_id.into(),
    };
    let prefix = format!(
        "{}/{work}/{attempt_id}/",
        crate::work_model::WORK_ARTIFACTS_DIR
    );
    for record in records {
        ensure!(
            record.starts_with(&prefix) && record.ends_with("/execution.json"),
            "execution record is outside its owning release Attempt"
        );
        let path = verification_assessment::validate_managed_file_path(root, &record)?;
        crate::usage_limit_contracts::unlocked(
            &path.with_file_name("execution-owner.lock"),
            false,
        )?;
        crate::execution::verify_settled(&path, &owner)?;
    }
    recovery_contracts::review_coverage::ensure_landing_review_bindings(root, &item, candidate)?;
    if item.learner_mode == crate::work_model::LearnerMode::NoExpertise {
        recovery_contracts::validate_completed_no_expertise_release_evidence(root, attempt)?;
    } else {
        recovery_contracts::validate_completed_downstream_evidence(root, attempt)?;
    }
    verify_host_contract(root, attempt, commit)?;
    let assessment = verification_assessment::assess_canonical_checks(root, attempt)?;
    ensure!(
        assessment.is_satisfied()
            && assessment.preexisting.is_empty()
            && assessment.reconstruction.is_none(),
        "release requires completed canonical proof for every configured command; baseline or reconstructed results cannot replace it"
    );
    let results: crate::tester::TesterResults =
        serde_json::from_slice(&std::fs::read(&assessment.results_path)?)?;
    let commands = results
        .commands
        .iter()
        .map(|c| (c.command.as_str(), c.test_harness.as_str()))
        .collect::<Vec<_>>();
    ensure!(
        results
            .tests
            .iter()
            .filter(|t| t.status == "fail")
            .all(
                |test| verification_assessment::failed_test_covered_by_accepted_command(
                    &commands,
                    &assessment.accepted,
                    test
                )
            ),
        "release has unresolved structured failures; advisory baselines do not satisfy release checks"
    );
    let handoff_ref = attempt
        .learning
        .as_ref()
        .and_then(|learning| learning.handoff.as_ref())
        .context("release Learning handoff is missing")?;
    verification_assessment::validate_managed_file_path(root, &handoff_ref.path)?;
    let handoff = crate::learner::load_verified_handoff(root, handoff_ref)?;
    ensure!(
        handoff.source_work_item_id == work
            && handoff.source_attempt_id == attempt_id
            && handoff.source_merge_candidate_id.as_deref() == Some(candidate.id.as_str()),
        "release Learning handoff belongs to another candidate"
    );
    // Check the source again after reading the proof, before returning authority.
    ensure!(
        git::run_stdout(root, &["rev-parse", "HEAD"], "resolve release HEAD")? == commit
            && git::run_stdout(
                root,
                &["status", "--porcelain", "--untracked-files=all"],
                "recheck release checkout"
            )?
            .is_empty(),
        "release checkout changed during verification"
    );
    Ok(())
}

/// Require the full host contract, preserving the committed legacy Tester gates.
fn verify_host_contract(
    root: &Path,
    attempt: &crate::work_model::Attempt,
    commit: &str,
) -> Result<()> {
    use crate::work_model::{
        CompletionResponsibility, WriterCompletionRequirementKind, WriterCompletionState,
    };
    let path = ".fluent/release-host.yaml";
    let entry = git::run_stdout(
        root,
        &["ls-tree", commit, "--", path],
        "inspect release host contract",
    )?;
    if entry.is_empty() {
        // Older releases collected host proof through their canonical Tester.
        // Absence alone must never exempt a new candidate from host acceptance.
        let tester_path = ".fluent/tester.yaml";
        let tester_entry = git::run_stdout(
            root,
            &["ls-tree", commit, "--", tester_path],
            "inspect legacy release Tester",
        )?;
        ensure!(
            tester_entry.starts_with("100644 blob ") || tester_entry.starts_with("100755 blob "),
            "missing release host contract requires a regular committed legacy Tester"
        );
        let bytes = git::run_stdout(
            root,
            &["show", &format!("{commit}:{tester_path}")],
            "read legacy release Tester",
        )?;
        let tester: crate::tester::TesterConfig =
            serde_yaml::from_str(&bytes).context("parse legacy release Tester")?;
        ensure!(
            REQUIRED_HOST_CHECKS.iter().all(|(command, _)| {
                tester
                    .commands
                    .iter()
                    .any(|check| check.command == *command)
            }),
            "missing release host contract: committed Tester must contain every required host command"
        );
        return Ok(());
    }
    ensure!(
        entry.starts_with("100644 blob ") || entry.starts_with("100755 blob "),
        "release host contract must be a regular committed file"
    );
    let bytes = git::run_stdout(
        root,
        &["show", &format!("{commit}:{path}")],
        "read candidate release host contract",
    )?;
    let config: crate::tester::TesterConfig =
        serde_yaml::from_str(&bytes).context("parse release host contract")?;
    validate_host_contract(&config)?;
    let (writer, source, mut matrix) =
        recovery_contracts::owned_host_completion_matrix_at(root, attempt, Some(root))?
            .context("release host contract requires host-owned Plan rows and accepted evidence")?;
    recovery_contracts::apply_completed_plan_host_evidence(
        root,
        attempt,
        &writer,
        &source,
        &mut matrix,
    );
    let mut seen = std::collections::BTreeSet::new();
    for check in config.commands {
        ensure!(
            !check.command.trim().is_empty() && seen.insert(check.command.clone()),
            "release host contract has an empty or duplicate command"
        );
        ensure!(
            matrix.rows.iter().any(|row| {
                row.kind == WriterCompletionRequirementKind::Plan
                    && row.responsibility == Some(CompletionResponsibility::Host)
                    && row.command.as_ref().is_some_and(|command| {
                        command.command == check.command
                            && command.working_directory == "."
                            && command.applicability == check.applicability
                    })
                    && row.state == WriterCompletionState::Complete
            }),
            "release host check requires accepted exact-candidate evidence: `{}`",
            check.command
        );
    }
    Ok(())
}

/// Validate the mandatory commands before checking their accepted evidence.
fn validate_host_contract(config: &crate::tester::TesterConfig) -> Result<()> {
    ensure!(
        config.commands.len() == REQUIRED_HOST_CHECKS.len()
            && REQUIRED_HOST_CHECKS.iter().all(|(command, harness)| {
                config
                    .commands
                    .iter()
                    .filter(|check| {
                        check.command == *command
                            && check.test_harness == *harness
                            && check.reject_process_leaks
                            && check.applicability.is_default()
                    })
                    .count()
                    == 1
            }),
        "release host contract must contain every required host command with its required harness and process settlement"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_contract() -> crate::tester::TesterConfig {
        serde_yaml::from_str(include_str!("../.fluent/release-host.yaml")).unwrap()
    }

    #[test]
    fn host_contract_rejects_each_missing_command() {
        let config = host_contract();
        // Keep the fixture complete so each iteration removes a distinct check.
        assert_eq!(config.commands.len(), 7);
        for index in 0..config.commands.len() {
            let mut truncated = config.clone();
            let missing = truncated.commands.remove(index);
            let error = validate_host_contract(&truncated)
                .expect_err(&format!("missing {}", missing.command));
            assert!(
                error.to_string().contains("every required host command"),
                "missing {}: {error:#}",
                missing.command
            );
        }

        let mut altered = config;
        altered.commands[0].command = "true".into();
        assert!(validate_host_contract(&altered).is_err());
    }

    #[test]
    fn host_contract_requires_exact_command_properties() {
        let config = host_contract();
        validate_host_contract(&config).unwrap();
        for index in 0..config.commands.len() {
            let mut wrong_harness = config.clone();
            wrong_harness.commands[index].test_harness = "unknown-harness".into();
            assert!(validate_host_contract(&wrong_harness).is_err());

            let mut no_settlement = config.clone();
            no_settlement.commands[index].reject_process_leaks = false;
            assert!(validate_host_contract(&no_settlement).is_err());

            let mut conditional = config.clone();
            conditional.commands[index]
                .applicability
                .environment
                .insert("OPTIONAL".into(), "1".into());
            assert!(validate_host_contract(&conditional).is_err());
        }

        let mut duplicate = config.clone();
        duplicate.commands[0] = duplicate.commands[1].clone();
        assert!(validate_host_contract(&duplicate).is_err());

        let mut extra = config;
        extra.commands.push(extra.commands[0].clone());
        assert!(validate_host_contract(&extra).is_err());
    }
}
