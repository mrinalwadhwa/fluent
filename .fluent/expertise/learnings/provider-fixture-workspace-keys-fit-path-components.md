---
name: provider-fixture-workspace-keys-fit-path-components
description: Give workspace-scoped provider fixtures stable, fixed-length storage keys so deep Attempt worktrees can persist and resume sessions
metadata:
  type: testing
---

When a hermetic provider double stores a session per Fluent Attempt workspace,
derive a stable, fixed-length directory key from the canonical workspace path
the child observes. A digest of the filesystem-encoded path preserves workspace
identity across launches and keeps the key short. Flattening the whole path into
one directory name can exceed the filesystem's per-component byte limit even
when every component of the workspace path is valid. The key is part of the
fixture's storage layout.

Exercise this boundary by nesting the fixture project under individually valid
components. Check that the launched child sees a workspace path whose flattened
form exceeds the component limit. Run the Writer and a corrective Writer
through Fluent, and verify that the second launch resumes the same session and
appends to the transcript under the same private configuration directory.

Related: [[release-fixture-roots-cover-managed-worktrees]],
[[external-adapter-contract-tests-drive-real-protocol]],
[[route-tests-drive-real-launch-wiring]].
