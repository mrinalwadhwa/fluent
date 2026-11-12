---
name: native-bootstrap-status-preserves-failure-boundary
description: Validate ignored Codex connection-status frames without extending bootstrap deadlines or weakening activity rejection
metadata:
  type: architecture
---

Native Codex bootstrap distinguishes connection status from model activity.
When admitting a connection-status notification, validate its complete envelope
and parameters, including allowed keys, required field types, enumerated values,
and optional-field nullability. Matching the method name alone cannot establish
that a frame contains only connection status. Reject request IDs, unexpected
fields, unknown methods, and model activity through the existing uncertain-evidence
failure path; they must not become recoverable bootstrap timeouts.

Keep waiting for the original response under the original shared bootstrap
deadline. Ignoring an admitted notification must neither resend the request nor
restart the timeout. Exercise valid status variants, malformed frames after a
valid notification, and a continuous notification stream through the WebSocket
request path to prove these boundaries.

Related: [[reviewer-bootstrap-proof-spans-task-history]],
[[provider-outage-evidence-fails-closed]].
