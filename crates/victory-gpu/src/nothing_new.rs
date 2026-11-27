//! Lock-free certificates for this fork's journal-based refresh checks.
//!
//! Upstream 19533398 / #2136 keep a dirty bit/count on each tracker. Here
//! copies keep asking timestamps, including partial ranges, in a shared
//! journal. Cache a successful locked range check until that state changes.
//! The epoch is deliberately global: unrelated writes can only cost a miss.
//! Never cache an unpolled native write watch or an in-place configuration.
//!
//! Mutation guards run even with the switch off. They begin before changing
//! the protected state and end after publishing it. Multiple writers may
//! overlap; an ordinary odd/even seqlock would incorrectly call that clean.

use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
    fence,
};

pub(crate) fn on() -> bool {
    victory_core::flip::NOTHING_NEW_FAST.on(mode() != 0)
}

fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("VICTORY_NOTHING_NEW_FAST").as_deref() {
            Ok("1") => 1,
            Ok("verify") if cfg!(feature = "diagnostics") => 2,
            _ => 0,
        },
    )
}

pub(crate) fn verify() -> bool {
    cfg!(feature = "diagnostics") && mode() == 2 && on()
}

/// Low 16 bits count active writers, high 48 bits number mutations. Zero is
/// reserved for an empty certificate. At one million mutations/second the
/// generation takes almost nine years to wrap; no certificate lives so long.
pub(crate) struct Epoch(AtomicU64);
const STEP: u64 = 1 << 16;
const ACTIVE: u64 = STEP - 1;

impl Epoch {
    const fn new() -> Self {
        Self(AtomicU64::new(STEP))
    }

    pub(crate) fn read(&self) -> Option<u64> {
        let value = self.0.load(Acquire);
        (value & ACTIVE == 0).then_some(value)
    }

    fn change(&self) -> Change<'_> {
        // AcqRel keeps subsequent writes after the invalidation as well as
        // publishing it. The last writer's Release publishes all changes.
        let old = self.0.fetch_add(STEP + 1, AcqRel);
        assert!(
            old & ACTIVE != ACTIVE,
            "too many simultaneous refresh mutations"
        );
        Change(self)
    }
}

pub(crate) struct Change<'a>(&'a Epoch);
impl Drop for Change<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Release);
    }
}

static EPOCH: Epoch = Epoch::new();

pub(crate) fn changing() -> Change<'static> {
    EPOCH.change()
}

pub(crate) fn stamp() -> Option<u64> {
    EPOCH.read()
}

pub(crate) fn unchanged(before: Option<u64>) -> bool {
    fence(Acquire);
    before.is_some() && stamp() == before
}

/// Last proven range. Atomic fields plus a publication sequence let readers
/// reject torn ranges without taking any lock. Contending publishers simply
/// leave the previous entry; there is no spinning on the submitting thread.
#[derive(Default)]
pub(crate) struct Clean {
    sequence: AtomicU64,
    epoch: AtomicU64,
    from: AtomicUsize,
    to: AtomicUsize,
}

impl Clean {
    pub(crate) fn contains(&self, from: usize, to: usize, stamp: Option<u64>) -> bool {
        let Some(stamp) = stamp else { return false };
        let sequence = self.sequence.load(Acquire);
        if sequence & 1 != 0 || self.epoch.load(Acquire) != stamp {
            return false;
        }
        let covers = self.from.load(Acquire) <= from && to <= self.to.load(Acquire);
        fence(Acquire);
        covers && self.sequence.load(Acquire) == sequence && unchanged(Some(stamp))
    }

    pub(crate) fn remember(&self, from: usize, to: usize, stamp: Option<u64>) {
        let Some(stamp) = stamp.filter(|_| unchanged(stamp)) else {
            return;
        };
        let sequence = self.sequence.load(Relaxed);
        if sequence & 1 != 0
            || self
                .sequence
                .compare_exchange(sequence, sequence.wrapping_add(1), AcqRel, Relaxed)
                .is_err()
        {
            return;
        }
        // A reader that sees any field from this publication also sees the
        // preceding odd sequence on its final check, even on weak memory.
        self.from.store(from, Release);
        self.to.store(to, Release);
        self.epoch.store(stamp, Release);
        self.sequence.store(sequence.wrapping_add(2), Release);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Count {
    Atomic,
    Locked,
    PendingAtomic,
    PendingLocked,
    Verified,
    Disagreed,
    Raced,
}

#[cfg(feature = "diagnostics")]
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

#[inline]
pub(crate) fn count(which: Count) {
    #[cfg(feature = "diagnostics")]
    COUNTS[which as usize].fetch_add(1, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = which;
}

/// A concurrent write between the two answers is not a disagreement: the
/// locked answer is used, and the raced comparison is reported separately.
pub(crate) fn compared(atomic: bool, locked: bool, before: Option<u64>) -> bool {
    if unchanged(before) {
        count(Count::Verified);
        if atomic != locked {
            count(Count::Disagreed);
            tracing::error!(atomic, locked, "NOTHING_NEW_FAST verification disagreement");
        }
        atomic == locked
    } else {
        count(Count::Raced);
        true
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn line(seconds: f64) {
    let c = COUNTS.each_ref().map(|c| c.swap(0, Relaxed));
    let seconds = seconds.max(0.001);
    tracing::info!(
        "nothing-new per second: atomic {:.0}, locked {:.0}; pending atomic {:.0}, locked {:.0}; verified {}, disagreements {}, raced {}; NOTHING_NEW_FAST={}, verify={}",
        c[0] as f64 / seconds,
        c[1] as f64 / seconds,
        c[2] as f64 / seconds,
        c[3] as f64 / seconds,
        c[4],
        c[5],
        c[6],
        on(),
        verify()
    );
}

#[cfg(all(test, feature = "diagnostics"))]
pub(crate) fn counts() -> [u64; 7] {
    COUNTS.each_ref().map(|c| c.load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_writers_never_publish_a_quiet_epoch() {
        let epoch = Epoch::new();
        let before = epoch.read().unwrap();
        let first = epoch.change();
        let second = epoch.change();
        assert!(epoch.read().is_none());
        drop(first);
        assert!(
            epoch.read().is_none(),
            "the other writer still owns its mutation"
        );
        drop(second);
        assert_ne!(epoch.read().unwrap(), before);
    }
}
