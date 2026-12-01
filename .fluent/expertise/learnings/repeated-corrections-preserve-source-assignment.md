---
name: repeated-corrections-preserve-source-assignment
description: Carry the original correction assignment across a verified no-change Writer when its successor repeats the same inputs
metadata:
  type: architecture
---

A corrective Writer that completes with no change can leave a successor with
the same correction inputs. Keep the original assignment's source Writer,
candidate, findings, and evidence bound to the successor. A correction with
new inputs gets a fresh assignment sourced from the preceding Writer.

To admit inheritance, verify the exact input references, unchanged candidate,
and managed workspace binding. Revalidate the predecessor's saved no-change
declaration against its accepted output and rehash any required Tester
artifacts it names. Each correction input needs a binding in the declaration's
verified inspection or in the assignment evidence. Use the shared lineage
contract in assignment preparation, Writer launch, and recovery that acts on
the reservation.

Related: [[corrective-writers-preserve-candidate-lineage]],
[[no-change-output-binds-preserved-commit]],
[[recovery-contracts-form-neutral-boundary]].
