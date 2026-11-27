//! Applies benchmark switches at a submission boundary.
//!
//! HOST_QUERIES only chooses the answer source of newly recorded resolves.
//! Begin/end queries always record; queued `thin` calls capture the switch
//! before translation. Old resolves keep their source through landing, so
//! there is no additional boundary work or query state to reset.
//!
//! JOIN_PARTS changes what the queue's thread joins next, with no boundary
//! work. A job already joined under B can arrive under A: submit keeps its
//! front refresh whenever parts are present. joins() only joins with
//! ahead_of_writes, and joined parts need those refreshes ahead of all writes.
//!
//! UPLOAD_AHEAD only gates new claims in take(). Jobs already on their way
//! finish, and listed() waits for them regardless of the switch. No boundary
//! work is needed and no upload walker is drained.
//!
//! CARD_STEPS changes only with every flight landed: no copy done on the card
//! is in the air and line.landing is empty. A list recorded under the other
//! side only makes a fill/copy that plan() refuses (the old wait path), or a
//! CPU fill into a shared buffer, as with a refused stage-2 submission.
//!
//! LAND_ECHO needs no boundary work. Landing notes are kept whatever the
//! switch says, and take_landed compares bytes, so both sides leave the card
//! copy equal to the CPU side.
//!
//! UNDER_WIDE needs no boundary work. It only chooses how many threads
//! compare the same pages; both sides compare the same bytes.
//!
//! UNDER_BATCH is read once per submission, including its settle retries.
//! Its flat fan-out is joined before proceeding, so nothing needs draining.
//!
//! STAGES_SPLIT needs no boundary work. It only adds, in a submission sent
//! ahead, the full settle `card_results_low` already does at the same point;
//! the flip itself comes with every flight landed.
//!
//! CARD_STEPS_SELF is read under the submission lock only, where flips are
//! applied with every flight landed: a submission is planned and prepared
//! under one side. Fills that took a copy's bytes are done on the CPU at
//! submission and hold nothing past it.
//!
//! RAY_ONLY_SKIP is sampled before each dispatch binds any resources; skipped
//! work has no writers, refreshes or copy-backs to drain. Its fallback gate
//! reads RT_HIT_FALLBACK's live scope too.
//!
//! PIPE_WAIT_OVERLAP needs no boundary work. It is read once per submission
//! with UPLOAD_PIPE, and every submission ends with a wait for all of the
//! pipe (`Batch`'s drop), claims or not.
//!
//! TEXTURE_COMMITTED_CACHE needs no boundary work. The ranges kept are
//! forgotten where title memory is mapped, unmapped or freed whatever the
//! side, so turning it on again finds nothing stale.
//!
//! HEAP_SYNC_AHEAD needs no boundary work. It is read once per submission,
//! which waits for the round it asked for either way.
//!
//! WIDE_OWN needs no boundary work. Each `wide` call and each help reads it
//! once; batches already queued under the other side finish as queued.
//!
//! STAGES_PIN needs no boundary work. The pinned threads (the line's and the
//! relay's) look at the switch each time they take up work and change their
//! own CPU sets and the process default then (`crate::stages::repin`).
//!
//! GUARDS_RWLOCK uses one RwLock on both sides. A takes read-only checks
//! exclusively, B shared. Old holders remain synchronized across a flip.
//! PORT_GUARD uses that same lock and atomic block sets on both sides. Shared
//! mutators hold BUSY claims; exclusive holders exclude all claims. They recheck
//! GUARD_TX under the lock and fall back to transactions when it is enabled.
//! PORT_GUARD_PLAN joins every helper job before returning; no boundary work.
//! PORT_JOURNAL keeps one sharded journal on both sides, with all range locks
//! taken in ascending order. At a flip it raises the heap-round floor so queued
//! marks from an earlier on interval cannot miss writes/waits completed while
//! off. HEAP_SYNC_AHEAD still selects when the submission requests its round.
//! GUARD_TX drains protection reservations before applying either side.
//! Mapping callbacks can need submission-owned cache locks, so a boundary
//! meeting an active mapping leaves the flip pending for the next submission.
//! Protection ownership survives both directions; the legacy VEH can open
//! guards installed by a transaction. TX also makes metadata lookups shared.
//! WATCH_REFUSED_MEMO is invalidated on allocation/remap/free on either
//! side; enabling it again cannot revive a refusal from an old mapping.
//! WATCH_RESERVATION is sampled once by ask_once, which retires the previous
//! answer on either side. Allocation boundaries live only for that pass;
//! the published journal has identical semantics, so no transition work.
//! ASK_HALVING builds an index only when enabled. Reads of an old answer
//! without an index fall back to the linear lookup; disabling also uses the
//! linear lookup. Neither direction discards coverage or needs boundary work.
//! REFRESH_LOCAL_INVALIDATE is sampled at Batch construction. Its coverage
//! and observation certificates die with the batch; no transition work.
//! REFRESH_RANGES is sampled by each Batch. The pipe is drained at its end;
//! prepare-ahead still certifies the same individual declared intervals.
//! NOTHING_NEW_FAST only selects how a refresh check is answered. Pending
//! counts and clean-certificate invalidations run on both sides of the flip.
//!
//! EMIT_WORKER is sampled once per preparation group. Host's boundary closure
//! drains the emitter before the existing settle, then this applies the flip.
//! The persistent thread stays alive on side A; all its packets are issued
//! and all flights landed before direct submission can resume.

