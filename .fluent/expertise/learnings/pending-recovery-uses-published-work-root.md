---
name: pending-recovery-uses-published-work-root
description: Use the published Work root to distinguish pending recovery authority from committed history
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
Once the root records the release, exact replay validates the retained audit
without requiring the checkout and artifact directory to stay in their
pre-release state.

Related: [[reused-recovery-authority-revalidates-publication]],
[[split-record-recovery-tests-cover-child-publication]],
[[old-reader-fences-use-recognized-wire-fields]].
