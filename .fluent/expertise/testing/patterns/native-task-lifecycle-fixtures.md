# Exercise native Task recovery with a managed child

## Context

Recovery reads the Task, execution record, and child receipt together. A
Writer sandbox can deny Unix socket binds and nested Seatbelt profiles,
which the native provider terminal needs to start.

## Mechanism

In a `test-support` build, scope the provider replacement to the test thread.
Launch and settle a child with `TerminalSession::start_owned_fixture` using
the invocation's actual `TerminalIdentity`. Return the fixture's outcome to
the public executor so it publishes the Task status and candidate state.
Retain the generated execution and receipt bytes to check that recovery
preserves them.

## Example

The landing tests in `tests/landing_recovery.rs` use
`with_native_launcher_for_test` to exercise the real Learner and Rebase
routes, including a failed invocation and its successful replacement.
