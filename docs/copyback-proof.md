# Copy-back port validation

Worktree: `wt-copyback`, branch `port-copyback`. Refresh comparison is
commit `d0db552fdb37ac5bb7712eea8f434cc2c3241b69`; this report accompanies
the separate lazy-copy-back commit. See [refresh comparison](refresh-compare.md)
and [lazy copy-back](lazy-copyback.md) for attribution, copy/adapt/replace
classification, switches, correctness arguments and remaining risks.

All cargo invocations used `MSYS2_ARG_CONV_EXCL=*` and
`cmd /c start "" /low /b /wait ...`, with `CARGO_TARGET_DIR` inside this
worktree. Per-command `.exit` files captured cargo's own exit code rather
than relying on `start`'s return value. Raw `.log`, `.exit` and `.cmd`
artifacts remain locally under `docs/`; none were deleted.

No game, `victory run`, opt-in GPU test, precompile/warm/shaders command,
push, process termination or destructive filesystem operation was run.
No bandwidth or frame-time improvement is claimed from these checks.

## Required diagnostics build

`cargo build --locked --profile diag -p victory --features diagnostics`

Final source: **passed**, exit 0. Tail of `copyback-last-build.log`:

```text
warning: `victory-gpu` (lib) generated 5 warnings (run `cargo fix --lib -p victory-gpu` to apply 1 suggestion)
   Compiling victory-hle v0.1.0
   Compiling victory v0.1.0
    Finished `diag` profile [optimized + debuginfo] target(s) in 41.59s
```

## Required GPU library suite and isolated reruns

`cargo test --locked -p victory-gpu --features diagnostics --lib`

The parallel run in `copyback-verified-gpu.log` ended:

```text
failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
    shadow::in_place_tests::verify_finds_bytes_in_place_that_the_mirror_does_not_hold

test result: FAILED. 688 passed; 2 failed; 56 ignored; 0 measured; 0 filtered out; finished in 20.19s
```

An earlier parallel run also hit the descriptor and PORT_7 tests below.
Each intermittent failure was rerun alone using the same command with its
full test name followed by `-- --exact`. All passed:

```text
test descriptor::tests::records_copied_as_bytes_are_made_at_the_next_sync ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 745 filtered out; finished in 0.24s

test watch::port7_tests::no_write_is_lost_with_port_7 ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 745 filtered out; finished in 0.77s

test shadow::in_place_tests::verify_finds_bytes_in_place_that_the_mirror_does_not_hold ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 745 filtered out; finished in 0.02s
```

Final GPU source was additionally run serially to separate parallel-test
interference from persistent failures:

`cargo test --locked -p victory-gpu --features diagnostics --lib -- --test-threads=1`

Tail of `copyback-serial-gpu.log`, exit 101:

```text
---- pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws stdout ----
called `Result::unwrap()` on an `Err` value: Error { code: HRESULT(0x80070057), message: "The parameter is incorrect." }

failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws

test result: FAILED. 689 passed; 1 failed; 56 ignored; 0 measured; 0 filtered out; finished in 121.29s
```

The user-identified depth-bounds failure also persists when run alone:

```text
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 745 filtered out; finished in 0.31s
```

It fails at `crates/victory-gpu/src/pipeline/host.rs:1333` with the same
HRESULT in `copyback-isolated-depth.log`. This suite is **not fully green**.

The new exact-compare and CPU-only lazy-coherence tests pass in both full
runs. The latter starts isolated child processes with GUARD_TX off/on and
REFRESH_COMPARE/WIDE_COMPARE enabled. Real mapped pages, protection faults,
concurrent readers, CPU/external writes, overlap dependencies, kernel
barriers and eager/relay baselines run against simulated GPU readback bytes.
The five focused item-1 test tails are in `refresh-compare.md`.

Ten retained upstream lazy fixtures assume private/shared deferral and are
explicitly ignored because this port keeps those pages eager. Other live
GPU fixtures require `VICTORY_GPU_TESTS=1`, which was never set. Suite pass
counts include gated tests that return without doing GPU work; they do not
establish real D3D12 demand-readback or title performance correctness.

## Required core library suite

`cargo test --locked -p victory-core --lib`

Tail of `copyback-verified-core.log`, exit 0:

```text
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

This includes flip parsing for both compare switches and the explicit
startup-only lazy rejection. The registry-size assertion was updated for
the two added compare entries.

## Physical-write regression

With `VICTORY_LAZY_COPYBACK=1` only in the test subprocess:

`cargo test --locked -p victory-hle --lib modules::xmem::tests::writes_cross_runs_and_allocations -- --exact`

Tail of `copyback-isolated-physical.log`, exit 0:

```text
test modules::xmem::tests::writes_cross_runs_and_allocations ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 166 filtered out; finished in 0.01s
```

`git diff --check` and the staged whitespace check also passed.
