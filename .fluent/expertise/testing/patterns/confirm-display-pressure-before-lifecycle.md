# Confirm display pressure before lifecycle events

## Context

Use this pattern when a terminal integration test withholds display reads to
exercise detach or worker shutdown. A fixed setup sleep neither proves pressure
nor needs to be repeated for every lifecycle outcome.

## Mechanism

Create a fresh per-scenario signal directory. Keep the real attachment, lease,
transport, and controlling PTY. Arm the output producer only after the driver
observes full-screen paint and stops consuming display bytes, so startup and
previous attachments cannot satisfy readiness.

Report pressure only with output still queued: first observe sustained lack of
write readiness, then attempt a nonblocking write and require `BlockingIOError`.
Keep servicing input while output is blocked. Bound the driver's receipt wait
and fail with the scenario and mode if pressure never forms. Reject a receipt
that exists before arming. Exercise both a blocked producer and a drained
producer through the same fixture protocol.

Trigger the lifecycle event only after that receipt. For eventual-drain cases,
wait for the existing action receipt before resuming reads. For unread cleanup,
keep withholding reads until local settlement and terminal restoration complete.
Retain representative prolonged stalls for behavior that depends on elapsed
time; a pressure handshake does not replace sustained-pressure coverage.

## Example

`tests/fixtures/ssh-terminal-client.py` reports pressure after queued output has
remained unwritable for 200 ms and a write fails. The five-second
`wait_for_pressure` deadline in `ssh-terminal-handoff.py` bounds setup without
assuming a fixed setup duration. The fixture uses 16,000 output lines through
the production SSH helper and full-screen path for lifecycle scenarios; the
driver never drains its controlling PTY during the handshake. This fills the
finite display path instead of merely recording that output was enqueued.

`ssh_fullscreen_pressure_probe_rejects_unpressured_fixture` checks timeout,
stale-receipt rejection, and a real drained producer. The existing client
pressure test checks reporting and detach without draining. Optional
`FLUENT_SSH_PTY_EVIDENCE_DIR` JSON records full-screen paint, pressure, trigger,
local settlement where required, and resumed reads in sequence. Keep these
fixture observations separate from real OpenSSH/tmux host acceptance.
