---
name: ssh-lifecycle-tests-confirm-display-pressure
description: Trigger SSH lifecycle tests only after fresh blocked-producer proof while retaining separate sustained-pressure coverage
metadata:
  type: testing
---

The SSH full-screen fixtures must establish display pressure before testing
detach or worker settlement. A paint marker or setup sleep alone cannot prove
that the display path is blocked. Arm a fresh per-scenario probe after paint,
withhold driver reads, and require queued output, sustained lack of write
readiness, and a failed nonblocking write before triggering the lifecycle event.
Reject stale receipts and bound the wait with mode and scenario diagnostics.

Preserve the Observe/Control and lifecycle scenario matrix. Eventual-drain cases
check the action receipt before resuming reads; unread cases require local
settlement and terminal restoration while reads remain withheld. Keep separate
prolonged-stall checks for elapsed-time behavior, and verify that a drained
producer cannot satisfy the pressure probe. Hermetic fixture receipts do not
replace real OpenSSH/tmux host acceptance.

See [Confirm display pressure before lifecycle events](../testing/patterns/confirm-display-pressure-before-lifecycle.md)
for the fixture protocol. Related: [[ssh-nextest-policy-protects-fixture-deadlines]],
[[terminal-host-tests-exercise-live-boundaries]].
