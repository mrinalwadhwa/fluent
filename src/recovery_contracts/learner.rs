//! Verify Learner candidate and artifact provenance without lifecycle mutation.

use super::verification_retirement;
use crate::{
    git,
    work_model::{Attempt, Task, WorkItem},
};
use anyhow::{Context, Result, bail};
use std::path::Path;

pub(crate) fn invocation_number(name: &str) -> Option<u64> {
    let number = name.strip_prefix("run-")?.parse().ok()?;
    (number > 0 && name == format!("run-{number}")).then_some(number)
}

pub(crate) fn verify_retired_correction_sources(
    project_root: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    writer: &Task,
) -> Result<()> {
    let published = item
        .transitions
        .iter()
        .filter(|transition| verification_retirement::is_retirement_transition(transition))
        .collect::<Vec<_>>();
    verification_retirement::validate_published_history(project_root, item, &published)?;
    let mut retired = verification_retirement::terminal_tasks(project_root, attempt)?;
    retired.extend(super::writer_completion::released_reservations(
        project_root,
        attempt,
    )?);
    anyhow::ensure!(
        attempt
            .corrections_bound_to(writer)
            .all(|task| retired.contains(&task.id)),
        "Learner advancement requires audited retirement of corrections bound to the Writer"
    );
    super::writer_completion::validate_terminal_superseded_history(
        project_root,
        attempt,
        &item.id,
        retired,
    )
}

/// Verify a capture transition using the original Tester identity and the
/// host-bound gates. The landing caller may supply a separately authenticated
/// pre-rebase tip after landing has advanced the current candidate pointer.
pub(crate) fn verify_historical_learner_bindings(
    project_root: &Path,
    item: &WorkItem,
    attempt: &Attempt,
    pre_rebase_tip: Option<&str>,
) -> Result<()> {
    let Some(writer_index) = attempt.latest_materialized_write_index() else {
        return Ok(());
    };
    let writer = &attempt.tasks[writer_index];
    let Some(output) = writer.output.as_ref() else {
        return Ok(());
    };
    let Some(transition) = &output.learner_canonicalization else {
        return Ok(());
    };
    if attempt.corrections_bound_to(writer).next().is_none() {
        return Ok(());
    }
    verify_retired_correction_sources(project_root, item, attempt, writer)?;
    let mut tested_attempt = attempt.clone();
    let tested_output = tested_attempt.tasks[writer_index].output.as_mut().unwrap();
    tested_output.commit.clone_from(&transition.from_commit);
    tested_output.learner_canonicalization = None;
    let canonical =
        crate::recovery_contracts::assess_canonical_checks(project_root, &tested_attempt)?;
    anyhow::ensure!(
        canonical.is_satisfied(),
        "Learner has unresolved canonical Tester checks"
    );
    let (tester, _) = canonical.tester_evidence();
    crate::candidate_gate::verify_learner_tester_binding(&attempt.artifacts, tester)?;

    let prefix = format!(
        "{}/runs/",
        crate::learner::handoff_dir_rel(&item.id, &attempt.id)
    );
    let mut gates = std::collections::BTreeMap::new();
    for artifact in attempt
        .artifacts
        .iter()
        .filter(|artifact| crate::candidate_gate::is_learner_gate_binding(artifact))
    {
        let run = artifact
            .path
            .strip_prefix(&prefix)
            .and_then(|path| path.strip_suffix("/candidate-gate.json"))
            .and_then(invocation_number)
            .context("Learner gate is outside its managed invocation")?;
        let (binding, bytes) =
            crate::managed_artifact::bound_recovery_artifact(project_root, &artifact.path)
                .with_context(|| format!("read retained Learner gate {}", artifact.path))?;
        crate::candidate_gate::verify_retained_learner_gate_binding(&attempt.artifacts, &binding)?;
        let gate =
            crate::candidate_gate::decode_candidate_gate(&bytes).map_err(anyhow::Error::msg)?;
        crate::candidate_gate::validate_retained_learner_gate(&gate)?;
        anyhow::ensure!(
            gate.tester_results_path.as_deref() == Some(tester.path.as_str())
                && gates.insert(run, gate).is_none(),
            "Learner gate changed its invocation or canonical Tester binding"
        );
    }
    let mut successor = pre_rebase_tip.unwrap_or(&transition.to_commit);
    anyhow::ensure!(
        successor != transition.from_commit,
        "Learner successor matches the reviewed Writer"
    );
    for gate in gates.values().rev() {
        anyhow::ensure!(
            gate.candidate_commit == successor,
            "Learner gate names a different historical successor"
        );
        if gate.base_commit != successor {
            let repository = crate::verification_assessment::committed_object_repository(
                project_root,
                &output.workspace_path,
                &[&gate.base_commit, successor],
            )?;
            verify_expertise_successor(&repository, &gate.base_commit, successor)?;
        }
        successor = &gate.base_commit;
    }
    anyhow::ensure!(
        successor == transition.from_commit,
        "Learner gates do not lead back to the retired corrections' reviewed Writer"
    );
    Ok(())
}

