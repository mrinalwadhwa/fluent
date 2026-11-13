#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../../.."

python3 - <<'PY'
from collections import Counter
from pathlib import Path
import os
import subprocess
import tempfile


def canonical_shell_selection_runs_first_run_harness_once():
    config = Path('.fluent/tester.yaml').read_text()
    assert 'test_harness: shell-harness' in config
    loop = config.split("      bash -c '\n", 1)[1].split("\n      '\n", 1)[0]
    expected = sorted(str(p) for directory in ('operations', 'skills')
                      for p in Path('tests/behaviors', directory).glob('*.sh'))
    wrapper = 'tests/behaviors/operations/test-first-run-smoke.sh'
    harness = 'tests/behaviors/operations/test-first-run-smoke-harness.sh'
    assert wrapper in expected and harness in expected
    expected.remove(wrapper)

    with tempfile.TemporaryDirectory() as directory:
        stub = Path(directory, 'bash')
        stub.write_text('#!/bin/sh\nprintf "%s\\n" "$1" >> "$SELECTION_LOG"\n'
                        'test "$1" != "${FAIL_SCRIPT:-}"\n')
        stub.chmod(0o755)
        log = Path(directory, 'selected')
        env = dict(os.environ, PATH=directory + os.pathsep + os.environ['PATH'],
                   SELECTION_LOG=str(log), FAIL_SCRIPT=harness)
        result = subprocess.run(['/bin/sh', '-c', loop], env=env, text=True,
                                capture_output=True)
        selected = log.read_text().splitlines()
        assert Counter(selected) == Counter(expected), (selected, expected)
        assert result.returncode == 1, result
        assert f'not ok {harness}' in result.stdout
        assert all(f'ok {script}' in result.stdout for script in expected if script != harness)


canonical_shell_selection_runs_first_run_harness_once()
print('ok tests/behaviors/operations/test-shell-tester-selection.sh::canonical_shell_selection_runs_first_run_harness_once')
PY
