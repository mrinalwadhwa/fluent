---
name: pending-recovery-uses-published-work-root
description: Use the published Work root to distinguish live recovery admission from replay against retained evidence
metadata:
  type: architecture
---

Fluent writes Attempt and Task records before it publishes the Work Item root.
After an interruption, a split Task can already show the recovery's terminal
state. Use the transition recorded in the published root to decide whether the
recovery took effect.

For an unpublished transition, enforce the live admission predicates at the
shared transaction applier. Ordinary recovering reads reach that applier just
as explicit retries do. For Writer reservation release, the applier checks
the unused artifact area and exact clean managed checkout, and rehashes the
correction evidence referenced by the saved no-change declaration. Validating
the declaration digest alone leaves changes to its referenced files invisible.
Once the root records a Writer reservation release, exact replay uses the
original candidate and resolution. Landing can rewrite the preceding Writer's
output or retire the checkout. Reconstruct the release binding from the
released Task and its recorded write workspace, the preceding completed
Writer's identity, and the retained declaration in that Writer's managed
artifact area. Rehash the declaration and compare the reconstructed binding
with the published operation so edits to the declaration bytes or released
Task still fail validation.

When exercising this boundary, settle candidate-bound verification separately
for each new landing tip. Exact release replay confirms the historical
operation, while a fresh attachment and passing targeted Tests Review show
that recovery can proceed on the new candidate.

Related: [[reused-recovery-authority-revalidates-publication]],
[[split-record-recovery-tests-cover-child-publication]],
[[old-reader-fences-use-recognized-wire-fields]],
[[failed-landing-host-proof-is-retry-scoped]].
