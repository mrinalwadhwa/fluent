#!/usr/bin/env bash
# test-work-attempt-loop - Verify Attempt loop orchestration from the CLI.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(dirname "$(dirname "$(dirname "$SCRIPT_DIR")")")"
FLUENT_BIN="${FLUENT_BIN_OVERRIDE:-${PROJECT_DIR}/target/debug/fluent}"

source "${PROJECT_DIR}/tests/lib/run_test.sh"
source "${PROJECT_DIR}/tests/lib/work_test_fixtures.sh"
LOG_DIR="${PROJECT_DIR}/tests/output/$(basename "$0" .sh)"

setup_test_project() {
  local planning_mode="${1:-legacy}"
  TEST_DIR="$(mktemp -d -t fluent-work-attempt-loop-XXXXXX)"
  mkdir -p "$TEST_DIR/project" "$TEST_DIR/bin"
  install_review_inspection_provider_helper "$TEST_DIR/bin"
  cd "$TEST_DIR/project"
  git init -b main > /dev/null 2>&1
  git config commit.gpgsign false
  git config user.email "test@test"
  git config user.name "test"
  printf 'test\n' > README.md
  seed_review_skill_stubs "."
  seed_tester_config "."
  git add . && git commit -m "init" > /dev/null 2>&1
  if [ "$planning_mode" = "matrix" ]; then
    mkdir -p tests/behaviors/operations
    printf '# completion matrix blocks review and final Tester\n' \
      > tests/behaviors/operations/test-work-attempt-loop.sh
    cat > .fluent/extract-tester-results <<'EXTRACTOR'
#!/bin/sh
printf '%s\n' '[{"id":"tests/behaviors/operations/test-work-attempt-loop.sh","test_harness":"shell-harness","status":"pass","duration_ms":1,"failure_excerpt":null}]'
EXTRACTOR
    chmod +x .fluent/extract-tester-results
    cat > behaviors.md <<'BEHAVIORS'
## Attempt loop

### B1

WHEN the Writer completes, THE SYSTEM SHALL retain its output.
Test: tests/behaviors/operations/test-work-attempt-loop.sh (completion matrix blocks review and final Tester)
BEHAVIORS
    git add behaviors.md tests/behaviors/operations/test-work-attempt-loop.sh \
      .fluent/extract-tester-results
    git commit -m "Add attempt behavior" > /dev/null 2>&1
    "$FLUENT_BIN" work-item create work-1 --title "Attempt loop" \
      --behaviors-file behaviors.md > /dev/null
  else
    "$FLUENT_BIN" work-item create work-1 --title "Attempt loop" > /dev/null
  fi
  "$FLUENT_BIN" attempt create work-1 attempt-1 > /dev/null
}

cleanup_test_project() {
  cd /
  if [ -d "${TEST_DIR}/project/.git" ]; then
    git -C "${TEST_DIR}/project" worktree list --porcelain 2>/dev/null | \
      awk '/^worktree / { print $2 }' | \
      grep -v "^${TEST_DIR}/project$" | while read -r wt; do
        git -C "${TEST_DIR}/project" worktree remove --force "$wt" 2>/dev/null || true
      done || true
  fi
  rm -rf "$TEST_DIR"
}

