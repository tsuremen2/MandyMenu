# Repeatable frame benchmarks

Build in this worktree, with its own target directory and six Cargo jobs:

```powershell
$env:CARGO_TARGET_DIR = '<your checkout>/target'
$env:CARGO_BUILD_JOBS = '6'
cargo build --release -p victory
# Or a diagnostics build:
cargo build --locked --profile diag -p victory --features diagnostics
```

Use the normal runtime DLL deployment beside the executable, including the
Agility SDK version 620 in `D3D12/`; Cargo does not stage those files.
Keep game data, screenshots, caches and benchmark output outside the repository.

Use the same executable, console profile, checkpoint, camera, input, resolution,
driver, power settings and cache preparation for comparisons. Fastboot detects
world rendering, not a particular room, camera angle or completed cutscene.
Prepare a stationary save and check the scene visually before trusting numbers.
`VICTORY_SKIP_CUTSCENES=1` keeps pressing A for 25 seconds after detection; use a
warmup longer than that when enabling it. Absolute-time `VICTORY_KEYS` scripts
(diagnostics builds) can reach different world positions when loading times differ.
An idle scene with no physical input is the simplest repeatable first benchmark.

## One run

Use an existing output directory and a **new** CSV name. This example measures
60 seconds after 30 seconds of world warmup, with the configured data/cache paths.

```powershell
$env:VICTORY_FAST_BOOT = '1'
$env:VICTORY_FRAMES_FILE = 'D:\Bench\single-001.csv'
$env:VICTORY_BENCH = '60:30'
.\target\release\victory.exe run 'D:\Game\title.exe' --execute --console series-x
python -B scripts\bench-summary.py 'D:\Bench\single-001.csv'
```

`VICTORY_BENCH=60` uses 30 seconds warmup; `60:0` starts at the first world
boundary. Both durations accept finite nonnegative decimal seconds; the measured
duration must be positive. Bench mode requires fastboot and a CSV path. Bad
settings, missing parent directories, and existing output files fail before the
title loads. If fastboot ends on its frame/time limit without world detection,
the benchmark records no rows and closes through the normal lifecycle path.

`VICTORY_FAST_BOOT_NO_START=1` presses A only, for a save already in the world
where START would open the pause menu.

`VICTORY_BENCH_SHOT=5,15,25` saves pictures at seconds after recording starts,
using the diagnostics capture path. Each time is claimed once, on the first
frame past it, as `<CSV stem>-shot-<seconds>s.png` beside the CSV. Values are
finite nonnegative seconds, sorted; at most 32 are used. No capture folder is
needed. Use the diagnostics build above for pictures; the CSV works in release.

With only `VICTORY_FRAMES_FILE` set, every successful host presentation is logged
from presenter creation until exit. Unset `VICTORY_BENCH` when using that mode.
With both variables unset, the per-frame measurement path is a single branch.
Neither feature needs `diagnostics`.

The first boundary at/after warmup is a baseline, not a sample. Recording ends
with the first complete frame at/after the duration: elapsed time can exceed the
request by one frame. The CSV is flushed before completion is printed and the
same suspend/cache-save function used by window close runs. A hung title with no
further presents cannot finish from that path. A run is complete only
when its log contains `bench complete: frames=...`; exit code zero alone is not
enough (window close and failed-world detection also use clean shutdown).

## In-run flip A/B (`VICTORY_FLIP`)

One launch alternates selected switches together: A forces off, B forces on.
Use the same frozen scene and a new output directory outside the repository:

```powershell
.\scripts\flip.ps1 -TitleExe 'D:\Game\title.exe' `
  -DataTemplate 'D:\Bench\frozen-data' -OutDir 'D:\Bench\flip-join-01' `
  -Exe '.\target\release\victory.exe' -Switches JOIN_PARTS -Seconds 90 -Window 3 -Settle 0.5 -Warmup 35
python -B scripts\bench-summary.py --flip 'D:\Bench\flip-join-01\F-001.csv'
```

Direct use: `VICTORY_FLIP=JOIN_PARTS,UPLOAD_AHEAD:3:0.5` with `VICTORY_BENCH`.
Names ignore case and the optional `VICTORY_` prefix; duplicates collapse.
Window defaults to 3 s (minimum 0.5); settle defaults to 0.5 s (0 <= settle < window).
Warmup uses each switch's env value. Recording requests A at its first boundary,
then alternates at elapsed-time window boundaries. Changes wait for a submission
lock and every flight to land, before this submission reads any switch. Apply lag,
the first three frames ending after each apply, and frames ending within settle
seconds of the apply are `S`, excluded from comparison. No submissions means `S`.
Completion requests restoration of env values at the next submission.

