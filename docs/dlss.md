# DLSS Super Resolution — Series X, phase 1

This port replaces the supported GTA VI 1.0.2.1 Series X image's FidelityFX
upscale dispatch with NVIDIA DLSS Super Resolution. It is **off by default**.
It contains no frame generation, Reflex, PCL markers, FG queue/factory proxies,
HUD-less capture or FG menu controls. `VICTORY_FRAMEGEN` has no effect here.

Adapted from **pepezin-ai VIctory-NVIDIA (foxhound) `9d6300fa2`**
(`pepezin/main`, readmet3xt-lab line); common ancestor `0a4356653`.
Upstream's DexNom attribution and GPL-3.0-or-later notices are preserved.
Only local Git source objects were used for the port. No NVIDIA or title
binaries are included, and the integration never downloads them.

## Files supplied by the user

Supply the Windows x64 Streamline **2.14.16** runtime together in one folder:

- `sl.interposer.dll`
- `sl.common.dll`
- `sl.dlss.dll`
- `nvngx_dlss.dll`

Use the matching runtime's supporting files. FG DLLs (`sl.dlss_g.dll`,
`nvngx_dlssg.dll`), Reflex and PCL are not requested by this port.
`VICTORY_STREAMLINE_DIR` names that folder. Its default is `streamline` relative
to the working directory, replacing foxhound's developer-specific absolute
path. Runtime folders named `streamline*` and all DLLs are ignored by Git;
the Rust source folder `crates/victory-gpu/src/streamline` is explicitly kept.

The title's own package must still supply `amd_fidelityfx_loader_xbox.dll`
and `amd_fidelityfx_upscaler_xbox.dll`, with the rest of its original DLLs.
The title's DLL creates and answers queries about its own FSR4 context.

The interposer is verified with `WinVerifyTrust`, using the local trust cache
and no online revocation fetch. DLL search is restricted to its absolute
folder and System32. This checks Authenticode validity; it does not independently
pin NVIDIA as the certificate subject. Plugin verification is delegated to
Streamline. OTA/download preference bits are not enabled.

## Startup switches

Every setting below is **startup-only**, not flippable. `VICTORY_FLIP` rejects
them with a startup-state explanation. Existing switches and play scripts
retain their settings; in particular `VICTORY_THIN=1` and the existing
`VICTORY_THIN_THREADS` worker policy remain supported.

| Switch | Default | Effect |
|---|---|---|
| `VICTORY_DLSS` | off | `1` requests SR. The library and native host device must be ready before the upscaler patch is selected. |
| `VICTORY_DLSS_MODE` | `quality` | `dlaa`, `quality`, `balanced`, `performance`, `ultraperformance`: scene scale 1, 2/3, 0.58, 1/2, 1/3. |
| `VICTORY_DLSS_PRESET` | `default` | Model hint: `default`, `e`, `f`, `j`, `k`, `l`, `m`; accepted models depend on the supplied runtime. |
| `VICTORY_DLSS_JITTER` | `1,1` | Finite x,y multipliers for dispatch jitter; malformed values use `1,1`. |
| `VICTORY_DLSS_MV` | `1,1` | Finite x,y multipliers for motion-vector scale. |
| `VICTORY_DLSS_REACTIVE` | enabled within SR | `0` omits the reactive-mask tag. Does not enable DLSS by itself. |
| `VICTORY_STREAMLINE_DIR` | `streamline` | User-supplied runtime folder. |
| `VICTORY_STREAMLINE_LOG` | off | A folder enables verbose Streamline logs; unset, empty or `0` disables it. |
| `VICTORY_STREAMLINE_PRESENT` | off | `1` upgrades only the already-created swap chain for SR present bookkeeping. The device, queue and factory remain native. |
| `VICTORY_FSR_PATH` | off | `1` explicitly selects renderer 7 without requiring DLSS; its scene scale uses `VICTORY_DLSS_MODE`. See the shipping FSR4 limitation below. |
| `VICTORY_NATIVE_1440P` | off | Optional 2560x1440 SDR output and matching frontend viewport correction. |
| `VICTORY_RENDER_1080P` | off | Optional 1920x1080 scene to 1440p output when SR/FSR mode is not selected. With that mode selected, `VICTORY_DLSS_MODE` controls scene size. |