write_mock_claude() {
  local verdict="$1"
  local write_mode="${2:-commit}"
  local matrix_mode="${3:-complete}"
  local write_count_file="${TEST_DIR}/write-count"
  printf '0\n' > "$write_count_file"
  cat > "${TEST_DIR}/bin/claude.next" <<MOCK_SCRIPT
#!/usr/bin/env bash
trap 'status=\$?; fluent-test-review-inspection claude "\$status" "\$@" || exit \$?; exit "\$status"' EXIT
if [ "\$1 \$2 \$3" = "auth status --json" ]; then
  printf '{"loggedIn":true}\n'
  exit 0
fi
if [ "\$1" = "--version" ]; then
  exit 0
fi
# A Learner invocation: satisfy it by writing a minimal valid follow-up draft to
# the path its prompt names and make no commit, so learning succeeds and the
# candidate can advance under the learning-readiness gate.
if printf '%s' "\$*" | grep -q 'follow-up draft as JSON'; then
  DRAFT_PATH="\$(printf '%s' "\$*" | grep -oE '/[^[:space:]]*follow-up-draft\.json' | head -1)"
  if [ -n "\$DRAFT_PATH" ]; then
    mkdir -p "\$(dirname "\$DRAFT_PATH")"
    printf '{"learning_summary":"loop learning","follow_ups":[]}\n' > "\$DRAFT_PATH"
  fi
  exit 0
fi
case "\$PWD" in
  */work-6-work-1-attempt-1)
    if [ "${write_mode}" = "fail" ]; then
      printf 'partial loop output\n' > partial-loop-output.txt
      exit 9
    fi
    count="\$(cat "${write_count_file}")"
    count="\$((count + 1))"
    printf '%s\n' "\$count" > "${write_count_file}"
    output_path="loop-output-\$count.txt"
    if [ "${verdict}" = "mixed-missing" ]; then
      mkdir -p documentation
      output_path="documentation/loop-output-\$count.txt"
    fi
    if [ "${write_mode}" = "repair-whitespace" ]; then
      for path in loop-output-*.txt; do
        number="\${path#loop-output-}"
        number="\${number%.txt}"
        printf 'loop output %s\n' "\$number" > "\$path"
        git add "\$path"
      done
    elif [ "${write_mode}" = "bad-whitespace" ]; then
      printf 'loop output %s    \n' "\$count" > "\$output_path"
      git add "\$output_path"
    else
      printf 'loop output %s\n' "\$count" > "\$output_path"
      git add "\$output_path"
    fi
    git commit -m "Add loop output \$count" > /dev/null 2>&1
    matrix_path="\$(printf '%s' "\$*" | grep -oE '/[^[:space:]]*writer-completion\.json' | head -1 || true)"
    if [ -n "\$matrix_path" ] && [ -f "\$matrix_path" ] && [ "${matrix_mode}" = "complete" ]; then
      jq '(.rows[] | .state) = "complete"
          | (.rows[] | .["implementation-evidence"]) = ["loop-output"]
          | (.rows[] | .verification) = [{"command":"test -f loop-output-1.txt","result":"pass"}]' \
        "\$matrix_path" > "\$matrix_path.tmp"
      mv "\$matrix_path.tmp" "\$matrix_path"
    fi
    ;;
  *)
    if [ "${verdict}" = "mixed-missing" ]; then
      case "\$PWD" in
        */attempt-1-review-documentation)
          printf 'Verdict: fail\n\nDocumentation review failed.\n' > review.md
          ;;
        */attempt-1-review-tests)
          printf 'Loop review without a verdict.\n' > review.md
          ;;
        *)
          printf 'Verdict: pass\n\nLoop review passed.\n' > review.md
          ;;
      esac
    elif [ "${verdict}" = "missing" ]; then
      printf 'Loop review without a verdict.\n' > review.md
    else
      printf 'Verdict: ${verdict}\n\nLoop review.\n' > review.md
    fi
    ;;
esac
exit 0
MOCK_SCRIPT
  chmod +x "${TEST_DIR}/bin/claude.next"
  mv "${TEST_DIR}/bin/claude.next" "${TEST_DIR}/bin/claude"
}

json_value() {
  "$FLUENT_BIN" work-item show work-1 | jq -r "$1"
}

assert_contains() {
  # Match literal text without a pipe that can fail on SIGPIPE.
  if [[ "$1" != *"$2"* ]]; then
    printf '    FAIL: output does not contain "%s"\n' "$2"
    printf '    Output:\n%s\n' "$1"
    return 1
  fi
}

assert_fails() {
  if "$@" > "$TEST_DIR/stdout" 2> "$TEST_DIR/stderr"; then
    printf '    FAIL: command unexpectedly succeeded: %s\n' "$*"
    printf '    Stdout:\n%s\n' "$(cat "$TEST_DIR/stdout")"
    printf '    Stderr:\n%s\n' "$(cat "$TEST_DIR/stderr")"
    return 1
  fi
}

run_attempt_loop() {
  PATH="${TEST_DIR}/bin:$PATH" \
    FLUENT_MAX_TOTAL_WRITE_ROUNDS="${FLUENT_MAX_TOTAL_WRITE_ROUNDS:-3}" \
    "$FLUENT_BIN" attempt run work-1 attempt-1 --no-sandbox
}

run_write_task() {
  PATH="${TEST_DIR}/bin:$PATH" "$FLUENT_BIN" task run \
    work-1 attempt-1 attempt-1-write-1 --no-sandbox
}

