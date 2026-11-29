---
name: learner-predecessor-capture-reconstructs-proof
description: Authenticate an unbound predecessor capture with settled execution, exact checkout history, and a reconstructed passing gate
metadata:
  type: architecture
---

Predecessor capture can leave an expertise commit and a passing Learner gate
without a durable digest in the Attempt. To recover that invocation, Fluent
requires the checkout reflog to identify the exact expertise successor of the
reviewed commit within the independently verified settlement window. A clean
checkout with equivalent expertise content alone cannot identify the commit
the original invocation produced.

Fluent reconstructs the gate for the exact successor and compares the full
serialized bytes with the retained gate before binding its digest. When an
executable project check is configured, replay runs in a disposable checkout
and must pass with the same log bytes. The original gate and log remain in
place. Exercise this compatibility route with predecessor-produced state
where possible, and invalidate each independent proof in isolation to verify
that the public retry withholds readiness.

Related [[learner-capture-proof-precedes-publication]],
[[legacy-evidence-compatibility-stays-isolated]], and
[[semantic-validation-tests-reach-target-branch]].
