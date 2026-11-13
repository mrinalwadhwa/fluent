#!/bin/bash
# Exercise packaging with synthetic files; never contact SSH or providers.
set -euo pipefail
repository=$(git rev-parse --show-toplevel)
export LOG_DIR="$repository/tests/output/test-ssh-evidence-package"
source "$repository/tests/lib/run_test.sh"

test_ssh_evidence_package() {
  python3 -I "$repository/tests/fixtures/ssh-evidence-package-tests.py"
}
run_test "package SSH observations and reject incomplete proof" test_ssh_evidence_package
summarize_and_exit