write_planned_followup_task() {
  local workspace_id workspace_path task_count
  workspace_id="$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-write-1") | .output.workspace_id')"
  workspace_path="$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-write-1") | .output.workspace_path')"
  task_count="$(json_value '.attempts[0].tasks | length')"
  mkdir -p .fluent/work/tasks/work-1/attempt-1
  jq -n \
    --argjson order "$task_count" \
    --arg workspace_id "$workspace_id" \
    --arg workspace_path "$workspace_path" \
    '{
      order: $order,
      id: "attempt-1-write-2",
      kind: "write",
      role: "author",
      work_item_id: "work-1",
      attempt_id: "attempt-1",
      workspace_access: {
        reads: [],
        writes: [{id: $workspace_id, path: $workspace_path}]
      },
      artifact_area: {
        path: ".fluent/work/artifacts/work-1/attempt-1/attempt-1-write-2"
      },
      input_artifacts: []
    }' > .fluent/work/tasks/work-1/attempt-1/attempt-1-write-2.json
  jq '.status = "planned" | .review_state = "failed"' \
    .fluent/work/attempts/work-1/attempt-1.json > "$TEST_DIR/attempt.json"
  mv "$TEST_DIR/attempt.json" .fluent/work/attempts/work-1/attempt-1.json
}

test_attempt_loop_passes_review_round() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass
  MAIN_BEFORE="$(git rev-parse main)"

  run_attempt_loop > "$TEST_DIR/stdout"

  grep -q 'Merge Candidate attempt-1-merge-candidate is ready' "$TEST_DIR/stdout" || return 1
  [ "$(json_value '.attempts[0].status')" = "complete" ] || return 1
  [ "$(json_value '.attempts[0].review_state')" = "passed" ] || return 1
  [ "$(json_value '.merge_candidates | length')" = "1" ] || return 1
  [ "$(json_value '.merge_candidates[0].id')" = "attempt-1-merge-candidate" ] || return 1
  [ "$(json_value '.merge_candidates[0].source_workspace.path')" = "../work-6-work-1-attempt-1" ] || return 1
  [ "$(json_value '.merge_candidates[0].target_workspace.id')" = "target" ] || return 1
  [ "$(json_value '.merge_candidates[0].target_workspace.path')" = "." ] || return 1
  [ "$(json_value '.merge_candidates[0].source_branch')" = "main" ] || return 1
  [ "$(json_value '.merge_candidates[0].target_branch')" = "main" ] || return 1
  [ "$(json_value '.merge_candidates[0].merge_review_state')" = "pending" ] || return 1
  [ "$(json_value '.merge_candidates[0].candidate_commit')" = "$(git -C ../work-6-work-1-attempt-1 rev-parse HEAD)" ] || return 1
  "$FLUENT_BIN" merge-candidate show work-1 attempt-1-merge-candidate > "$TEST_DIR/candidate"
  [ "$(jq -r '.candidate_commit' "$TEST_DIR/candidate")" = "$(json_value '.merge_candidates[0].candidate_commit')" ] || return 1
  [ "$(jq -r '.target_workspace.path' "$TEST_DIR/candidate")" = "." ] || return 1
  [ "$(jq -r '.source_branch' "$TEST_DIR/candidate")" = "main" ] || return 1
  [ "$(jq -r '.target_branch' "$TEST_DIR/candidate")" = "main" ] || return 1
  [ "$(git rev-parse main)" = "$MAIN_BEFORE" ] || return 1
}

test_work_show_includes_merge_candidate() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass

  run_attempt_loop > "$TEST_DIR/stdout"
  "$FLUENT_BIN" work-item show work-1 > "$TEST_DIR/show"

  [ "$(jq -r '.merge_candidates | length' "$TEST_DIR/show")" = "1" ] || return 1
  [ "$(jq -r '.merge_candidates[0].id' "$TEST_DIR/show")" = "attempt-1-merge-candidate" ] || return 1
  [ "$(jq -r '.merge_candidates[0].candidate_commit' "$TEST_DIR/show")" = "$(json_value '.merge_candidates[0].candidate_commit')" ] || return 1
}

test_work_merge_candidate_prints_pretty_json() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass

  run_attempt_loop > "$TEST_DIR/stdout"
  "$FLUENT_BIN" merge-candidate show work-1 attempt-1-merge-candidate > "$TEST_DIR/candidate"

  jq -e '.id == "attempt-1-merge-candidate"' "$TEST_DIR/candidate" > /dev/null || return 1
  grep -q '^{' "$TEST_DIR/candidate" || return 1
  grep -q '^  "id": "attempt-1-merge-candidate"' "$TEST_DIR/candidate" || return 1
}

