# Measure v0.8.0 Tester variability

The historical results localize the slowdown to fixture-heavy Rust CLI tests,
but do not establish its historical cause. Focused repeats reproduce timings
near the final Tester, and quantify substantial Git subprocess work. They do
not reproduce the slow baseline. No concurrency, test selection, baseline reuse,
or release-host policy changed during this investigation.

## Compare the preserved results

The managed `0000-tester-results.json` and `0001-tester-results.json` inputs have
SHA-256 digests, respectively:

- `176f9d4e0f96588481aa02e65a54f5cc56f1f2fdfa485f32597de1c29e4e9077`
- `0e85201a812768c0c5221def0dd3902a8819ab5571c29375ab5f6abc83fbe2cc`

The comparison checks every exact test ID, structured identity when present,
harness, status, command text, and command exit status. Both snapshots contain
4,315 unique test IDs: 4,283 pass and 32 skip. Each test is associated with its
harness's command in the saved comparison. All command exits succeed.

| Command | Baseline minutes | Final minutes | Difference minutes |
|---|---:|---:|---:|
| Rust and its build/fixture prelude | 120.698 | 30.616 | 90.082 |
| Shell scripts and their build prelude | 18.661 | 11.821 | 6.840 |
| Total command wall time | 139.359 | 42.437 | 96.922 |

Summed Rust test durations fall from 25,593.344 to 6,234.343 seconds. The
`fluent::binary` tests alone fall from 22,272.534 to 4,291.336 seconds: about
93% of the aggregate Rust duration difference. Aggregate durations overlap under
nextest and must not be added to command wall time.

At the unchanged four-thread setting, aggregate Rust durations divided by four
are lower bounds of 106.639 and 25.976 minutes. Subtracting those bounds from
Rust command wall time leaves 14.059 and 4.640 minutes. Thus the Rust command's
90.082-minute difference decomposes arithmetically into an 80.663-minute change
in this lower bound and a 9.419-minute change in the residual. This accounts for
the command gap without assigning a cause: the residual combines build/setup,
underoccupied workers, scheduling, and other overhead, not measured Cargo time.
All shell test durations are null; their individual costs cannot be recovered
from these inputs. Null durations remain null in the comparison artifact.

## Repeat divergent fixtures

Measure the largest per-test difference and an independent full-Attempt fixture,
twice, on candidate `9b3b140256358eef6d02e7f9bae3f465d9315b6f`:

| Test in `fluent::binary` | Baseline seconds | Final seconds | Repeat 1 seconds | Repeat 2 seconds |
|---|---:|---:|---:|---:|
| `release_verify_rejects_missing_or_truncated_host_contract` | 717.098 | 125.812 | 103.569 | 103.542 |
| `workflow_cleanup_retains_pending_recovery` | 416.099 | 9.503 | 9.483 | 9.129 |

Both tests pass in both repeats. The selected command retains four nextest
threads, but has only two eligible tests, so it does not recreate full-suite
contention. The release test constructs fresh repositories and full Attempts
for absent, truncated, altered, and valid host contracts; its helper attaches
synthetic host evidence and drives the normal lifecycle. The cleanup test runs
and lands a full Attempt and exercises recovery. These tests execute synthetic
fixtures, not the real release-host commands.

A temporary C wrapper intercepts PATH-resolved Git and Cargo children, retaining
monotonic wall time, wait4 CPU/resource counters, and exit codes. It records
only the tool and first argument, not prompts or complete arguments. Across the
two-test workload, the repeats record 6,059 and 6,054 Git children, totaling
75.657 and 75.522 seconds of child wall time, and 55.517 and 55.901 seconds of
child CPU time. Maximum individual Git waits are 0.349 and 0.287 seconds.
These aggregate child times overlap and cannot be assigned to one test or
subtracted directly from suite wall time. The wrapper adds fork/wait and log
cost; no uninstrumented control quantifies that perturbation.

Cargo reports 10.59 and 0.18 seconds to prepare the focused test binaries. Whole
profile invocations take 116.216 and 104.734 seconds. Only the outer Cargo
nextest invocation is observed; these fixtures do not launch nested Cargo builds
through the instrumented PATH. Thus local binary preparation explains much of
the invocation difference, while the fixture durations remain stable. This
observation does not establish the historical build or fixture-cache cost.

## Record the environment and limits

The environment fingerprint reports macOS 26.5.2 on arm64, 16 CPUs, 128 GiB RAM,
and Rust/Cargo 1.91.1. Both repeats reuse the assigned private `CARGO_HOME`,
existing candidate targets, and `.scratch`; they do not clear caches or access
the operator's global Cargo cache. Disk usage for `target/production`,
`target/test-support`, `.scratch`, and the private dependency cache remains
unchanged across repeats. `target/debug` changes during binary preparation.
Disk usage is an inventory, not evidence of filesystem page-cache hits.

Host-wide load and process inventories are unavailable here: `os.getloadavg()`
raises `OSError: Load averages are unobtainable`; launching `ps` raises
`PermissionError: Operation not permitted`; `sysctl -n vm.loadavg` returns no
usable output. The profiler retains these limitations and child resource
counters. Initial profiler attempts stopped at these restrictions before the
completed bounded repeats. The historical snapshots contain no host load,
process CPU, cache inventory, or build-phase timings. Current resource counters
cannot reconstruct those historical conditions.

The supported finding is substantial repeated fixture/subprocess work with
stable current timings. Historical host contention, filesystem/cache effects,
process startup costs, and pre-test build waits remain plausible and unresolved;
none is a confirmed root cause of the 96.922-minute gap. A second full suite
would be expensive and would still lack historical host controls, so this
investigation stops at the focused evidence. A future controlled experiment
should collect host load and process/build timings in an environment that grants
those observations, before changing concurrency.

## Retain evidence and follow-ups

The Task artifact directory is
`.fluent/work/artifacts/20261110-235935-test-runtime-inputs/attempt-1/attempt-1-write-1/`.
It retains `timing-comparison.json` with every test, `profile-environment.json`,
`focused-profiles.json`, both focused nextest logs, both child JSONL logs,
`profile-command.c`, and `measure-tester.py`. The managed snapshots remain the
only historical inputs. From the candidate checkout, reproduce the comparison
with `python3 <artifact-directory>/measure-tester.py compare`; the `profile`
mode uses the retained `profile-bin` wrapper and the assigned private cache.
The exact selected nextest command is:

```sh
cargo nextest run --offline --features test-support --test binary --test-threads 4 -E 'test(=release_verify_rejects_missing_or_truncated_host_contract) | test(=workflow_cleanup_retains_pending_recovery)'
```

The wider assessment remains in the Work Item's `research.md`. Safe manual
baseline reuse, test-value consolidation, release-host evidence packaging and
applicability, and a controlled four-versus-eight-thread trial remain separate,
unapproved follow-ups. The exact-candidate final Tester and seven release-host
checks retain their existing contracts.