| Flippable switch | What changes safely at the boundary |
| --- | --- |
| `JOIN_PARTS` | A joins one part; B uses the env count or 8. Already joined jobs keep front refreshes even after B turns off; requires `VICTORY_REFRESH_AHEAD` not 0. |
| `UPLOAD_AHEAD` | New upload claims turn off/on; jobs already on their way finish and `listed()` still waits for them. No boundary work. |
| `CARD_STEPS` | A uses 0; B uses `VICTORY_CARD_STEPS=1` or `2` (set in `-Common`). Every flight lands first, leaving no card copy in flight and `line.landing` empty; older lists use the refused-plan wait/CPU-fill path safely. |
| `LAND_ECHO` | Refresh comparison turns off/on; landing notes are always kept and compared by bytes, leaving the card copy equal to the CPU side. No boundary work. |
| `UNDER_WIDE` | Changes only the number of threads comparing the same pages. No boundary work. |
| `STAGES_SPLIT` | B: a submission sent ahead is prepared while earlier flights run and land, and its card-side steps wait until they have all landed (next ea976628); A: sent at once. Needs late wait (on with the relay) and the line's thread (`VICTORY_ASYNC_SUBMIT` or `VICTORY_THIN`). No boundary work. Read the `preparing beside the card per frame` line. |
| `STAGES_PIN` | B: the line's thread and the relay's each get a physical core of their own, the rest of the process the other cores (at least four; fastest class first); A: no reservation (back to `VICTORY_FAST_CORES`). Each pinned thread changes its sets when it next takes up work. |
| `POOL_FIT` | B: the busy pools let only so many of their threads work at once, from the physical cores less those of the stage threads (8 cores, 2 for the line and the relay: list translation 5 of 8, under 4 of 6, land 3 of 4, copy threads 3 of 4 besides their caller, views 3 of 4, records 4 of 6; `VICTORY_POOL_FIT_<THIN\|UNDER\|LAND\|WIDE\|VIEWS\|RECORDS>=n` sets one by hand); A: all of them. The threads are started either way; each looks at the switch when it asks for a turn. No boundary work. Read the `pools of our threads per frame` line. |
| `CARD_STEPS_SELF` | B: a fill behind a copy at its place in a list that reads only bytes that copy writes, while the copy takes its source on the CPU, takes the copy's staged bytes instead of waiting for the flights that write its destination; with `CARD_STEPS`, steps ahead of such a copy that only read its bytes are done on the card; A: refused and waited, as before. Read under the submission lock, every flight landed. Read the `copies at their place in a list, per frame` line and the `waited for flights` lines. |
| `PIPE_WAIT_OVERLAP` | With `UPLOAD_PIPE`. B: before a title buffer copy (or a copy at its place done at submission) the submitting thread waits only for the pipe's work that reads the 64 KiB pages it writes (and other views of them) or holds the copies it refreshes next; A: for all of the pipe, as before. Steps of ours, host work and the end of a submission wait for all of it either way. Read once per submission. Read the `upload pipe waits per frame (VICTORY_PIPE_WAIT_OVERLAP)` line. |
| `TEXTURE_COMMITTED_CACHE` | B: a texture refresh remembers the ranges it found all mapped and answers from them until title memory there is mapped, unmapped or freed (`watch::title_memory_remapped`, `_unmapping`, `_splitting`, `_freed` forget them, whichever side is on); A: the kernel is asked each time, as before. No boundary work. Read the `texture refreshes' questions whether their memory is mapped` line. |
| `HEAP_SYNC_AHEAD` | B: a submission asks the heap-sync thread for its round of the title's raw descriptor records once its card steps are chosen, before it waits for or settles flights, so the round runs meanwhile; A: after those waits, as before. The round covers every record written before the submission was taken off the queue (its waits all met). Not `HEAP_SYNC_EARLY`, which is the thread's own rounds in ms. Read once per submission; no boundary work. Read the `heaps' records asked for before the waits for flights` line. |
| `WIDE_OWN` | B: a caller of the kept copy threads (`shadow::wide`) runs only jobs of its own batch, the threads take the rest through tickets to it; a thread waiting for the upload pipe helps only with the pipe's pieces; A: any job in the shared queue, as before. Every job runs once either way. No boundary work. Read the `work spread over threads per frame` line. |

