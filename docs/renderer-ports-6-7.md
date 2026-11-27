# Renderer ports 6 and 7

Base: `ask-cheaper` / `a072b62be`. All new switches default off. No shader
translation changes, so no shader-cache key changes.

## Port 6 — adapted

From avatarmanz `9d723e88a`, `2edf84465`, `65f9707d2`, `00ab2acfb`,
`8f02bf743`, `88b63a2cc` (local <local@localhost>), merged as `cc761bf34`.

- `VICTORY_PORT_GUARD=1`: faults, refresh protection and publication share
  GUARDS and claim each affected 64 KiB block with BUSY. Mappings and other
  broad changes keep exclusive access. Known view memory bypasses refused
  kernel write-watch calls.
- `VICTORY_PORT_GUARD_PLAN=1`: independently moves small batches' no-copy
  checks to helpers and folds front-refresh lists on helpers from 4096 steps
  and two lists. The fork's disjoint refresh ranges, texture observation and
  local invalidation are retained. Upstream's randomized fold/join test also
  checks gaps 0 and 16 in addition to the old single envelope.
- Both use `VICTORY_FLIP`; helpers finish before proceeding. Old and new guard
  holders use one RwLock and the same atomic block sets. Shared publication
  takes a block claim even on the old side, protecting against a shared fault
  still running across a flip. GUARDS_RWLOCK still controls other old-side
  read sites. GUARD_TX keeps its existing path and takes precedence over shared
  protection when both are on; the shared path rechecks TX under GUARDS.
- Shared storage is necessary on both sides for mixed-mode safety: atomic
  block words and a separately locked rest table. Off retains the existing
  protection/refresh algorithms, but these representation and publication
  synchronization costs also exist on side A. Transaction snapshots own and
  reclaim their allocated bit directories and pieces.
- `VICTORY_GUARD_HOT` remains unset/off; upstream's optional experiment is
  retained but is not part of the recommended configuration.
- One-second counters report shared faults and lock waits, shared refreshes,
  missed claims/spins, skipped view asks, and helper lists/checks. Existing
  write-watch, GUARDS_RWLOCK and GUARD_TX counters remain.

Risks to measure: BUSY contention for aliased hot blocks; fairness of the
Windows reader/writer lock; shared storage overhead on side A; helpers can
still contend on locks outside this port. The upstream frame-time claims are
not measurements of this fork. No game or GPU-enabled tests are run here.

Port 6 focused validation: 76 watch tests passed (including legacy transactions,
reservation asks, indexed asking and shared/mixed-mode stress); the 3000-case
planner equivalence test passed. Full required proof is recorded after port 7.

## Port 7 — adapted

From avatarmanz `673be0ea1`, `a609a2fc1`, `a39509f5c`
(local <local@localhost>).

`VICTORY_PORT_JOURNAL=1` requests a heap-sync round when title work enters the
submit queue. Memory-satisfied waits request a later round and raise that
queue's minimum required round. Waits satisfied only by a card write do not
raise it. Joined and unfolded submissions retain their marks. The lane waits
for the required round instead of always starting another at preparation.
Unmarked submissions and a missing heap-sync worker use the existing path.

The journal stores notes in 64 locked parts. Shared writers lock their parts
in ascending order and get an asking number while holding them. Notes and
partial-page stamps only advance. Coverage changes still take JOURNAL alone.
Both sides use this representation and fresh readers lock their range's parts,
so an old-side reader cannot miss a lower-numbered shared write across a flip.
This common representation adds part-lock costs on side A too.

Fork adaptations:

- Shared notes keep the `NOTHING_NEW_FAST` mutation lifetime and the ahead
  generation invalidation. No-op paths retain certificate invalidation.
- Reservation asking publishes its notes through the same shared path when
  enabled and retains its exact coverage/kept semantics. `ASK_HALVING` keeps
  the same index and fallback behavior.
- `HEAP_SYNC_AHEAD` still controls when preparation requests its round; port 7
  controls which round it needs. With both off, timing stays on the old path.
- A `VICTORY_FLIP` transition raises the global heap-round floor after the
  boundary, invalidating old queued marks across B/A/B. CPU copy/placed/run
  steps raise it after their writes. Off-side writes are covered by the next
  flip, avoiding heap-table scans for this feature while off.
- A joined wait is classified after acceptance, so a CPU wait that becomes
  satisfied while joining is included. Off-side queue insertion keeps the old
  direct iteration, avoiding the new temporary collection.
