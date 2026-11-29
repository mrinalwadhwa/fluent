---
name: tester-result-proof-reads-full-artifacts
description: Hash and parse full Tester results for proof while streaming native recheck logs and bounding metadata reads
metadata:
  type: gotcha
---

Canonical and recheck Tester results can legitimately exceed the size limit
for structured proof metadata. Use the managed Tester-results reader when
binding a result for planning or assessment. Hash the exact full buffer
passed to the parser so the digest identifies the data that informed the
decision.

During native recheck staging and verification, stream stdout and stderr
logs through the managed artifact reader. Hash the same bytes copied into
the extractor snapshot. Keep bounded reads for proof metadata such as
manifests and receipts. All three paths retain managed-path and regular-file
validation.

Related entries include [[native-recheck-proof-follows-completion-order]]
and [[accepted-proof-selection-revalidates-original-sources]].
