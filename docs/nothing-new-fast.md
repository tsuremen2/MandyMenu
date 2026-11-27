# Atomic refresh checks

`VICTORY_NOTHING_NEW_FAST` defaults to off. `1` enables the atomic fast
paths; `verify` enables diagnostics comparisons with the original locked
answer and uses that locked answer. In a build without `diagnostics`,
`verify` is off. The existing flip controller accepts `nothing_new_fast`:
side A is off, side B is on, and returning to the environment restores the
startup setting. The registry, header comments and registry tests include
the switch. No boundary drain beyond the existing flip boundary is needed.

`Shadow::nothing_new` can answer a previously proven clean range (or a
subrange) with atomic loads, without locking `pending`, `copied`, `ranged`
or the write journal and without walking pages. The first check, an
invalidated certificate, and a range outside the certificate use the old
check. Its partial-page and ranged timestamps remain authoritative.

The empty-pending shortcut also serves `merge_under_writes`,
`stale_under_writes`, `update`, `writes_pending` and `writes_pending_in`.
Nonempty pending sets still use the existing range-overlap logic. There is
no new GPU command, copy, or change to snapshot ownership.

## Port and adaptation

Sources read locally, with the current PR descriptions read using `gh`:

* Marvis, `19533398f17c819574fb41aa9b3c0a888b11a8ea`: the clean-tracker
  early-return design, with Release publication and Acquire reads.
