# Renderer port 1: constants heap in place

Set `VICTORY_PORT_CONSTANTS=1` **before starting the process** to enable
avatarmanz's port of the title's 32-bit graphics heap. Unset, `0`, or any
other value leaves it off. The GPU and XMem halves each cache the environment
value on first use; this is not a live flip-file switch. Restart to change it.

Sources, applied in order with `git cherry-pick -x`:

| Source | Applied commit | Integration |
| --- | --- | --- |
| from avatarmanz `86dc1097` | `8d913c2c` | Resolved `host.rs`, `inplace.rs`, and `shadow.rs`; retained the base's range-aware copy journal, placement fallback, waits, mirror verification, and accounting. |
| from avatarmanz `4b82f6c2` | `7648ba6c` | Applied cleanly; fresh physical-page slices follow reservation address order. |
| from avatarmanz `9c23e8dd` | `6b5e2ac1` | Applied cleanly; recognizes the title's actual `0x42000` reservation kind. |

The starting commit was `75602340355c7f83c242527df61f2f68f6c71841`.
Branch names in the shared repository may move independently.

The new placement attempt precedes the base's card-memory selection for
buffers and windows. If disabled or refused, the existing selection runs
unchanged. The port's unbounded stretch helper is named `stretch_for_port`;
the existing bounded `VICTORY_STRETCH` helper remains intact. Ported buffers
use the base's in-place submission waits, landing notifications, and optional
`VICTORY_IN_PLACE=verify` mirrors. Their placements and releases participate
in its accounting, including windows opened through another view.

XMem already creates one section per physical allocation on this branch.
There is no `VICTORY_SECTION_MB` or equivalent section subdivision to bypass.

Each frame-rate report (approximately once a second) now includes:

```text
constants ring 0x37840000+0xae00000 (VICTORY_PORT_CONSTANTS=0): per second ... MB sent up / ... MB compared (GPU ..., CPU ...) / ... MB fetched; MB=1048576 bytes, host copies only
```

The line appears with either switch value after registration of the title's
`0xae00000`-byte buffer below 4 GiB. It follows the registered address, including
the source branch's `0x34e10000`, instead of assuming one address. Counts clip
operations to the ring and divide by the report's actual elapsed duration.

Uploads count ring payload submitted to card copies, including the existing
scatter and upload-queue paths. GPU comparisons count the complete pieces
hashed by comparison passes (not the initial/re-upload hash passes). CPU
comparisons count refresh, under-flight, and copy-back scan spans, once per
scan rather than every internal comparison instruction. Fetches count the
recorded transfer ranges on both synchronous and relay paths, including
expanded torn-fetch checks. Direct shader accesses and CPU constant-buffer
fills are not host-copy traffic; the source's fill/copy line remains separate.
Mirrors and other overlapping copies can therefore still produce traffic
with the port on.

Host support for `OpenExistingHeapFromAddress1`, committed contiguous section
views, and available locked system memory are required. A refusal retains the
base's copying path. Shader accesses now cross the system-memory bus; the
source's reported GPU cost is not a measurement on this branch. Successful
private views remain mapped for the process lifetime, as in the source;
repeated remapping can retain additional views. The ring counter's size-based
identification assumes the title continues to use this buffer size.

The first conflict continuation committed without opening the requested
message editor. Its original coauthor trailer is followed by Git's `-x`
line. The follow-up integration commit records the explicit `from avatarmanz
86dc1097` attribution and ends with the requested coauthor trailer; the first
commit has not been rewritten.

Validation on 2026-11-27, all commands launched with
`MSYS2_ARG_CONV_EXCL='*' cmd /c start "" /low /b /wait`, a worktree-local
`CARGO_TARGET_DIR`, and `VICTORY_GPU_TESTS=0`:

```text
cargo build --locked --profile diag -p victory --features diagnostics
Finished `diag` profile [optimized + debuginfo] target(s) in 1m 09s
EXIT_CODE=0

cargo test --locked -p victory-gpu --features diagnostics --lib
test result: FAILED. 566 passed; 2 failed; 43 ignored; 0 measured; 0 filtered out; finished in 30.16s
EXIT_CODE=101

cargo test --locked -p victory-hle --lib
test result: ok. 160 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 2.49s
EXIT_CODE=0
```

GPU failures: the known
`pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws`
(`HRESULT(0x80070057)`), and
`timeline::report::tests::real_waits_are_recorded_with_who_ended_them`
(expected lock waker missing). The unchanged timeline test passed alone with
`--exact --test-threads=1`. The existing in-place mirror test passed in the
full run. All new port tests and the source's stretch test passed.

With `VICTORY_PORT_CONSTANTS=1`, the GPU `port::tests::` filter passed
(six tests: the three port tests plus three matching `report::tests` tests),
and the exact HLE
`modules::xmem::tests::the_32_bit_heap_gets_its_slices_in_address_order` test
passed. Both focused runs used one test thread.

Full local logs remain under `out/port-constants-proof/` (ignored build
evidence). Existing switch names and test functions in the touched files
were checked against the starting commit and retained. No game or replay was
run, so hardware performance and in-game behavior remain unmeasured.