test_work_merge_candidate_missing_requests_leave_state_unchanged() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass

  run_attempt_loop > "$TEST_DIR/stdout"
  BEFORE="$(cat .fluent/work/items/work-1.json)"

  RESULT=0
  assert_fails "$FLUENT_BIN" merge-candidate show missing-work attempt-1-merge-candidate || RESULT=1
  assert_fails "$FLUENT_BIN" merge-candidate show work-1 missing-candidate || RESULT=1
  [ "$(cat .fluent/work/items/work-1.json)" = "$BEFORE" ] || RESULT=1
  return $RESULT
}

test_attempt_loop_runs_planned_review_tasks() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass

  run_write_task > "$TEST_DIR/write-stdout" 2> "$TEST_DIR/write-stderr"
  "$FLUENT_BIN" review work-1 attempt-1 > "$TEST_DIR/review-stdout"

  RESULT=0
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and (.status // "planned") == "planned")] | length')" = "5" ] || RESULT=1
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Completed Task attempt-1-review-tests" || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and .status == "complete")] | length')" = "5" ] || RESULT=1
  [ "$(json_value '.attempts[0].review_state')" = "passed" ] || RESULT=1
  [ "$(json_value '.merge_candidates[0].id')" = "attempt-1-merge-candidate" ] || RESULT=1
  return $RESULT
}

test_attempt_loop_plans_followup() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude fail

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout"

  grep -q 'Planned write Task attempt-1-write-2' "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Completed Task attempt-1-write-2" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Planned write Task attempt-1-write-3" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Completed Task attempt-1-write-3" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "needs user input" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '.attempts[0].review_state')" = "failed" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.id == "attempt-1-write-4")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and (.id | startswith("attempt-1-review-2-")))] | length')" = "5" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-tests") | .review_context.candidate_commit')" = "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-write-2") | .output.commit')" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-tests") | .review_context.candidate_workspace_path')" = "../work-6-work-1-attempt-1" ] || RESULT=1
  assert_contains "$(cat .fluent/work/artifacts/work-1/attempt-1/needs-user.md)" "write-round ceiling" || RESULT=1
  return $RESULT
}

test_attempt_loop_plans_followup_with_mixed_failed_and_missing_reviews() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude mixed-missing

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Planned write Task attempt-1-write-2" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Completed Task attempt-1-write-2" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Planned 2 review Tasks for Attempt attempt-1" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "attempt-1-review-2-documentation" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Merge Candidate attempt-1-merge-candidate is ready" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "complete" ] || RESULT=1
  [ "$(json_value '.attempts[0].review_state')" = "passed" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.id == "attempt-1-write-2") | .input_artifacts[] | select(.path == ".fluent/work/artifacts/work-1/attempt-1/attempt-1-review-documentation/review.md")] | length')" = "1" ] || RESULT=1
  [ "$(json_value '[.attempts[0].artifacts[] | select(.producer_id == "attempt-1-write-2" and (.path | endswith("/candidate-gate.json")))] | length')" = "1" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and (.id | startswith("attempt-1-review-2-")))] | length')" = "2" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-documentation") | .role')" = "documentation" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.id == "attempt-1-review-2-documentation") | .input_artifacts[] | select(.producer_id == "attempt-1-write-2" and (.path | endswith("/candidate-gate.json")))] | length')" = "1" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-tests") | .role')" = "tests" ] || RESULT=1
  return $RESULT
}

test_attempt_loop_counts_preplanned_followup_against_budget() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude fail

  RESULT=0
  run_write_task > "$TEST_DIR/write-stdout" || RESULT=1
  write_planned_followup_task

  run_attempt_loop > "$TEST_DIR/followup-stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/followup-stdout")" "Completed Task attempt-1-write-2" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/followup-stdout")" "Planned 5 review Tasks for Attempt attempt-1" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/followup-stdout")" "Planned write Task attempt-1-write-3" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/followup-stdout")" "Completed Task attempt-1-write-3" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/followup-stdout")" "needs user input" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.id == "attempt-1-write-4")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and (.id | startswith("attempt-1-review-2-")))] | length')" = "5" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-documentation") | .role')" = "documentation" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[] | select(.id == "attempt-1-review-2-tests") | .role')" = "tests" ] || RESULT=1
  assert_contains "$(cat .fluent/work/artifacts/work-1/attempt-1/needs-user.md)" "write-round ceiling" || RESULT=1
  return $RESULT
}

