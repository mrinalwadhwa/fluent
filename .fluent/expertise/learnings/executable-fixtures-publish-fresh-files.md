---
name: executable-fixtures-publish-fresh-files
description: Replace executed fixture scripts through fresh files and preserve executable permissions to avoid stale macOS execution
metadata:
  type: gotcha
---

Fluent tests replace provider scripts, sandbox wrappers, extractors, and build
outputs at paths they have already executed. On macOS, truncating these files
can produce stale behavior or empty readiness responses on later invocations.
Publish a fresh file through the shared atomic writer and restore executable
permissions; keep this behavior in the common fixture helper.

Verify both an invocation held open across replacement and a later invocation:
the active process must finish its original script and the next process must
run the replacement. Preserve provider readiness checks and existing assertions
rather than masking fixture publication failures with retries.

See [Replace executable fixtures atomically](../testing/patterns/replace-executable-fixtures.md)
for the Rust and shell mechanisms. Related: [[atomic-write-replace-through-utility]].