/// `VICTORY_FLIP` switches change here: under the submission lock, after
/// every flight in the air has landed (`settle`).
pub(crate) fn at_submission(drain: impl FnOnce(), settle: impl FnOnce()) {
    let Some(change) = victory_core::flip::pending() else {
        return;
    };
    drain();
    settle();
    if change.involves(&victory_core::flip::GUARD_TX) {
        if !crate::watch::guard_tx_flip(|| victory_core::flip::apply(change)) {
            tracing::debug!("guard transaction flip deferred until mapping callbacks finish");
            return;
        }
    } else {
        victory_core::flip::apply(change);
    }
    if change.involves(&victory_core::flip::PORT_JOURNAL)
        || change.involves(&victory_core::flip::HEAP_SYNC_AT_SUBMIT)
    {
        crate::port_journal::after_flip();
    }
    // Apply first: producers now enqueue. Seeding under each dirty lock
    // catches producers that saw A, including those racing this boundary.
    if change.involves(&victory_core::flip::CARD_DIRTY_QUEUE) && crate::shadow::dirty_queue::on() {
        crate::shadow::dirty_queue::seed();
    }
    if change.involves(&victory_core::flip::TEXTURE_UNMAP_EVICT) {
        crate::resource::clear_unmapped();
    }
    tracing::debug!(?change, "flip applied");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use victory_core::flip::{self, Flip, Side};

    /// Tests that change switches or the requested side, one at a time.
    static ONE: Mutex<()> = Mutex::new(());

    /// Holds [`ONE`]; when dropped, puts every switch back to its env value.
    pub(crate) struct Restore {
        flips: Vec<&'static Flip>,
        _one: MutexGuard<'static, ()>,
    }
    impl Restore {
        pub(crate) fn new(flips: Vec<&'static Flip>) -> Self {
            let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            Self { flips, _one }
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            flip::request(Side::Env);
            if let Some(change) = flip::pending() {
                flip::apply(change);
            }
            for f in &self.flips {
                f.set(Side::Env);
            }
        }
    }

    /// Every flippable switch; the flip configuration is set once a process.
    pub(crate) fn all() -> Vec<&'static Flip> {
        let all = vec![
            &flip::JOIN_PARTS,
            &flip::UPLOAD_AHEAD,
            &flip::CARD_STEPS,
            &flip::LAND_ECHO,
            &flip::UNDER_WIDE,
            &flip::UNDER_BATCH,
            &flip::PREPARE_AHEAD,
            &flip::NOTHING_NEW_FAST,
            &flip::CARD_DIRTY_QUEUE,
            &flip::REFRESH_LOCAL_INVALIDATE,
        ];
        flip::configure_for_tests(
            &all,
            std::time::Duration::from_secs(3),
            std::time::Duration::from_millis(500),
        );
        all
    }

    fn follows(f: &'static Flip, read: fn() -> bool) {
        let _restore = Restore::new(vec![f]);
        f.set(Side::A);
        assert!(!read());
        f.set(Side::B);
        assert!(read());
    }

    #[test]
    fn refresh_compare_follows_its_switch() {
        follows(&flip::REFRESH_COMPARE, crate::shadow::refresh_compare::on);
        follows(&flip::WIDE_COMPARE, crate::shadow::refresh_compare::wide_compare);
    }

    #[test]
    fn unmap_eviction_follows_its_switch() {
        follows(&flip::TEXTURE_UNMAP_EVICT, crate::resource::unmap_evict);
    }

    #[test]
    fn refresh_local_invalidate_follows_its_switch() {
        follows(&flip::REFRESH_LOCAL_INVALIDATE, crate::host::refresh_local::on);
    }

    #[test]
    fn card_dirty_queue_follows_its_switch() {
        follows(&flip::CARD_DIRTY_QUEUE, crate::shadow::dirty_queue::on);
    }

    #[test]
    fn upload_ahead_follows_its_switch() {
        follows(&flip::UPLOAD_AHEAD, crate::texture::ahead::on);
    }

    #[test]
    fn port_journal_follows_its_switch() {
        follows(&flip::PORT_JOURNAL, crate::watch::port_journal);
    }

    #[test]
    fn port_guard_follows_its_switch() {
        follows(&flip::PORT_GUARD, crate::watch::port_guard);
    }

    #[test]
    fn port_guard_plan_follows_its_switch() {
        follows(&flip::PORT_GUARD_PLAN, crate::watch::port_guard_plan);
    }

    #[test]
    fn guards_rwlock_follows_its_switch() {
        follows(&flip::GUARDS_RWLOCK, crate::copyfix::guards_rwlock);
    }

    #[test]
    fn refused_memo_follows_its_switch() {
        follows(&flip::WATCH_REFUSED_MEMO, crate::copyfix::refused_memo);
    }

    #[test]
    fn watch_reservation_follows_its_switch() {
        follows(&flip::WATCH_RESERVATION, crate::watch::reservation::on);
    }

    #[test]
    fn ask_halving_follows_its_switch() {
        follows(&flip::ASK_HALVING, crate::watch::asked_ahead::on);
    }

    #[test]
    fn refresh_ranges_follows_its_switch() {
        follows(&flip::REFRESH_RANGES, crate::copyfix::refresh_ranges);
    }

    #[test]
    fn nothing_new_fast_follows_its_switch() {
        follows(&flip::NOTHING_NEW_FAST, crate::nothing_new::on);
    }

    #[test]
    fn land_echo_follows_its_switch() {
        follows(&flip::LAND_ECHO, crate::shadow::land_echo);
    }

    #[test]
    fn stages_split_follows_its_switch() {
        follows(&flip::STAGES_SPLIT, crate::stages::split);
    }

    #[test]
    fn stages_pin_follows_its_switch() {
        follows(&flip::STAGES_PIN, crate::stages::pinned);
    }

    #[test]
    fn pool_fit_follows_its_switch() {
        follows(&flip::POOL_FIT, crate::fit::on);
    }

    #[test]
    fn under_wide_follows_its_switch() {
        follows(&flip::UNDER_WIDE, crate::shadow::under_wide);
    }

    #[test]
    fn under_batch_follows_its_switch() {
        follows(&flip::UNDER_BATCH, crate::shadow::under::on);
    }

    #[test]
    fn prepare_ahead_follows_its_switch() {
        follows(&flip::PREPARE_AHEAD, crate::ahead::on);
    }

    #[test]
    fn wide_own_follows_its_switch() {
        follows(&flip::WIDE_OWN, crate::shadow::wide_own);
    }

    #[test]
    fn pipe_wait_overlap_follows_its_switch() {
        follows(&flip::PIPE_WAIT_OVERLAP, crate::upload_pipe::overlap);
    }

    #[test]
    fn texture_committed_cache_follows_its_switch() {
        follows(&flip::TEXTURE_COMMITTED_CACHE, crate::texture::committed_cache);
    }

    #[test]
    fn heap_sync_ahead_follows_its_switch() {
        follows(&flip::HEAP_SYNC_AHEAD, crate::descriptor::sync_ahead);
    }

    #[test]
    fn emit_worker_follows_its_switch() {
        follows(&flip::EMIT_WORKER, crate::host::emit::on);
    }

    #[test]
    fn host_queries_follows_its_switch() {
        follows(&flip::HOST_QUERIES, crate::query::on);
    }

    #[test]
    fn upload_pipe_follows_its_switch() {
        follows(&flip::UPLOAD_PIPE, crate::upload_pipe::on);
    }

    #[test]
    fn join_parts_and_card_steps_follow_their_switches() {
        // Fresh processes give the cached env reads both modes without
        // mutating the environment underneath the other Rust test threads.
        if std::env::var_os("VICTORY_FLIP_READ_TEST").is_none() {
            for (parts, stage) in [("1", "1"), ("4", "2")] {
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "flip::tests::join_parts_and_card_steps_follow_their_switches",
                    ])
                    .env("VICTORY_FLIP_READ_TEST", "1")
                    .env("VICTORY_JOIN_PARTS", parts)
                    .env("VICTORY_JOIN_LISTS", "48")
                    .env("VICTORY_CARD_STEPS", stage)
                    .env("VICTORY_REFRESH_AHEAD", "1")
                    .env("VICTORY_WIDE_REFRESH", "1")
                    .env("VICTORY_LIGHT_REFRESH", "1")
                    .env("VICTORY_AB", "")
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
            }
            return;
        }
        follows(&flip::JOIN_PARTS, || {
            let parts = std::env::var("VICTORY_JOIN_PARTS")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let expected = match flip::JOIN_PARTS.side() {
                Side::A => 1,
                Side::B => {
                    if parts > 1 {
                        parts
                    } else {
                        8
                    }
                }
                Side::Env => parts,
            };
            assert_eq!(crate::host::joins(), (expected, 48));
            crate::host::joins().0 > 1
        });
        follows(&flip::CARD_STEPS, || {
            let stage = std::env::var("VICTORY_CARD_STEPS")
                .unwrap()
                .parse::<u32>()
                .unwrap();
            assert_eq!(
                crate::host::card_steps::stage(),
                if flip::CARD_STEPS.side() == Side::A {
                    0
                } else {
                    stage
                }
            );
            crate::host::card_steps::stage() > 0
        });
        assert_eq!(
            crate::host::joins().0,
            std::env::var("VICTORY_JOIN_PARTS")
                .unwrap()
                .parse::<usize>()
                .unwrap()
        );
        assert_eq!(
            crate::host::card_steps::stage(),
            std::env::var("VICTORY_CARD_STEPS")
                .unwrap()
                .parse::<u32>()
                .unwrap()
        );
    }

    #[test]
    fn submission_settles_once_only_when_a_change_is_pending() {
        let all = all();
        let _restore = Restore::new(all.clone());
        flip::request(Side::Env);
        if let Some(change) = flip::pending() {
            flip::apply(change);
        }
        at_submission(|| panic!("no change must not drain"), || panic!("no change must not settle"));
        flip::request(Side::B);
        let change = flip::pending().unwrap();
        let calls = std::cell::Cell::new(0);
        let sequence = std::cell::Cell::new(0);
        at_submission(
            || { assert_eq!(sequence.replace(1), 0); assert!(flip::pending().is_some()); },
            || { assert_eq!(sequence.replace(2), 1); assert!(flip::pending().is_some()); calls.set(calls.get() + 1); },
        );
        assert_eq!(sequence.get(), 2);
        assert_eq!(calls.get(), 1);
        assert!(flip::pending().is_none());
        for f in all.iter().filter(|f| change.involves(f)) {
            assert_eq!(f.side(), Side::B);
        }
        flip::request(Side::A);
        at_submission(|| {}, || calls.set(calls.get() + 1));
        assert_eq!(calls.get(), 2);
        for f in all.iter().filter(|f| change.involves(f)) {
            assert_eq!(f.side(), Side::A);
        }
        flip::request(Side::Env);
        at_submission(|| {}, || {});
        for f in all.iter().filter(|f| change.involves(f)) {
            assert_eq!(f.side(), Side::Env);
        }
    }
}
