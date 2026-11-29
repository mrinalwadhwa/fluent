use fluent::content::ContentResolver;
use fluent::git;
use fluent::work_merge_executor::{WorkMergeConfig, merge_candidate};
use fluent::work_model::{
    AttemptCancellation, AttemptLearning, AttemptReviewState, AttemptStatus, EvidenceDocument,
    EvidenceRecoveryState, EvidenceResult, LandingIntent, LearnerCommitCanonicalization,
    LearnerMode, MergeCandidateMergeState, MergeCandidateMergeStatus, NoChangeOutput,
    NoChangeVerification, NoChangeVerificationResult, PauseKind, TaskOutput, TaskStatus, WorkItem,
    WorkModelStore,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct LandingFixture {
    _tmp: TempDir,
    root: PathBuf,
    store: WorkModelStore,
    candidate: String,
    mode: LearnerMode,
    bin: PathBuf,
}

fn git_run(root: &Path, args: &[&str]) {
    git::run(root, args, "landing recovery fixture").unwrap();
}

fn head(root: &Path) -> String {
    git::run_stdout(root, &["rev-parse", "main"], "target tip").unwrap()
}

fn fixture() -> LandingFixture {
    fixture_mode(LearnerMode::NoExpertise)
}

fn fixture_mode(mode: LearnerMode) -> LandingFixture {
    fixture_mode_with_candidate_tester(mode, None)
}

fn fixture_mode_with_candidate_tester(
    mode: LearnerMode,
    candidate_tester: Option<(&str, &str)>,
) -> LandingFixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    git_run(&root, &["init", "-q", "-b", "main"]);
    git_run(&root, &["config", "user.email", "test@example.com"]);
    git_run(&root, &["config", "user.name", "Test"]);
    fs::write(root.join("file.txt"), "base\n").unwrap();
    fs::create_dir(root.join(".fluent")).unwrap();
    fs::write(
        root.join(".fluent/tester.yaml"),
        "commands:\n  - command: true\n    test_harness: shell-harness\n",
    )
    .unwrap();
    let extractor = root.join(".fluent/extract-tester-results");
    fs::write(&extractor, "#!/bin/sh\nprintf '[]\\n'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&extractor, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git_run(&root, &["add", "."]);
    git_run(&root, &["commit", "-q", "-m", "Add baseline"]);
    git_run(&root, &["checkout", "-q", "-b", "work/attempt-1"]);
    fs::write(root.join("file.txt"), "reviewed\n").unwrap();
    if let Some((config, extractor)) = candidate_tester {
        fs::write(root.join(".fluent/tester.yaml"), config).unwrap();
        fs::write(root.join(".fluent/extract-tester-results"), extractor).unwrap();
    }
    git_run(&root, &["add", "."]);
    git_run(&root, &["commit", "-q", "-m", "Add reviewed change"]);
    let candidate = git::run_stdout(&root, &["rev-parse", "HEAD"], "candidate tip").unwrap();
    git_run(&root, &["checkout", "-q", "main"]);
    let workspace = tmp.path().join("work-6-work-1-attempt-1");
    git_run(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            workspace.to_str().unwrap(),
            &candidate,
        ],
    );

    let store = WorkModelStore::new(&root);
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let claude = bin.join("claude");
    fs::write(
        &claude,
        r##"#!/bin/bash
if [ "${1:-} ${2:-} ${3:-}" = "auth status --json" ]; then printf '{"loggedIn":true}\n'; exit 0; fi
if [ "${1:-}" = "--version" ]; then printf '2.1.211 (Claude Code)\n'; exit 0; fi
prompt=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "-p" ]; then prompt="$arg"; break; fi
  previous="$arg"
done
printf 'call\n' >> "$0.calls"
if printf '%s' "$prompt" | grep -q 'Rebase the candidate branch'; then
  target=$(printf '%s' "$prompt" | grep -o 'onto `[^`]*`' | sed 's/onto `//;s/`//')
  git rebase "$target"
fi
case "$PWD" in
  */.fluent/work/artifacts/*/attempt-*-review-*)
    printf 'Verdict: pass\n\nExact host proof accepted.\n' > review.md
    candidate=$(printf '%s\n' "$prompt" | sed -n 's/^- Workspace: //p' | head -1)
    commit=$(printf '%s\n' "$prompt" | sed -n 's/^[[:space:]]*"candidate-commit": "\([^"]*\)",$/\1/p' | head -1)
    role=$(printf '%s\n' "$prompt" | sed -n 's/^[[:space:]]*"role": "\([^"]*\)",$/\1/p' | head -1)
    inspected=$(git -C "$candidate" ls-tree -r --name-only "$commit" | head -1)
    jq -n --arg commit "$commit" --arg role "$role" --arg path "$inspected" \
      '{"schema-version":1,"candidate-commit":$commit,role:$role,inspections:[{path:$path,summary:"Inspected the retained candidate source."}]}' \
      > review-inspection.json
    jq -cn --arg absolute "$candidate/$inspected" \
      '{type:"assistant",message:{content:[{type:"tool_use",id:"review-read",name:"Read",input:{file_path:$absolute}}]}}'
    jq -cn '{type:"user",message:{content:[{type:"tool_result",tool_use_id:"review-read",content:"source"}]}}'
    ;;
esac
"##,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut item = WorkItem {
        id: "work-1".into(),
        title: "Landing recovery".into(),
        learner_mode: mode,
        ..Default::default()
    };
    item.add_initial_attempt("attempt-1").unwrap();
    let handoff_path = root.join(".fluent/work/artifacts/work-1/attempt-1/learner/handoff.json");
    fs::create_dir_all(handoff_path.parent().unwrap()).unwrap();
    let mut handoff = fluent::follow_up::LearnerHandoffV1::new(
        "work-1",
        "attempt-1",
        fluent::follow_up::LearningRecord {
            summary: "Verified landing".into(),
            expertise: Vec::new(),
        },
    );
    handoff.source_merge_candidate_id = Some("attempt-1-merge-candidate".into());
    handoff.follow_ups.push(fluent::follow_up::FollowUpDraftV1 {
        id: "verify-follow-up".into(),
        summary: "Retain recovered landing follow-up".into(),
        ..Default::default()
    });
    let handoff_bytes = serde_json::to_vec(&handoff).unwrap();
    fs::write(&handoff_path, &handoff_bytes).unwrap();
    let attempt = &mut item.attempts[0];
    let write = &mut attempt.tasks[0];
    write.status = TaskStatus::Complete;
    write.output = Some(TaskOutput {
        workspace_id: write.workspace_access.writes[0].id.clone(),
        workspace_path: "../work-6-work-1-attempt-1".into(),
        source_branch: "main".into(),
        base_commit: None,
        commit: candidate.clone(),
        no_change: None,
        learner_canonicalization: None,
    });
    let write_artifact = root.join(&write.artifact_area.as_ref().unwrap().path);
    fs::create_dir_all(&write_artifact).unwrap();
    fs::write(
        write_artifact.join("transcript.jsonl"),
        "{\"type\":\"result\",\"subtype\":\"success\"}\n",
    )
    .unwrap();
    let reviews = item
        .add_review_tasks("attempt-1", fluent::review::REVIEWERS)
        .unwrap();
    for id in reviews {
        let review = item.attempts[0]
            .tasks
            .iter_mut()
            .find(|task| task.id == id)
            .unwrap();
        review.status = TaskStatus::Complete;
        let area = root.join(&review.artifact_area.as_ref().unwrap().path);
        fs::create_dir_all(&area).unwrap();
        fs::write(area.join("review.md"), "Verdict: pass\n").unwrap();
    }
    let tester_id = item.add_final_tester_task("attempt-1").unwrap();
    item.attempts[0].status = AttemptStatus::Complete;
    item.attempts[0].review_state = Some(AttemptReviewState::Passed);
    item.attempts[0].learning = Some(AttemptLearning::succeeded(
        1,
        fluent::follow_up::ArtifactRef {
            path: ".fluent/work/artifacts/work-1/attempt-1/learner/handoff.json".into(),
            digest: fluent::follow_up::content_digest(&handoff_bytes),
        },
    ));
    let tester = item.attempts[0]
        .tasks
        .iter_mut()
        .find(|task| task.id == tester_id)
        .unwrap();
    tester.status = TaskStatus::Complete;
    let results = root.join(format!(
        ".fluent/work/artifacts/work-1/attempt-1/{tester_id}/tester-results.json"
    ));
    fs::create_dir_all(results.parent().unwrap()).unwrap();
    fs::write(
        &results,
        serde_json::to_vec(&fluent::tester::TesterResults {
            candidate_commit: Some(candidate.clone()),
            commands: Vec::new(),
            tests: Vec::new(),
            summary: fluent::tester::Summary {
                total: 0,
                pass: 0,
                fail: 0,
                skipped: 0,
            },
            error: None,
        })
        .unwrap(),
    )
    .unwrap();
    item.create_or_get_merge_candidate("attempt-1").unwrap();
    store.create_work_item(&item).unwrap();
    LandingFixture {
        _tmp: tmp,
        root,
        store,
        candidate,
        mode,
        bin,
    }
}

fn failed_landing_fixture() -> LandingFixture {
    failed_landing_fixture_with_config(
        "commands:\n  - command: false\n    test_harness: shell-harness\n",
    )
}

fn failed_landing_fixture_with_config(config: &str) -> LandingFixture {
    let fx = fixture_mode_with_candidate_tester(
        LearnerMode::Capture,
        Some((
            config,
            "#!/bin/sh\nprintf '[{\"id\":\"host-only::qualification\",\"test_harness\":\"shell-harness\",\"status\":\"fail\"}]\\n'\n",
        )),
    );
    assert!(
        fs::read_to_string(fx.root.join(".fluent/tester.yaml"))
            .unwrap()
            .contains("true")
    );
    assert!(
        fs::read_to_string(
            fx.root
                .parent()
                .unwrap()
                .join("work-6-work-1-attempt-1/.fluent/tester.yaml")
        )
        .unwrap()
        .contains("false")
    );
    let error = land(&fx).expect_err("the sandboxed post-rebase command must fail");
    assert!(
        error
            .to_string()
            .contains("Exact post-rebase Tester verification failed"),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .contains("--merge-candidate attempt-1-merge-candidate --required-check <landing:"),
        "{error:#}"
    );
    let item = fx.store.read_work_item("work-1").unwrap();
    assert_eq!(
        item.merge_candidates[0].merge_state.status,
        MergeCandidateMergeStatus::Failed
    );
    fx
}

fn failed_landing_fixture_with_carried_reviews() -> LandingFixture {
    let mut fx = fixture_mode_with_candidate_tester(
        LearnerMode::Capture,
        Some((
            "commands:\n  - command: false\n    test_harness: shell-harness\n",
            "#!/bin/sh\nprintf '[{\"id\":\"host-only::qualification\",\"test_harness\":\"shell-harness\",\"status\":\"fail\"}]\\n'\n",
        )),
    );
    let workspace = fx.root.parent().unwrap().join("work-6-work-1-attempt-1");
    fs::create_dir_all(workspace.join("tests")).unwrap();
    fs::write(
        workspace.join("tests/repeated-landing.txt"),
        "second Writer changed only the tests domain\n",
    )
    .unwrap();
    git_run(&workspace, &["add", "tests/repeated-landing.txt"]);
    git_run(
        &workspace,
        &["commit", "-q", "-m", "Add landing regression"],
    );
    let second_writer_commit =
        git::run_stdout(&workspace, &["rev-parse", "HEAD"], "second Writer tip").unwrap();

    fx.store
        .mutate_work_item("work-1", |item| {
            let mut candidate = item.merge_candidates.remove(0);
            let writer_id = item.add_next_write_round("attempt-1", Vec::new())?;
            let writer = item.attempts[0]
                .tasks
                .iter_mut()
                .find(|task| task.id == writer_id)
                .unwrap();
            writer.status = TaskStatus::Complete;
            writer.output = Some(TaskOutput {
                workspace_id: writer.workspace_access.writes[0].id.clone(),
                workspace_path: writer.workspace_access.writes[0].path.clone(),
                source_branch: "main".into(),
                base_commit: None,
                commit: second_writer_commit.clone(),
                no_change: None,
                learner_canonicalization: None,
            });
            let review_ids = item.add_next_review_tasks("attempt-1", &["tests"])?;
            for review_id in review_ids {
                let review = item.attempts[0]
                    .tasks
                    .iter_mut()
                    .find(|task| task.id == review_id)
                    .unwrap();
                review.status = TaskStatus::Complete;
                let area = fx.root.join(&review.artifact_area.as_ref().unwrap().path);
                fs::create_dir_all(&area).unwrap();
                fs::write(area.join("review.md"), "Verdict: pass\n").unwrap();
            }
            item.attempts[0].status = AttemptStatus::Complete;
            item.attempts[0].review_state = Some(AttemptReviewState::Passed);
            candidate.candidate_commit = second_writer_commit.clone();
            item.merge_candidates.push(candidate);
            Ok(())
        })
        .unwrap();
    fx.candidate = second_writer_commit;
    let writer_artifact = fx
        .root
        .join(".fluent/work/artifacts/work-1/attempt-1/attempt-1-write-2");
    fs::create_dir_all(&writer_artifact).unwrap();
    fs::write(
        writer_artifact.join("transcript.jsonl"),
        "{\"type\":\"result\",\"subtype\":\"success\"}\n",
    )
    .unwrap();

    fs::write(
        fx.root.join("README.md"),
        "target-only documentation advance\n",
    )
    .unwrap();
    git_run(&fx.root, &["add", "README.md"]);
    git_run(
        &fx.root,
        &["commit", "-q", "-m", "Advance target documentation"],
    );

    let error = land(&fx).expect_err("the first post-rebase command must fail");
    assert!(
        error
            .to_string()
            .contains("Exact post-rebase Tester verification failed"),
        "{error:#}"
    );
    fx.candidate = fx.store.read_work_item("work-1").unwrap().merge_candidates[0]
        .candidate_commit
        .clone();
    fx
}

fn failed_landing_fixture_with_reviewed_learning_commit() -> (LandingFixture, String) {
    let mut fx = fixture_mode_with_candidate_tester(
        LearnerMode::Capture,
        Some((
            "commands:\n  - command: false\n    test_harness: shell-harness\n",
            "#!/bin/sh\nprintf '[{\"id\":\"host-only::qualification\",\"test_harness\":\"shell-harness\",\"status\":\"fail\"}]\\n'\n",
        )),
    );
    let reviewed = fx.candidate.clone();
    let workspace = fx.root.parent().unwrap().join("work-6-work-1-attempt-1");
    fs::create_dir_all(workspace.join(".fluent/expertise")).unwrap();
    fs::write(
        workspace.join(".fluent/expertise/review-provenance.md"),
        "# Review provenance\n\nRetain the reviewed source across Learning.\n",
    )
    .unwrap();
    git_run(
        &workspace,
        &["add", ".fluent/expertise/review-provenance.md"],
    );
    git_run(&workspace, &["commit", "-q", "-m", "Capture expertise"]);
    let learned = git::run_stdout(&workspace, &["rev-parse", "HEAD"], "learned tip").unwrap();

    fx.store
        .mutate_work_item("work-1", |item| {
            let writer = item.attempts[0]
                .tasks
                .iter_mut()
                .find(|task| task.kind == fluent::work_model::TaskKind::Write)
                .unwrap();
            let artifact = writer.artifact_area.as_ref().unwrap().path.clone();
            let output = writer.output.as_mut().unwrap();
            output.base_commit = Some(reviewed.clone());
            output.commit = learned.clone();
            output.no_change = Some(NoChangeOutput {
                schema_version: 1,
                declaration_path: format!("{artifact}/no-change.json"),
                reason: "The reviewed candidate required no corrective product change".into(),
                verification: vec![NoChangeVerification {
                    command: "cargo nextest run --test landing_recovery".into(),
                    result: NoChangeVerificationResult::Pass,
                }],
            });
            output.learner_canonicalization = Some(LearnerCommitCanonicalization {
                from_commit: reviewed.clone(),
                to_commit: learned.clone(),
            });
            item.merge_candidates[0].candidate_commit = learned.clone();
            Ok(())
        })
        .unwrap();
    fx.candidate = learned;

    let item = fx.store.read_work_item("work-1").unwrap();
    for review in item.attempts[0].tasks.iter().filter(|task| {
        task.kind == fluent::work_model::TaskKind::Review && task.evidence_review_context.is_none()
    }) {
        assert_eq!(
            review.review_context.as_ref().unwrap().candidate_commit,
            reviewed
        );
    }

    let error = land(&fx).expect_err("the sandboxed post-Learning command must fail");
    assert!(
        error
            .to_string()
            .contains("Exact post-rebase Tester verification failed"),
        "{error:#}"
    );
    (fx, reviewed)
}

fn write_host_proof(fx: &LandingFixture, command: &str) -> PathBuf {
    let path = fx.root.parent().unwrap().join("host-proof.json");
    fs::write(
        &path,
        serde_json::to_vec_pretty(&EvidenceDocument {
            schema_version: 1,
            producer: "authorized-host".into(),
            check: command.into(),
            working_directory: ".".into(),
            result: EvidenceResult::Pass,
            output: "qualified on the authorized host".into(),
            run_at: "2026-11-26T20:00:00Z".into(),
            environment: BTreeMap::new(),
            comparison_commits: BTreeMap::new(),
            native_observations: vec![fluent::work_model::NativeTestObservation {
                id: "host-only::qualification".into(),
                harness: "shell-harness".into(),
            }],
        })
        .unwrap(),
    )
    .unwrap();
    path
}

fn failed_landing_check_id(fx: &LandingFixture) -> String {
    let item = fx.store.read_work_item("work-1").unwrap();
    fluent::host_evidence::failed_landing_required_checks(
        &fx.root,
        &item,
        "attempt-1-merge-candidate",
    )
    .unwrap()[0]
        .id
        .clone()
}

fn attach_failed_landing_proof(fx: &LandingFixture) -> fluent::work_model::EvidenceRecovery {
    let check = failed_landing_check_id(fx);
    let evidence = write_host_proof(fx, "false");
    fluent::host_evidence::attach_failed_landing_required_check(
        &fx.root,
        &fx.store,
        "work-1",
        "attempt-1",
        "attempt-1-merge-candidate",
        &fx.candidate,
        &check,
        &evidence,
    )
    .unwrap()
}

fn assert_failed_landing_attachment_preserves(fx: &LandingFixture, check: &str, evidence: &Path) {
    let before = fx.store.read_work_item("work-1").unwrap();
    let target = head(&fx.root);
    let retained = before.merge_candidates[0]
        .merge_state
        .check_artifacts
        .iter()
        .map(|artifact| {
            (
                artifact.path.clone(),
                fs::read(fx.root.join(&artifact.path)).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        fluent::host_evidence::attach_failed_landing_required_check(
            &fx.root,
            &fx.store,
            "work-1",
            "attempt-1",
            "attempt-1-merge-candidate",
            &fx.candidate,
            check,
            evidence,
        )
        .is_err()
    );
    assert_eq!(fx.store.read_work_item("work-1").unwrap(), before);
    assert_eq!(head(&fx.root), target);
    for (path, bytes) in retained {
        assert_eq!(fs::read(fx.root.join(path)).unwrap(), bytes);
    }
}

fn attach_failed_landing_proof_through_cli(
    fx: &LandingFixture,
) -> fluent::work_model::EvidenceRecovery {
    let check = failed_landing_check_id(fx);
    let evidence = write_host_proof(fx, "false");
    let output = Command::new(env!("CARGO_BIN_EXE_fluent"))
        .current_dir(&fx.root)
        .args([
            "attempt",
            "evidence",
            "attach",
            "work-1",
            "attempt-1",
            "--candidate",
            &fx.candidate,
            "--evidence-file",
            evidence.to_str().unwrap(),
            "--required-check",
            &check,
            "--merge-candidate",
            "attempt-1-merge-candidate",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("targeted review: tests"), "{stdout}");
    assert!(
        stdout.contains("Next: fluent attempt run work-1 attempt-1"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "After targeted Tests Review passes: fluent merge-candidate land work-1 attempt-1-merge-candidate"
        ),
        "{stdout}"
    );
    fx.store.read_work_item("work-1").unwrap().attempts[0]
        .evidence_recoveries
        .last()
        .unwrap()
        .clone()
}

fn land(fx: &LandingFixture) -> anyhow::Result<String> {
    with_fixture_provider(fx, || land_with_effort(fx, None))
}

fn with_fixture_provider<T>(fx: &LandingFixture, run: impl FnOnce() -> T) -> T {
    let old_path = std::env::var_os("PATH");
    if fx.mode == LearnerMode::Capture {
        unsafe {
            std::env::set_var(
                "PATH",
                format!(
                    "{}:{}",
                    fx.bin.display(),
                    old_path.as_ref().unwrap().to_string_lossy()
                ),
            );
            std::env::set_var("FLUENT_TEST_HERMETIC_PROVIDERS", "1");
        }
    }
    let result = run();
    if fx.mode == LearnerMode::Capture {
        unsafe {
            std::env::set_var("PATH", old_path.unwrap());
            std::env::remove_var("FLUENT_TEST_HERMETIC_PROVIDERS");
        }
    }
    result
}

fn land_with_effort(fx: &LandingFixture, effort: Option<&str>) -> anyhow::Result<String> {
    let resolver = ContentResolver::new(None);
    let result = merge_candidate(WorkMergeConfig {
        project_root: &fx.root,
        store: &fx.store,
        work_item_id: "work-1",
        merge_candidate_id: "attempt-1-merge-candidate",
        resolver: &resolver,
        extra_args: &[],
        coder_kind: if fx.mode == LearnerMode::Capture {
            fluent::coder::CoderKind::Claude
        } else {
            fluent::coder::CoderKind::Codex
        },
        coder_override: None,
        model: None,
        effort,
        use_attempt_mapping: false,
        no_sandbox: true,
        run_post_merge_review: false,
    });
    Ok(result?.merged_commit)
}

#[cfg(feature = "test-support")]
mod native_learner_landing {
    use super::*;
    use fluent::execution::{ExecutionRecord, ExecutionState};
    use fluent::native_agent::claude::{ClaudeNativeTask, with_native_launcher_for_test};
    use fluent::terminal_sessions::TerminalSession;
    use fluent::work_attempt_loop::{WorkAttemptRunConfig, run_attempt};
    use fluent::work_model::{TaskKind, TerminalMode};

    const FAILED_LEARN: &str = "attempt-1-learn-run-1";
    const FAILED_REBASE: &str = "attempt-1-rebase";

    fn launch(task: ClaudeNativeTask<'_>) -> anyhow::Result<()> {
        let failed = matches!(task.identity.task_id.as_str(), FAILED_LEARN | FAILED_REBASE);
        launch_and_settle(task, failed)
    }

    fn launch_and_settle(task: ClaudeNativeTask<'_>, failed: bool) -> anyhow::Result<()> {
        let mut child = Command::new("/bin/sleep");
        child.arg("30");
        let mut session = TerminalSession::start_owned_fixture(task.identity, child, || Ok(()))?;
        if failed {
            session.stop()?;
            anyhow::bail!("fixture native invocation failed");
        }
        session.finish()
    }

    fn launch_with_expertise(task: ClaudeNativeTask<'_>) -> anyhow::Result<()> {
        if task.identity.role == "rebase" && task.identity.task_id != FAILED_REBASE {
            git::run(task.workspace, &["rebase", "main"], "rebase native fixture")?;
        }
        if task.identity.role == "learner" && task.identity.task_id != FAILED_LEARN {
            let expertise = task.workspace.join(".fluent/expertise");
            fs::create_dir_all(&expertise)?;
            fs::write(expertise.join("landing.md"), "# Retain landing evidence\n")?;
        }
        launch(task)
    }

    fn launch_with_interruption(task: ClaudeNativeTask<'_>) -> anyhow::Result<()> {
        let failed = if task.identity.role == "learner" {
            WorkModelStore::new(&task.identity.source_root)
                .read_work_item("work-1")?
                .attempts[0]
                .learning
                .as_ref()
                .unwrap()
                .runs
                <= 2
        } else {
            task.identity.task_id == FAILED_REBASE
        };
        launch_and_settle(task, failed)
    }

    fn failed_landing_after_learner_retry(
        expect_expertise: bool,
        interrupt_first: bool,
    ) -> LandingFixture {
        failed_landing_after_learner_retry_with_tester(expect_expertise, interrupt_first, None)
    }

    fn failed_landing_after_learner_retry_with_tester(
        expect_expertise: bool,
        interrupt_first: bool,
        candidate_tester: Option<(&str, &str)>,
    ) -> LandingFixture {
        let mut fx = fixture_mode_with_candidate_tester(LearnerMode::Capture, candidate_tester);
        fx.root = fx.root.canonicalize().unwrap();
        fx.store = WorkModelStore::new(&fx.root);
        let workspace = fx.root.parent().unwrap().join("work-6-work-1-attempt-1");
        let claude = fx.bin.join("claude");
        fs::write(
            &claude,
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo '2.1.295 (Claude Code)' ;;\n  --help) echo '--settings --setting-sources --resume --effort' ;;\n  auth) echo '{\"loggedIn\":true}' ;;\n  *) exit 70 ;;\nesac\n",
        )
        .unwrap();
        let item = fx.store.read_work_item("work-1").unwrap();
        let tester = item.attempts[0]
            .tasks
            .iter()
            .find(|task| task.kind == TaskKind::Tester)
            .unwrap();
        let artifact = fx.root.join(&tester.artifact_area.as_ref().unwrap().path);
        let resolver = ContentResolver::new(Some(&fx.root));
        fluent::tester::run(&workspace, &artifact, true, &resolver).unwrap();
        fluent::tester::bind_candidate_commit(&artifact, &fx.candidate).unwrap();

        fx.store
            .mutate_work_item("work-1", |item| {
                let attempt = &mut item.attempts[0];
                attempt.terminal_mode = TerminalMode::Native;
                attempt.coder_mapping.write.model = "sonnet".into();
                attempt.coder_mapping.write.effort = Some("low".into());
                attempt.learning = None;
                Ok(())
            })
            .unwrap();

        with_fixture_provider(&fx, || {
            let runs = if interrupt_first { 3 } else { 2 };
            for run in 1..=runs {
                run_attempt(WorkAttemptRunConfig {
                    project_root: &fx.root,
                    store: &fx.store,
                    work_item_id: "work-1",
                    attempt_id: "attempt-1",
                    resolver: &resolver,
                    extra_args: &[],
                    no_sandbox: false,
                    tester_no_sandbox: false,
                    resume_cancellation_requested_at: None,
                    coder_mapping_inputs: None,
                })
                .unwrap();
                let item = fx.store.read_work_item("work-1").unwrap();
                let learning = item.attempts[0].learning.as_ref().unwrap();
                assert_eq!(learning.is_succeeded(), run == runs, "{learning:?}");
                assert_eq!(learning.runs, run);
                if run == 1 && interrupt_first {
                    // Model the crash window after child and run settlement
                    // but before publishing the Task and Learning outcome.
                    // The next public run must produce the interruption proof.
                    fx.store
                        .mutate_work_item("work-1", |item| {
                            let attempt = &mut item.attempts[0];
                            let task = attempt.tasks.last_mut().unwrap();
                            assert_eq!(task.id, FAILED_LEARN);
                            assert_eq!(task.status, TaskStatus::Failed);
                            task.status = TaskStatus::Executing;
                            task.completed_at = None;
                            attempt.learning = Some(AttemptLearning::in_progress(run));
                            Ok(())
                        })
                        .unwrap();
                }
            }
            let error = land_with_effort(&fx, Some("low")).unwrap_err();
            assert!(
                format!("{error:#}").contains("fixture native invocation failed"),
                "{error:#}"
            );
        });
        let item = fx.store.read_work_item("work-1").unwrap();
        assert_eq!(
            item.merge_candidates[0].merge_state.status,
            MergeCandidateMergeStatus::Failed
        );
        let learned = &item.merge_candidates[0].candidate_commit;
        assert_eq!(learned != &fx.candidate, expect_expertise);
        fx.candidate.clone_from(learned);
        for id in [FAILED_LEARN, FAILED_REBASE] {
            let task = item.attempts[0]
                .tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap();
            if id == FAILED_LEARN && interrupt_first {
                assert_eq!(task.status, TaskStatus::Executing);
                assert!(task.completed_at.is_none());
            } else {
                assert_eq!(task.status, TaskStatus::Failed);
                assert!(task.completed_at.is_some());
            }
        }
        fx
    }

    fn native_execution_path(fx: &LandingFixture, task: &str) -> PathBuf {
        fx.root
            .join(fluent::work_model::work_artifact_path(
                "work-1",
                "attempt-1",
                task,
            ))
            .join("execution.json")
    }

    fn failed_task_history(fx: &LandingFixture) -> Vec<(PathBuf, Vec<u8>)> {
        task_history(fx, &[FAILED_LEARN, FAILED_REBASE])
    }

    fn task_history(fx: &LandingFixture, task_ids: &[&str]) -> Vec<(PathBuf, Vec<u8>)> {
        task_ids
            .into_iter()
            .flat_map(|&task| {
                let execution = native_execution_path(fx, task);
                let record: ExecutionRecord =
                    serde_json::from_slice(&fs::read(&execution).unwrap()).unwrap();
                assert_eq!(record.state, ExecutionState::Canceled);
                assert!(record.leader_pid > 0);
                assert!(record.settled_at.is_some());
                let task_record = fx
                    .store
                    .work_task_path("work-1", "attempt-1", task)
                    .unwrap();
                let receipt = execution.with_file_name("execution-receipt");
                let child_binding = execution.with_file_name("execution-child");
                let descriptor = fx
                    .root
                    .join(".fluent/work/terminal-sessions/work-1/attempt-1")
                    .join(task)
                    .join("terminal-session.json");
                [task_record, execution, receipt, descriptor]
                    .into_iter()
                    .chain(
                        task.starts_with("attempt-1-learn-")
                            .then_some(child_binding),
                    )
                    .map(|path| {
                        let bytes = fs::read(&path)
                            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
                        (path, bytes)
                    })
            })
            .collect()
    }

    pub(super) fn assert_retry_accepts_settled_history() {
        for (launcher, expect_expertise) in [
            (
                launch as fn(ClaudeNativeTask<'_>) -> anyhow::Result<()>,
                false,
            ),
            (launch_with_expertise, true),
        ] {
            with_native_launcher_for_test(launcher, || {
                let fx = failed_landing_after_learner_retry(expect_expertise, false);
                let failed_history = failed_task_history(&fx);
                assert_eq!(
                    with_fixture_provider(&fx, || land_with_effort(&fx, Some("low"))).unwrap(),
                    fx.candidate
                );
                assert_eq!(head(&fx.root), fx.candidate);
                assert_eq!(failed_task_history(&fx), failed_history);
                let item = fx.store.read_work_item("work-1").unwrap();
                let retry = item.attempts[0].tasks.last().unwrap();
                assert_eq!(retry.id, "attempt-1-rebase-2");
                assert_eq!(retry.status, TaskStatus::Complete);
                let record: ExecutionRecord = serde_json::from_slice(
                    &fs::read(native_execution_path(&fx, &retry.id)).unwrap(),
                )
                .unwrap();
                assert_eq!(record.state, ExecutionState::Settled);
                assert!(record.leader_pid > 0);
                assert_eq!(
                    item.merge_candidates[0].merge_state.status,
                    MergeCandidateMergeStatus::Merged
                );
            });
        }
        with_native_launcher_for_test(launch_with_interruption, || {
            let fx = failed_landing_after_learner_retry(false, true);
            let item = fx.store.read_work_item("work-1").unwrap();
            let attempt = &item.attempts[0];
            let failed = attempt
                .tasks
                .iter()
                .find(|task| task.kind == TaskKind::Learn && task.status == TaskStatus::Failed)
                .unwrap();
            let history = task_history(&fx, &[FAILED_LEARN, &failed.id, FAILED_REBASE]);
            let proof = attempt
                .artifacts
                .iter()
                .find(|artifact| artifact.producer_id == "learner-settled-interruption")
                .unwrap();
            assert_eq!(
                fx.root.join(&proof.path),
                native_execution_path(&fx, FAILED_LEARN)
            );
            fx.store
                .mutate_work_item("work-1", |item| {
                    item.attempts[0]
                        .artifacts
                        .retain(|artifact| artifact != proof);
                    Ok(())
                })
                .unwrap();
            let unproven = fx.store.read_work_item("work-1").unwrap();
            unproven.validate().unwrap();
            let target = head(&fx.root);
            let error = retry_land(&fx).unwrap_err();
            assert!(
                format!("{error:#}").contains("does not match a settled Learning invocation"),
                "{error:#}"
            );
            assert_eq!(fx.store.read_work_item("work-1").unwrap(), unproven);
            assert_eq!(head(&fx.root), target);
            assert!(!native_execution_path(&fx, "attempt-1-rebase-2").exists());
            fx.store
                .mutate_work_item("work-1", |item| {
                    item.attempts[0].artifacts.push(proof.clone());
                    Ok(())
                })
                .unwrap();
            assert_eq!(retry_land(&fx).unwrap(), fx.candidate);
            assert_eq!(
                task_history(&fx, &[FAILED_LEARN, &failed.id, FAILED_REBASE]),
                history
            );
            assert!(
                fx.store.read_work_item("work-1").unwrap().attempts[0]
                    .artifacts
                    .contains(proof)
            );
        });
    }

    fn retry_land(fx: &LandingFixture) -> anyhow::Result<String> {
        with_fixture_provider(fx, || land_with_effort(fx, Some("low")))
    }

    fn fail_before_rebase_publication(fx: &LandingFixture) {
        unsafe { std::env::set_var("FLUENT_TEST_FAIL_CAPTURE_PROVENANCE_REGENERATION", "1") };
        let unpublished = retry_land(fx);
        unsafe { std::env::remove_var("FLUENT_TEST_FAIL_CAPTURE_PROVENANCE_REGENERATION") };
        let error = unpublished.unwrap_err();
        assert!(
            format!("{error:#}").contains("injected capture provenance regeneration failure"),
            "{error:#}"
        );
    }

    #[test]
    fn failed_landing_retry_preserves_learner_proof_across_rebases() {
        use std::os::unix::fs::PermissionsExt;

        with_native_launcher_for_test(launch_with_expertise, || {
            let fx = failed_landing_after_learner_retry(true, false);
            let history = failed_task_history(&fx);
            let workspace = fx.root.parent().unwrap().join("work-6-work-1-attempt-1");
            fs::write(fx.root.join("target.txt"), "target advance\n").unwrap();
            git_run(&fx.root, &["add", "target.txt"]);
            git_run(&fx.root, &["commit", "-qm", "Advance target"]);
            let advanced_target = head(&fx.root);

            let hooks = fx.root.join(".fluent/hooks");
            fs::create_dir_all(&hooks).unwrap();
            let check = hooks.join("check-pre-merge");
            fs::write(&check, "#!/bin/sh\nexit 42\n").unwrap();
            fs::set_permissions(&check, fs::Permissions::from_mode(0o755)).unwrap();
            fail_before_rebase_publication(&fx);
            let rebased =
                git::run_stdout(&workspace, &["rev-parse", "HEAD"], "rebased tip").unwrap();
            assert_ne!(rebased, fx.candidate);
            let item = fx.store.read_work_item("work-1").unwrap();
            assert_eq!(item.merge_candidates[0].candidate_commit, fx.candidate);
            assert_eq!(
                item.merge_candidates[0].merge_state.status,
                MergeCandidateMergeStatus::Failed
            );
            assert_eq!(
                item.attempts[0]
                    .tasks
                    .last()
                    .unwrap()
                    .output
                    .as_ref()
                    .unwrap()
                    .commit,
                rebased
            );
            assert_eq!(head(&fx.root), advanced_target);

            // Advance the target while the first Rebase tip is still unpublished.
            fs::write(fx.root.join("target.txt"), "advance during recovery\n").unwrap();
            git_run(&fx.root, &["add", "target.txt"]);
            git_run(
                &fx.root,
                &["commit", "-qm", "Advance target during recovery"],
            );
            let advanced_target = head(&fx.root);
            fail_before_rebase_publication(&fx);
            let second_tip =
                git::run_stdout(&workspace, &["rev-parse", "HEAD"], "rebased tip").unwrap();
            assert_ne!(second_tip, rebased);
            let still_unpublished = fx.store.read_work_item("work-1").unwrap();
            assert_eq!(
                still_unpublished.merge_candidates[0].candidate_commit,
                fx.candidate
            );
            assert_eq!(
                still_unpublished.merge_candidates[0].merge_state.status,
                MergeCandidateMergeStatus::Failed
            );
            let second_rebase = still_unpublished.attempts[0].tasks.last().unwrap();
            let second_output = second_rebase.output.as_ref().unwrap();
            assert_eq!(second_output.commit, second_tip);
            assert_eq!(head(&fx.root), advanced_target);

            let error = retry_land(&fx).unwrap_err();
            assert!(
                format!("{error:#}").contains("check-pre-merge failed (exit 42)"),
                "{error:#}"
            );
            let published = fx.store.read_work_item("work-1").unwrap();
            assert_eq!(second_output.base_commit.as_deref(), Some(rebased.as_str()));
            assert_eq!(failed_task_history(&fx), history);
            assert_eq!(published.merge_candidates[0].candidate_commit, second_tip);
            assert_eq!(
                published.merge_candidates[0].merge_state.status,
                MergeCandidateMergeStatus::Failed
            );
            assert_eq!(head(&fx.root), advanced_target);

            // After a published transition, another landing can again fail
            // between completing its Rebase Task and moving the candidate pointer.
            fs::write(fx.root.join("target.txt"), "second target advance\n").unwrap();
            git_run(&fx.root, &["add", "target.txt"]);
            git_run(&fx.root, &["commit", "-qm", "Advance target again"]);
            let advanced_target = head(&fx.root);
            fail_before_rebase_publication(&fx);
            let final_tip =
                git::run_stdout(&workspace, &["rev-parse", "HEAD"], "rebased tip").unwrap();
            assert_ne!(final_tip, second_tip);
            let unpublished = fx.store.read_work_item("work-1").unwrap();
            assert_eq!(unpublished.merge_candidates[0].candidate_commit, second_tip);
            assert_eq!(
                unpublished.merge_candidates[0].merge_state.status,
                MergeCandidateMergeStatus::Failed
            );
            assert_eq!(head(&fx.root), advanced_target);

            fs::remove_file(check).unwrap();
            assert_eq!(retry_land(&fx).unwrap(), final_tip);
            assert_eq!(head(&fx.root), final_tip);
            assert_eq!(failed_task_history(&fx), history);
            assert_eq!(
                fx.store.read_work_item("work-1").unwrap().attempts[0].learning,
                item.attempts[0].learning
            );
        });
    }

    #[test]
    fn failed_landing_retry_carries_published_autofix() {
        use std::os::unix::fs::PermissionsExt;

        with_native_launcher_for_test(launch_with_expertise, || {
            for advance_target in [false, true] {
                let fx = failed_landing_after_learner_retry_with_tester(
                    true,
                    false,
                    Some((
                        "commands:\n  - command: test ! -f fixed.txt || test -f ../allow-fixed\n    test_harness: shell-harness\n",
                        "#!/bin/sh\nprintf '[]\\n'\n",
                    )),
                );
                let history = failed_task_history(&fx);
                let target = head(&fx.root);
                let hooks = fx.root.join(".fluent/hooks");
                fs::create_dir_all(&hooks).unwrap();
                fs::write(fx.root.join(".git/info/exclude"), "/.fluent/hooks/\n").unwrap();
                for (name, script) in [
                    ("check-pre-merge", "#!/bin/sh\ntest -f fixed.txt\n"),
                    (
                        "fix-pre-merge",
                        "#!/bin/sh\nprintf 'fixed\\n' > fixed.txt\n",
                    ),
                ] {
                    let path = hooks.join(name);
                    fs::write(&path, script).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                }
                let error = retry_land(&fx).unwrap_err();
                assert!(
                    format!("{error:#}").contains("Exact post-rebase Tester verification failed"),
                    "{error:#}"
                );
                let before = fx.store.read_work_item("work-1").unwrap();
                let fixed = &before.merge_candidates[0].candidate_commit;
                assert_ne!(fixed, &fx.candidate);
                assert_eq!(head(&fx.root), target);
                assert_eq!(
                    before.merge_candidates[0].merge_state.status,
                    MergeCandidateMergeStatus::Failed
                );
                let first_completed = before.attempts[0].tasks.last().unwrap();
                assert_eq!(first_completed.status, TaskStatus::Complete);
                assert_eq!(
                    first_completed.output.as_ref().unwrap().commit,
                    fx.candidate
                );
                assert_eq!(failed_task_history(&fx), history);

                if advance_target {
                    fs::write(fx.root.join("target.txt"), "target advance\n").unwrap();
                    git_run(&fx.root, &["add", "target.txt"]);
                    git_run(&fx.root, &["commit", "-qm", "Advance target"]);
                    // Keep the old failed Tester context tied to its original
                    // target. This retry stops before running a new Tester.
                    fail_before_rebase_publication(&fx);
                }
                fs::write(fx.root.parent().unwrap().join("allow-fixed"), "").unwrap();
                let landed = retry_land(&fx).unwrap();
                assert_eq!(&landed != fixed, advance_target);
                assert_eq!(head(&fx.root), landed);
                assert_eq!(
                    fs::read_to_string(fx.root.join("fixed.txt")).unwrap(),
                    "fixed\n"
                );
                let after = fx.store.read_work_item("work-1").unwrap();
                let retry = &after.attempts[0].tasks[before.attempts[0].tasks.len()];
                assert_eq!(retry.status, TaskStatus::Complete);
                let output = retry.output.as_ref().unwrap();
                assert_eq!(output.base_commit.as_deref(), Some(fixed.as_str()));
                assert_eq!(output.commit, landed);
                assert_eq!(after.attempts[0].learning, before.attempts[0].learning);
                assert_eq!(failed_task_history(&fx), history);
            }
        });
    }

    pub(super) fn assert_retry_rejects_unresolved_work() {
        with_native_launcher_for_test(launch, || {
            let fx = failed_landing_after_learner_retry(false, false);
            let target = head(&fx.root);
            let workspace = fx.root.parent().unwrap().join("work-6-work-1-attempt-1");
            let reject = |diagnostic: &str| {
                let before = fx.store.read_work_item("work-1").unwrap();
                before.validate().unwrap();
                let error =
                    with_fixture_provider(&fx, || land_with_effort(&fx, Some("low"))).unwrap_err();
                assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
                assert_eq!(fx.store.read_work_item("work-1").unwrap(), before);
                assert_eq!(head(&fx.root), target);
                assert_eq!(
                    git::run_stdout(&workspace, &["rev-parse", "HEAD"], "candidate tip").unwrap(),
                    fx.candidate
                );
                assert!(!native_execution_path(&fx, "attempt-1-rebase-2").exists());
            };
            let item = fx.store.read_work_item("work-1").unwrap();
            let handoff = fx.root.join(
                &item.attempts[0]
                    .learning
                    .as_ref()
                    .unwrap()
                    .handoff
                    .as_ref()
                    .unwrap()
                    .path,
            );
            let original = fs::read(&handoff).unwrap();
            fs::write(&handoff, b"changed handoff").unwrap();
            reject("but reference expects");
            fs::write(&handoff, original).unwrap();

            let successful = item.attempts[0]
                .tasks
                .iter()
                .rev()
                .find(|task| task.kind == TaskKind::Learn)
                .unwrap();
            let failed_receipt =
                native_execution_path(&fx, FAILED_LEARN).with_file_name("execution-receipt");
            let successful_receipt =
                native_execution_path(&fx, &successful.id).with_file_name("execution-receipt");
            let retained_receipt = fs::read(&failed_receipt).unwrap();
            fs::remove_file(&failed_receipt).unwrap();
            reject("child receipt");
            fs::write(&failed_receipt, retained_receipt).unwrap();
            for (path, other) in [
                (&failed_receipt, &successful_receipt),
                (&successful_receipt, &failed_receipt),
            ] {
                let original = fs::read(path).unwrap();
                fs::copy(other, path).unwrap();
                reject("child receipt");
                fs::write(path, original).unwrap();
            }

            let learning = item.attempts[0].learning.clone();
            fx.store
                .mutate_work_item("work-1", |item| {
                    item.attempts[0].learning = Some(AttemptLearning::failed(2, "learning failed"));
                    Ok(())
                })
                .unwrap();
            reject("failed Learn Tasks require succeeded Learning");
            fx.store
                .mutate_work_item("work-1", |item| {
                    let attempt = &mut item.attempts[0];
                    attempt.learning = learning;
                    attempt.status = AttemptStatus::NeedsUser;
                    let mut unresolved = attempt.tasks[0].clone();
                    unresolved.id = "attempt-1-write-2".into();
                    unresolved.output = None;
                    unresolved.status = TaskStatus::Failed;
                    attempt.tasks.push(unresolved);
                    Ok(())
                })
                .unwrap();
            reject("unresolved non-landing Task attempt-1-write-2");
        });
    }
}

#[cfg(feature = "test-support")]
#[test]
fn failed_landing_retry_accepts_settled_learner_history() {
    native_learner_landing::assert_retry_accepts_settled_history();
}

#[cfg(feature = "test-support")]
#[test]
fn failed_landing_retry_rejects_unresolved_non_landing_work() {
    native_learner_landing::assert_retry_rejects_unresolved_work();
}

// The environment seam is available only in test-support builds. These tests
// use a disposable Git repository and invoke the same public land executor.
fn interrupt(fx: &LandingFixture, point: &str) {
    let key = format!("FLUENT_TEST_INTERRUPT_{point}_LANDING_GIT");
    unsafe { std::env::set_var(&key, "1") };
    let result = land(fx);
    unsafe { std::env::remove_var(&key) };
    assert!(result.is_err(), "injection must interrupt landing");
}

fn observation_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<_> = fs::read_dir(root.join(".fluent/observations"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn evidence_snapshot(root: &Path, intent: &LandingIntent) -> Vec<(String, Vec<u8>)> {
    intent
        .check_artifacts
        .iter()
        .chain(&intent.review_artifacts)
        .map(|artifact| {
            (
                artifact.path.clone(),
                fs::read(root.join(&artifact.path)).unwrap(),
            )
        })
        .collect()
}

fn assert_published_evidence(
    root: &Path,
    intent: &LandingIntent,
    merge_state: &MergeCandidateMergeState,
    expected_bytes: &[(String, Vec<u8>)],
) {
    assert_eq!(merge_state.check_artifacts, intent.check_artifacts);
    assert_eq!(merge_state.review_artifacts, intent.review_artifacts);
    assert_eq!(evidence_snapshot(root, intent), expected_bytes);
}

#[test]
fn landing_recovery_persists_intent_before_git_effect() {
    let fx = fixture();
    let before = head(&fx.root);
    interrupt(&fx, "BEFORE");
    assert_eq!(head(&fx.root), before);
    let item = fx.store.read_work_item("work-1").unwrap();
    let intent = item.merge_candidates[0]
        .merge_state
        .landing_intent
        .as_ref()
        .unwrap();
    assert_eq!(intent.verified_commit, fx.candidate);
    assert_eq!(intent.target_before, before);
    assert_eq!(intent.target_branch, "main");
    assert_eq!(intent.learner_mode, LearnerMode::NoExpertise);
    assert_eq!(
        intent.operation_id,
        format!("landing:work-1:attempt-1-merge-candidate:{}", fx.candidate)
    );
    assert!(!intent.check_artifacts.is_empty());
    let mut evidence = Sha256::new();
    for artifact in intent
        .check_artifacts
        .iter()
        .chain(&intent.review_artifacts)
    {
        assert!(!artifact.producer_id.is_empty());
        assert!(!artifact.path.is_empty());
        let bytes = fs::read(fx.root.join(&artifact.path)).unwrap();
        assert!(!bytes.is_empty());
        evidence.update(artifact.producer_id.as_bytes());
        evidence.update([0]);
        evidence.update(artifact.path.as_bytes());
        evidence.update([0]);
        evidence.update(bytes);
        evidence.update([0]);
    }
    assert_eq!(intent.evidence_digest, format!("{:x}", evidence.finalize()));
    assert!(!intent.accepted_model_digest.is_empty());
    assert!(!intent.authorization_digest.is_empty());
    let status = fluent::work_status::summarize_work_item(&item, Some(&fx.root));
    assert_eq!(status.action, "landing-pending");
    assert!(status.merge.starts_with("publication-pending"));
    assert_eq!(head(&fx.root), before, "status cannot replay landing");
}

#[test]
fn landing_recovery_resumes_unapplied_intent() {
    for mode in [LearnerMode::NoExpertise, LearnerMode::Capture] {
        let fx = fixture_mode(mode);
        interrupt(&fx, "BEFORE");
        let before = fx.store.read_work_item("work-1").unwrap();
        let intent = before.merge_candidates[0]
            .merge_state
            .landing_intent
            .clone();
        let calls =
            (mode == LearnerMode::Capture).then(|| fs::read(fx.bin.join("claude.calls")).unwrap());
        assert_eq!(land(&fx).unwrap(), fx.candidate);
        let after = fx.store.read_work_item("work-1").unwrap();
        assert_eq!(after.merge_candidates[0].merge_state.landing_intent, intent);
        assert_eq!(
            after.attempts[0].tasks.len(),
            before.attempts[0].tasks.len()
        );
        if let Some(calls) = calls {
            assert_eq!(fs::read(fx.bin.join("claude.calls")).unwrap(), calls);
        }
    }

    let fx = fixture();
    interrupt(&fx, "BEFORE");
    let before = head(&fx.root);
    let intent = fx.store.read_work_item("work-1").unwrap().merge_candidates[0]
        .merge_state
        .landing_intent
        .clone();
    fs::write(fx.root.join("file.txt"), "dirty target\n").unwrap();
    assert!(land(&fx).is_err());
    assert_eq!(head(&fx.root), before);
    assert_eq!(
        fx.store.read_work_item("work-1").unwrap().merge_candidates[0]
            .merge_state
            .landing_intent,
        intent
    );
    git_run(&fx.root, &["restore", "file.txt"]);
    assert_eq!(land(&fx).unwrap(), fx.candidate);
}

#[test]
fn landing_recovery_recognizes_effect_after_owner_crash() {
    let fx = fixture();
    interrupt(&fx, "AFTER");
    assert_eq!(head(&fx.root), fx.candidate);
    assert_eq!(land(&fx).unwrap(), fx.candidate);
    let item = fx.store.read_work_item("work-1").unwrap();
    assert_eq!(
        item.merge_candidates[0]
            .merge_state
            .merged_commit
            .as_deref(),
        Some(fx.candidate.as_str())
    );
}

#[test]
fn landing_recovery_preserves_later_target_commits() {
    let fx = fixture();
    interrupt(&fx, "AFTER");
    fs::write(fx.root.join("later.txt"), "later\n").unwrap();
    git_run(&fx.root, &["add", "."]);
    git_run(&fx.root, &["commit", "-q", "-m", "Add later change"]);
    let later = head(&fx.root);
    assert_eq!(land(&fx).unwrap(), fx.candidate);
    assert_eq!(head(&fx.root), later);
}

#[test]
fn landing_recovery_replay_preserves_operation_and_evidence() {
    let fx = fixture();
    interrupt(&fx, "AFTER");
    let before = fx.store.read_work_item("work-1").unwrap();
    let intent = before.merge_candidates[0]
        .merge_state
        .landing_intent
        .clone()
        .unwrap();
    let evidence = evidence_snapshot(&fx.root, &intent);
    land(&fx).unwrap();
    let after = fx.store.read_work_item("work-1").unwrap();
    assert_eq!(
        after.merge_candidates[0].merge_state.landing_intent,
        Some(intent.clone())
    );
    assert_published_evidence(
        &fx.root,
        &intent,
        &after.merge_candidates[0].merge_state,
        &evidence,
    );
    assert_eq!(after.attempts.len(), before.attempts.len());
    land(&fx).unwrap();
    let repeated = fx.store.read_work_item("work-1").unwrap();
    assert_published_evidence(
        &fx.root,
        &intent,
        &repeated.merge_candidates[0].merge_state,
        &evidence,
    );

    let fx = fixture_mode(LearnerMode::Capture);
    interrupt(&fx, "AFTER");
    let calls = fs::read(fx.bin.join("claude.calls")).unwrap();
    let before = fx.store.read_work_item("work-1").unwrap();
    let intent = before.merge_candidates[0]
        .merge_state
        .landing_intent
        .clone()
        .unwrap();
    let evidence = evidence_snapshot(&fx.root, &intent);
    land(&fx).unwrap();
    assert_eq!(fs::read(fx.bin.join("claude.calls")).unwrap(), calls);
    let after = fx.store.read_work_item("work-1").unwrap();
    assert_eq!(
        after.merge_candidates[0].merge_state.landing_intent,
        Some(intent.clone())
    );
    assert_published_evidence(
        &fx.root,
        &intent,
        &after.merge_candidates[0].merge_state,
        &evidence,
    );
    assert_eq!(after.attempts.len(), before.attempts.len());
    land(&fx).unwrap();
    let repeated = fx.store.read_work_item("work-1").unwrap();
    assert_published_evidence(
        &fx.root,
        &intent,
        &repeated.merge_candidates[0].merge_state,
        &evidence,
    );
}

#[test]
fn landing_recovery_rejects_unbound_or_changed_intent() {
    for change in ["branch", "repository", "evidence", "candidate"] {
        let fx = fixture();
        let before = head(&fx.root);
        interrupt(&fx, "BEFORE");
        let mut item = fx.store.read_work_item("work-1").unwrap();
        let intent = item.merge_candidates[0]
            .merge_state
            .landing_intent
            .as_mut()
            .unwrap();
        match change {
            "branch" => intent.target_branch = "other".into(),
            "repository" => intent.repository = "/other/repository".into(),
            "evidence" => intent.evidence_digest = "substituted".into(),
            "candidate" => intent.verified_commit = before.clone(),
            _ => unreachable!(),
        }
        if change == "candidate" {
            let child = fx
                .root
                .join(".fluent/work/merge-candidates/work-1/attempt-1-merge-candidate.json");
            fs::write(
                &child,
                serde_json::to_vec_pretty(&item.merge_candidates[0]).unwrap(),
            )
            .unwrap();
        } else {
            fx.store.write_work_item(&item).unwrap();
        }
        assert!(land(&fx).is_err(), "{change} must block landing");
        assert_eq!(head(&fx.root), before, "{change} changed target");
    }
    // An old crash can leave Executing after Git has already advanced, but
    // without the new authority it cannot publish a successful result.
    let fx = fixture();
    let mut item = fx.store.read_work_item("work-1").unwrap();
    item.merge_candidates[0].merge_state.status =
        fluent::work_model::MergeCandidateMergeStatus::Executing;
    fx.store.write_work_item(&item).unwrap();
    git_run(&fx.root, &["merge", "--ff-only", &fx.candidate]);
    assert!(land(&fx).is_err());
    assert_eq!(head(&fx.root), fx.candidate);

    let fx = fixture();
    let before = head(&fx.root);
    interrupt(&fx, "BEFORE");
    let root = fx.root.join(".fluent/work/items/work-1.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&root).unwrap()).unwrap();
    value["authorization"] = serde_json::json!({"state": "proposed"});
    fs::write(&root, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    assert!(
        land(&fx).is_err(),
        "revoked authority must block the unapplied effect"
    );
    assert_eq!(head(&fx.root), before);

    for mode in [LearnerMode::NoExpertise, LearnerMode::Capture] {
        let fx = fixture_mode(mode);
        let before = head(&fx.root);
        interrupt(&fx, "BEFORE");
        let item = fx.store.read_work_item("work-1").unwrap();
        let artifact = &item.merge_candidates[0]
            .merge_state
            .landing_intent
            .as_ref()
            .unwrap()
            .check_artifacts[0];
        let path = fx.root.join(&artifact.path);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b"\nchanged evidence\n");
        fs::write(&path, bytes).unwrap();
        assert!(land(&fx).is_err());
        assert_eq!(head(&fx.root), before);
    }
}

#[test]
fn landing_recovery_preserves_cancellation_boundary() {
    let fx = fixture();
    let before = head(&fx.root);
    interrupt(&fx, "BEFORE");
    let mut item = fx.store.read_work_item("work-1").unwrap();
    item.attempts[0].cancellation = Some(AttemptCancellation {
        requested_at: fluent::work_model::now_iso8601(),
        settled_at: None,
        resumed_at: None,
    });
    item.attempts[0].status = AttemptStatus::NeedsUser;
    item.attempts[0].pause_kind = Some(PauseKind::Interrupted);
    fx.store.write_work_item(&item).unwrap();
    assert!(land(&fx).is_err());
    assert_eq!(head(&fx.root), before);
    assert!(fx.store.read_work_item("work-1").unwrap().attempts[0].cancellation_requested());

    let fx = fixture();
    interrupt(&fx, "AFTER");
    let mut item = fx.store.read_work_item("work-1").unwrap();
    item.attempts[0].cancellation = Some(AttemptCancellation {
        requested_at: fluent::work_model::now_iso8601(),
        settled_at: None,
        resumed_at: None,
    });
    item.attempts[0].status = AttemptStatus::NeedsUser;
    item.attempts[0].pause_kind = Some(PauseKind::Interrupted);
    fx.store.write_work_item(&item).unwrap();
    assert_eq!(land(&fx).unwrap(), fx.candidate);
    let after = fx.store.read_work_item("work-1").unwrap();
    assert!(after.attempts[0].cancellation_requested());
    assert_eq!(
        after.merge_candidates[0]
            .merge_state
            .merged_commit
            .as_deref(),
        Some(fx.candidate.as_str())
    );
}

#[test]
fn landing_recovery_replays_partial_work_publication() {
    for stage in [
        "after-attempt-record",
        "after-task-record",
        "before-root-publication",
    ] {
        let fx = fixture();
        interrupt(&fx, "AFTER");
        let mut item = fx.store.read_work_item("work-1").unwrap();
        item.attempts[0].cancellation = Some(AttemptCancellation {
            requested_at: fluent::work_model::now_iso8601(),
            settled_at: None,
            resumed_at: None,
        });
        item.attempts[0].status = AttemptStatus::NeedsUser;
        item.attempts[0].pause_kind = Some(PauseKind::Interrupted);
        fx.store.write_work_item(&item).unwrap();
        unsafe {
            std::env::set_var(
                "FLUENT_TEST_WORK_MODEL_INTERRUPT",
                format!("{stage}:work-1"),
            )
        };
        let first = land(&fx);
        unsafe { std::env::remove_var("FLUENT_TEST_WORK_MODEL_INTERRUPT") };
        assert!(first.is_err(), "{stage} must interrupt publication");
        let transaction = fx.root.join(".fluent/work/transactions/work-1.json");
        let root = fx.root.join(".fluent/work/items/work-1.json");
        let pending_bytes = fs::read(&transaction).unwrap();
        let root_bytes = fs::read(&root).unwrap();
        let _ = fx.store.read_work_item_snapshot("work-1");
        assert_eq!(fs::read(&transaction).unwrap(), pending_bytes);
        assert_eq!(fs::read(&root).unwrap(), root_bytes);
        let target = head(&fx.root);
        assert_eq!(target, fx.candidate);
        assert_eq!(land(&fx).unwrap(), fx.candidate);
        assert_eq!(head(&fx.root), target);
        let after = fx.store.read_work_item("work-1").unwrap();
        assert!(after.attempts[0].cancellation_requested());
        assert_eq!(
            after.merge_candidates[0]
                .merge_state
                .merged_commit
                .as_deref(),
            Some(fx.candidate.as_str())
        );
    }
}

#[test]
fn landing_recovery_preserves_both_learner_modes() {
    for mode in [LearnerMode::NoExpertise, LearnerMode::Capture] {
        let fx = fixture_mode(mode);
        if mode == LearnerMode::Capture {
            let hooks = fx.root.join(".fluent/hooks");
            fs::create_dir_all(&hooks).unwrap();
            for (name, body) in [
                ("check-pre-merge", "#!/bin/sh\ngrep -q admitted file.txt\n"),
                (
                    "fix-pre-merge",
                    "#!/bin/sh\nprintf 'admitted\\n' >> file.txt\n",
                ),
            ] {
                let path = hooks.join(name);
                fs::write(&path, body).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
        }
        interrupt(&fx, "AFTER");
        let before = fx.store.read_work_item("work-1").unwrap();
        let intent = before.merge_candidates[0]
            .merge_state
            .landing_intent
            .clone()
            .unwrap();
        let evidence = evidence_snapshot(&fx.root, &intent);
        assert_eq!(intent.learner_mode, mode);
        let expected = intent.verified_commit.clone();
        if mode == LearnerMode::Capture {
            assert_ne!(expected, fx.candidate, "hook must create a final tip");
        } else {
            assert_eq!(expected, fx.candidate);
        }
        assert_eq!(head(&fx.root), expected);
        assert_eq!(land(&fx).unwrap(), expected);
        let after = fx.store.read_work_item("work-1").unwrap();
        assert_eq!(after.merge_candidates[0].candidate_commit, expected);
        assert_eq!(
            after.merge_candidates[0]
                .merge_state
                .merged_commit
                .as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            after.attempts[0].tasks[0].output.as_ref().unwrap().commit,
            expected
        );
        assert_eq!(
            after.merge_candidates[0].merge_state.landing_intent,
            Some(intent.clone())
        );
        assert_published_evidence(
            &fx.root,
            &intent,
            &after.merge_candidates[0].merge_state,
            &evidence,
        );
        assert!(
            after.merge_candidates[0]
                .merge_state
                .follow_up_failure
                .is_none()
        );
        assert_eq!(
            after.attempts[0].tasks.len(),
            before.attempts[0].tasks.len()
        );
        let observations = observation_snapshot(&fx.root);
        assert_eq!(observations.len(), 1);
        let observation = String::from_utf8(observations[0].1.clone()).unwrap();
        assert!(observation.contains("follow-up-id: verify-follow-up"));
        assert!(observation.contains(&format!("merged-commit: {expected}")));
        assert!(
            !fx.root
                .parent()
                .unwrap()
                .join("work-6-work-1-attempt-1")
                .exists()
        );
        assert_eq!(land(&fx).unwrap(), expected);
        assert_eq!(observation_snapshot(&fx.root), observations);
        let repeated = fx.store.read_work_item("work-1").unwrap();
        assert_published_evidence(
            &fx.root,
            &intent,
            &repeated.merge_candidates[0].merge_state,
            &evidence,
        );
    }
}

#[test]
fn failed_landing_host_proof_requires_targeted_review() {
    let fx = failed_landing_fixture();
    let before = fx.store.read_work_item("work-1").unwrap();
    let failed = &before.merge_candidates[0];
    let retained = failed
        .merge_state
        .check_artifacts
        .iter()
        .map(|artifact| {
            (
                artifact.path.clone(),
                fs::read(fx.root.join(&artifact.path)).unwrap(),
            )
        })
        .collect::<Vec<_>>();

    let recovery = attach_failed_landing_proof_through_cli(&fx);
    let after = fx.store.read_work_item("work-1").unwrap();
    let candidate = &after.merge_candidates[0];
    assert_eq!(candidate.merge_state, failed.merge_state);
    assert_eq!(candidate.candidate_commit, fx.candidate);
    assert_eq!(
        head(&fx.root),
        before.merge_candidates[0]
            .merge_state
            .check_artifacts
            .iter()
            .find(|artifact| artifact.producer_id == "merge-target-baseline")
            .and_then(|artifact| fs::read(fx.root.join(&artifact.path)).ok())
            .and_then(|bytes| serde_json::from_slice::<fluent::tester::TesterResults>(&bytes).ok())
            .and_then(|results| results.candidate_commit)
            .unwrap()
    );
    assert_eq!(
        candidate
            .merge_state
            .check_artifacts
            .iter()
            .map(|artifact| (
                artifact.path.clone(),
                fs::read(fx.root.join(&artifact.path)).unwrap()
            ))
            .collect::<Vec<_>>(),
        retained
    );
    assert_eq!(recovery.state, EvidenceRecoveryState::Reviewing);
    let review_id = recovery.targets[0].review_task_id.as_ref().unwrap();
    assert!(after.attempts[0].tasks.iter().any(|task| {
        task.id == *review_id && task.role == "tests" && task.status == TaskStatus::Planned
    }));
    assert_eq!(
        candidate.merge_state.status,
        MergeCandidateMergeStatus::Failed
    );
}

#[test]
fn failed_landing_host_proof_preserves_normal_review_provenance() {
    let (fx, reviewed) = failed_landing_fixture_with_reviewed_learning_commit();
    let recovery = attach_failed_landing_proof_through_cli(&fx);

    let attached = fx.store.read_work_item("work-1").unwrap();
    for review in attached.attempts[0].tasks.iter().filter(|task| {
        task.kind == fluent::work_model::TaskKind::Review && task.evidence_review_context.is_none()
    }) {
        assert_eq!(
            review.review_context.as_ref().unwrap().candidate_commit,
            reviewed,
            "attachment must preserve each ordinary Review's native source"
        );
    }
    assert_eq!(
        attached.merge_candidates[0].candidate_commit, fx.candidate,
        "the failed landing remains bound to the post-Learning candidate"
    );

    run_targeted_review_through_cli(&fx, &recovery.id);
    let merged = land(&fx).expect("reviewed exact host proof permits an explicit retry");
    assert_eq!(head(&fx.root), merged);
    let landed = fx.store.read_work_item("work-1").unwrap();
    assert_eq!(
        landed.merge_candidates[0].merge_state.status,
        MergeCandidateMergeStatus::Merged
    );
    for review in landed.attempts[0].tasks.iter().filter(|task| {
        task.kind == fluent::work_model::TaskKind::Review && task.evidence_review_context.is_none()
    }) {
        assert_eq!(
            review.review_context.as_ref().unwrap().candidate_commit,
            reviewed,
            "landing must not rewrite ordinary Review provenance"
        );
    }

    let (unrelated, _) = failed_landing_fixture_with_reviewed_learning_commit();
    let unrelated_check = failed_landing_check_id(&unrelated);
    let unrelated_evidence = write_host_proof(&unrelated, "false");
    unrelated
        .store
        .mutate_work_item("work-1", |item| {
            let target =
                git::run_stdout(&unrelated.root, &["rev-parse", "main"], "main tip").unwrap();
            for review in item.attempts[0].tasks.iter_mut().filter(|task| {
                task.kind == fluent::work_model::TaskKind::Review
                    && task.evidence_review_context.is_none()
            }) {
                review.review_context.as_mut().unwrap().candidate_commit = target.clone();
            }
            Ok(())
        })
        .unwrap();
    assert_failed_landing_attachment_preserves(&unrelated, &unrelated_check, &unrelated_evidence);

    let (mut changed_source, _) = failed_landing_fixture_with_reviewed_learning_commit();
    let changed_check = failed_landing_check_id(&changed_source);
    let changed_evidence = write_host_proof(&changed_source, "false");
    let workspace = changed_source
        .root
        .parent()
        .unwrap()
        .join("work-6-work-1-attempt-1");
    fs::write(workspace.join("file.txt"), "changed after review\n").unwrap();
    git_run(&workspace, &["add", "file.txt"]);
    git_run(
        &workspace,
        &["commit", "-q", "-m", "Change reviewed source"],
    );
    let changed = git::run_stdout(&workspace, &["rev-parse", "HEAD"], "changed tip").unwrap();
    changed_source
        .store
        .mutate_work_item("work-1", |item| {
            let output = item.attempts[0]
                .tasks
                .iter_mut()
                .find(|task| task.kind == fluent::work_model::TaskKind::Write)
                .unwrap()
                .output
                .as_mut()
                .unwrap();
            let reviewed = output.base_commit.clone().unwrap();
            output.commit = changed.clone();
            output.learner_canonicalization = Some(LearnerCommitCanonicalization {
                from_commit: reviewed,
                to_commit: changed.clone(),
            });
            item.merge_candidates[0].candidate_commit = changed.clone();
            Ok(())
        })
        .unwrap();
    changed_source.candidate = changed;
    assert_failed_landing_attachment_preserves(&changed_source, &changed_check, &changed_evidence);

    let (tampered_artifact, _) = failed_landing_fixture_with_reviewed_learning_commit();
    let tampered_check = failed_landing_check_id(&tampered_artifact);
    let tampered_evidence = write_host_proof(&tampered_artifact, "false");
    let item = tampered_artifact.store.read_work_item("work-1").unwrap();
    let review = item.attempts[0]
        .tasks
        .iter()
        .find(|task| {
            task.kind == fluent::work_model::TaskKind::Review
                && task.evidence_review_context.is_none()
        })
        .unwrap();
    fs::write(
        tampered_artifact
            .root
            .join(&review.artifact_area.as_ref().unwrap().path)
            .join("review.md"),
        "Verdict: fail\n",
    )
    .unwrap();
    assert_failed_landing_attachment_preserves(
        &tampered_artifact,
        &tampered_check,
        &tampered_evidence,
    );
}

#[test]
fn failed_landing_retry_preserves_carried_reviews_across_noop_rebases() {
    let fx = failed_landing_fixture_with_carried_reviews();
    let before = fx.store.read_work_item("work-1").unwrap();
    let ordinary_contexts = before.attempts[0]
        .tasks
        .iter()
        .filter(|task| {
            task.kind == fluent::work_model::TaskKind::Review
                && task.evidence_review_context.is_none()
        })
        .map(|task| (task.id.clone(), task.review_context.clone()))
        .collect::<Vec<_>>();
    let first_rebase = before.attempts[0]
        .tasks
        .iter()
        .find(|task| task.kind == fluent::work_model::TaskKind::Rebase)
        .and_then(|task| task.output.as_ref())
        .unwrap();
    assert_ne!(
        first_rebase.base_commit.as_deref(),
        Some(first_rebase.commit.as_str())
    );

    let recovery = attach_failed_landing_proof_through_cli(&fx);
    run_targeted_review_through_cli(&fx, &recovery.id);
    let merged = land(&fx).expect("the no-op retry preserves carried ordinary Reviews");
    assert_eq!(head(&fx.root), merged);

    let landed = fx.store.read_work_item("work-1").unwrap();
    let rebases = landed.attempts[0]
        .tasks
        .iter()
        .filter(|task| {
            task.kind == fluent::work_model::TaskKind::Rebase && task.status == TaskStatus::Complete
        })
        .map(|task| task.output.as_ref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rebases.len(), 2);
    assert_eq!(
        rebases[1].base_commit.as_deref(),
        Some(rebases[1].commit.as_str())
    );
    assert_eq!(
        landed.attempts[0]
            .tasks
            .iter()
            .filter(|task| {
                task.kind == fluent::work_model::TaskKind::Review
                    && task.evidence_review_context.is_none()
            })
            .map(|task| (task.id.clone(), task.review_context.clone()))
            .collect::<Vec<_>>(),
        ordinary_contexts,
        "landing must preserve ordinary Review contexts"
    );
}

fn replace_ordinary_review_verdict(fx: &LandingFixture, role: &str, verdict: &str) {
    let item = fx.store.read_work_item("work-1").unwrap();
    let review = item.attempts[0]
        .tasks
        .iter()
        .rev()
        .find(|task| {
            task.kind == fluent::work_model::TaskKind::Review
                && task.role == role
                && task.evidence_review_context.is_none()
        })
        .unwrap();
    fs::write(
        fx.root
            .join(&review.artifact_area.as_ref().unwrap().path)
            .join("review.md"),
        format!("Verdict: {verdict}\n"),
    )
    .unwrap();
}

fn retain_later_failed_run(fx: &LandingFixture) -> fluent::work_model::EvidenceRecovery {
    let historical = attach_failed_landing_proof_through_cli(fx);
    run_targeted_review_through_cli(fx, &historical.id);
    let item = fx.store.read_work_item("work-1").unwrap();
    let review = item.attempts[0]
        .tasks
        .iter()
        .find(|task| {
            task.kind == fluent::work_model::TaskKind::Review
                && task.role == "documentation"
                && task.evidence_review_context.is_none()
        })
        .unwrap();
    let review_path = fx
        .root
        .join(&review.artifact_area.as_ref().unwrap().path)
        .join("review.md");
    assert!(!review_path.to_string_lossy().contains('\''));
    let provider = fx.bin.join("claude");
    let provider_source = fs::read_to_string(&provider).unwrap();
    let injected = provider_source.replacen(
        "  git rebase \"$target\"\n",
        &format!(
            "  git rebase \"$target\"\n  printf 'Verdict: fail\\n' > '{}'\n",
            review_path.display()
        ),
        1,
    );
    assert_ne!(injected, provider_source);
    fs::write(&provider, injected).unwrap();
    let error = land(fx).expect_err("the stale ordinary Review must reject the retry");
    fs::write(&provider, provider_source).unwrap();
    assert!(
        error
            .to_string()
            .contains("ordinary documentation review binding changed before landing"),
        "{error:#}"
    );
    replace_ordinary_review_verdict(fx, "documentation", "pass");
    let current = fluent::host_evidence::failed_landing_required_checks(
        &fx.root,
        &fx.store.read_work_item("work-1").unwrap(),
        "attempt-1-merge-candidate",
    )
    .unwrap();
    assert_ne!(
        historical.required_check.as_ref().unwrap().source,
        current[0].source,
        "the later failed retry must retain its own verification context"
    );
    fx.store.read_work_item("work-1").unwrap().attempts[0]
        .evidence_recoveries
        .iter()
        .find(|recovery| recovery.id == historical.id)
        .unwrap()
        .clone()
}

#[test]
fn failed_landing_retry_keeps_prior_run_proofs_historical() {
    let historical_only = failed_landing_fixture_with_carried_reviews();
    let historical = retain_later_failed_run(&historical_only);
    let retained_historical = historical_only
        .store
        .read_work_item("work-1")
        .unwrap()
        .attempts[0]
        .evidence_recoveries
        .iter()
        .find(|recovery| recovery.id == historical.id)
        .unwrap()
        .clone();
    let target = head(&historical_only.root);
    assert!(
        land(&historical_only).is_err(),
        "historical proof alone must not accept a later retained failure"
    );
    assert_eq!(head(&historical_only.root), target);
    assert_eq!(
        historical_only
            .store
            .read_work_item("work-1")
            .unwrap()
            .attempts[0]
            .evidence_recoveries
            .iter()
            .find(|recovery| recovery.id == historical.id)
            .unwrap(),
        &retained_historical
    );

    let current = failed_landing_fixture_with_carried_reviews();
    let historical = retain_later_failed_run(&current);
    let before_current = current.store.read_work_item("work-1").unwrap();
    let historical_check = historical.required_check.as_ref().unwrap();
    let current_check = fluent::host_evidence::failed_landing_required_checks(
        &current.root,
        &before_current,
        "attempt-1-merge-candidate",
    )
    .unwrap()
    .remove(0);
    assert_ne!(historical_check.source, current_check.source);

    let accepted = attach_failed_landing_proof_through_cli(&current);
    assert_ne!(accepted.id, historical.id);
    run_targeted_review_through_cli(&current, &accepted.id);
    let merged = land(&current).expect("only the current retained proof supplies acceptance");
    assert_eq!(head(&current.root), merged);
    let landed = current.store.read_work_item("work-1").unwrap();
    assert_eq!(landed.attempts[0].evidence_recoveries.len(), 2);
    assert_eq!(
        landed.attempts[0]
            .evidence_recoveries
            .iter()
            .find(|recovery| recovery.id == historical.id)
            .unwrap(),
        &historical
    );
}

#[test]
fn failed_landing_retry_rejects_stale_provenance_after_noop_rebase() {
    let fx = failed_landing_fixture_with_carried_reviews();
    retain_later_failed_run(&fx);
    let target = head(&fx.root);
    fx.store
        .mutate_work_item("work-1", |item| {
            let mut rebases = item.attempts[0]
                .tasks
                .iter_mut()
                .filter(|task| {
                    task.kind == fluent::work_model::TaskKind::Rebase
                        && task.status == TaskStatus::Complete
                })
                .collect::<Vec<_>>();
            assert_eq!(rebases.len(), 2);
            assert_ne!(rebases[0].output.as_ref().unwrap().commit, target);
            rebases[1].output.as_mut().unwrap().base_commit = Some(target.clone());
            Ok(())
        })
        .unwrap();
    let before = fx.store.read_work_item("work-1").unwrap();
    let error = land(&fx).expect_err("a broken no-op rebase chain must refuse landing");
    assert!(
        error
            .to_string()
            .contains("does not continue the proven rebase history"),
        "{error:#}"
    );
    assert_eq!(head(&fx.root), target);
    assert_eq!(fx.store.read_work_item("work-1").unwrap(), before);
}

#[test]
fn failed_landing_host_proof_rejects_stale_authority() {
    let fx = failed_landing_fixture();
    let check = failed_landing_check_id(&fx);
    let evidence = write_host_proof(&fx, "false");
    let before_item = fx.store.read_work_item("work-1").unwrap();
    let before_tip = head(&fx.root);
    let before_artifacts = before_item.merge_candidates[0]
        .merge_state
        .check_artifacts
        .iter()
        .map(|artifact| {
            (
                artifact.path.clone(),
                fs::read(fx.root.join(&artifact.path)).unwrap(),
            )
        })
        .collect::<Vec<_>>();

    for (candidate, merge_candidate, selector) in [
        (
            "0000000000000000000000000000000000000000",
            "attempt-1-merge-candidate",
            check.as_str(),
        ),
        (
            fx.candidate.as_str(),
            "missing-merge-candidate",
            check.as_str(),
        ),
        (
            fx.candidate.as_str(),
            "attempt-1-merge-candidate",
            "tester:stale:0",
        ),
    ] {
        assert!(
            fluent::host_evidence::attach_failed_landing_required_check(
                &fx.root,
                &fx.store,
                "work-1",
                "attempt-1",
                merge_candidate,
                candidate,
                selector,
                &evidence,
            )
            .is_err()
        );
        assert_eq!(fx.store.read_work_item("work-1").unwrap(), before_item);
        assert_eq!(head(&fx.root), before_tip);
        for (path, bytes) in &before_artifacts {
            assert_eq!(fs::read(fx.root.join(path)).unwrap(), *bytes);
        }
    }

    let live = failed_landing_fixture();
    let live_check = failed_landing_check_id(&live);
    let live_evidence = write_host_proof(&live, "false");
    let live_item = live.store.read_work_item("work-1").unwrap();
    let task_id = live_item.attempts[0].tasks[0].id.clone();
    let _lease = fluent::lease::acquire_blocking(&fluent::lease::task_lock_path(
        &live.root, "work-1", &task_id,
    ))
    .unwrap();
    assert!(
        fluent::host_evidence::attach_failed_landing_required_check(
            &live.root,
            &live.store,
            "work-1",
            "attempt-1",
            "attempt-1-merge-candidate",
            &live.candidate,
            &live_check,
            &live_evidence,
        )
        .is_err()
    );
    assert_eq!(live.store.read_work_item("work-1").unwrap(), live_item);

    let canceled = failed_landing_fixture();
    let canceled_check = failed_landing_check_id(&canceled);
    let canceled_evidence = write_host_proof(&canceled, "false");
    canceled
        .store
        .mutate_work_item("work-1", |item| {
            item.attempts[0].cancellation = Some(AttemptCancellation {
                requested_at: fluent::work_model::now_iso8601(),
                settled_at: Some(fluent::work_model::now_iso8601()),
                resumed_at: None,
            });
            item.attempts[0].status = AttemptStatus::NeedsUser;
            item.attempts[0].pause_kind = Some(PauseKind::Interrupted);
            item.attempts[0].completed_at = None;
            Ok(())
        })
        .unwrap();
    let canceled_item = canceled.store.read_work_item("work-1").unwrap();
    assert!(
        fluent::host_evidence::attach_failed_landing_required_check(
            &canceled.root,
            &canceled.store,
            "work-1",
            "attempt-1",
            "attempt-1-merge-candidate",
            &canceled.candidate,
            &canceled_check,
            &canceled_evidence,
        )
        .is_err()
    );
    assert_eq!(
        canceled.store.read_work_item("work-1").unwrap(),
        canceled_item
    );

    for mismatch in ["command", "working-directory", "result", "schema"] {
        let mismatched = failed_landing_fixture();
        let mismatched_check = failed_landing_check_id(&mismatched);
        let evidence = write_host_proof(&mismatched, "false");
        let mut document: EvidenceDocument =
            serde_json::from_slice(&fs::read(&evidence).unwrap()).unwrap();
        match mismatch {
            "command" => document.check = "true".into(),
            "working-directory" => document.working_directory = "tests".into(),
            "result" => document.result = EvidenceResult::Fail,
            "schema" => document.schema_version = 2,
            _ => unreachable!(),
        }
        fs::write(&evidence, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
        assert_failed_landing_attachment_preserves(&mismatched, &mismatched_check, &evidence);
    }

    let ambiguous = failed_landing_fixture();
    let ambiguous_check = failed_landing_check_id(&ambiguous);
    let ambiguous_evidence = write_host_proof(&ambiguous, "false");
    ambiguous
        .store
        .mutate_work_item("work-1", |item| {
            let duplicate = item.merge_candidates[0]
                .merge_state
                .check_artifacts
                .iter()
                .find(|artifact| artifact.producer_id == "merge-tester")
                .unwrap()
                .clone();
            item.merge_candidates[0]
                .merge_state
                .check_artifacts
                .push(duplicate);
            Ok(())
        })
        .unwrap();
    assert_failed_landing_attachment_preserves(&ambiguous, &ambiguous_check, &ambiguous_evidence);

    for drift in ["incomplete-run", "configuration", "extractor"] {
        let changed = failed_landing_fixture();
        let changed_check = failed_landing_check_id(&changed);
        let evidence = write_host_proof(&changed, "false");
        let item = changed.store.read_work_item("work-1").unwrap();
        let producer = if drift == "incomplete-run" {
            "merge-tester"
        } else {
            "merge-tester-manifest"
        };
        let path = item.merge_candidates[0]
            .merge_state
            .check_artifacts
            .iter()
            .find(|artifact| artifact.producer_id == producer)
            .unwrap()
            .path
            .clone();
        let path = changed.root.join(path);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        match drift {
            "incomplete-run" => {
                value["error"] = serde_json::json!({
                    "kind": "interrupted",
                    "message": "incomplete",
                    "details": "canonical run did not settle"
                })
            }
            "configuration" => value["config_digest"] = "sha256:changed".into(),
            "extractor" => value["extractor_digest"] = "sha256:changed".into(),
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        assert_failed_landing_attachment_preserves(&changed, &changed_check, &evidence);
    }

    for producer in ["merge-tester", "merge-target-baseline"] {
        let leaking = failed_landing_fixture();
        let leaking_check = failed_landing_check_id(&leaking);
        let evidence = write_host_proof(&leaking, "false");
        let item = leaking.store.read_work_item("work-1").unwrap();
        let path = item.merge_candidates[0]
            .merge_state
            .check_artifacts
            .iter()
            .find(|artifact| artifact.producer_id == producer)
            .unwrap()
            .path
            .clone();
        let path = leaking.root.join(path);
        let mut results: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        results["commands"][0]["process_settlement"] = serde_json::json!({
            "settlement_directory": "retained",
            "leaks": [{
                "pid": 424242,
                "kind": "fixture",
                "settlement_directory": "retained"
            }]
        });
        fs::write(&path, serde_json::to_vec_pretty(&results).unwrap()).unwrap();
        let error = fluent::host_evidence::failed_landing_required_checks(
            &leaking.root,
            &item,
            "attempt-1-merge-candidate",
        )
        .unwrap_err();
        let expected = if producer == "merge-tester" {
            "unresolved command process leaks"
        } else {
            "target or baseline changed"
        };
        assert!(error.to_string().contains(expected), "{error:#}");
        assert_failed_landing_attachment_preserves(&leaking, &leaking_check, &evidence);
    }

    let merged = failed_landing_fixture();
    let merged_item = merged.store.read_work_item("work-1").unwrap();
    let error = fluent::host_evidence::failed_landing_required_checks(
        &merged.root,
        &WorkItem {
            merge_candidates: vec![fluent::work_model::MergeCandidate {
                merge_state: MergeCandidateMergeState {
                    status: MergeCandidateMergeStatus::Merged,
                    merged_commit: Some(merged.candidate.clone()),
                    ..merged_item.merge_candidates[0].merge_state.clone()
                },
                ..merged_item.merge_candidates[0].clone()
            }],
            ..merged_item
        },
        "attempt-1-merge-candidate",
    )
    .unwrap_err();
    assert!(error.to_string().contains("failed, unapplied landing"));

    let missing = failed_landing_fixture();
    let mut item = missing.store.read_work_item("work-1").unwrap();
    item.merge_candidates[0]
        .merge_state
        .check_artifacts
        .retain(|artifact| artifact.producer_id != "merge-tester-manifest");
    let error = fluent::host_evidence::failed_landing_required_checks(
        &missing.root,
        &item,
        "attempt-1-merge-candidate",
    )
    .unwrap_err();
    assert!(error.to_string().contains("artifact is missing"));

    let protected = failed_landing_fixture();
    let mut item = protected.store.read_work_item("work-1").unwrap();
    let workspace = protected
        .root
        .parent()
        .unwrap()
        .join("work-6-work-1-attempt-1");
    let config = b"commands:\n  - command: false\n    test_harness: shell-harness\n    permissions: [process-table-read]\n";
    fs::write(workspace.join(".fluent/tester.yaml"), config).unwrap();
    git_run(&workspace, &["add", ".fluent/tester.yaml"]);
    git_run(&workspace, &["commit", "-q", "-m", "Protect host command"]);
    let candidate =
        git::run_stdout(&workspace, &["rev-parse", "HEAD"], "protected candidate").unwrap();
    item.attempts[0].tasks[0].output.as_mut().unwrap().commit = candidate.clone();
    for review in item.attempts[0]
        .tasks
        .iter_mut()
        .filter(|task| task.kind == fluent::work_model::TaskKind::Review)
    {
        review.review_context.as_mut().unwrap().candidate_commit = candidate.clone();
    }
    for rebase in item.attempts[0]
        .tasks
        .iter_mut()
        .filter(|task| task.kind == fluent::work_model::TaskKind::Rebase)
    {
        let output = rebase.output.as_mut().unwrap();
        output.base_commit = Some(candidate.clone());
        output.commit = candidate.clone();
    }
    item.merge_candidates[0].candidate_commit = candidate.clone();
    let results_path = item.merge_candidates[0]
        .merge_state
        .check_artifacts
        .iter()
        .find(|artifact| artifact.producer_id == "merge-tester")
        .unwrap()
        .path
        .clone();
    let mut results: serde_json::Value =
        serde_json::from_slice(&fs::read(protected.root.join(&results_path)).unwrap()).unwrap();
    results["candidate_commit"] = candidate.into();
    fs::write(
        protected.root.join(results_path),
        serde_json::to_vec_pretty(&results).unwrap(),
    )
    .unwrap();
    let manifest_path = item.merge_candidates[0]
        .merge_state
        .check_artifacts
        .iter()
        .find(|artifact| artifact.producer_id == "merge-tester-manifest")
        .unwrap()
        .path
        .clone();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(protected.root.join(&manifest_path)).unwrap()).unwrap();
    manifest["config_digest"] = format!("sha256:{:x}", Sha256::digest(config)).into();
    manifest["commands"][0]["permissions"] = serde_json::json!(["process-table-read"]);
    fs::write(
        protected.root.join(manifest_path),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let error = fluent::host_evidence::failed_landing_required_checks(
        &protected.root,
        &item,
        "attempt-1-merge-candidate",
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("protected permissions"),
        "{error:#}"
    );
}

fn settle_targeted_review(fx: &LandingFixture, recovery_id: &str, verdict: &str) {
    fx.store
        .mutate_work_item("work-1", |item| {
            let attempt = &mut item.attempts[0];
            let recovery = attempt
                .evidence_recoveries
                .iter()
                .find(|recovery| recovery.id == recovery_id)
                .unwrap();
            let review_id = recovery.targets[0].review_task_id.clone().unwrap();
            let review = attempt
                .tasks
                .iter_mut()
                .find(|task| task.id == review_id)
                .unwrap();
            let path = format!("{}/review.md", review.artifact_area.as_ref().unwrap().path);
            fs::create_dir_all(fx.root.join(&path).parent().unwrap()).unwrap();
            let content = if verdict == "fail" {
                "Verdict: fail\nDisposition: evidence-needed\nExternal-Condition: Re-run the exact command on an authorized host.\nAdditional-Proof: Attach corrected exact-command evidence.\n".to_string()
            } else {
                format!("Verdict: {verdict}\n")
            };
            fs::write(fx.root.join(&path), content).unwrap();
            review.status = TaskStatus::Complete;
            review.completed_at = Some(fluent::work_model::now_iso8601());
            Ok(())
        })
        .unwrap();
    fluent::work_attempt_loop::interpret_completed_reviews_for_test(
        &fx.root,
        &fx.store,
        "work-1",
        "attempt-1",
    )
    .unwrap();
}

fn run_targeted_review_through_cli(fx: &LandingFixture, recovery_id: &str) {
    let item = fx.store.read_work_item("work-1").unwrap();
    let recovery = item.attempts[0]
        .evidence_recoveries
        .iter()
        .find(|recovery| recovery.id == recovery_id)
        .unwrap();
    let review_id = recovery.targets[0].review_task_id.as_ref().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fluent"))
        .current_dir(&fx.root)
        .args(["attempt", "run", "work-1", "attempt-1", "--no-sandbox"])
        .env(
            "PATH",
            format!(
                "{}:{}",
                fx.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("FLUENT_TEST_HERMETIC_PROVIDERS", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "public targeted Review failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let item = fx.store.read_work_item("work-1").unwrap();
    let attempt = &item.attempts[0];
    assert_eq!(
        attempt
            .tasks
            .iter()
            .find(|task| task.id == *review_id)
            .unwrap()
            .status,
        TaskStatus::Complete
    );
    assert_eq!(
        attempt
            .evidence_recoveries
            .iter()
            .find(|recovery| recovery.id == recovery_id)
            .unwrap()
            .state,
        EvidenceRecoveryState::Complete
    );
}

#[test]
fn failed_landing_host_proof_retry_preserves_all_gates() {
    let rejected = failed_landing_fixture();
    let rejected_recovery = attach_failed_landing_proof(&rejected);
    settle_targeted_review(&rejected, &rejected_recovery.id, "fail");
    let rejected_item = rejected.store.read_work_item("work-1").unwrap();
    let rejected_attempt = &rejected_item.attempts[0];
    assert_eq!(rejected_attempt.status, AttemptStatus::NeedsUser);
    assert_eq!(rejected_attempt.pause_kind, Some(PauseKind::Uncertain));
    assert_eq!(
        rejected_attempt.review_state,
        Some(AttemptReviewState::Failed)
    );
    assert_eq!(
        rejected_attempt
            .evidence_recoveries
            .iter()
            .find(|recovery| recovery.id == rejected_recovery.id)
            .unwrap()
            .state,
        EvidenceRecoveryState::NeedsEvidence
    );
    let next_action = fluent::work_status::attempt_recovery_next_action(
        Some(rejected_attempt),
        Some(&rejected.root),
    )
    .unwrap();
    assert!(
        next_action
            .contains("--merge-candidate attempt-1-merge-candidate --required-check landing:"),
        "{next_action}"
    );
    let target_before = head(&rejected.root);
    assert!(
        land(&rejected).is_err(),
        "a failed targeted review must not permit landing"
    );
    assert_eq!(head(&rejected.root), target_before);

    let unexplained = failed_landing_fixture_with_config(
        "commands:\n  - command: false\n    test_harness: shell-harness\n  - command: false\n    test_harness: shell-harness\n",
    );
    let checks = fluent::host_evidence::failed_landing_required_checks(
        &unexplained.root,
        &unexplained.store.read_work_item("work-1").unwrap(),
        "attempt-1-merge-candidate",
    )
    .unwrap();
    assert_eq!(checks.len(), 2);
    let proof = write_host_proof(&unexplained, "false");
    let recovery = fluent::host_evidence::attach_failed_landing_required_check(
        &unexplained.root,
        &unexplained.store,
        "work-1",
        "attempt-1",
        "attempt-1-merge-candidate",
        &unexplained.candidate,
        &checks[0].id,
        &proof,
    )
    .unwrap();
    settle_targeted_review(&unexplained, &recovery.id, "pass");
    let target_before = head(&unexplained.root);
    assert!(
        land(&unexplained).is_err(),
        "proof for one occurrence must not excuse another failed command"
    );
    assert_eq!(head(&unexplained.root), target_before);

    let drifted = failed_landing_fixture();
    let drifted_recovery = attach_failed_landing_proof(&drifted);
    settle_targeted_review(&drifted, &drifted_recovery.id, "pass");
    fs::write(drifted.root.join("target-drift.txt"), "new target input\n").unwrap();
    git_run(&drifted.root, &["add", "target-drift.txt"]);
    git_run(
        &drifted.root,
        &["commit", "-q", "-m", "Advance target inputs"],
    );
    let target_before = head(&drifted.root);
    assert!(
        land(&drifted).is_err(),
        "a rebased commit cannot reuse proof from the earlier candidate"
    );
    assert_eq!(head(&drifted.root), target_before);

    let configuration_drift = failed_landing_fixture();
    let configuration_recovery = attach_failed_landing_proof(&configuration_drift);
    settle_targeted_review(&configuration_drift, &configuration_recovery.id, "pass");
    let item = configuration_drift.store.read_work_item("work-1").unwrap();
    let manifest = item.merge_candidates[0]
        .merge_state
        .check_artifacts
        .iter()
        .find(|artifact| artifact.producer_id == "merge-tester-manifest")
        .unwrap();
    let path = configuration_drift.root.join(&manifest.path);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["config_digest"] = "sha256:changed".into();
    fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    let target_before = head(&configuration_drift.root);
    assert!(
        land(&configuration_drift).is_err(),
        "configuration drift must invalidate accepted proof"
    );
    assert_eq!(head(&configuration_drift.root), target_before);

    let review_gate = failed_landing_fixture();
    let review_recovery = attach_failed_landing_proof(&review_gate);
    settle_targeted_review(&review_gate, &review_recovery.id, "pass");
    let item = review_gate.store.read_work_item("work-1").unwrap();
    let review = item.attempts[0]
        .tasks
        .iter()
        .find(|task| {
            task.kind == fluent::work_model::TaskKind::Review
                && task.role == "architecture"
                && task.evidence_review_context.is_none()
        })
        .unwrap();
    fs::write(
        review_gate
            .root
            .join(&review.artifact_area.as_ref().unwrap().path)
            .join("review.md"),
        "Verdict: fail\n",
    )
    .unwrap();
    let target_before = head(&review_gate.root);
    assert!(
        land(&review_gate).is_err(),
        "targeted proof must not replace an ordinary Review gate"
    );
    assert_eq!(head(&review_gate.root), target_before);

    let learning_gate = failed_landing_fixture();
    let learning_recovery = attach_failed_landing_proof(&learning_gate);
    settle_targeted_review(&learning_gate, &learning_recovery.id, "pass");
    let mut item = learning_gate.store.read_work_item("work-1").unwrap();
    item.attempts[0].learning = Some(AttemptLearning::failed(1, "invalidated Learning"));
    learning_gate.store.write_work_item(&item).unwrap();
    let target_before = head(&learning_gate.root);
    assert!(
        land(&learning_gate).is_err(),
        "targeted proof must not replace the Learning gate"
    );
    assert_eq!(head(&learning_gate.root), target_before);

    let accepted = failed_landing_fixture();
    let accepted_recovery = attach_failed_landing_proof(&accepted);
    settle_targeted_review(&accepted, &accepted_recovery.id, "pass");
    let merged = land(&accepted).expect("reviewed exact host proof permits an explicit retry");
    assert_eq!(head(&accepted.root), merged);
    let item = accepted.store.read_work_item("work-1").unwrap();
    assert_eq!(
        item.merge_candidates[0].merge_state.status,
        MergeCandidateMergeStatus::Merged
    );
    let retained = &item.attempts[0].evidence_recoveries[0];
    assert_eq!(retained.id, accepted_recovery.id);
    assert_eq!(retained.attachment, accepted_recovery.attachment);
    assert_eq!(retained.required_check, accepted_recovery.required_check);
    assert_eq!(retained.state, EvidenceRecoveryState::Complete);
}

#[test]
fn landing_recovery_old_reader_rejects_new_intent() {
    let old_bin = PathBuf::from(
        std::env::var("FLUENT_LANDING_RECOVERY_OLD_BIN")
            .expect("prepare the pinned predecessor before this test"),
    );
    let identity: serde_json::Value = serde_json::from_slice(
        &fs::read(
            old_bin
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("identity.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        identity["source_commit"],
        "dfa960cd3bb7ba2087ab8562c728755e75d37f04"
    );
    assert_eq!(
        identity["binary_sha256"],
        format!("{:x}", Sha256::digest(fs::read(&old_bin).unwrap()))
    );
    let archive = old_bin
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("source.tar");
    assert_eq!(
        identity["source_archive_sha256"],
        format!("{:x}", Sha256::digest(fs::read(archive).unwrap()))
    );
    let source = old_bin
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("source/src/work_model.rs");
    assert_eq!(
        identity["work_model_sha256"],
        format!("{:x}", Sha256::digest(fs::read(source).unwrap()))
    );
    let fx = fixture();
    interrupt(&fx, "BEFORE");
    let root = fx.root.join(".fluent/work/items/work-1.json");
    let child = fx
        .root
        .join(".fluent/work/merge-candidates/work-1/attempt-1-merge-candidate.json");
    let before_root = fs::read(&root).unwrap();
    let before_child = fs::read(&child).unwrap();
    let before_tip = head(&fx.root);
    let output = Command::new(&old_bin)
        .current_dir(&fx.root)
        .args(["work-item", "upgrade", "work-1"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "older writer accepted new landing authority"
    );
    assert_eq!(fs::read(&root).unwrap(), before_root);
    assert_eq!(fs::read(&child).unwrap(), before_child);
    assert_eq!(head(&fx.root), before_tip);

    // Restore only the predecessor's record and writer envelope versions.
    // The retained child authority must still reject the old reader.
    let mut root_value: serde_json::Value = serde_json::from_slice(&before_root).unwrap();
    root_value["schema_version"] = 11.into();
    root_value["model_writer_version"]["schema_version"] = 9.into();
    fs::write(&root, serde_json::to_vec_pretty(&root_value).unwrap()).unwrap();
    let attempts = fx.root.join(".fluent/work/attempts/work-1");
    for entry in fs::read_dir(&attempts).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["schema_version"] = 11.into();
            fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        }
    }
    let inner_root = fs::read(&root).unwrap();
    let inner_child = fs::read(&child).unwrap();
    let output = Command::new(&old_bin)
        .current_dir(&fx.root)
        .args(["work-item", "upgrade", "work-1"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "older writer accepted the landing child"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("landing-pending"),
        "the child status must reject the old reader: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&root).unwrap(), inner_root);
    assert_eq!(fs::read(&child).unwrap(), inner_child);

    // Failed landing evidence uses a new, explicit provenance tag. Even when
    // only predecessor schema versions remain, the predecessor must reject
    // that authority instead of interpreting it as ordinary Tester evidence.
    let failed = failed_landing_fixture();
    attach_failed_landing_proof(&failed);
    let failed_root = failed.root.join(".fluent/work/items/work-1.json");
    let failed_child = failed
        .root
        .join(".fluent/work/merge-candidates/work-1/attempt-1-merge-candidate.json");
    let failed_attempts = failed.root.join(".fluent/work/attempts/work-1");
    let mut root_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&failed_root).unwrap()).unwrap();
    root_value["schema_version"] = 11.into();
    root_value["model_writer_version"]["schema_version"] = 9.into();
    fs::write(
        &failed_root,
        serde_json::to_vec_pretty(&root_value).unwrap(),
    )
    .unwrap();
    for entry in fs::read_dir(&failed_attempts).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["schema_version"] = 11.into();
            fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        }
    }
    let failed_root_before = fs::read(&failed_root).unwrap();
    let failed_child_before = fs::read(&failed_child).unwrap();
    let failed_attempts_before = fs::read_dir(&failed_attempts)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<Vec<_>>();
    assert!(
        failed_attempts_before
            .iter()
            .any(|(_, bytes)| { String::from_utf8_lossy(bytes).contains("failed-landing-tester") })
    );
    let failed_tip = head(&failed.root);
    let output = Command::new(&old_bin)
        .current_dir(&failed.root)
        .args(["work-item", "upgrade", "work-1"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "older writer accepted failed landing authority"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed-landing-tester"),
        "the explicit provenance tag must reject the old reader: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&failed_root).unwrap(), failed_root_before);
    assert_eq!(fs::read(&failed_child).unwrap(), failed_child_before);
    for (path, bytes) in failed_attempts_before {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    assert_eq!(head(&failed.root), failed_tip);
}
