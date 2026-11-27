# Host query experiment

Hand port from [Marvisak/VIctory PR #159 (r4tedx)](https://github.com/Marvisak/VIctory/pull/159), local `pr159` head `ba872ae2306c80b3968198dd673eead322664959`, onto `port-occlusion` base `938da176b80f6f14e786392ce8b61a1578398b5c`. The upstream behavior and D3D12 helpers are retained where they fit this branch.

`VICTORY_HOST_QUERIES` defaults off. Unset or `0` gives the existing stand-ins: 2^20 samples, binary visible, zero pipeline statistics, and the submission-time timestamp. `1` selects measured host results when available. Other nonzero values follow this branch's usual boolean switch convention.

The switch is registered with `VICTORY_FLIP` as `host_queries` (or `VICTORY_HOST_QUERIES`): A uses stand-ins, B uses host results. Each new ResolveQueryData call captures the choice. A queued `VICTORY_THIN` resolve captures it before worker translation. Already recorded resolves, including submissions still in flight, keep their selected source. BeginQuery/EndQuery always record on both sides, so a flip cannot leave half a host query. No additional draining or reset is needed beyond the existing flip controller's submission boundary.

This means the off side preserves answers but still pays host heap and begin/end recording costs. It does not allocate query read-back chunks or record query resolves. Compare draws per frame and CPU frame time as well as FPS; 1,000 fewer draws at the supplied estimate of 5.4 microseconds per draw would save approximately 5.4 ms before query overhead. This port makes no claim of a measured gain.

Ported behavior:

- Lazy host heaps for occlusion, binary occlusion, timestamps and pipeline statistics, capped at 2^18 entries. Unsupported heap/query types, invalid ranges, unavailable host resources and unmeasured queries retain stand-ins. Resolves outside the destination buffer write nothing, with checked offset arithmetic.
- D3D12 begin/end rules, duplicate-begin rejection, timestamps that only end, and closing outstanding queries without treating them as measured.
- List-owned, mapped 64 KiB READBACK chunks and larger dedicated allocations. Resolves never depend on a title buffer's host-copy state. Storage is retained through landing and reused only on list reset.
- Ordered deferred writes of measured results and stand-ins, including unaligned destinations and overlapping resolves. Host timestamps are calibrated to the title's 100 MHz clock before the landing batch's writes.
- Occlusion queries surrounding dropped direct, indexed, mesh or indirect commands retain visible stand-ins; statistics retain host measurements.

Adaptations for this lineage:

- Host helpers live in `host/queries.rs`; all three completion paths (synchronous submission, late settle and relay landing) convert timestamps before delivering writes and keep list-owned read-back memory alive.
- One deferred item represents a whole result, so statistics count once rather than eleven times. Word writes retain the existing wake/trace behavior. Known stand-ins remain usable by wait prediction; host results must land before their value is known.
- Thin list tables now queue begin/end alongside draws; resolve streams include the captured switch value.
- Missing indirect signatures, partial direct mesh dimensions and direct mesh group truncation also mark active occlusion queries conservative. A list omitted after an out-of-memory Close delivers stand-ins for its own resolves rather than reading unwritten storage.
- Existing `VICTORY_GPU_LOAD_MS` timestamp shaping remains on stand-in timestamps; calibrated host timestamps are not shaped. Leave that independent override unset when evaluating real timestamp spans or mixed host/stand-in ordering.

The once-per-second frame log includes:

```text
queries per frame (VICTORY_HOST_QUERIES=0|1): begun ..., resolved ..., answered host ..., stand-in ..., occluded (samples == 0) ...
```

Begun counts BeginQuery calls, including rejected calls (timestamps normally have no begin); resolved counts query entries in destination-valid resolve calls. Host/stand-in counts increment when answers are delivered, not when GPU work is recorded. Occluded counts delivered zero occlusion or binary-occlusion results only. Counts are divided by presented frames in the reporting interval; recording and asynchronous delivery can fall in different intervals. The displayed switch is its current value, while delivered answers can belong to earlier phases. An overlapping resolve counts each delivered answer even if a later write overwrites it.

Known limits retained from upstream:

- GPU consumers and CPU copies recorded later in the same submission still see earlier destination bytes; query results reach title memory at completion. Predication is not implemented by this port.
- Measurement eligibility follows recording order rather than execution order. Reordered, abandoned or otherwise unexecuted query-producing lists can affect another list's resolve. The local out-of-memory fallback covers the omitted list's own resolves, not this cross-list limitation.
- Indirect records emptied by GPU budget/clamp logic can still report a successful command. The dropped-command guard cannot detect all such partial executions. Helper passes count in pipeline statistics.
- No title run, draw-count reduction, real occlusion behavior or GPU debug-layer validation was performed for this port. Translation/rendering inaccuracies can still make host results differ from the console.

Validation includes the upstream interface/fallback tests plus CPU checks for frozen answer sources, overlapping and unaligned writes, statistics layouts, known wait values and timestamp conversion, and the updated thin table/flip registry tests. Six upstream hardware query tests are retained as explicitly ignored tests: samples/statistics, last-resolve ordering, resolve after indirect clamp, results with no shader copy-back, dropped draws, and timestamps. The upstream `defer_missed` suppression flag does not exist in this lineage; that test instead covers delivery without any shader copy-back ranges. Their branch API adapters compile, but their hardware assertions were not run.

Build/test evidence is kept locally in `out/host-queries-proof/` (ignored build artifacts); final command tails and results are reported with the commit. All build, test and commit-hook work runs at low priority with a worktree-local target directory. No game, shader warming, precompilation command, push, process termination or external victory.exe update is part of validation.

Validation on 2026-11-26:

```text
cargo build --locked --profile diag -p victory --features diagnostics
Finished `diag` profile [optimized + debuginfo] target(s) in 2m 11s

cargo test --locked -p victory-gpu --features diagnostics --lib
failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
test result: FAILED. 563 passed; 1 failed; 43 ignored; 0 measured; 0 filtered out; finished in 24.29s

cargo test --locked -p victory-core flip::tests --lib
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 24 filtered out; finished in 0.01s
```

The sole GPU-suite failure is the known depth-bounds test, at `pipeline/host.rs:1245`, returning HRESULT `0x80070057` (incorrect parameter). The potentially flaky `shadow::in_place_tests::verify_finds_bytes_in_place_that_the_mirror_does_not_hold` passed in both full runs. All active query/flip tests passed. The 43 ignored tests include the six ported hardware query tests; no ignored tests were enabled. Build warnings are in existing unrelated code. `git diff --check` passed.
