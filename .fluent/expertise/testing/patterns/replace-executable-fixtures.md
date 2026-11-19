# Replace executable fixtures atomically

## Context

Use this pattern when a test rewrites a provider, sandbox wrapper, or built
executable between invocations at the same path. On macOS, truncating a script
that already ran can leave subsequent invocations executing stale behavior,
returning empty authentication output, or exiting before the new body runs.

## Mechanism

Write the complete replacement into a new file in the destination directory,
then rename it over the old path. Restore the required executable permissions
before the next invocation. Keep replacement inside the existing fixture writer
so every caller benefits, including wrappers rewritten by two fixture helpers.

In Rust, use `fluent::atomic_write::atomic_write` and then set the fixture's
permissions. In a shell build double, write and chmod a temporary output beside
the target before moving it over the published executable. Each rebuild must
create a fresh file rather than truncate the old output.

Keep real readiness probes and behavioral assertions. Verify the test's state
transition through the rewritten executable; changing provider authentication
or adding retries would obscure a fixture publication failure.

## Example

`tests/binary.rs:write_mock_executable` publishes provider and `sandbox-exec`
replacements through the existing atomic writer. The Learner readiness,
interrupted Writer recovery, and usage-limit journal regressions all invoke
replacement providers without weakening their assertions.

The build double in `tests/behaviors/operations/test-release-script.sh` writes
`fluent.next`, makes it executable, and moves it over `fluent` before the release
script invokes it. This preserves every proof-refusal scenario and leaves real
release host requirements unchanged.

Test result extractors need the same treatment. When a fixture replaces a
tracked executable, preserve its executable permissions after atomic writing.
Exercise both an invocation already waiting for input and a later invocation:
the old process must finish its original body, and the later one must use the
replacement. `rewritten_fixture_executable_preserves_active_invocation` in
`src/work_merge_executor.rs` covers this without depending on cached execution
state reproducing during an isolated run.
