# Submission-wide under-flight merging

`VICTORY_UNDER_BATCH=1` enables a flat batch for putting title changes into
copies that flights may still be writing. It defaults off. It is registered
with `VICTORY_FLIP` as `UNDER_BATCH` (for example,
`VICTORY_FLIP=UNDER_BATCH:3:0.5`). The environment read is cached; the final
flip value is sampled once after the submission boundary and reused by all
of that submission's settle retries. Every batch joins before submission
continues, so a flip needs no extra drain.

## Call paths

Off: `stale_under_flights` keeps its existing span gathering and ordered
`retain` / `Shadow::merge_under_writes` traversal. The shared merge body has
separate compile-time specializations for serial and prepared work, so the
serial page loop does not make runtime batch decisions. Its per-shadow
`UNDER_WIDE` behavior is retained.

On: the existing scan still coalesces refreshes by shadow. `shadow::under`
discovers each shadow's joined pending ranges, watch generation, and stale
64 KiB pages. This discovery stays on the submission thread and does not
read title bytes. It also calculates a conservative upper bound on copy
commands, including temporary reservations made by fused comparison.

Stale page intervals are grouped by shadow and connected overlaps. Physical
aliases use the canonical address from `inplace::pages_of`, including views
above the watcher's `MANY_VIEWS` threshold. These addresses are used only
for scheduling. Each group's shadows run in original traversal order.
Independent groups use one `land::each_under` call, under the existing
`VICTORY_UNDER_THREADS` and pool-fit limits. The submit thread participates.
The prepared specialization never calls `each_under` inside a job, even for
a shadow with many pages or with `UNDER_WIDE` enabled.

The workers do the title reads, comparisons, reference updates, dirty-run
notes, ahead invalidation, and copied-page updates. The submit thread then
collects the settle results in original traversal order. Submission tail,
queue emission, and upload packing are unchanged.

## Exactness and fallback

The existing `merging` write lock and `before` mutex surround each title
read, reference update, and dirty-run note. Both landing paths still use
their existing exclusion. Workers call the original per-page merge,
including byte handling at unaligned edges. Dirty and sent-history queries
retain the same exact runs. Neither uploads nor landing exclusions are
expanded to scheduling intervals or pages.

An admitted batch shares one atomic copy budget. Its bound guarantees that
even concurrent fused reservations fit. If the bound might exceed the
remaining budget, the entire set uses the original ordered traversal before
any title bytes are merged. This preserves which pages fit, the remaining
budget, and the settle set when capacity runs out. Unknown watch information
or `VICTORY_LIGHT_REFRESH=0` also selects that path. Missing snapshots retain
the original settle result; unreadable pages remain untaken.

The optional live `verify` mode is not implemented. Device-free tests run
serial and batched merges on separate CPU copies and compare their bytes,
snapshots, copied-page stamps where the journal asking is shared, exact
dirty runs, sent-history exclusions, remaining budget, and settle results.
Tests exercise one/four under threads, word/byte mode, fused/unfused
comparison, multi-page shadows, partial and overlapping declarations,
physical aliases, reference exclusion, unreadable memory, unwatched copies,
missing snapshots, budget exhaustion, and actual CPU-side landings beside
dirty and already-sent words.

## Measurement and limits

The existing per-second frame log gains:

```text
under batch per frame (VICTORY_UNDER_BATCH): ... jobs, ... batches, ... wall ms, ... ms on workers (including submit), ... serial fallbacks
```

Counts and times are divided by presented frames. `batches` counts admitted
sets, `jobs` counts overlap groups, wall time includes discovery and any
serial fallback, and worker time sums job durations including submit-thread
participation and lock waits. Settle retries are included.

No game benchmark was run. This change is intended to parallelize the
comparison and run-noting work across the many small shadows. It leaves
watch discovery and upload packing costs in place. Conservative budget
fallback, large connected alias groups, a single large shadow, and contention
with landing can limit gains. In particular, a 64 KiB aligned word page
reserves a bound of 253 copies even when its actual short runs cost none;
the fallback count is needed when evaluating a recording. Runtime writes
and landings can still change what a concurrent read observes, as on the
existing path; the reference exclusion remains mandatory.

## Validation (2026-11-27)

All Cargo commands ran through `MSYS2_ARG_CONV_EXCL='*' cmd /c start ""
/low /b /wait ...`, with `CARGO_TARGET_DIR` inside this worktree. Full logs
and command files are retained in `target/under-batch-proof/` (untracked
build output). No game or precompile/warm/shaders command was run, and no
GPU-test opt-in was set.

Requested build:

```text
cargo build --locked --profile diag -p victory --features diagnostics
Finished `diag` profile [optimized + debuginfo] target(s) in 1m 31s
```

Requested GPU suite, after fixing the new test fixtures:

```text
cargo test --locked -p victory-gpu --features diagnostics --lib
failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
    timeline::report::tests::real_waits_are_recorded_with_who_ended_them
test result: FAILED. 581 passed; 2 failed; 43 ignored; 0 measured; 0 filtered out; finished in 27.15s
```

Each failure was rerun with its full name and `-- --exact --nocapture`.
The descriptor failure below occurred in the earlier parallel suite and
also passed in the final parallel suite:

```text
descriptor::tests::records_copied_as_bytes_are_made_at_the_next_sync
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 625 filtered out; finished in 0.25s
timeline::report::tests::real_waits_are_recorded_with_who_ended_them
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 625 filtered out; finished in 0.46s
pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
HRESULT(0x80070057): The parameter is incorrect.
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 625 filtered out; finished in 0.27s
```

The depth-bounds failure is the known failure identified in the task. The
new tests also passed as their own suite:

```text
cargo test --locked -p victory-gpu --features diagnostics --lib shadow::under::tests -- --nocapture
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 618 filtered out; finished in 4.80s
cargo test --locked -p victory-core --lib
test result: ok. 31 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s
```

Existing compiler warnings remain. The new core registry assertion was
updated for the added switch. No runtime speedup or frame-time claim has
been measured.
