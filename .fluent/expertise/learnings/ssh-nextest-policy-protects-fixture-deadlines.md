---
name: ssh-nextest-policy-protects-fixture-deadlines
description: Select the whole SSH integration binary early and reserve the full Nextest pool to protect attachment and transport deadlines
metadata:
  type: testing
---

SSH integration fixtures have attachment and transport deadlines that unrelated
test processes can consume. The default Nextest profile in
`.config/nextest.toml` selects the entire SSH integration binary with
`binary(=ssh_agent_sources)`, gives it elevated priority, and reserves every
configured slot for each case with `threads-required = "num-test-threads"`.
Priority orders cases; the slot reservation prevents other tests in the same
pool from running alongside them. Selecting the binary also covers cases whose
names do not start with `ssh_`.

Preserve the separate process-and-relay reservation when changing this policy.
The canonical `.fluent/tester.yaml` command uses the default profile and eight
slots; changing that command can change the scheduling contract even when the
TOML stays intact.

`tests/behaviors/operations/test-ssh-nextest-policy.sh` checks the parsed TOML
and active canonical command together. It runs the same validator against
in-memory negative mutations without rewriting checkout files. This proves the
configuration contract; actual SSH execution remains a separate verification
surface in the final Tester.