Late wait/frames and relay modes are rejected (flights/thread setup); inplace
and inplace views are rejected (startup mappings); thin modes are rejected
(list-recording threads set up once); async submit is rejected (its thread
can wait at a present needing the submission lock); present pace is rejected
(swap-chain/thread creation). WAVE*, DXIL*, SHADER*, OPT and FAST_HASH change
translation/cache keys and are rejected. Other names need registration.
Rejections print reasons even at warn log level; the runner fails and records
`flip_rejected` in its completion marker. No accepted switches runs a plain bench.

`flip complete:` counts measured windows, A/B frames, settling frames and pairs.
`flip A:` / `flip B:` report all measured frames' mean/median and mean parts.
`flip B-A:` uses each measured B window minus the average of both neighbouring
measured A window means; missing/empty neighbours skip the pair. It reports the
mean difference, mean pair percent, median pair difference and paired part means.
The 95% bootstrap uses 10,000 whole-pair resamples, seed 0; fewer than two pairs
has no interval. Python supports `--json`, `--bootstrap` and `--seed`; settings
come from the sibling run JSON (shown as unknown for a standalone CSV).
Adjacent pairs share A windows, so intervals are somewhat optimistic. Effects
slower than a window (cache warming, streaming) are underestimated; lasting
after-effects can bleed into the next window beyond settle. Check the scene.

To add a switch, add one line to `victory_core::flip`'s `flippable!` registry,
keep its OnceLock env read but return `flip::NAME.on(env_value)` without caching
that result, and add any boundary work to `victory-gpu/src/flip.rs` `at_submission`.

`VICTORY_HEAP_TEX_LEAN` (off; `1` on; flippable, no boundary work; ported from
next 452e3af0): the pass over textures picked by index keeps its upload loop
within one time budget a frame for every caller but bake runs
(`VICTORY_HEAP_TEX_MS`, default 12; `VICTORY_HEAP_TEX_CATCHUP_MS`, default 40
while 1,024 or more slots are due), looks at textures uploaded whole by
write-watch or the guards (asked before the upload reads the memory) instead
of reading 48 KiB for a fingerprint, and builds its due list and census in one
walk. Memory that cannot be asked, pages shown at other addresses too, and
`VICTORY_PAGE_WRITES=0` keep the fingerprint. Slots uploaded on side B keep
their asking after a flip to A (still correct). The once-a-second line
"textures picked by index per frame" gives calls, ms, looks (by write-watch or
fingerprint), us a look, changes found, and calls the frame budget stopped.

`VICTORY_AB` is this base's existing diagnostics-only in-run switch sampler.
It is unchanged. `VICTORY_FLIP` also works in release builds, follows the bench
recording, applies overrides at settled submission boundaries, and records the
side/window and comparison in the frame CSV and summary. Use one mechanism per
experiment; a FLIP override takes precedence over the usual AB/env read.

`flip.ps1` copies the whole `-DataTemplate` into a fresh run data root and sets
`VICTORY_DATA_DIR` to that copy. This base reads `<data root>/<8-digit title id>/storage`
and sibling `saves` (plus `temp`); it has no save slots. `-SaveSlot` (default
`default`) and `VICTORY_SAVE_SLOT` remain for wrapper compatibility, but the base
ignores that variable. The template check requires a title directory containing
`saves` or `storage`; a slots-only layout is not sufficient. The template is
never run or written, and existing output directories are refused.

## CSV and statistics

| Column | Meaning |
| --- | --- |
| `frame` | Title present-call number; gaps can indicate failed/unhandled presents. |
| `wall_time_s` | UTC seconds since Unix epoch at the boundary; not used for durations. |
| `frame_ms` | Monotonic time between successful host `Present` returns. First standalone sample begins at presenter creation. This measures submission/presentation cadence, not monitor scanout. |
| `preparing_ms` | Existing CPU submission preparation counter. |
| `copies_ms`, `textures_ms` | Existing preparation subparts (overlap `preparing_ms`). |
| `gpu_ms` | Existing stats line's “on the GPU”: host submission/relay wait durations, **not GPU execution timestamps**. |
| `copy_back_ms` | Existing copy-back/relay landing durations. |
| `gpu_wait_ms` | Existing card-clock time the submission-lock holder stood waiting. Overlaps `gpu_ms`; do not add them. |
| `draws`, `dropped_draws` | Deltas of existing host draw/dispatch and missing-pipeline counters. Some indirect work has separate legacy diagnostics; this is not a count of every visible primitive. |
| `pipelines_making` | Instantaneous outstanding pipeline creation count at the boundary. |
| `guard_faults` | Always 0 in this base: its only guarded-write count is diagnostics-only and reset by the legacy reader; there is no cumulative counter. |
| `late_mismatches` | Always 0 in this base, which has no `VICTORY_LATE_VERIFY`. |
| `side`, `window` | Appended flip fields: A/B measured, S settling, '-' plain bench; zero-based elapsed recording window (0 for plain benches). Older CSVs without them still work for ordinary summaries. |

