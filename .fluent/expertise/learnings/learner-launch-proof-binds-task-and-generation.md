---
name: learner-launch-proof-binds-task-and-generation
description: Bind retained native Learn execution to its managed Task path and launch generation before retrying
metadata:
  type: architecture
---

Native Learner retry needs a settled execution with its identity lock released
and terminal resources retired. A retained terminal descriptor must match the
exact Task and execution generation. Any retained `execution-receipt` must match
the execution's generation and child process identity. A receipt can move with
its execution record, so their agreement alone leaves the original Task unknown.

Without a terminal descriptor, recovery requires a host-written sibling of
`execution.json`. For a child launch, `execution-child` binds the managed,
project-relative Learn Task artifact directory and the launch generation after
the host validates the child receipt. Recovery requires both that binding and
the matching receipt. For a reservation that never launched a child,
`execution-unused` binds the same directory and generation when the receipt is
absent and the leader and process group are both zero. Both files encode the
directory and generation on two lines with a trailing newline. Publish the
unused proof under the execution lock before exposing the settled record, so a
failed proof write leaves the same reservation available to settle again.

Test launched failures with a child started and settled by the managed terminal
code. An unused reservation exercises a different proof path. For substitution
coverage, copy a different invocation's execution, receipt, and host binding
together, and verify that retry rejects them even when their timestamps fit.

Related: [[local-execution-identity-requires-receipt]],
[[managed-terminal-receipt-precedes-publication]],
[[test-fixtures-use-production-state]].
