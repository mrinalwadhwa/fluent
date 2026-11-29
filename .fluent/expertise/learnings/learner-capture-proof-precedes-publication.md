---
name: learner-capture-proof-precedes-publication
description: Persist the accepted capture gate, canonical Tester digest, and invocation draft proof before advancing a candidate with retired corrections
metadata:
  type: architecture
---

When capture Learning advances a Writer with audited retired corrections,
Fluent records the accepted invocation's exact candidate gate and canonical
Tester digests in the Work model before publishing the new Writer and Merge
Candidate pointers. The same settlement records a digest of that invocation's
submitted draft or explicitly records its absence. An absent submission
produces an empty handoff, while a missing snapshot with a recorded digest
blocks recovery. A draft from an earlier invocation supplies no input to the
current handoff.

Foreground retry can finish the authenticated invocation while Learning is
still in progress and the Merge Candidate still points to the reviewed
commit. The checkout must hold the exact clean expertise successor bound by
the proof. Retry verifies those bindings before provider preparation and
finishes through ordinary Learning finalization. Preserve the proof during
split-store writes and journal replay, including the revision whose
candidate pointers still name the reviewed commit.

Related [[landing-retry-verifies-retained-learner-history]],
[[superseded-history-requires-recovery-provenance]], and
[[old-reader-fences-use-recognized-wire-fields]].
