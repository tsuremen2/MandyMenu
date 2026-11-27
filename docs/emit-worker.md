# Ordered submission emission

`VICTORY_EMIT_WORKER=1` moves the immutable submission tail to one persistent
`victory-emitter` thread. It defaults off. `VICTORY_FLIP=emit_worker` alternates
it through the existing flip controller. The environment value is read once;
the override is read once per preparation group, after applying any pending flip.

The disabled branch retains `Host::card_before` and direct queue issuance. No
worker is created until the first enabled packet. A flip drains issuance before
settling flights and applying the new side; the thread remains available for the
next enabled interval.

## Ownership and ordering

Preparation stays under `Host::submitted`: refreshes, write-watch/guards,
`card_steps`, CPU copies, upload-pipe completion, snapshots, descriptor work,
freezing upload bytes, creating resources, and reserving compare slots and fence
values. Enabled emission requires owned upload bytes even if `VICTORY_SEND_OWN=0`;
failure to freeze nonempty dirty ranges is fatal, never a fallback to mutable
staging. Diagnostic up-check notes and their bytes are frozen here too.

The packet contains command lists, original part cuts, frozen GPU bindings and
hash spans, dedicated upload/check allocator-list pairs, owned staging, optional
copy-queue slot and its reserved signal value, the host fence value, and timeline
stamp identity. The emitter resets/records/closes those upload and check lists,
issues optional copy-queue Execute/Signal and drawing-queue Wait, issues the
separate upload Execute call, then the original submission Execute calls and
host Signal. Synchronous and GPU-timing submissions still wait after each
original group. There is no deferred read of Shadow bytes or metadata.

The queue holds at most four waiting packets, plus one being issued and the
submission currently being prepared. GPU flights keep their existing limits.
A full queue blocks the submitter. Drains capture a ticket prefix, so concurrent
later handoffs cannot indefinitely extend a wait. Issuance completion is distinct
from GPU completion: upload memory, allocators, copy-queue bounce slots, command
resources and detached title lists remain owned by the flight until it lands.

`submit` returns with the submission lock held. `send_late` and `execute_own`
register the flight's reserved fence, written/read ranges and bottom-of-pipe
writes before releasing it. Consequently another preparation sees unissued work
through exactly the same dependency tracking as issued flights. Copy-back and
title signals continue through the existing landing paths.

The queue-order lock spans `sent_as` reservation, dirty-range extraction, and
handoff. Relay fetches take that lock and drain before issuing their fetch or
retiring send notes for an empty fetch. The emitter never takes that lock,
`Host::submitted`, LINE or CARD_WORK. It does not wait for landing. This avoids a
cycle when the submitter blocks on the bounded queue or on a relay landing.

## Drain points

- Flip boundary: drain, existing settle, apply the override, sample next group.
- `Host::settle`: before relay/non-relay settling, including stale ranges,
  compare-result capacity, stage splitting, sweep, flight limits and title writes.
- `relay_wait`: before acquiring LINE or waiting on any dependency predicate.
- Late helper: before waiting for the selected host fence.
- Relay worker: before fence waits and before processing completed flights.
- Relay direct-queue fetch: under QUEUE_ORDER before Execute; also under that
  lock for an empty fetch before retiring send notes.
- `card_back`, `read_backs`, and the diagnostic up-check's direct readback runner.
- Synchronous submission: after handoff, before SetEventOnCompletion/GPU wait.
- `settle_for_present`, and immediately before DXGI Present, including a present
  copy submitted through `execute_own`.
- `Host::queue`: before exposing the direct queue for external tile mappings.
- Diagnostic timeline stamp reads and restart.

Independent residency, warm-clock and upload-ahead fences retain their existing
ownership: they concern commands already issued on their own queues, not a
reserved submission fence. The copy-queue wait in an emitted packet is issued
by the emitter itself after that packet's copy signal.

## Errors and counters

The worker stores the first issuance error or panic. Drains, blocked producers,
and the next submission observe it. A failed packet and queued successors stay
owned because an error can follow partial GPU issuance; no allocator is recycled
from that state. Copy-queue Reset/Close/Signal/Wait failures propagate rather than
silently falling back after partial issuance.

The existing per-second meter emits counters in diagnostics and release builds:
packets handed off, emitter busy milliseconds, full-channel wait count and submit
wait milliseconds, and drain count/milliseconds for settle, flight, readback,
present and flip. Drain counts include calls that find an already-issued prefix.

## Validation and limits

CPU-only tests exercise frozen payloads, original Execute boundaries (including
empty/repeated cuts), prefix drains, bounded backpressure, the reservation/handoff
relay gate, failure wakeups, resource retention on failure, panic propagation,
switch registration and drain-before-settle-before-flip ordering.

No game run or frame-time claim is part of this change. Additional owned staging
and GPU references are bounded by queued packets and the existing flight limits;
packet byte size itself is workload-dependent. GPU correctness and the practical
frame-time benefit still need an authorized runtime A/B measurement. The frozen
recording path intentionally parallels the legacy recorder so that disabling the
switch keeps its behavior; future changes to either recorder must update both.


## Recorded proof (2026-11-27)

`date` reported 01:15:02 AUSEDT before the first Cargo invocation. All Cargo
validation used `MSYS2_ARG_CONV_EXCL=* cmd /c start "" /low /b /wait` and the child
reported priority `Idle`. Outputs are retained under `target/emit-proof/` in this
worktree. No game, precompile/warm/shader command, push or process termination
was run; no files were deleted.

- `cargo build --locked --profile diag -p victory --features diagnostics`:
  `Finished diag profile [optimized + debuginfo] target(s) in 48.87s`, exit 0
  (`build-2.log`; initial build also passed).
- `cargo test --locked -p victory-gpu --features diagnostics --lib`:
  `581 passed; 1 failed; 43 ignored; 0 measured; 0 filtered out`, 13.22s,
  exit 101 (`gpu-1.log`). All seven new ordering tests and the switch/drain tests
  passed. The only failure was the known
  `pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws`:
  `HRESULT(0x80070057), "The parameter is incorrect."`
- That failure rerun with its exact name and `--test-threads=1`: same HRESULT,
  `0 passed; 1 failed; 624 filtered out`, exit 101 (`depth-1.log`).
- Same complete GPU library suite with `VICTORY_EMIT_WORKER=1` and
  `--test-threads=1`: `581 passed; 1 failed; 43 ignored`, 30.10s, exit 101;
  only the same depth-bounds failure (`gpu-emit-1.log`). No `VICTORY_GPU_TESTS`
  override was set.
- `cargo test --locked -p victory-core --lib`: `31 passed; 0 failed`, exit 0
  (`core-2.log`). The initial run caught the registry test's old expected count;
  its list and expected count now include EMIT_WORKER.
- `cargo check --locked -p victory-gpu --lib` without diagnostics: finished in
  7.02s, exit 0 (`no-diagnostics-2.log`). The initial check exposed a pre-existing
  unguarded call to diagnostics-only `nothing_new::line`; the call now has the
  same compile guard as that function. No refresh/watch logic changed.
- `git diff --check`: passed. Existing unrelated compiler warnings remain.
