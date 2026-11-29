---
name: recheck-assessment-consumes-verified-bytes
description: Assess reviewed failed-command rechecks from the same artifact bytes used to verify their stored digests
metadata:
  type: architecture
---

Fluent's verification assessment revalidates reviewed failed-command recheck
proof against its managed artifact paths and stored digests. Use the bytes
from each verified read to decode the manifest and results, derive the
required command log bindings, and assess the command. The artifact paths
can resolve to different content after that read. Keep the path-and-digest
comparison and parsing tied to the same read within each assessment.

To exercise this boundary, replace each artifact immediately after its
controlled read through the shared production reader. Check that the reader
consumes the captured bytes and reads the artifact once. Separately, change
an artifact before assessment to verify that a stale binding withholds proof.

Related: [[accepted-proof-selection-revalidates-original-sources]],
[[required-checks-outlive-individual-results]].