pub(crate) fn verify_expertise_successor(
    workspace: &Path,
    base: &str,
    successor: &str,
) -> Result<()> {
    verify_canonical_expertise_commit(workspace, base, successor)?;
    let paths = crate::review_invalidation::changed_paths_between(workspace, base, successor)?;
    anyhow::ensure!(
        !paths.is_empty() && paths.iter().all(|path| is_learner_path_in_bounds(path)),
        "Learner candidate gate successor changes paths outside expertise or has no expertise change"
    );
    Ok(())
}

pub(crate) fn learner_expertise_refs(
    workspace: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<crate::follow_up::ArtifactRef>> {
    // The commit is the authority for deletions; produce artifact references
    // only for the expertise blobs present in the accepted result.
    let changed = git::run_raw(workspace, &["diff", "--name-only", "-z", base, head])?;
    if !changed.status.success() {
        bail!("failed to inventory the canonical expertise commit");
    }
    let mut expertise = Vec::new();
    for raw in changed
        .stdout
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = std::str::from_utf8(raw)
            .map_err(|_| anyhow::anyhow!("canonical expertise commit contains a non-UTF-8 path"))?;
        if !is_learner_path_in_bounds(path) {
            bail!("canonical expertise commit contains out-of-bounds path {path:?}");
        }
        let blob = git::run_raw(workspace, &["rev-parse", &format!("{head}:{path}")])?;
        if !blob.status.success() {
            // A deletion: the commit records it, but there is no blob to cite.
            continue;
        }
        let digest = String::from_utf8_lossy(&blob.stdout);
        expertise.push(crate::follow_up::ArtifactRef {
            path: path.to_string(),
            digest: format!("git:{}", digest.trim()),
        });
    }
    Ok(expertise)
}

/// Verify the identity of the host-normalized expertise successor.
pub(crate) fn verify_canonical_expertise_commit(
    workspace: &Path,
    base: &str,
    head: &str,
) -> Result<()> {
    let parents = git::run_stdout(
        workspace,
        &[
            "show",
            "--no-patch",
            "--format=%P",
            "--end-of-options",
            head,
        ],
        "resolve canonical commit parents",
    )?;
    let mut parents = parents.split_whitespace();
    if parents.next() != Some(base) || parents.next().is_some() {
        bail!("canonical expertise commit must have the Learner baseline as its sole parent");
    }
    let subject = git::run_stdout(
        workspace,
        &[
            "show",
            "--no-patch",
            "--format=%s",
            "--end-of-options",
            head,
        ],
        "resolve canonical commit subject",
    )?;
    if subject != "Update expertise" {
        bail!("canonical expertise commit has an unexpected subject {subject:?}");
    }
    Ok(())
}

/// Whether an accounted Learner path is a file strictly beneath
/// `.fluent/expertise/`. The check is component-aware, not a textual prefix: it
/// rejects the directory itself, sibling prefixes such as
/// `.fluent/expertise-notes`, absolute paths, and any `.`/`..`/empty component,
/// so a lexical near-miss can never be accepted as expertise.
pub(crate) fn is_learner_path_in_bounds(path: &str) -> bool {
    let mut components = path.split('/');
    if components.next() != Some(".fluent") {
        return false;
    }
    if components.next() != Some("expertise") {
        return false;
    }
    let rest: Vec<&str> = components.collect();
    // Require at least one further component (reject the directory itself and a
    // trailing slash), and reject any empty, `.`, or `..` component.
    !rest.is_empty()
        && rest
            .iter()
            .all(|c| !c.is_empty() && *c != "." && *c != "..")
}

const DRAFT_BINDING_PREFIX: &str = "learner-submitted-draft:";

pub(crate) fn is_capture_draft_binding(artifact: &crate::work_model::ArtifactRef) -> bool {
    artifact.producer_id.starts_with(DRAFT_BINDING_PREFIX)
}

