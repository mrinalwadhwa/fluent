---
name: superseded-history-requires-recovery-provenance
description: Admit retained Superseded Tasks to Learner retry only when recovery evidence accounts for every one
metadata:
  type: architecture
---

A Superseded Task can remain in a completed Attempt after supported Writer
recovery. Before queue admission, claim, or foreground Learner retry treats the
Attempt as complete, account for each retained Superseded Task through its
recovery owner. Writer-completion recovery binds its authority artifact and
operation to a completed replacement Writer. Verification retirement binds its
immutable audit and operation to the canceled Writer's preserved assignment
and resulting Task record. Lifecycle recovery verifies retirement authority
and passes the verified Task IDs into the neutral Writer-completion validator.
The combined authorized Task set must equal the retained Superseded set, with
one authority per Task.

Exercise this rule through the public recovery and retry commands. Build the
positive fixture with supported recovery, then check that retries preserve the
stored Task evidence and Merge Candidate identity. A synthetic Superseded Task
proves only that structural validation accepts its shape, not that the route
admits legitimate recovery history.

Related: [[recovery-contracts-form-neutral-boundary]],
[[test-fixtures-use-production-state]], [[route-tests-drive-real-launch-wiring]].
