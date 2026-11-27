# Refresh comparison port

Sources studied: from ka1qux 7189565b7 (Victor Corrêa), and from soldsawn
f8f583c96 / e94621752 (Victor Corrêa). The first two have the same byte
comparison; ka1qux also preserves that fork's stale-page diagnostic.

- **Copy:** soldsawn's exact chunk comparison, page-aligned work cutting,
  read-once comparison loop, and its three focused tests.
- **Adapt:** insert after this tree's existing ranged/parts journal planning.
  Never-initialized ranges still use the original take path. Unreadable pages
  fall back to the original sparse copy. Change notifications go through
  `changed` and `card_changed`, including `VICTORY_CARD_DIRTY_QUEUE`.
- **Replace:** use this tree's owned batch implementation instead of the
  older fork's `wide_apart`. A caller can finish every unclaimed job itself;
  it never helps unrelated work while holding a shadow's page lock.

`VICTORY_REFRESH_COMPARE=1` compares previously copied, refreshed bytes and
uploads only differing 4 KiB chunks. `VICTORY_WIDE_COMPARE=1` additionally
spreads at least 1 MiB of comparison across the existing snapshot pool in
roughly 256 KiB pieces. Both default off and are registered in `flippable!`.
Every compare completes before returning and retains no cross-flip state.

Off retains the original `take_all` path after a switch branch. Existing
precise dword uploads (`VICTORY_SEND_CHANGED` or a copy's `changes_only`) and
the upload auditor retain their original paths even when comparison is on.
This avoids widening CPU updates over undeclared GPU stores. PORT_CBV's raw
views, ranges and refresh declarations are unchanged.

The once-per-second line reports decimal MB/s compared, changed, skipped
unchanged and actually sent up (all card upload producers), plus changed
runs/s. It drains counters even on side A. Changed comparison bytes and
actual card sends are intentionally separate: first copies and other
producers also send data, and ranges can be joined before submission.

Correctness: compare actual bytes, with no hashes or probabilistic equality.
Every differing byte belongs to an uploaded chunk. Jobs cover disjoint
stretches, read title bytes once, join before publishing dirty ranges, and
leave pending shader-write exclusion and journal timestamps intact.

Validation includes the source chunk and partition tests, exact staging and
dirty-range checks with serial/parallel switches, first-copy behavior, and
flip reads. The final build/core/GPU library proof is reported with the
second item. No game or GPU-enabled benchmark was run. Runtime bandwidth
and frame-time gains remain to be measured on this tree.

Focused proof tail (`cargo test --locked -p victory-gpu --features diagnostics --lib refresh_compare`, low priority):

```text
test flip::tests::refresh_compare_follows_its_switch ... ok
test shadow::refresh_compare::tests::changed_chunks_are_the_whole_steps_that_differ ... ok
test shadow::refresh_compare::tests::compare_jobs_cut_the_runs_at_page_boundaries ... ok
test shadow::refresh_compare::tests::take_changed_takes_the_steps_that_differ ... ok
test shadow::refresh_compare::tests::refreshes_keep_exact_bytes_and_publish_card_dirty_ranges ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 725 filtered out; finished in 0.01s
```