Counters are cumulative with independent readers for the CSV and legacy stats;
the one-second stats cannot consume CSV samples. Worker timings are attributed
when completed, can cross frame boundaries, and can overlap wall time and one
another. Flip mode drains flights at its switching boundaries; otherwise no new
GPU synchronization is inserted. Timestamp queries are added
only with `VICTORY_GPU_PASSES`, below. CSV I/O
and summary collection have overhead; use identical measurement settings for A/B.

Mean/median/p90/p99 use frame milliseconds; percentiles linearly interpolate at
`(n-1)*p`. FPS is `1000 / mean(frame_ms)`, not the mean of instantaneous FPS.
All part columns, including draw/drop counts and pipeline gauge, are averaged.
Python validates required columns, finite values and increasing frame numbers.
The unchanged analyzer includes `guard_faults` in its part means; it does not
summarize the additional `late_mismatches` column.
It reads one/many paths, quoted globs and repeated `--pair A.csv B.csv`.
The compatible `--pairs-dir` mode requires matched successful completion markers;
this port does not include a separate-launch runner.
`--json`, `--seed` (0), and `--bootstrap` (10000) support reproducible analysis.

Differences are **B minus A**, equally weighted by matched run. The 95% percentile
bootstrap resamples whole pairs, preserving within-run frame correlation; it
does not pretend each frame is an independent experiment. One pair gives a point
estimate but no interval. Prefer at least five pairs and sufficiently long runs
for tail percentiles. A narrower interval cannot establish visual correctness:
reject comparisons that change the scene, drop required draws, or are dominated
by unfinished pipeline creation.

## GPU pass costs (`VICTORY_GPU_PASSES`)

Where the card's time goes, with late wait and relay left on (it adds no wait,
signal or submission; release and diagnostics builds alike). Add to the
environment of an otherwise normal bench run:

```powershell
$env:VICTORY_GPU_PASSES = '1'          # 2: one stamp per draw/dispatch
$env:VICTORY_LATE_WAIT = '3'; $env:VICTORY_RELAY = '2'   # the overlap being measured
# optional: $env:VICTORY_GPU_PASSES_FILE = 'D:\Bench\run-007-passes.csv'
# optional: $env:VICTORY_GPU_PASSES_CAP = '8192'
```

Each host list gets a timestamp at its start and end, and one where the
shaders change inside it (a *run*: consecutive draws/dispatches with the same
stage and vertex/pixel, mesh/pixel or compute shader hashes). Work between runs
(barriers, copies, clears) counts toward the run before it; work before the
first draw of a list is the `(list start)` row. Times are end-to-end between
stamps, so a list's runs add up to the list's time exactly.

Outputs:

- Log, every second: `GPU passes per frame (...)`: lists timed and their ms,
  that as a share of the frame line's `gpu_ms`, runs and draws+dispatches,
  idle gaps (ms, count, largest), capped stamps, pool-full stamps, top 8.
- Stdout (survives `VICTORY_LOG=warn`), every 10 s and once at bench end: the
  top 30 of the window by GPU ms per frame, with flags `w` (console wave64
  compute run as two host waves of 32), `W` (wave-wide form allowed for the
  program), `p` (paired meetings allowed), `r` (BVH node tests: RT traversal),
  `-` no, `?` not inspected yet or unavailable in this base. `W`/`p` say what the switches allow; which form
  a program kept is decided at translation (`victory translate` with
  `VICTORY_WAVE_WHY=1` names it).
