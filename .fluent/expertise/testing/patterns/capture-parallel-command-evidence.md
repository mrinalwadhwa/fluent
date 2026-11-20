# Capture parallel command evidence through one supervisor

## Context

Use this pattern when several test commands must share one Task execution
identity without sharing an output or result channel.

## Mechanism

Launch one Fluent supervisor through `execution::output`, and let that process
start ordinary shell children in its inherited process group. Give each shell
its own anonymous stdout/stderr files, with close-on-exec descriptors for every
other command's captures. Redirect shell stdin too, so children cannot access the
supervisor's request. Only the supervisor writes its JSON result pipe.

Capture through anonymous files instead of draining shell output pipes to EOF:
a leaked descendant can retain a pipe indefinitely. After the shell exits, read
only the capture file's observed length and let the host's per-command settlement
inventory detect leaks. Create captures inside the command's settlement directory
or workspace so the sandbox can inspect its inherited descriptors.

Take every eligible command's settlement baseline before starting the supervisor.
Validate result indexes and completeness on the host, then write canonical logs
in declared order. Retain proven command output on supervisor failure, reject
unproven results, and never start extraction after an incomplete run.

## Example

`tester::run_parallel_commands` uses `tester_supervisor::serve` for the private
launch protocol. `tester_parallel_commands_preserve_ordered_results` proves
concurrency with a bounded two-way file rendezvous, rather than an elapsed-time
threshold. `tester_parallel_command_output_cannot_forge_peer_evidence` prints a
fake peer result and writes a fake peer log, then requires the host to retain the
peer's real nonzero exit and captured output. The binary cancellation test checks
all shell and descendant PIDs before fixture guards can clean them up.