For an ordinary run with the new switches unset, renderer **6**, the stock
image-cache folder and direct title import binding remain selected. No DLSS
option parsing, Streamline loading, image patch, import wrapper or swap-chain
upgrade occurs. Stray tuning variables alone cannot activate SR or break
startup. The explicitly requested FSR-path and optional display switches are
independent exceptions to the stock path.

## Image and dispatch path

The image patch is Series X only. The original BLAKE3 must be
`b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`.
`prepare_upscaler` preflights every affected instruction/constant before writing:

- `title+0x7e9421`: renderer selection 6 to 7 (FidelityFX).
- `title+0x28ef69a`: the quality-mode value and branch selecting scaled render size.
- `title+0x28ef6a8` / `+0x28ef6b2`: checked native/scaled loads; non-quality
  scales use a literal in the now-unreachable native branch.
- `title+0x28f1e7e`: matching temporal scale. The shared scale at `+0x615d95c`
  stays untouched.

Patched images have separate cache folders: `images/upscaler-<mode>` or
`images/native-1440p-upscaler-<mode>-sdr`. A refused SR patch leaves the
unpatched renderer and direct imports selected, and shuts down Streamline
before title execution. Optional 1440p patches also check their stock bytes;
a rejected display patch stops preparation.

Only the executable's imports from `amd_fidelityfx_loader_xbox.dll` are
interposed. `ffxCreateContext`, `ffxDestroyContext`, `ffxConfigure`, `ffxQuery`
and non-upscale `ffxDispatch` calls still reach the original title DLL.
Upscale dispatch type **`0x10001`** is decoded into the same colour, depth,
motion vectors, optional exposure/reactive mask, output and camera constants.

SR is recorded through `list::external` at that point in the title list.
With THIN enabled, `EXTERNAL = after(17)` owns a boxed closure in the existing
word stream. The existing translating workers consume it in list order.
Consumed, skipped and abandoned closures have exactly one owner; an
unhanded closure is also dropped on reset/release. The worker-count selection
and submission ordering are unchanged.

External resource preparation uses the renderer's alias, upload and depth-twin
rules, transitions its host copies and retains them through the list's state
tracking. Streamline receives local tags with those states and records into
the open host command list. The output is marked host-written after successful
evaluation. The title's graphics/compute state is replayed even on failure:
input preparation or a rejected library call may already have changed it.

SR uses viewport 1 and monotonically allocated dispatch IDs. Non-thread-safe
Streamline evaluation/options calls are serialized. Mode selection uses the
smallest runtime-reported optimal size that contains the title's actual render
rectangle. Constants, state mappings and ABI layouts follow foxhound; ABI
offset/size assertions and pure camera/mode tests are retained.
This retains foxhound's single SR viewport assumption. Inter-list temporal
ordering under the title's actual workload, motion/jitter signs, visual quality
and runtime resource lifetimes still need a user-authorized gameplay check.

## Failure and lifetime limits

Missing or invalidly signed runtime files, unsupported hardware and failed
device hand-over leave the original renderer selected (unless `VICTORY_FSR_PATH`
was explicitly requested). Errors after a list accepts the dispatch cannot
synchronously fall back on a THIN recording: a failed evaluation leaves the
output unchanged and is counted/logged.

**Shipping FSR4 limitation:** foxhound found the supplied FSR4 context accepts
the shipping fixed-resolution tables, 1280x720 render to 1920x1080 output
(also a legacy 1920x1080 maximum render allocation). With DLSS active, this
port creates the context using 1280x720 / 1920x1080 and keeps the originally
requested sizes separately for SR. This is the `4fcaebdb5` workaround.
If such a clamped context's dispatch is rejected, it is **skipped**, never
passed to FSR4 at incompatible sizes. Other, unclamped dispatches may fall back
to the title DLL. These outcomes have separate meter counters.

