---
name: provider-readiness-crosses-reservation
description: Retain prepared provider admission across reservation and recheck Writer readiness before consuming invocation or fallback eligibility
metadata:
  type: architecture
---

Provider admission has one shared `CoderKind`-keyed boundary
(`provider_readiness::ProviderReadiness::prepare`) for configured setup and
autonomous Writer, Reviewer, Learner, and Rebase launches. Provider adapters at
this boundary must verify only local command and authentication readiness: they
must not start an interactive session or request model inference. When a
provider returns structured authentication status, parse and validate the
declared state rather than treating a successful process exit as proof of
authentication.

Configured setup may add a separate check before mutation when first-use
confidence requires more than local authentication. Claude configured init does
this with one bounded, safe-mode, tool-free response from every distinct
selected model. Keep that canary outside `prepare`: it proves only that the
chosen model answers now, is not retained as a launch capability, and must not
make autonomous phase admission consume model quota before reservation.

Do not assume a provider's isolated `HOME` can locate host credentials. On
macOS, the `security` command derives its default Keychain search list from
`HOME`; a clean worker home can therefore make a valid login Keychain appear
empty. A host credential bridge should address the effective Unix account's
login Keychain explicitly, then pass only the supported credential into the
prepared provider environment. Never copy the Keychain or credential into the
worker home.

Run initial readiness before a phase records its durable in-progress reservation.
If readiness prepares a launch capability, such as the private Codex worker
environment, retain the complete readiness object through the reserved launch
rather than reconstructing a provider-specific subset.

Writer setup and the pre-Writer baseline can outlive that initial admission.
Recheck volatile readiness and native capabilities before launch with the
retained readiness object. `ProviderReadiness::recheck` must preserve the admitted
Codex home and restored sessions rather than prepare a replacement worker.
A late prerequisite failure pauses the same Task resumably and bypasses generic
coder retries.

Run these fallible launch checks before `claude_session::begin_invocation` or
`reserve_fallback` writes invocation or fallback markers. Those durable markers
consume recovery eligibility even when no provider process starts; a prerequisite
failure must leave the one fresh-session fallback available for the same Task.
The shared validator and admission/launch ownership are recorded in
`decisions.md` under “Validate native Writer inputs before the baseline.”

Launch-route regressions must distinguish the boundaries: initial admission
failure leaves the phase unreserved and never starts the baseline or coder;
a provider change after admission prevents launch. For continuation recovery,
assert absent invocation/fallback markers after a late failure, then restore
readiness and prove the same Task launches with its retained home and candidate
ancestry. Do not require exactly one readiness probe across Writer setup.

Related: [[atomic-task-start-reservation]],
[[route-tests-drive-real-launch-wiring]],
[[sandbox-preflight-uses-admitted-private-home]].
