---
name: reviewer-bootstrap-proof-spans-task-history
description: Preserve native Codex bootstrap recovery eligibility across all Review Task launches and resume using host-owned proof
metadata:
  type: architecture
---

A native Codex adapter's settled bootstrap timeout proves only that invocation
stopped before prompt delivery. The Review Task executor must retain eligibility
across every launch: an earlier ordinary error, activity, or uncertain evidence
prevents a later timeout from qualifying the Task for bootstrap recovery.

Keep the `.codex-bootstrap-history` sidecar beside the host-owned Task record,
outside the provider's writable artifact area. Publish and sync unproven history
before execution; publish settled-timeouts-only history only after every launch
qualifies and workspace confinement succeeds. On resume, missing history is safe
only for a never-started Task. Pending, malformed, or conflicting history and
retained transcript or verdict paths exclude recovery. Check absence through
`symlink_metadata` so dangling links and inspection errors cannot count as absent
evidence.

Exercise mixed launch histories through the Review Task execution route, including
an ordinary failure followed by a settled timeout and retained progress across
resume. Isolated error-classifier tests cannot establish this Task-wide property.
The regression
`codex_bootstrap_recovery_rejects_prior_launches_and_retained_progress` covers
these boundaries in `src/work_task_executor.rs`.

Related: [[provider-outage-evidence-fails-closed]],
[[route-tests-drive-real-launch-wiring]],
[[terminal-coder-errors-bypass-retry-budget]].
