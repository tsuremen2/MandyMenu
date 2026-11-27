# Lazy copy-back port

From Proudnoob4 f42d67be5 (hybrid-v2), their port of klbf-lab#59.

`VICTORY_LAZY_COPYBACK=1` is opt-in and defaults off. It is startup-only:
NOACCESS ownership, in-progress faults, pins and flushed baselines can
outlive submissions. `VICTORY_FLIP` explicitly rejects it with that reason.
The compare switches remain independently flippable.

## Port classification

- **Copy:** the source's armed/busy page ownership, fault rendezvous,
  dedicated readback context, idempotent baseline intervals, remap barriers,
  deferred-page refresh exclusion and relay dependency model.
- **Adapt:** this tree's vector of copied timestamps, sharded journal,
  guard transactions, pending counters, under-flight batches, refresh
  certificates and existing card dirty queue. State arrays allocate only
  with lazy copy-back enabled. Existing callbacks and switches stay in place.
- **Replace:** private/shared-memory deferral with the eager fallback.
  The source opens private pages before filling them; a newly arriving
  CPU reader could see incomplete data. This port defers only card-resident,
  whole, initialized 64 KiB pages backed by a known, single-view section
  with a clean owned guard. It writes through an alias while the title
  view remains NOACCESS, then publishes access.
- **Adapt:** memory syscall and physical DirectStorage access lifetimes.
  A free/protect can fail, so bytes are materialized before attempting it.
  Physical writes flush before modifying backing pages and hold a barrier
  through completion; a notification after the write alone cannot prevent
  a concurrent demand flush from overwriting the arriving bytes. Scatter
  writes invalidate their guards before releasing that barrier, including
  partial failures, so the caller's later notice leaves no re-arming gap.
- **Replace:** the source's diagnostic line with a per-second breakdown.
  Live-GPU tests are gated. Source tests that assume private/shared deferral
  are explicitly ignored with that explanation; they are retained as source
  references, not claimed as validation of this conservative port.

Neither SKIP_WC_COMPARE nor SKIP_WC_BACK was ported.

## Coherence and ordering

A changed card piece is skipped from eager fetch only after it becomes
owned by the lazy page table. A busy entry precedes NOACCESS, so a racing
fault waits for arming to finish. The guard transfer drains transactions,
checks clean single-view ownership, and never briefly opens the page.
Guard protection changes cannot weaken lazy ownership. Dirty/sent uploads
are checked under their original lock; arming holds that lock through
ownership transfer and excludes under-flight staging merges.

The VEH runs before safecopy's failure redirect. It takes metadata, releases
it, performs the readback, fills an alias, and publishes the complete page.
It never acquires submission, shadow, journal or guard locks. Other faulting
threads wait for the same publication. A readback or alias-publication error
fails loudly while keeping stale title bytes inaccessible. The readback
checks both the OS wait result and the completed fence, including the
device-removed sentinel, before using mapped bytes.

Host copies, safe/kernel reads, writes, fence polling and completion writes
use materialization or permanent pins. Kernel-write and memory-syscall
guards prevent re-arming for their full lifetime. Physical-page writes
hold stable mapping and title-access guards. Remaps, releases, overlapping
shadows and UAV-only dependencies force the corresponding deferred work.

Deferred pages are excluded from refresh and under-flight comparison.
After a fault, RESYNC invalidates cached refresh answers. The saved GPU
baseline is consumed once per byte before eager/relay merging, preserving
CPU writes made after materialization. The next unblocked refresh or UAV
write resynchronizes staging and queues uploads through the existing
`card_changed` path. PORT_CBV declarations and raw-byte views are unchanged.

## Counters

The once-per-second line reports decimal MB/s and accumulated ms/s:

- eager bytes written to title memory, card bytes fetched, and the existing
  eager copy-back CPU time;
- deferred bytes selected instead of fetching, and time spent accepting
  those deferrals (including repeat residency hits; not unique live bytes);
- actual forced readback bytes and elapsed time;
- forced counts in the reporting interval by CPU read fault, CPU write
  fault, host access, overlapping-shadow dependency, mapping, external
  write, release, and fence pin; plus live resident pages.

Time moved into a demand fault is included in forced time; it is not a claim
that the work disappeared. Nested forced work can also contribute to an
existing outer eager CPU timer. Counters are measurements of these scopes,
not an additive partition of total frame time.

## Validation and remaining limits

The CPU-only coherence regression runs in isolated child processes with
GUARD_TX off/on, PORT_GUARD, PORT_JOURNAL, REFRESH_COMPARE, WIDE_COMPARE and
NOTHING_NEW_FAST enabled. Only GPU readback bytes are simulated. Real
section mappings, NOACCESS guards, VEH reads, concurrent faults, baseline
application, CPU writes, partial external writes, overlapping shadows,
kernel-access barriers and relay resynchronization use production paths.

The required diagnostics build and library-suite tails are recorded in
`copyback-proof.md`. No game, `victory run`, shader warmup/precompile,
opt-in GPU test, push, process termination or file deletion was performed.

Performance has not been measured on the title. Conservative eligibility
may defer fewer pages than the source fork; other pages keep the eager
path. First CPU access can incur a GPU wait. Real D3D12 demand readback,
device-loss handling and title-specific synchronization still need runtime
validation before enabling this for a benchmark or normal play.