`VICTORY_FSR_PATH=1` alone does not apply the clamp or interpose imports. With
the shipping FSR4, a 1440p or stock 4K output can therefore fail context
creation and the title may fault at its first upscale. It is a diagnostic
comparison switch, not a guaranteed usable FSR4 mode at those outputs.

`VICTORY_STREAMLINE_PRESENT=1` is optional SR bookkeeping from foxhound.
Without present observation, foxhound's runtime warned that `presentCommon()`
was not observed after 60 evaluations and did not retire some resources.
Neither setting has been measured or visually validated in this port.

`slShutdown` is called after the standalone check (including the no-device
check) and on preparation failures before title execution. Submitted work is
settled and the optional presenter released while the device remains alive.
The mapped DLL stays resident. **Gameplay exit does not yet call slShutdown**:
the title-main join does not prove all title, THIN and presenting threads
have stopped. Adding shutdown in a termination callback would race those
callers or deadlock. Foxhound's known `0xC0000409` exit failure is consequently
not claimed fixed for gameplay. A complete stop/join protocol is the remaining
seam; no process-termination hooks were added.

## Standalone check and verification

The new `victory upscaler-check` CLI loads the user-supplied runtime and reports
SR support without title code. `--device` evaluates three stand-in frames;
`--present` implies a device and presents stand-in textures. With
`VICTORY_STREAMLINE_PRESENT=1`, the latter performs 120 evaluations/presents
to exercise SR bookkeeping. `--output <width>x<height>` defaults to 2560x1440;
both dimensions must be positive. This check does not generate frames or test
title image quality. It was **not run** during the port, to avoid GPU workload
alongside the running benchmarks.

Required proof commands, with offline Cargo and local target/temp paths, run
under `MSYS2_ARG_CONV_EXCL='*' cmd /c start "" /low /b /wait ...`:

```text
cargo build --locked --profile diag -p victory --features diagnostics
cargo test --locked -p victory-gpu --features diagnostics --lib
cargo test --locked -p victory-core --lib
```

Additional focused CPU-only tests cover HLE wrappers and synthetic image
patches. The optional retail-image tests return without checking a title file
unless `VICTORY_DISPLAY_PROFILE_TEST_IMAGE` is supplied. No game, GPU opt-in
test, shader warm/precompile command or download is part of this verification.
The actual results and log tails are recorded below.

## Port inventory

| Classification | Item / upstream source | What changed and why |
|---|---|---|
| Copy | `external.rs`, `streamline/plan.rs` at `9d6300fa2` | Logic retained, attribution/formatting added; input/state helpers and pure SR planning. |
| Adapt | `streamline.rs`, `streamline/abi.rs`; `fc8b9caeb`, final `9d6300fa2` | SR subset only; no FG functions/features/structures. Relative runtime default, device-ready startup gate, SR meter and safe pre-title/check shutdown. |
| Adapt | `list.rs`, `list/thin.rs`; `fc8b9caeb` | External closure/op ported into our existing translator; preserve THIN_THREADS; release unhanded closures and always replay state. |
| Adapt | `host.rs` SR seams | Native device hand-over, optional SR-only present upgrade, meter and quiescent presenter release. No `HostList.upscale`, submit-loop tags, `present_begins/ends` or `swap_format` visibility change: these are only needed by upstream FG. |
| Adapt | `fidelityfx.rs`; `d11233aa2`, `4fcaebdb5`, final `9d6300fa2` | Five original forwards and upscale interception; retain shipping-size workaround, omit FG-only branch and replace misleading rejection logs. |
| Copy/adapt | `native_1440p.rs`, optional frontend viewport; `9a791323b`, `d11233aa2` | Checked Series X patches and optional display correction, without HUD-less draw hooks; add synthetic refusal tests. |
| Adapt | app runner/CLI and module/Cargo wiring | Strict Series X startup gate, mode-specific image caches, conditional resolver, SR-only check; add only the existing formats dependency and WinTrust/Cryptography features. |
| Adapt | `VICTORY_FSR_PATH`; `24d6bbb87` | Explicit opt-in comparison switch; preserve the shipping-size limitation in the documentation. |
| Replace | docs and runtime folder policy | Series X / SR-only instructions and user-supplied files; all new switches are startup-only and explicitly rejected by the flip controller. |
| Omit | `b8aadfae2` FG-only diagnosis; `8a9353817` FG timing | No FG-only state or timing counters to port. SR failure diagnostics are kept separately. |
| Omit | `1d0fa87f3`, `22c6be2e7` | No HUD-less capture, FG 2–6x menu, FG queue/factory proxies or FG draw hooks. |