- `VICTORY_GPU_PASSES_FILE`, default `<VICTORY_FRAMES_FILE stem>-gpu-passes.csv`:
  every row of the window, sorted by time. Columns `rank,stage,shader_a,shader_b,
  gpu_ms_per_frame,pct_of_timed,ms_per_run,runs_per_frame,ops_per_frame,w64,
  wide_ok,pairs_ok,rt` (flags 0/1/?). `stage` is `vs/ps`, `ms/ps`, `cs`,
  `(list start)` or `(over cap)`. Beside it `<stem>-summary.txt`: frames,
  lists, timed list ms, run ms, gap ms, gaps, largest gap, gaps over 1 s
  (pauses, left out of the gap sum), mean `gpu_ms` and coverage, capped and
  pool-full stamps, the switch values. Both are rewritten every 5 s and at bench
  end.

The window is the bench recording (reset when recording starts, frozen when it
ends); without `VICTORY_BENCH` it is the whole run. Reading it:

- **Coverage**: timed list ms/frame against `gpu_ms`. With late wait/relay on,
  `gpu_ms` is only what the CPU waited for, so compare with `frame_ms` too: timed
  + gap ≈ the card's whole frame.
- **Gaps** are the time from one list's end to the next list's start on the queue:
  the card idle (waiting for the CPU to submit) or running untimed work
  (preludes, card compare lists, present copies). The overlap's benefit shows as
  gap ms shrinking between A (overlap off) and B (on).
- Cost of the measurement itself is not yet measured: run one pair with the
  switch off and on (same everything else) before reading small differences.

In this base, `w` reads native wave64 compute metadata and the host wave size;
`W` uses `VICTORY_WAVE_WIDE=1`; `p` is `?` because there is no equivalent
wave-pair meeting switch (`VICTORY_FIRST_HALF` concerns interpolation operands).
`r` still detects `image_bvh` instructions. There are no per-program wide lists.
If `VICTORY_GPU_TIMING` is set, GPU pass measurement stays off and warns once;
that existing switch disables late wait in this base, even in release builds.

## CPU checks

With the Cargo environment above, these checks do not launch the title:

```powershell
cargo test -p victory-core --locked
cargo test -p victory-gpu --lib flip::
cargo test -p victory-gpu --lib host::
cargo test -p victory-gpu --lib gpu_passes
python -B -m unittest discover -s scripts -p 'test_*.py'
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\test-bench.ps1
cargo clippy -p victory-core -p victory-gpu -p victory-hle -p victory --all-targets
cargo xtask policy
```

## DirectStorage streaming (`dstorage stream`)

While anything is pending or moving, an info line `dstorage stream: last 1.0 s`
reports at most once a second (idle workers wake each second for it):
`req_per_s`, `mb_per_s` / `src_mb_per_s` (destination / source MB of finished
requests), `pending` / `waiting` / `unsubmitted` / `statuses`, `staged_mb` of
`staging_mb` (bytes held by running compressed or page-destination requests),
`oldest_ms` (and `oldest` = `path@offset+size` past the slow threshold),
p50/p90/p99 of `wait_ms` (submit to a worker taking it) and `total_ms` (+ max
and `total_mean_ms`), p50/p99 of `exec_ms` and `status_ms`, `split_ms`
(read/inflate/bcpack/copy/open/close/finish summed over the window), `formats`
(count/MB of zlib, bcpack, zlib+bcpack, raw), `busy_avg` (execution seconds
per wall second), `busy_now`, `threads`, `slow` and `fast`. Percentiles are
log2-microsecond bucket upper bounds. High `wait_ms` with low `busy_avg`: the
workers are not getting the CPU; high `split_ms read`: the disk.

| Switch | Default; read | Effect |
| --- | --- | --- |
| `VICTORY_DSTORAGE_SLOW_MS` | 2000; once | Requests slower than this (submit to done) log `dstorage: slow request` (path, offset, sizes, options, name, stage times, result), at most 16 a second; 0 off. |
| `VICTORY_DSTORAGE_FAST` | 0; once | Nonzero: workers at above-normal priority and at most 4 of them (they read and decode, so this also caps reads in flight at 4). Not flippable: the pool is made once. |
| `VICTORY_DS_PRIORITY` | unset (1 with FAST); once | Worker thread priority -2..2, with or without FAST. |
| `VICTORY_DS_WORKERS` | logical CPUs (4 with FAST); once | Worker count 1..64, with or without FAST. |

CPU-only throughput check (does not start the title or use the card), once per
setting in a fresh process: `cargo test -p victory-hle --release --lib
bench_stream_throughput -- --ignored --nocapture --exact
modules::dstorage::tests::bench_stream_throughput`; `VICTORY_DS_BENCH_LOAD=N`
adds N above-normal spinning threads.
