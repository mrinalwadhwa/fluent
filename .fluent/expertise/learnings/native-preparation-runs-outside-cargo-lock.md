---
name: native-preparation-runs-outside-cargo-lock
description: Audit native dependency preparation before overlapping Tester commands because Cargo does not serialize the install receipt writer with build.rs
metadata:
  type: gotcha
---

Fluent's Rust Tester command prepares native terminal dependencies before
invoking Cargo. That preparation rewrites the install receipt that `build.rs`
validates. The shell Tester command also starts with a Cargo build that reads
those prepared inputs. Cargo's target lock does not serialize the preparation
script with that build, so the commands are not independent merely because both
eventually invoke Cargo.

Keep the project's Tester commands sequential until the shared preparation and
its mutable outputs have been isolated or explicitly ordered. Audit setup and
build-script inputs before enabling `parallel_commands`; a successful sequential
suite cannot establish that concurrent preparation is safe or faster.
