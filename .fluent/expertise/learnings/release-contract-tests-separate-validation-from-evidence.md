---
name: release-contract-tests-separate-validation-from-evidence
description: Exercise release manifest variations through the production validator while retaining CLI coverage for committed inputs, evidence bindings, and read-only verification
metadata:
  type: testing
---

Release acceptance has two distinct test boundaries: validate the mandatory
manifest commands and verify their reviewed, exact-candidate evidence. Exhaustive
manifest variations can call the production validator directly without building
a complete Work lifecycle fixture for every variation. Load the valid fixture
from `.fluent/release-host.yaml`, establish that it passes, then independently
remove or alter commands and their required properties. Keep the mandatory
command set independent of that fixture.

Retain public `fluent tester verify` journeys for absent, truncated, and altered
committed contracts and historical compatibility. Keep separate integration
coverage for missing host Plan rows and tampered or absent evidence and reviews.
Validator tests cannot establish those evidence bindings. The CLI assertions
must also prove that verification leaves Work records and artifacts unchanged
and does not execute configured commands. Reducing repeated manifest fixtures
does not justify reducing those assertions or the evidence-binding cases.

Related: [[extract-logic-to-avoid-test-duplication]],
[[release-host-contract-stays-independent]],
[[behaviors-test-citation-sync]].
