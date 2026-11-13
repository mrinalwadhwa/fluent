---
name: shell-tester-selection-executes-configured-loop
description: Verify canonical shell Tester selection by executing its configured loop and comparing exact script multiplicities
metadata:
  type: testing
---

The canonical shell Tester in `.fluent/tester.yaml` selects operation and skill
scripts by glob. Compatibility wrappers can execute a harness that the same
glob already selects directly. Keep the wrapper available for direct callers,
but exclude it from canonical selection when it would replay that harness.

Verify selection by executing the actual configured loop with a temporary
`bash` runner double that records each script path. Compare the selected paths
as a multiset against the operation and skill globs minus the explicit wrapper
exception. A set comparison would miss duplicate execution; a copied loop would
miss configuration regressions.

Have the runner fail a selected harness and assert that the loop still runs
every other selected script, reports the failure, and returns nonzero. The
selection check exercises orchestration without recursively running its own
script or the expensive harnesses.

Related: [[extract-logic-to-avoid-test-duplication]],
[[shell-test-evidence-uses-script-path]].
