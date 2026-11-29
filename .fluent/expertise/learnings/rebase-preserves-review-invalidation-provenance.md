---
name: rebase-preserves-review-invalidation-provenance
description: Authenticate the full landing Rebase chain to recover the original proof identity and authorize the live tip
metadata:
  type: architecture
---

Capture landing may rebase a Merge Candidate after its ordinary Reviews pass.
The rebase can rewrite the final Writer output and make a diff against the new
target hide paths that Writer changed. Record each Rebase's actual input
checkout HEAD and settled output tip. A completed Rebase can move HEAD before
Fluent publishes either candidate pointer, so another Rebase can start from
an unpublished tip while the saved candidate still names an earlier commit.

Authenticate the complete chain in the shared read-only recovery contract.
Use the original input to reconstruct ordinary review coverage and to locate
retained Learning proof. Use the latest completed tip to authorize an
unpublished live HEAD. A no-op retry still carries the original proof identity
forward. Equal contents on the target do not restore a Review invalidated by
an earlier Writer change.

Before landing, bind each retained ordinary Review to the Writer that produced
its candidate and require every currently applicable role. A Review bound to
an unrelated existing commit must not gain credit merely because that commit
exists. A published landing autofix can bridge two Rebase Tasks when its input
descends from the preceding Rebase output and the saved Writer and Merge
Candidate provenance agree. The next Rebase can rewrite that fix. Require the
live checkout to match the published candidate or the exact authorized
unpublished tip before landing continues.

Related: [[ordinary-review-coverage-follows-writer-history]],
[[capture-landing-owns-exact-tester-evidence]],
[[landing-retry-verifies-retained-learner-history]].
