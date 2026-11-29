---
name: learner-run-directories-precede-reservations
description: Distinguish unused managed headless Learner allocation directories from settled execution and logical Learning runs
metadata:
  type: gotcha
---

Fluent allocates a managed Learner invocation directory before it can reserve
execution. The first settled headless execution may therefore have an
invocation number greater than one, even when it belongs to the first
logical Learning run.

When recovering predecessor-only or mixed-version headless history, require
the canonical allocation directory sequence through the last referenced
slot. Accept an unreferenced slot only when its directory is empty. A missing
directory makes the sequence incomplete, and a populated unreferenced slot
makes execution history unverified. Use the Work references, settlement
windows, and child receipts to establish the execution history. Directory
numbers alone establish allocation order.

Related [[learner-launch-proof-binds-task-and-generation]] and
[[learner-predecessor-capture-reconstructs-proof]].