* r4tedx / r4., [PR #2136](https://github.com/Marvisak/VIctory/pull/2136),
  original implementation `937f329a4987918f38890ff9fe010c40710e6437`:
  atomic tracker counts, mutation under the corresponding lock, skip
  accounting and invalidation tests. The fetched branch has since merged
  upstream's clean-bit implementation; its current PR description covers
  skip accounting and an alias-release fix. Neither unrelated fix is
  transplanted here.
* Nazar Ukolov, [PR #2848, item 4](https://github.com/Marvisak/VIctory/pull/2848),
  `6319997d224b5f62195e45b9f05d365e32a84eb7`: `pending_len: AtomicUsize`
  and the zero-count shortcut before range collection. Adapted from a
  `HashSet` to this fork's `Vec`, including its card branch and relay
  flight accounting. Publication is strengthened from Relaxed to Release,
  under the pending lock, before insertion; readers use Acquire.

This lineage has a shared write journal and per-copy timestamps, rather
than upstream's per-tracker changed-page sets. The clean-bit implementation
therefore cannot be copied verbatim. Here a per-copy atomic range
certificate records the last successful locked check and the global
mutation generation. A publication sequence prevents torn range reads;
contending publishers abandon the cache update instead of spinning.

## Invalidation and ordering

All bookkeeping runs with the switch both off and on. A mutation guard
increments a generation and active-writer count with AcqRel before state
changes, then decrements the active count with Release after publication.
Readers accept only the same quiet generation before and after their
atomic reads. Overlapping writers cannot manufacture a quiet generation.
Certificate fields publish with Release and are read with Acquire; seeing
a field from a newer publication forces its sequence change to be seen.

| Writer or state change | Invalidation / conservative treatment |
| --- | --- |
| Shader write declarations, including card copies | `Shadow::writing` publishes the new `pending_len` before pushing the range, while holding `pending`; duplicate declarations leave the count alone. It also changes the certificate epoch. |
| Completed shader writes, including relay flights | `copy_back_done` keeps the epoch active through prepare-ahead bumps and range removal, then publishes the remaining count while still holding `pending`. |
| CPU guard faults and writes through aliases | Every `PUBLISHED` clear goes through `unpublish`, which changes the epoch before clearing the bit. Existing guard code clears all relevant mappings before giving write access back. |
| Title stores/copies beside guards | `put_beside` holds a mutation guard from before its write callback until `BESIDE` and `PUBLISHED` are updated at every mapping. |
| Native write-watch polling and submission asking coverage | `JournalWrite` brackets every mutable journal access, including written-page notes, ahead/once coverage and its end. Native watched ranges stay on the locked path; the existing polling schedule is preserved. |
| Kernel and DirectStorage notifications | Existing `ahead::written` / `written_blocks` hooks now also change the refresh epoch, including kernel-write begin/end and write-completion notifications. Guard opening also unpublishes. Existing page-write policy remains authoritative. |
| Title-memory landing, mapping, allocation, freeing and splitting | Existing `ahead` hooks invalidate; all publication-bit clears and journal edits invalidate as well. |
| Deferred landings beside guards | `land::Notes` holds a mutation guard from before the first piece is written through `flush`, until the journal and copies' landing marks have been published. |
| Refresh / copied / ranged marks | `copy_stale` holds the mutation guard across bytes, copied timestamps and ranged timestamps; direct `copy` also brackets its bytes. |
| Merge under shader writes | `merge_under_writes` brackets the merge and copied timestamps. The existing prepare-ahead copy generations remain in place. |
| Copy-back and card paths | `copy_back_with`, `card_merge`, `card_merge_relay`, `placed_copy`, `card_changed_runs`, `note_landing`, and `landed` bracket their mutations; piece landings use `Notes`. Clearing upload work cannot make the CPU copy stale and does not bypass the existing upload logic. |
| Prepare-ahead generations | Both title-memory `bump` and `copy_bump` invalidate independently of the prepare-ahead switch and its test-only skipped-bump injection. No snapshot is newly adopted by this change. |
| Private `VICTORY_WATCH_UNWATCHED` guards | Admitted private allocations use the same guard/publication/journal path. Unknown or untracked memory cannot acquire a certificate. |
| In-place configurations and their mirrors | The clean-certificate shortcut is disabled whenever `inplace::placing()` is true. Existing direct in-place `nothing_new` behavior and locked checks for other copies remain. Pending-count shortcuts still preserve empty-set semantics. |

A certificate is warmed only when the copy is guarded and every requested
block is currently published. An earlier native-watch asking alone cannot
warm one. A concurrent write after an atomic answer is ordered after that
answer, just as after a successful locked check; subsequent checks cannot
reuse the invalidated certificate.

## Diagnostics and limits

The existing per-second diagnostics report adds `nothing-new per second`:

* refresh checks answered by the certificate versus the locked path;
* pending-empty checks answered by the count versus the locked path;
* stable verification comparisons, disagreements, and comparisons crossed
  by a concurrent mutation.

Verification uses the locked result. A mutation between the two
observations is counted as `raced`, not as a disagreement. Pending-count
verification compares the count and vector under the writer's lock without
performing a merge twice. No per-check clock sampling or time-saved estimate
is added: that overhead could materially distort the operation being
measured. The normal mode records counters only in diagnostics builds.

The epoch is global. An unrelated write or a long-running landing can
invalidate otherwise reusable certificates or prevent warming them; every
such check falls back. Maintaining the epoch adds writer-side atomic
traffic even with the switch off. This deliberately conservative port does
not claim upstream's 6 ns timing or an in-game speedup. The hit counters and
existing in-run A/B controller are the evidence for deciding whether a
later per-region invalidation scheme is worthwhile.

The packed epoch allows 65,535 simultaneous mutation guards and has a
48-bit generation (almost nine years at one million mutations per second).
It assumes certificates do not survive a full generation wrap.

## Proof

All build/test commands use `MSYS2_ARG_CONV_EXCL='*'` and
`cmd /c start "" /low /b /wait`, with `CARGO_TARGET_DIR` pointing to this
worktree's `target`. No game launch, `victory run`, GPU-test opt-in,
precompile/warm/shader command, process termination or push was performed.
No existing file was deleted, emptied, or cleaned up. Existing test cleanup
was left intact.

Logs are retained under `artifacts/nothing-new-proof-20261126/` (not staged).
The first focused run exposed a test setup issue: a freshly allocated native
watch page needed refreshing after the next asking before asserting it was
current. The corrected setup passed; no runtime behavior was changed for it.

`cargo test --locked -p victory-core --lib`:

```text
test result: ok. 30 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

`cargo test --locked -p victory-gpu --features diagnostics --lib`:

```text
---- pipeline::host::tests::depth_bounds_pipeline_loads_and_filters_draws stdout ----
called `Result::unwrap()` on an `Err` value: Error { code: HRESULT(0x80070057), message: "The parameter is incorrect." }

test result: FAILED. 569 passed; 1 failed; 43 ignored; 0 measured; 0 filtered out; finished in 14.35s
```

Only the predeclared depth-bounds failure occurred; the in-place mirror test
passed in this parallel run. All six added tests passed: overlapping
mutation guards, live-switch reads, answering while the copy's three locks
are held, concurrent guard/alias writers, the writer-path/partial-range/
pending/flip matrix, and the in-place fallback. The subprocess tests assert
zero verification disagreements and assert that verification actually ran.
The focused run (`--lib nothing_new -- --nocapture`) printed:

```text
writer paths and flips: verified 28, disagreements 0
400 rounds, two concurrent writers: verified 3926, disagreements 0, raced 14
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 607 filtered out; finished in 0.14s
```

The full suite above also covers the final stronger certificate-field
Release/Acquire publication.

`cargo build --locked --profile diag -p victory --features diagnostics`:

```text
warning: `victory-shader` (lib) generated 1 warning
warning: `victory-gpu` (lib) generated 5 warnings
    Finished `diag` profile [optimized + debuginfo] target(s) in 1m 21s
```

Exit status 0. The executable is this worktree's `target/diag/victory.exe`;
it was built, not launched. Compiler warnings were in pre-existing code.