test_attempt_loop_marks_uncertain_reviews_needs_user() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude uncertain

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Attempt attempt-1 needs user input" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '.attempts[0].review_state')" = "uncertain" ] || RESULT=1
  [ -f .fluent/work/artifacts/work-1/attempt-1/needs-user.md ] || RESULT=1
  assert_contains "$(cat .fluent/work/artifacts/work-1/attempt-1/needs-user.md)" "attempt-1-review-tests/review.md" || RESULT=1
  return $RESULT
}

test_attempt_loop_marks_missing_verdict_needs_user() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude missing

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '.attempts[0].review_state')" = "uncertain" ] || RESULT=1
  [ -f .fluent/work/artifacts/work-1/attempt-1/needs-user.md ] || RESULT=1
  assert_contains "$(cat .fluent/work/artifacts/work-1/attempt-1/needs-user.md)" "uncertain or missing review verdicts" || RESULT=1
  return $RESULT
}

test_attempt_loop_stops_after_task_executor_failure() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass fail

  export FLUENT_MAX_TASK_RETRIES=0
  RESULT=0
  assert_fails run_attempt_loop || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stderr")" "Coder exited with code 9" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '.attempts[0].tasks[0].status')" = "failed" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review")] | length')" = "0" ] || RESULT=1
  unset FLUENT_MAX_TASK_RETRIES
  return $RESULT
}

test_completion_matrix_blocks_review_and_final_tester() {
  setup_test_project matrix
  trap cleanup_test_project RETURN
  write_mock_claude pass commit pending

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "needs user input" || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "tester")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "write")] | length')" -ge "2" ] || RESULT=1
  [ "$(json_value '.attempts[0].writer_runs[0].completed_matrix')" = "0" ] || RESULT=1
  return $RESULT
}

test_candidate_gate_blocks_review_and_final_tester() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass bad-whitespace

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "needs user input" || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "tester")] | length')" = "0" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "write")] | length')" = "2" ] || RESULT=1
  [ "$(json_value '.attempts[0].writer_runs[-1].outcome')" = "blocked" ] || RESULT=1
  [ "$(json_value '.attempts[0].pause_kind')" = "candidate-gate" ] || RESULT=1
  [ -f .fluent/work/artifacts/work-1/attempt-1/candidate-gates/attempt-1-write-2/candidate-gate.json ] || RESULT=1
  return $RESULT
}

test_candidate_gate_resume_runs_one_correction() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass bad-whitespace

  RESULT=0
  run_attempt_loop > "$TEST_DIR/paused-stdout" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "needs-user" ] || RESULT=1
  [ "$(json_value '.attempts[0].pause_kind')" = "candidate-gate" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "write")] | length')" = "2" ] || RESULT=1
  assert_contains "$(cat .fluent/work/artifacts/work-1/attempt-1/candidate-gate-needs-user.md)" \
    "fluent queue resume work-1 --attempt attempt-1" || RESULT=1

  write_mock_claude pass repair-whitespace
  run_attempt_loop > "$TEST_DIR/resumed-stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/resumed-stdout")" \
    "Completed Task attempt-1-write-3" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/resumed-stdout")" \
    "Merge Candidate attempt-1-merge-candidate is ready" || RESULT=1
  [ "$(json_value '.attempts[0].status')" = "complete" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "write")] | length')" = "3" ] || RESULT=1
  [ "$(json_value '.merge_candidates | length')" = "1" ] || RESULT=1
  return $RESULT
}

test_completion_matrix_admits_review_and_final_tester() {
  setup_test_project matrix
  trap cleanup_test_project RETURN
  write_mock_claude pass

  RESULT=0
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Merge Candidate attempt-1-merge-candidate is ready" || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "review" and .status == "complete")] | length')" = "5" ] || RESULT=1
  [ "$(json_value '[.attempts[0].tasks[] | select(.kind == "tester" and .status == "complete")] | length')" = "1" ] || RESULT=1
  [ "$(json_value '.attempts[0].writer_runs[0].completed_matrix')" = "1" ] || RESULT=1
  return $RESULT
}