## Verification record (2026-11-27)

All Cargo commands ran offline at low process priority, with `CARGO_TARGET_DIR`
and `TEMP`/`TMP` inside this worktree. `VICTORY_GPU_TESTS=0`; no game,
`victory run`, standalone GPU probe, precompile/warm command, download,
process kill or push was performed. Existing test cleanup was left intact.

The requested diagnostic build passed (`target/dlss-build-final.log`, exit 0):

```text
   Compiling victory v0.1.0
    Finished `diag` profile [optimized + debuginfo] target(s) in 1m 13s
```

The requested full GPU command produced this tail (`target/dlss-gpu-tests.log`):

```text
failures:
    pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws
    shader_cache::tests::a_program_kept_out_of_the_deep_skips_form_has_a_key_of_its_own
    shader_cache::tests::translations_come_back_from_the_cache
    watch::port7_tests::a_fresh_number_sees_every_lower_note_and_nobody_deadlocks

test result: FAILED. 716 passed; 4 failed; 56 ignored; 0 measured; 0 filtered out; finished in 80.03s
```

The watcher timeout passed alone with `--exact --test-threads=1`
(`target/dlss-watch-rerun.log`):

```text
test watch::port7_tests::a_fresh_number_sees_every_lower_note_and_nobody_deadlocks ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 775 filtered out; finished in 13.74s
```

The known depth-bounds failure persisted alone (`target/dlss-depth-rerun.log`):

```text
called `Result::unwrap()` on an `Err` value: Error { code: HRESULT(0x80070057), message: "The parameter is incorrect." }
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 775 filtered out; finished in 0.28s
```

Both shader-cache failures are deterministic fixture-location failures: the
existing `ensure_outside_repo` policy rejects `target/dlss-test-temp/.tmp...`.
The full core command has the same constraint conflict
(`target/dlss-core-tests.log`):

```text
failures:
    policy::tests::accepts_unrelated_directories

test result: FAILED. 34 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
```

That test assumes its temporary directory is outside every source tree. The
task requires writes to stay inside `wt-dlss`, so these three fixtures cannot
pass under that temp setting. The asset policy and its tests were not weakened
to hide the conflict. The new startup-switch rejection assertions passed.

Focused port tests passed:

```text
# target/dlss-sr-final.log: ABI, modes, camera/state mapping, options
test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 764 filtered out; finished in 0.00s
# target/dlss-thin-final.log: consumed/skipped/abandoned closure ownership
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 774 filtered out; finished in 0.00s
# target/dlss-hle-tests.log: five forwards, dispatch mapping and clamped fallback refusal
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 167 filtered out; finished in 0.00s
# target/dlss-image-tests.log
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.00s
```

Of the three image tests, the synthetic all-mode/stock-byte-refusal test did
the checks; the two retail-file tests returned early because no retail image
was supplied. No image-quality, performance or gameplay-exit claim follows
from these tests. Build warnings observed were in existing shader, indirect,
book, host and pipeline-known code; no warning came from the ported SR modules.