pub(crate) fn is_capture_proof_binding(artifact: &crate::work_model::ArtifactRef) -> bool {
    is_capture_draft_binding(artifact) || crate::candidate_gate::is_learner_proof_binding(artifact)
}

pub(crate) fn capture_draft_binding(
    project_root: &Path,
    run_dir: &Path,
) -> Result<crate::work_model::ArtifactRef> {
    let file = run_dir.join("submitted-draft.json");
    let relative = file
        .strip_prefix(project_root)?
        .to_str()
        .context("Learner draft snapshot path is not UTF-8")?;
    read_capture_draft_proof(project_root, relative).map(|(binding, _)| binding)
}

fn read_capture_draft_proof(
    project_root: &Path,
    relative: &str,
) -> Result<(crate::work_model::ArtifactRef, Option<Vec<u8>>)> {
    let (digest, bytes) = match std::fs::symlink_metadata(project_root.join(relative)) {
        Ok(_) => {
            let (bound, bytes) =
                crate::managed_artifact::bound_recovery_artifact(project_root, relative)
                    .context("read the settled Learner invocation's submitted draft")?;
            (bound.digest, Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ("none".to_owned(), None),
        Err(error) => return Err(error.into()),
    };
    Ok((
        crate::work_model::ArtifactRef {
            producer_id: format!("{DRAFT_BINDING_PREFIX}{digest}"),
            path: relative.into(),
        },
        bytes,
    ))
}

pub(crate) fn verified_capture_draft(
    project_root: &Path,
    attempt: &Attempt,
    run_dir: &str,
) -> Result<crate::follow_up::LearnerDraftV1> {
    let path = format!("{run_dir}/submitted-draft.json");
    let mut bindings = attempt
        .artifacts
        .iter()
        .filter(|artifact| artifact.path == path && is_capture_draft_binding(artifact));
    let recorded = bindings
        .next()
        .context("missing host-recorded Learner draft proof")?;
    let (actual, bytes) = read_capture_draft_proof(project_root, &path)?;
    anyhow::ensure!(
        bindings.next().is_none() && *recorded == actual,
        "Learner submitted draft differs from its recorded proof: {path}"
    );
    bytes
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map(|draft| draft.unwrap_or_default())
        .context("decode the authenticated Learner draft")
}

pub(crate) fn authenticate_legacy_draft(
    project_root: &Path,
    work_item_id: &str,
    attempt_id: &str,
    run_dir: &str,
) -> Result<(
    crate::follow_up::LearnerDraftV1,
    crate::work_model::ArtifactRef,
)> {
    let (binding, submitted) =
        read_capture_draft_proof(project_root, &format!("{run_dir}/submitted-draft.json"))?;
    let (_, staged) = read_capture_draft_proof(
        project_root,
        &format!("{run_dir}/staging/{}", crate::learner::DRAFT_FILE_NAME),
    )?;
    let (_, canonical) = read_capture_draft_proof(
        project_root,
        &crate::learner::draft_path_rel(work_item_id, attempt_id),
    )?;
    anyhow::ensure!(
        submitted == staged && submitted == canonical,
        "legacy Learner draft differs from the retained staged or published draft"
    );
    let draft = submitted
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    Ok((draft, binding))
}

const RESERVATION_PREFIX: &str = "learner-headless-reserved-at:";

pub(crate) fn headless_reservation(
    execution_path: &str,
    started_at: &str,
) -> crate::work_model::ArtifactRef {
    crate::work_model::ArtifactRef {
        producer_id: format!("{RESERVATION_PREFIX}{started_at}"),
        path: execution_path.to_owned(),
    }
}

pub(crate) fn is_headless_reservation(artifact: &crate::work_model::ArtifactRef) -> bool {
    artifact.producer_id.starts_with(RESERVATION_PREFIX)
}

pub(crate) fn headless_reserved_at<'a>(
    attempt: &'a Attempt,
    execution_path: &str,
) -> Result<Option<&'a str>> {
    let mut starts = attempt
        .artifacts
        .iter()
        .filter(|artifact| artifact.path == execution_path)
        .filter_map(|artifact| artifact.producer_id.strip_prefix(RESERVATION_PREFIX));
    let start = starts.next();
    anyhow::ensure!(
        starts.next().is_none(),
        "duplicate headless Learner reservation"
    );
    Ok(start)
}
