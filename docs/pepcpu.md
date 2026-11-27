# Submit-thread ports from foxhound

Source: pepezin-ai/VIctory-NVIDIA (foxhound), `pepezin/main` at
`9d6300fa2`; merge-base with base7900 `0a4356653`. Target: `port-pepcpu`.
All new switches default off. No launch preset is changed.

## 1. Fresh host lists — adapt

From pepezin-ai VIctory-NVIDIA (foxhound) `a7b86676e`.
`VICTORY_FRESH_OPEN=1`, flippable as `FRESH_OPEN`.
The source enables it by default; this port requires an explicit opt-in.

Both detach paths leave new/recycled replacement lists open. Their next
reset skips only the D3D allocator/list reset when nothing accessed the
wrapped command list or changed the host epoch. Other reset bookkeeping,
OOM retry, queries and pool/reaper ownership remain as before. Repeat
submission without reset closes the replacement before taking it to run.

The source's title-call serial does not exist here. Its freshness certificate
is replaced with an armed mark in `Rec`: every dereference and nonempty
barrier call dirties it (including barriers held for later). The host epoch
also catches deferred changes. Read-only accesses conservatively lose reuse.
An old mark remains consumable after a flip off; future replacements close
normally. GPU-pass and diagnostic timestamp recording use the old path
because creation/reset already emitted queries. The mark adds one relaxed
load/branch at wrapped list accesses, even off; no increments while unarmed.

One-second counters report lists left open, resets kept and later closes.
Risks: conservative misses reduce the gain; GPU timing modes cannot measure
this optimization. No measured speedup is claimed.

## 2. Reused batches and shared spans — adapt

From pepezin-ai VIctory-NVIDIA (foxhound) `19720fee0`, unconditional there.
New `VICTORY_BATCH_REUSE=1`, flippable as `BATCH_REUSE`.

A thread-local spare retains empty collection capacity. It drains the upload
pipe before storage, releases all copy/texture references, forwarding bytes
and local certificates, and resets/resamples every submission mode. Abnormal
exits still run the original `Batch::drop` drain; they do not store a spare.
The emit worker receives frozen data and never borrows the batch. Reaper and
card-dirty ownership are unchanged. Address hashing for textures was already
present here, so that source change is not duplicated.

One ordered span walk supplies write-watch asking, stale-flight checks and
the serial front planner's copy references. Unlike the source's single
envelopes, asking keeps `REFRESH_RANGES` gaps; hazard checks keep their old
envelopes/order and `UNDER_BATCH` budget, including lazy-copyback UAV-only
hazards and checks after partial waits. The parallel `PORT_GUARD_PLAN` front
planner remains intact; it still builds its per-list plans on helpers.

Counters report new/reused batches, span walks and copies per second. Tests
compare 12,000 generated spans against separate legacy envelope/disjoint
collections and check empty-state reuse across flips. Risks: spare capacity
tracks the largest submission per submit thread; the parallel planner limits
the span-sharing gain. Off uses fresh batches and the original gather/planner.

## 3. Wake only needed helpers — adapt

From pepezin-ai VIctory-NVIDIA (foxhound) `8c1fa5d57`, unconditional there.
New `VICTORY_WAKE_NEEDED=1`, flippable as `WAKE_NEEDED`.

`wide` wakes at most jobs minus the caller's one, capped by the existing
`POOL_FIT` limit. The same bound applies to `WIDE_OWN` tickets. Notifications
change; queues, completion counters, helping, gate ownership and joining do
not. Busy helpers check the queue again, and the caller drains untaken work.
The upload pipe's one-job asynchronous wake is unchanged. Off calls the old
wake algorithm. No persistent state needs draining at a flip.

One-second counters count batches and requested/avoided helper wake slots
(not measured scheduler wakeups). The concurrent CPU test checks exactly-once
completion for 0/1/2/3/8/33 jobs, both queue modes, both pool-fit sides and
A/B/A transitions. Risk: less notification fanout can change scheduling and
throughput on a loaded machine; measurement is still needed.

