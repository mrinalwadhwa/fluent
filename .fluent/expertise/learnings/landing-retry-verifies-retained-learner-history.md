---
name: landing-retry-verifies-retained-learner-history
description: Verify successful Learning and settled native invocations before treating prior Learn Tasks as landing history
metadata:
  type: architecture
---

A failed landing can retry after successful Learning even when the Attempt
retains failed native Learn Tasks or interrupted Learn Tasks still recorded
as Executing. Verify the digest and identity of the managed handoff against
the Work Item, Attempt, and Merge Candidate. Match the latest logical run to
a completed Learn Task with successful child settlement. Require recorded
interruption proof for earlier Executing Learn Tasks and verify each retained
invocation's identity, inactive lease, and retired execution. Preserve those
records when retrying, and reject unrelated unresolved Tasks.

Validate the retained Learn gates against the candidate that entered landing.
When capture produced an expertise successor, follow the retained gates back
to the original Tester and verify the bound gate and Tester artifacts. A
later landing Rebase can move the current Writer output and Merge Candidate
pointers, so authenticate its history to recover the original proof identity
and independently check the exact clean checkout that landing may use.

Related: [[learner-launch-proof-binds-task-and-generation]],
[[rebase-preserves-review-invalidation-provenance]],
[[capture-landing-owns-exact-tester-evidence]].
