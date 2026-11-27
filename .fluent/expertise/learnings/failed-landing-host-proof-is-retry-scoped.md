---
name: failed-landing-host-proof-is-retry-scoped
description: Bind host proof for a failed post-rebase Tester occurrence to the retained run and require an explicit fully revalidated landing retry
metadata:
  type: architecture
---

A failed exact post-rebase Tester run may supply a required host check only
while its Merge Candidate remains failed, unmerged, and unapplied. Reconstruct
that check from one retained verification run: require unique results, manifest,
and target-baseline artifacts from the same run; bind their bytes and command
logs; and revalidate the candidate, target, Tester configuration, extractor,
ordered command occurrence, applicability, complete result summary, and process
settlement. Commands that require protected permissions are not eligible for
host-evidence replacement through this route.

Give this authority distinct persisted provenance from ordinary Attempt Tester
evidence. Its identity includes the Merge Candidate, Tester configuration
digest, and command index, so duplicate command text cannot collapse separate
occurrences and an older reader cannot interpret the new authority as an
ordinary required check.

Attaching evidence preserves the failed landing result and schedules a targeted
Tests Review. It does not reopen the Merge Candidate, change the retained run,
or grant merge authority. A passing targeted Review completes only its bound
check; the operator must explicitly retry landing. That retry revalidates the
accepted evidence, ordinary Reviews, Learning, current candidate and target,
and every other landing failure before it may fast-forward. Candidate, target,
configuration, extractor, source-artifact, or review drift invalidates the
proof, and proof for one command occurrence never excuses another failure.

Related: [[capture-landing-owns-exact-tester-evidence]],
[[ordinary-review-coverage-follows-writer-history]],
[[reviewed-host-proof-keeps-baseline-attribution]],
[[old-reader-fences-use-recognized-wire-fields]].