## 4. Earlier heap rounds — adapt, reuse existing port-7 machinery

From pepezin-ai VIctory-NVIDIA (foxhound) `66f7e545e` and `d2e24b3bc`.
`VICTORY_HEAP_SYNC_FIRST=1` and `VICTORY_HEAP_SYNC_AT_SUBMIT=1` both default
off and are independently flippable under those names.

- `FIRST` starts a late submission's round under the submission lock before
  card-step planning, unless a queued round mark already exists.
- `AT_SUBMIT` requests a round at queue insertion and preserves memory-wait,
  join/part, CPU heap-write and global flip floors. Those algorithms already
  existed here under `PORT_JOURNAL`; only the independent heap-only opt-in is
  new. It does not enable journal sharding. Existing `PORT_JOURNAL=1` keeps its
  original combined behavior, even with `AT_SUBMIT=0`.
- With either new switch on, an early ticket/queued mark is superseded after
  a flight wait. This includes the fork's placed-memory wait, periodic sweep,
  stale-flight retries, stage-split and card-result-pressure waits. Worker
  rounds still finish in order; only the superseded ticket's wait is omitted.
- Existing `HEAP_SYNC_AHEAD` starts after card-step planning, before flight
  waits. With both new switches off, its old timing remains unchanged. With
  them on, a `FIRST` ticket avoids a duplicate ahead request; a queued mark
  takes precedence; flight waits require a fresh round regardless of ahead.

`SYNC_IN_PLACE` changes how changed heap pages are read/compared;
`SPANS_QUICK` avoids unnecessary descriptor span work;
`SYNC_FINE` changes page/record job granularity. All three already exist and
are untouched. They optimize work inside a round; the new switches change
when a round starts and which completed round a submission may use.

`AT_SUBMIT` and `PORT_JOURNAL` share counters for rounds, waits and prep writes;
the log names both. Additional one-second counters report first rounds and
fresh rounds after initial/later waits. The existing heap-only round and
queue tests remain, plus a real empty-heap worker test for the independent
switch's B/A/B floor, post-write floor and ticket supersession (no GPU).

Risk: earlier reads may defer title descriptor writes made after submit or
after a satisfied queue wait to a later round. These switches change timing,
not just CPU cost. Heap writes during preparation keep the existing port-7
next-submission floor; this adds no general guarantee for simultaneous GPU
writes to descriptor memory. The heap worker and asynchronous submit queue
are needed for the intended overlap gain. No in-game result is claimed.

## 5. Heat-haze pass exclusion — adapt

From pepezin-ai VIctory-NVIDIA (foxhound) `672442b71`.
`VICTORY_LEAVE_OUT` is an explicit comma-separated list, empty/unset by
default, available in all builds. For this item use
`VICTORY_LEAVE_OUT=731a39171b568298` (or the local alias `heat-haze`).
No other shader is excluded implicitly; in particular the source launcher's
decal-defrag hash is not part of this setting.

The source's normalized 16-digit hash matching is retained. This adaptation
also accepts `name:<case-sensitive debug name substring>` in shader
containers, for any shader stage. Blank/invalid entries are ignored; `1`
alone is not a list. The heat-haze alias resolves to the exact requested hash.

The reason is cached in `Pending` before translation, library loading or
queueing, using this branch's existing omitted-pipeline path. It is therefore
startup-only, with an explicit `VICTORY_FLIP` rejection. Existing RT and
diagnostic skip switches remain unchanged. One-second counters count matching
pipeline decisions, not skipped draws; the existing once-per-program log
names the shaders and reason. CPU tests cover list parsing, exact heat-haze
selection and actual pipeline refusal by hash/name before translation/load.

