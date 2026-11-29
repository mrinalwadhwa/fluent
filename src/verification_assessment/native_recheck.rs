use super::{bound_recovery_artifact, validate_check_applicability_at};
use crate::execution::{AttemptExecutionOwner, ExecutionRecord, verify_settled_child};
use crate::managed_artifact::{
    is_recheck_command_log, read_bound_tester_results, stream_command_log,
};
use crate::tester::{
    CanonicalRunManifest, CommandFailureCause, FailedCommandRecheckManifest, NativeRecheckProof,
    TesterResults,
};
use crate::verification_reference::{NativeTestIdentity, normalized_result};
use crate::work_model::{
    ArtifactRef, Attempt, BoundRecheckArtifact, EvidenceDocument, EvidenceResult, RequiredCheck,
    Task, TaskStatus, work_artifact_path,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub(super) type Credits = BTreeMap<usize, Credit>;

pub(super) struct Credit {
    pub(super) bindings: Vec<BoundRecheckArtifact>,
    pub(super) unexecuted_aliases: Vec<usize>,
}

struct ValidatedRecheck {
    output: BoundRecheckArtifact,
    results: TesterResults,
    indexes: Vec<usize>,
    bindings: Vec<BoundRecheckArtifact>,
}

pub(super) fn credits(
    project: &Path,
    attempt: &Attempt,
    canonical_task: &Task,
    canonical_manifest: &CanonicalRunManifest,
    canonical_binding: &BoundRecheckArtifact,
    canonical_results: &TesterResults,
    checks: &[RequiredCheck],
    now: DateTime<Utc>,
) -> Credits {
    let directory = NativeRecheckProof::directory(&attempt.work_item_id, &attempt.id);
    let mut registrations = attempt
        .artifacts
        .iter()
        .filter(|artifact| Path::new(&artifact.path).parent() == Some(Path::new(&directory)))
        .peekable();
    if registrations.peek().is_none() {
        return Credits::new();
    }
    let identity_occurrences: Vec<_> = (0..canonical_manifest.commands.len()).collect();
    let prior = observations(canonical_results, canonical_manifest, &identity_occurrences);
    let failures: HashMap<_, _> = prior
        .into_iter()
        .filter_map(|(key, observation)| match observation.executed {
            Some(Executed::Single {
                index,
                passed: false,
            }) => Some((key, (index, observation.unexecuted_aliases))),
            _ => None,
        })
        .collect();
    if failures.is_empty() {
        return Credits::new();
    }

    let mut accepted = Credits::new();
    let mut history = HashMap::<&str, ValidatedRecheck>::new();
    // Registry order is completion order, including when unrelated rechecks
    // were planned before the earlier execution finished.
    for registration in registrations {
        let Some(task) = attempt.tasks.iter().find(|task| {
            task.id == registration.producer_id
                && task.is_failed_command_recheck()
                && task.status == TaskStatus::Complete
        }) else {
            continue;
        };
        let Some(source_id) = task.depends_on.as_deref() else {
            continue;
        };
        let source = if source_id == canonical_task.id {
            Some((
                canonical_binding,
                canonical_results,
                identity_occurrences.as_slice(),
            ))
        } else {
            history
                .get(source_id)
                .map(|source| (&source.output, &source.results, source.indexes.as_slice()))
        };
        let Some((source_binding, source_results, source_indexes)) = source else {
            continue;
        };
        let Ok(mut run) = validate(
            project,
            attempt,
            task,
            registration,
            canonical_manifest,
            source_binding,
            source_results,
            source_indexes,
            checks,
            now,
        ) else {
            continue;
        };
        if let Some(source) = history.get(source_id) {
            for binding in &source.bindings {
                if !run.bindings.contains(binding) {
                    run.bindings.push(binding.clone());
                }
            }
        }
        for (key, observation) in observations(&run.results, canonical_manifest, &run.indexes) {
            if let Some((index, unexecuted_aliases)) = failures.get(&key) {
                match observation.executed {
                    Some(Executed::Single { passed: true, .. }) => {
                        accepted.insert(
                            *index,
                            Credit {
                                bindings: run.bindings.clone(),
                                unexecuted_aliases: unexecuted_aliases.clone(),
                            },
                        );
                    }
                    Some(executed) if executed.has_failure() => {
                        accepted.remove(index);
                    }
                    _ => {}
                }
            }
        }
        history.insert(&task.id, run);
    }
    accepted
}

fn read_registration(
    project: &Path,
    registration: &ArtifactRef,
) -> Result<(BoundRecheckArtifact, NativeRecheckProof)> {
    let (binding, bytes) = bound_recovery_artifact(project, &registration.path)?;
    let digest = binding
        .digest
        .strip_prefix("sha256:")
        .context("invalid proof digest")?;
    ensure!(
        Path::new(&registration.path)
            .file_name()
            .and_then(|name| name.to_str())
            == Some(format!("{digest}.json").as_str()),
        "native recheck proof registration differs from its bytes"
    );
    Ok((binding, serde_json::from_slice(&bytes)?))
}

/// Get a completed source recheck's recorded occurrence mapping for planning
/// the next subset. Assertion credit independently validates the full chain.
pub(crate) fn registered_indexes(
    project: &Path,
    attempt: &Attempt,
    task: &Task,
    output: &BoundRecheckArtifact,
) -> Option<Vec<usize>> {
    let directory = NativeRecheckProof::directory(&attempt.work_item_id, &attempt.id);
    let mut registrations = attempt.artifacts.iter().filter(|artifact| {
        artifact.producer_id == task.id
            && Path::new(&artifact.path).parent() == Some(Path::new(&directory))
    });
    let (_, proof) = read_registration(project, registrations.next()?).ok()?;
    if registrations.next().is_some()
        || proof.schema_version != NativeRecheckProof::SCHEMA_VERSION
        || proof.work_item_id != attempt.work_item_id
        || proof.attempt_id != attempt.id
        || proof.task_id != task.id
        || task.status != TaskStatus::Complete
        || task.started_at.as_deref() != Some(&proof.started_at)
        || task.review_context.as_ref()?.candidate_commit != proof.candidate_commit
        || !proof.artifacts.contains(output)
    {
        return None;
    }
    Some(proof.original_command_indexes)
}

fn validate(
    project: &Path,
    attempt: &Attempt,
    task: &Task,
    registration: &ArtifactRef,
    canonical: &CanonicalRunManifest,
    source_binding: &BoundRecheckArtifact,
    source_results: &TesterResults,
    source_indexes: &[usize],
    checks: &[RequiredCheck],
    now: DateTime<Utc>,
) -> Result<ValidatedRecheck> {
    let (registration_binding, proof) = read_registration(project, registration)?;
    let directory = Path::new(&registration.path).parent();
    ensure!(
        attempt
            .artifacts
            .iter()
            .filter(|other| {
                other.producer_id == task.id && Path::new(&other.path).parent() == directory
            })
            .count()
            == 1,
        "native recheck proof registration is ambiguous"
    );
    let context = task
        .review_context
        .as_ref()
        .context("missing recheck candidate")?;
    let area = work_artifact_path(&attempt.work_item_id, &attempt.id, &task.id);
    let [source] = task.input_artifacts.as_slice() else {
        anyhow::bail!("native recheck has no unique source");
    };
    let candidate = context.candidate_commit.as_str();
    ensure!(
        proof.schema_version == NativeRecheckProof::SCHEMA_VERSION
            && task
                .artifact_area
                .as_ref()
                .is_some_and(|value| value.path == area)
            && proof.work_item_id == attempt.work_item_id
            && proof.attempt_id == attempt.id
            && proof.task_id == task.id
            && task.started_at.as_deref() == Some(&proof.started_at)
            && proof.candidate_commit == candidate
            && source_results.candidate_commit.as_deref() == Some(candidate)
            && source_results.error.is_none()
            && source.path == source_binding.path
            && proof.source_results == *source_binding
            && source.producer_id == proof.source_task_id
            && task.depends_on.as_deref() == Some(&proof.source_task_id)
            && source_results.commands.len() == source_indexes.len(),
        "native recheck proof has mismatched source or execution identity"
    );

    let mut artifacts = HashMap::new();
    let mut log_digests = HashMap::new();
    let area_prefix = format!("{area}/");
    for binding in &proof.artifacts {
        let name = binding
            .path
            .strip_prefix(&area_prefix)
            .context("native recheck proof points outside its artifact area")?;
        if is_recheck_command_log(name) {
            let digest = stream_command_log(project, &binding.path, std::io::sink())?;
            ensure!(
                digest == binding.digest,
                "native recheck artifact changed: {}",
                binding.path
            );
            ensure!(
                log_digests.insert(name, digest).is_none(),
                "duplicate native recheck artifact"
            );
            continue;
        }
        let (actual, bytes) = if name == "tester-results.json" {
            read_bound_tester_results(project, &binding.path)?
        } else {
            bound_recovery_artifact(project, &binding.path)?
        };
        ensure!(
            actual == *binding,
            "native recheck artifact changed: {}",
            binding.path
        );
        ensure!(
            artifacts.insert(name, bytes).is_none(),
            "duplicate native recheck artifact"
        );
    }
    let read = |name: &str| -> Result<&[u8]> {
        artifacts
            .get(name)
            .map(Vec::as_slice)
            .with_context(|| format!("missing native recheck {name}"))
    };
    let log_digest = |name: &str| -> Result<&str> {
        log_digests
            .get(name)
            .map(String::as_str)
            .with_context(|| format!("missing native recheck {name}"))
    };
    let execution: ExecutionRecord = serde_json::from_slice(read("execution.json")?)?;
    ensure!(
        proof.extractor_child.record == execution
            && proof.extractor_child.receipt.as_bytes() == read("execution-receipt")?,
        "native recheck extractor identity differs from the retained execution"
    );
    let mapping: FailedCommandRecheckManifest =
        serde_json::from_slice(read("failed-command-recheck.json")?)?;
    let run: CanonicalRunManifest = serde_json::from_slice(read("canonical-run.json")?)?;
    let run_at = run
        .run_at
        .as_deref()
        .context("missing native recheck run time")?;
    validate_execution(project, attempt, task, &proof, run_at)?;
    let results: TesterResults = serde_json::from_slice(read("tester-results.json")?)?;
    ensure!(
        read("commands.json")? == serde_json::to_vec_pretty(&results.commands)?,
        "native recheck command results differ from the settled command records"
    );
    let failed_local = source_results
        .commands
        .iter()
        .enumerate()
        .filter_map(|(index, command)| (command.exit_code != 0).then_some(index))
        .collect::<Vec<_>>();
    let expected_indexes: Vec<_> = failed_local
        .iter()
        .map(|&index| source_indexes[index])
        .collect();
    ensure!(
        mapping.schema_version == crate::tester::FAILED_COMMAND_RECHECK_SCHEMA_VERSION
            && mapping.candidate_commit == candidate
            && mapping.source_results == source.path
            && !failed_local.is_empty()
            && mapping.failed_command_indexes == failed_local
            && proof.original_command_indexes == expected_indexes
            && results.candidate_commit.as_deref() == Some(candidate)
            && results.error.is_none()
            && run.config_digest == canonical.config_digest
            && run.extractor_digest == canonical.extractor_digest
            && run.commands.len() == expected_indexes.len()
            && run.applicability.len() == expected_indexes.len()
            && run.environment.len() == expected_indexes.len()
            && results.commands.len() == expected_indexes.len(),
        "native recheck does not match the complete configured occurrence mapping"
    );
    ensure!(
        results.tests.iter().all(|test| {
            normalized_result(test).is_ok()
                && test.command_index.is_none_or(|index| {
                    run.commands
                        .get(index)
                        .is_some_and(|command| command.test_harness == test.test_harness)
                })
        }),
        "native recheck assertion has an invalid identity or occurrence"
    );
    for (position, (&index, command)) in expected_indexes.iter().zip(&results.commands).enumerate()
    {
        let definition = &run.commands[position];
        let check = checks.get(index).context("missing configured occurrence")?;
        ensure!(
            canonical.commands.get(index) == Some(definition)
                && command.command == definition.command
                && command.test_harness == definition.test_harness
                && command.stdout_log == format!("commands/{position}-stdout.log")
                && command.stderr_log == format!("commands/{position}-stderr.log")
                && run.applicability[position] == check.applicability,
            "native recheck command, log or applicability binding changed"
        );
        log_digest(&command.stdout_log)?;
        log_digest(&command.stderr_log)?;
        ensure!(
            command.exit_code >= 0
                && !matches!(
                    command.failure_cause,
                    Some(CommandFailureCause::UnmetPrerequisite { .. })
                )
                && (!definition.reject_process_leaks || command.process_settlement.is_some())
                && command
                    .process_settlement
                    .as_ref()
                    .is_none_or(|settlement| settlement.leaks.is_empty()),
            "native recheck command did not execute and settle"
        );
        let evidence = EvidenceDocument {
            schema_version: 1,
            producer: task.id.clone(),
            check: check.command.clone(),
            working_directory: check.working_directory.clone(),
            result: EvidenceResult::Pass,
            output: String::new(),
            run_at: run_at.into(),
            environment: run.environment[position].clone(),
            comparison_commits: run.applicability[position].comparison_commits.clone(),
            native_observations: vec![],
        };
        validate_check_applicability_at(&check.applicability, &evidence, now)?;
    }
    let permission_read = |name: &str| Ok(read(name)?.to_vec());
    if run
        .commands
        .iter()
        .any(|command| !command.permissions.is_empty())
    {
        crate::tester_permissions::validate_recheck_permissions(
            candidate,
            canonical,
            &run,
            &expected_indexes,
            &results,
            permission_read,
            Some(&|name| Ok(log_digest(name)?.to_owned())),
        )?;
    } else {
        crate::tester_permissions::validate_manifest_permissions(
            candidate,
            &run,
            &results,
            permission_read,
        )?;
    }
    let output = proof
        .artifacts
        .iter()
        .find(|artifact| artifact.path == format!("{area}/tester-results.json"))
        .context("missing bound native recheck output")?
        .clone();
    ensure!(
        attempt
            .artifacts
            .iter()
            .any(|artifact| artifact.producer_id == task.id && artifact.path == output.path),
        "native recheck output was not registered"
    );
    let mut bindings = proof.artifacts;
    bindings.extend([registration_binding, source_binding.clone()]);
    Ok(ValidatedRecheck {
        output,
        results,
        indexes: expected_indexes,
        bindings,
    })
}

fn validate_execution(
    project: &Path,
    attempt: &Attempt,
    task: &Task,
    proof: &NativeRecheckProof,
    run_at: &str,
) -> Result<()> {
    let owner = AttemptExecutionOwner {
        project_root: project.canonicalize()?,
        work_item_id: attempt.work_item_id.clone(),
        attempt_id: attempt.id.clone(),
    };
    let start = DateTime::parse_from_rfc3339(&proof.started_at)?;
    let complete = DateTime::parse_from_rfc3339(
        task.completed_at
            .as_deref()
            .context("missing Task settlement")?,
    )?;
    let mut previous = DateTime::parse_from_rfc3339(run_at)?;
    ensure!(
        start <= previous,
        "native recheck run predates the reservation"
    );
    ensure!(
        proof
            .command_children
            .iter()
            .all(|child| !child.positions.is_empty())
            && proof
                .command_children
                .iter()
                .flat_map(|child| child.positions.iter().copied())
                .eq(0..proof.original_command_indexes.len()),
        "native recheck child identities do not cover the ordered command occurrences"
    );
    let mut generations = HashSet::new();
    for child in proof
        .command_children
        .iter()
        .map(|binding| &binding.child)
        .chain(std::iter::once(&proof.extractor_child))
    {
        let record = &child.record;
        verify_settled_child(record, child.receipt.as_bytes(), &owner)?;
        let launched = DateTime::parse_from_rfc3339(&record.started_at)?;
        let settled = DateTime::parse_from_rfc3339(
            record
                .settled_at
                .as_deref()
                .context("missing child settlement")?,
        )?;
        ensure!(
            previous <= launched
                && launched <= settled
                && settled <= complete
                && generations.insert(record.launch_generation.as_deref())
                && record.owner_pid == proof.extractor_child.record.owner_pid,
            "native recheck child generation falls outside its ordered Task settlement"
        );
        previous = settled;
    }
    Ok(())
}

type ObservationKey = (usize, NativeTestIdentity);

#[derive(Default)]
struct Observation {
    executed: Option<Executed>,
    unexecuted_aliases: Vec<usize>,
}

enum Executed {
    Single { index: usize, passed: bool },
    Multiple { has_failure: bool },
}

impl Executed {
    fn has_failure(&self) -> bool {
        matches!(
            self,
            Self::Single { passed: false, .. } | Self::Multiple { has_failure: true }
        )
    }
}

fn observations(
    results: &TesterResults,
    canonical: &CanonicalRunManifest,
    indexes: &[usize],
) -> HashMap<ObservationKey, Observation> {
    let mut observations = HashMap::<_, Observation>::new();
    for (index, test) in results.tests.iter().enumerate() {
        let Some(identity) = test.identity.as_ref() else {
            continue;
        };
        match identity {
            NativeTestIdentity::NamedTest { .. }
            | NativeTestIdentity::Rust {
                binary: Some(_), ..
            }
            | NativeTestIdentity::Python { path: Some(_), .. } => {}
            _ => continue,
        }
        if normalized_result(test).is_err() {
            continue;
        }
        let occurrence = if let Some(local) = test.command_index {
            indexes.get(local).copied()
        } else {
            let mut matches = canonical
                .commands
                .iter()
                .enumerate()
                .filter(|(_, command)| command.test_harness == test.test_harness);
            matches
                .next()
                .filter(|_| matches.next().is_none())
                .map(|(index, _)| index)
                .filter(|index| indexes.contains(index))
        };
        let Some(occurrence) = occurrence.filter(|&index| {
            canonical
                .commands
                .get(index)
                .is_some_and(|command| command.test_harness == test.test_harness)
        }) else {
            continue;
        };
        let observation = observations
            .entry((occurrence, identity.clone()))
            .or_default();
        match test.status.as_str() {
            "pass" | "fail" => {
                let passed = test.status == "pass";
                observation.executed = Some(match &observation.executed {
                    None => Executed::Single { index, passed },
                    Some(prior) => Executed::Multiple {
                        has_failure: prior.has_failure() || !passed,
                    },
                });
            }
            "skipped" | "not_run" => observation.unexecuted_aliases.push(index),
            _ => {}
        }
    }
    observations
}