test_attempt_loop_invalid_request_preserves_state_and_completes_learning() {
  setup_test_project
  trap cleanup_test_project RETURN
  write_mock_claude pass

  RESULT=0
  BEFORE="$(cat .fluent/work/items/work-1.json)"
  assert_fails "$FLUENT_BIN" attempt run missing-work attempt-1 --no-sandbox || RESULT=1
  assert_fails "$FLUENT_BIN" attempt run ../escape attempt-1 --no-sandbox || RESULT=1
  assert_fails "$FLUENT_BIN" attempt run work-1 missing-attempt --no-sandbox || RESULT=1
  assert_fails "$FLUENT_BIN" attempt run work-1 ../escape --no-sandbox || RESULT=1
  [ "$(cat .fluent/work/items/work-1.json)" = "$BEFORE" ] || RESULT=1

  # A passing round runs the Learner exactly once and records a succeeded run, so
  # the candidate is ready under the learning-readiness gate.
  run_attempt_loop > "$TEST_DIR/stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/stdout")" "Merge Candidate attempt-1-merge-candidate is ready" || RESULT=1
  [ "$(json_value '.attempts[0].learning.status')" = "succeeded" ] || RESULT=1
  FIRST_RUNS="$(json_value '.attempts[0].learning.runs')"
  [ "$FIRST_RUNS" -ge 1 ] || RESULT=1

  # A rerun is idempotent: the candidate stays ready and a succeeded Learner is not
  # re-run, so the run count does not advance.
  run_attempt_loop > "$TEST_DIR/rerun-stdout" || RESULT=1
  assert_contains "$(cat "$TEST_DIR/rerun-stdout")" "Merge Candidate attempt-1-merge-candidate is ready" || RESULT=1
  [ "$(json_value '.attempts[0].learning.runs')" -eq "$FIRST_RUNS" ] || RESULT=1
  return $RESULT
}

test_literal_output_assertions() {
  local output
  output="$(python3 - <<'OUTPUT'
print("EARLY_LITERAL")
print(("x" * 80 + "\n") * 4096, end="")
print("LITERAL [*]")
print("LAST_LITERAL")
OUTPUT
)"
  local result=0
  assert_contains "$output" "EARLY_LITERAL" || result=1
  assert_contains "$output" "LAST_LITERAL" || result=1
  assert_contains "$output" "LITERAL [*]" || result=1
  if assert_contains "$output" "ABSENT_LITERAL" >/dev/null 2>&1; then
    printf '    FAIL: matched an absent literal\n'
    result=1
  fi
  return "$result"
}

run_test "output assertions handle large literal output" test_literal_output_assertions

run_test "attempt loop passes review round" test_attempt_loop_passes_review_round
run_test "work show includes Merge Candidate" test_work_show_includes_merge_candidate
run_test "work merge-candidate prints pretty JSON" test_work_merge_candidate_prints_pretty_json
run_test "work merge-candidate missing requests leave state unchanged" test_work_merge_candidate_missing_requests_leave_state_unchanged
run_test "attempt loop runs planned review Tasks" test_attempt_loop_runs_planned_review_tasks
run_test "attempt loop plans follow-up write" test_attempt_loop_plans_followup
run_test "attempt loop plans follow-up with mixed missing review" test_attempt_loop_plans_followup_with_mixed_failed_and_missing_reviews
run_test "attempt loop counts preplanned follow-up against budget" test_attempt_loop_counts_preplanned_followup_against_budget
run_test "attempt loop marks uncertain reviews needs-user" test_attempt_loop_marks_uncertain_reviews_needs_user
run_test "attempt loop marks missing verdict needs-user" test_attempt_loop_marks_missing_verdict_needs_user
run_test "attempt loop stops after Task executor failure" test_attempt_loop_stops_after_task_executor_failure
run_test "completion matrix blocks review and final Tester" test_completion_matrix_blocks_review_and_final_tester
run_test "candidate gate blocks review and final Tester" test_candidate_gate_blocks_review_and_final_tester
run_test "candidate gate resumes one explicit correction" test_candidate_gate_resume_runs_one_correction
run_test "completion matrix admits review and final Tester" test_completion_matrix_admits_review_and_final_tester
run_test "attempt loop preserves invalid state and completes Learning" test_attempt_loop_invalid_request_preserves_state_and_completes_learning

summarize_and_exit