Risk: this omits the whole matching pass (heat haze and in-scattering in the
source description), so other effects produced by that shader can change.
No screenshot, GPU runtime or visual validation was performed.

## Verification (2026-11-27)

All commands ran through `cmd /c start "" /low /b /wait` with
`MSYS2_ARG_CONV_EXCL=*`. Cargo/rustc/link priority was observed as Idle.
Build output and complete logs are inside this worktree (`target/`,
`out/pepcpu/`). `VICTORY_GPU_TESTS=0`; no game, victory run, warmup,
precompile command, push, process kill or agent filesystem deletion ran.
Existing test cleanup code is unchanged. No files were recommended for deletion.

The worktree-only rule also applies to TEMP/TMP in these runs. Two GPU cache
tests and one core policy test explicitly require a directory outside the
source tree and fail under that constraint. No policy bypass or test skip
was introduced. Permission to use ordinary system temp for test-owned files
was requested separately; the results below do not assume that permission.

Required proof tails:

```text
cargo build --locked --profile diag -p victory --features diagnostics
    Finished `diag` profile [optimized + debuginfo] target(s) in 1m 53s
COMMAND_EXIT=0

cargo test --locked -p victory-gpu --features diagnostics --lib
failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
    shader_cache::tests::a_program_kept_out_of_the_deep_skips_form_has_a_key_of_its_own
    shader_cache::tests::translations_come_back_from_the_cache
    watch::tests::a_write_opens_the_view_it_goes_through
    watch::tests::kernel_reads_into_guarded_blocks_after_opening
test result: FAILED. 711 passed; 5 failed; 56 ignored; 0 measured; 0 filtered out; finished in 27.10s
COMMAND_EXIT=101

cargo test --locked -p victory-core --lib
failures:
    policy::tests::accepts_unrelated_directories
test result: FAILED. 35 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
COMMAND_EXIT=101
```

The core tail is the rerun after updating the registry's existing expected
count from 54 to 59. All five new entries and LEAVE_OUT's rejection pass.
This correction changes test code only; the diagnostic build's production
code is the final production code. Logs: `proof-build.log`, `proof-gpu.log`,
`proof-core-fixed.log`. The original core run is retained as `proof-core.log`.

Each non-temp GPU failure was rerun alone with the same built test executable,
`--exact <name> --nocapture --test-threads=1`, still at low priority:

```text
watch::tests::a_write_opens_the_view_it_goes_through
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 771 filtered out; finished in 0.00s
COMMAND_EXIT=0

watch::tests::kernel_reads_into_guarded_blocks_after_opening
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 771 filtered out; finished in 0.00s
COMMAND_EXIT=0

pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
called `Result::unwrap()` on an `Err` value: Error { code: HRESULT(0x80070057), message: "The parameter is incorrect." }
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 771 filtered out; finished in 0.35s
COMMAND_EXIT=101
```

Logs: `rerun-watch-open-v2.log`, `rerun-watch-kernel-v2.log`,
`rerun-depth-v2.log`. The depth-bounds failure is the known one. Timeline's
previously flaky real-waits test passed in this full run. The suite is not
reported as green: the known depth failure and three temp-policy failures
remain. The first rerun launcher used a relative executable path Windows
refused; it ran no tests. Those empty logs were kept and v2 used an absolute
path.

All ten new GPU-side regression tests passed in the full suite. Earlier
focused runs also passed fresh-list marks (2), batch reuse/spans (2), wake
concurrency (1), heap timing/rounds (3), and both exclusion tests. The wider
pipeline-only run passed 33 tests and failed only known depth bounds.

The non-diagnostic code path also compiled:

```text
cargo check --locked -p victory-gpu --lib
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 26.41s
COMMAND_EXIT=0
```

Full log: `proof-no-diagnostics.log`. These checks establish compilation and
the tested CPU invariants; they do not establish frame-time gains or picture
quality. The existing preset files and all shader-translation code are
unchanged.
