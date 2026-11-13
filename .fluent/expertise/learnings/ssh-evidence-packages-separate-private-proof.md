---
name: ssh-evidence-packages-separate-private-proof
description: Keep raw SSH proof external while attaching complete observations and a digest-bound, bounded projection
metadata:
  type: architecture
---

The SSH host journey keeps raw terminal captures, source configuration, and
dashboard home data in a private external evidence directory. Its attachment
carries complete required action/result observations, source identity digests,
and a manifest of required retained files with relative paths, sizes, and
SHA-256 digests. It excludes the dashboard home. Terminal selections expose
only fixed interface labels with offsets into the hashed original capture;
they cannot establish complete rendered frames or prove operator observations.

Preserve this boundary when extending the journey or its packager. Validate
every required input and recheck its bytes before publication. Reject missing,
empty, symlinked, nonregular, changed, or inconsistent proof. Keep required
observations complete: reject an oversized serialized attachment rather than
truncate observations to fit. A failed run retains raw proof and an incomplete
marker while withholding passing artifacts; use a new directory for a new run.

Observation checks reject terminal controls and configured source identities,
but cannot recognize arbitrary secrets in free text. The operator must inspect
the document before attachment. Reviewers receive the JSON snapshot and may
request bounded additional proof; package creation and attachment still require
Targeted Tests Review before the host obligation can pass.

See [SSH host evidence](../../../docs/ssh-agent-sources.md).
Related: [[release-host-contract-stays-independent]],
[[accepted-proof-selection-revalidates-original-sources]].
