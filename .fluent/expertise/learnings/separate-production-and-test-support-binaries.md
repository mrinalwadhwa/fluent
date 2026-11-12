---
name: separate-production-and-test-support-binaries
description: Build production and test-support Fluent binaries in separate target directories during the declared Tester suite
metadata:
  type: testing
---

The declared Tester suite needs both a production Fluent binary and a binary
built with `test-support`. Build them under `target/production` and
`target/test-support` and point `FLUENT_PRODUCTION_BIN` and
`FLUENT_BIN_OVERRIDE` to those distinct files. Building both variants at
`target/debug/fluent` can replace a binary while a scheduler fixture is
running. Scheduler reuse compares the current executable's digest with its
recorded build identity, so that replacement makes a live coordinator appear
to have a different build.

Keep the separate paths in shell harnesses and tests that inspect the declared
Tester commands. Related: [[shared-service-ownership-spans-drain]].

Direct `std::process::Command` launches in Rust fixtures must honor
`FLUENT_BIN_OVERRIDE`, with `CARGO_BIN_EXE_fluent` as the fallback, just as
`fluent_cmd()` does. Otherwise setup and execution can select different builds
and runtime behavior. When a fixture must own unread pipes, retain that launch
mechanism and select the executable consistently. A wrapper that records launches
while running the actual fixtures can verify executable selection without
weakening their pressure or completion assertions.
