---
name: termination-fixtures-require-successful-delays
description: Require successful shell delays before side-effect markers in coder process-group termination fixtures
metadata:
  type: testing
---

Coder supervision tests use shell leaders and descendants with delayed file
markers to detect work that survives process-group termination. A group SIGKILL
can reach a child `sleep` before its waiting shell. With `sleep 1; write_marker`,
the shell can resume after the interrupted delay and write the marker before
receiving its own signal. That marker does not prove the process survived for
the intended delay.

Require the delay to succeed before writing each marker, using
`sleep 1 && write_marker` for both leaders and descendants. Preserve the
readiness barrier, PID-liveness checks, bounded completion, and failure-status
assertions; successful-delay gating makes the marker meaningful without
replacing the independent settlement checks.

Related: [[capture-pump-terminate-descendants-before-eof]],
[[release-fixture-process-group-ownership]].
