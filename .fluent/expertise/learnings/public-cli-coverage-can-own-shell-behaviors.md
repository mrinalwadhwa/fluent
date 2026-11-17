---
name: public-cli-coverage-can-own-shell-behaviors
description: Rust integration tests that invoke the real CLI can retain behavior coverage when duplicate shell cases are removed
metadata:
  type: testing
---

Fluent's Rust integration tests can own a user-visible behavior regression when
they invoke the real CLI and inspect its persisted effects. A behavior does not
require a duplicate case in `tests/behaviors/operations/` solely because the
retained test is written in Rust.

Before removing a shell case, compare its assertions with the retained public
CLI test and verify that the retained test covers every required effect. For a
rejected landing command, this includes the diagnostic, target ref, candidate
state, and the absence of handoff or queue effects required by the behavior.
Preserve independent shell scenarios and their runner registrations; shared
fixture setup alone does not make cases redundant. Keep behavior citations
pointing to the retained test and require passing exact-candidate evidence.

Related: [[behaviors-test-citation-sync]],
[[declared-behavior-tests-must-exist-before-land]],
[[shell-test-evidence-uses-script-path]].
