---
name: cancellation-episodes-have-distinct-ledger-entries
description: Record each explicit Attempt cancellation by request identity even when the Attempt status stays the same
metadata:
  type: architecture
---

An Attempt can receive a new explicit stop while it is already paused. The
Work model records a request-bound cancellation entry in the same transaction
as the stop, even when the ordinary status transition would be suppressed.
Settling or repeating the same request preserves that entry. A later request
has its own identity and requires its own resume authority.

When recovery uses a stop that has already been consumed, establish which
recorded operation consumed that exact stop. A required-check evidence
attachment can consume it while its targeted review is still pending, and
the attachment can concern an independent check. Validate that resume lineage
and the accepted proof for the recovery action independently.

Related links include [[model-owned-lifecycle-transition-ledger]] and
[[scheduler-resume-requires-explicit-dispatch-intent]].
