---
name: native-recheck-proof-follows-completion-order
description: Preserve native recheck proof registration order as the order for granting, revoking, and restoring assertion credit
metadata:
  type: architecture
---

Fluent appends a native recheck proof reference in the locked Work model
transaction that completes its Tester Task. The assessment replays valid
registrations in that persisted order. Preserve their relative order when
rewriting or migrating Attempt artifacts. Task planning order, artifact paths,
and timestamps can differ from the registration order. Reordering can change
the effective verdict or put a chained recheck ahead of the source proof it
needs to validate.

Credit belongs to a structured assertion identity at its original command
occurrence in the full Tester configuration. Map a subset's local positions
back to those occurrences. If a result supplies no local position, infer it
only when the harness occurs once in the full configuration. A later valid
recheck's executed failure revokes credit for that pair even when an alias
passes in the same run. A later sole executed pass can restore credit.
Skipped or unrun aliases, duplicate passes with no failures, and invalid
proofs leave existing credit as it was.

Related entries include [[required-checks-outlive-individual-results]] and
[[rust-test-evidence-preserves-native-qualifiers]].
