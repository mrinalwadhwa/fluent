#!/usr/bin/env bash
# Verify the configuration contract that orders and isolates SSH cases (B1/B2).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(dirname "$(dirname "$(dirname "$SCRIPT_DIR")")")"
# shellcheck source=tests/lib/run_test.sh
source "$PROJECT_DIR/tests/lib/run_test.sh"
LOG_DIR="$PROJECT_DIR/tests/output/$(basename "$0" .sh)"

test_ssh_nextest_policy() {
  # macOS may put its older system Python ahead of a Python with tomllib.
  local python_bin candidate
  python_bin=""
  while IFS= read -r candidate; do
    if "$candidate" -c 'import tomllib' 2>/dev/null; then
      python_bin="$candidate"
      break
    fi
  done < <(type -ap python3)
  if [[ -z "$python_bin" ]]; then
    printf 'FAIL: Python 3.11 or newer with tomllib is required\n' >&2
    return 1
  fi

  "$python_bin" - "$PROJECT_DIR" <<'PY'
from copy import deepcopy
from pathlib import Path
import shlex
import sys
import tomllib

root = Path(sys.argv[1])
policy = tomllib.loads((root / '.config/nextest.toml').read_text())
tester = (root / '.fluent/tester.yaml').read_text()
legacy_cases = [
    'attempt_cancel_between_tester_command_and_extractor_blocks_next_child',
    'attempt_cancel_between_tester_commands_blocks_next_child',
    'integrated_upgrade_driver_settles_foreground_attempt',
    'launch_handoff_route_task_recovers_after_parent_publication_loss',
    'tester_settled_command_barrier_allows_normal_completion',
    'verification_worker_does_not_block_unrelated_attempt_progress',
    'codex_relay_delivers_overlapping_app_responses_and_turn_events',
    'workflow_integrated_child_receipt_survives_parent_crash',
]


def check_policy(config, commands):
    overrides = config['profile']['default']['overrides']
    assert len(overrides) == 2, 'preserve both scheduling overrides'
    assert overrides[0] == {
        'filter': 'binary(=ssh_agent_sources)',
        'priority': 100,
        'threads-required': 'num-test-threads',
    }, 'SSH cases must run first and reserve every slot'
    assert overrides[1] == {
        'filter': overrides[1]['filter'],
        'threads-required': 'num-test-threads',
    }, 'preserve the existing slot reservation'
    assert ''.join(overrides[1]['filter'].split()) == '+'.join(
        f'test(={name})' for name in legacy_cases
    ), 'preserve the existing case selection'

    # Check the active command line in the canonical YAML literal block.
    lines = commands.replace('\\\n', '').splitlines()
    invocations = [line[line.index('cargo nextest run'):]
                   for line in lines
                   if line.lstrip().startswith('FLUENT_TEST_HOST_SANDBOX_PREFLIGHT=pass ')
                   and 'cargo nextest run' in line]
    expected = '''cargo nextest run --features test-support --no-fail-fast
        --test-threads 8 --message-format libtest-json
        -E "not ($(cat tests/fixtures/dashboard-terminal-host.filter))" 2>&1'''
    assert [shlex.split(line) for line in invocations] == [shlex.split(expected)], (
        'preserve the canonical default-profile eight-slot SSH selection'
    )


check_policy(policy, tester)
# Exercise the same validator on mutations; never change the checkout files.
mutations = [
    ('remove SSH rule', lambda rules: rules.pop(0)),
    ('remove priority', lambda rules: rules[0].pop('priority')),
    ('remove slots', lambda rules: rules[0].pop('threads-required')),
    ('select by test name', lambda rules: rules[0].update(filter='test(/^ssh_/)')),
    ('remove legacy rule', lambda rules: rules.pop(1)),
]
for label, mutate in mutations:
    changed = deepcopy(policy)
    mutate(changed['profile']['default']['overrides'])
    try:
        check_policy(changed, tester)
    except AssertionError:
        print(f'rejected: {label}')
    else:
        raise AssertionError(f'validator accepted mutation: {label}')

changed_tester = tester.replace('--test-threads 8', '--test-threads 4')
try:
    check_policy(policy, changed_tester)
except AssertionError:
    print('rejected: change canonical slot count')
else:
    raise AssertionError('validator accepted a changed canonical slot count')
PY
}

run_test "SSH Nextest policy and negative checks" test_ssh_nextest_policy
summarize_and_exit
