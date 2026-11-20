---
name: tester-success-tests-consume-command-evidence
description: Exercise an opt-in Tester mode through successful extraction and normalized passing records rather than relying on command-output or rejection tests
metadata:
  type: testing
---

When adding a Tester execution mode, cover its successful gate explicitly.
Tests that inspect command records, discard the returned outcome, or use an
extractor that always emits an empty list can pass even if the mode never
returns `TesterOutcome::Passed`. The project's canonical configuration may
remain sequential, so a green final suite alone does not exercise an opt-in
mode's successful gate.

Use eligible, successful commands and an extractor that consumes the published
command evidence. For concurrent execution, have extraction verify that all
commands finished, their outputs were published, and guarded commands have
clean process-settlement evidence. Assert the passing outcome, absence of a
persisted harness error, normalized test identities, and retained passing
records and summary. Keep prerequisite, failure, and cancellation cases separate
so they cannot substitute for successful extraction.

Related: [[tester-readiness-shares-production-boundary]]. See
[Capture parallel command evidence](../testing/patterns/capture-parallel-command-evidence.md)
for the command rendezvous and capture pattern.