- One-second counters report heap wait time and preparations on each side,
  rounds requested early/late, missing marks, shared notes, skipped exclusive
  acquisitions, and lock waits. Lane lock time includes part locks.

The early-round optimization needs the asynchronous submit lane and heap-sync
worker to save waits; the journal optimization can still apply without them.
As upstream, shader writes landing in descriptor-heap memory are not given a
new ordering guarantee. No speedup is claimed without an in-game A/B run.

## Measurement configuration

Apply these entries over your existing play settings (not a replacement for
the current hashtable):

```powershell
@{
    VICTORY_PORT_GUARD      = '1'
    VICTORY_PORT_GUARD_PLAN = '1'
    VICTORY_PORT_JOURNAL    = '1'
}
```

All three are default off and independently registered in `VICTORY_FLIP`.
For a combined A/B recording:

```powershell
$env:VICTORY_FLIP = 'PORT_GUARD,PORT_GUARD_PLAN,PORT_JOURNAL'
```

Keep the existing `GUARDS_RWLOCK` setting. Leave `GUARD_TX` off to measure
port 6's shared protection, and leave `GUARD_HOT` unset/off. The existing
`WATCH_RESERVATION`, `ASK_HALVING`, `HEAP_SYNC_AHEAD`, and other switches remain
available. None of the new switches changes shader translation.

## Verification (2026-11-27)

All Cargo commands ran at low process priority with their target directory
inside this worktree. Tests retained the system temporary directory.
`VICTORY_GPU_TESTS=0`; no game, warmup, or shader-precompile command was run.
Complete logs are in the ignored `out/am-speed/` directory.

Required command tails:

```text
cargo build --locked --profile diag -p victory --features diagnostics
    Finished `diag` profile [optimized + debuginfo] target(s) in 3m 08s
CARGO_EXIT=0

cargo test --locked -p victory-gpu --features diagnostics --lib
failures:
    descriptor::host::slot_wait::tests::a_wait_that_ran_out_is_not_repeated
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
    shadow::in_place_tests::verify_finds_bytes_in_place_that_the_mirror_does_not_hold
    timeline::report::tests::real_waits_are_recorded_with_who_ended_them
test result: FAILED. 635 passed; 4 failed; 43 ignored; 0 measured; 0 filtered out; finished in 99.69s
CARGO_EXIT=101

cargo test --locked -p victory-core --lib
test result: ok. 32 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
CARGO_EXIT=0
```

The three possible parallel failures were rerun individually using the same
GPU test executable, `--exact --nocapture --test-threads=1`, at low priority:

```text
descriptor::host::slot_wait::tests::a_wait_that_ran_out_is_not_repeated
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 681 filtered out; finished in 0.29s
TEST_EXIT=0

shadow::in_place_tests::verify_finds_bytes_in_place_that_the_mirror_does_not_hold
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 681 filtered out; finished in 0.06s
TEST_EXIT=0

timeline::report::tests::real_waits_are_recorded_with_who_ended_them
panicked at crates\victory-gpu\src\timeline\report.rs:943:36:
no entry found for key
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 681 filtered out; finished in 0.24s
TEST_EXIT=101
```

Depth bounds is the known `HRESULT(0x80070057)` failure. The unchanged timeline
test still failed alone here; the same missing-waker failure is already
documented in [port-constants.md](port-constants.md) and
[under-batch.md](under-batch.md), where earlier isolated reruns passed. These
two failures remain unresolved; the GPU suite is not reported as green.

All added tests passed in the full GPU suite. Focused results additionally
cover the 3000-case planner equivalence test, three port-6 mixed-mode stress
tests, four port-7 journal tests, queue round ordering, B/A/B heap-round
invalidation, and combined reservation/ask-halving/fast-cache coherence.
With `GUARDS_RWLOCK=1`, `PORT_JOURNAL=1`, `WATCH_RESERVATION=1`,
`ASK_HALVING=1`, and `NOTHING_NEW_FAST=verify`, the three port-6 stress tests
passed again. With `PORT_GUARD=1` added, all nine existing transaction tests
passed. No victory-shader or victory-hle source was changed.

No frame-time or title-thread/submit-thread speedup was measured. Compare
the flip windows for the new algorithm effects, and compare a separate base
build if measuring the cost of their common storage representations.
