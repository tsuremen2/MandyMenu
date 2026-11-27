//! Adapted from pepezin-ai VIctory-NVIDIA (foxhound) a7b86676e.
//! This branch has no title-call serial: Rec observes every D3D list access
//! (including held barriers), and HostList also checks its deferred epoch.
//! A mark is honored across a flip until close/reset consumes it.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::OnceLock;

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::FRESH_OPEN.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_FRESH_OPEN").is_some_and(|v| v == "1")
    }))
}

#[derive(Default)]
pub(super) struct Mark {
    // 0: not left open, 1: untouched, 2: accessed since being left open.
    state: AtomicU8,
    epoch: AtomicU64,
}

impl Mark {
    pub(super) fn arm(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Relaxed);
        self.state.store(1, Ordering::Release);
    }

    #[inline]
    pub(super) fn touch(&self) {
        if self.state.load(Ordering::Relaxed) == 1 {
            self.state.store(2, Ordering::Relaxed);
        }
    }

    pub(super) fn clear(&self) {
        self.state.store(0, Ordering::Release);
    }

    pub(super) fn pending(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }

    /// None: ordinary closed list; Some: left open, and whether still fresh.
    pub(super) fn take(&self, epoch: u64) -> Option<bool> {
        match self.state.swap(0, Ordering::AcqRel) {
            0 => None,
            state => Some(state == 1 && self.epoch.load(Ordering::Relaxed) == epoch),
        }
    }
}

pub(super) static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(super) fn line(seconds: f64) {
    let [open, kept, closed] = COUNTS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if open + kept + closed != 0 {
        let s = seconds.max(f64::EPSILON);
        tracing::info!("fresh host lists per second (VICTORY_FRESH_OPEN): {:.1} left open, {:.1} resets kept, {:.1} closed after all", open as f64 / s, kept as f64 / s, closed as f64 / s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_or_epoch_change_requires_reset_and_marks_are_consumed() {
        let mark = Mark::default();
        assert_eq!(mark.take(7), None);
        mark.arm(7);
        assert_eq!(mark.take(7), Some(true));
        assert_eq!(mark.take(7), None);
        mark.arm(7);
        mark.touch(); // Also used by Rec::barriers before a deferred barrier.
        assert_eq!(mark.take(7), Some(false));
        mark.arm(7);
        assert_eq!(mark.take(8), Some(false));
        mark.arm(8);
        mark.clear();
        assert!(!mark.pending());
        assert_eq!(mark.take(8), None);
    }

    #[test]
    fn a_flip_off_does_not_forget_an_open_list() {
        use victory_core::flip::{FRESH_OPEN, Side};
        let _restore = crate::flip::tests::Restore::new(vec![&FRESH_OPEN]);
        FRESH_OPEN.set(Side::B);
        assert!(on());
        let mark = Mark::default();
        mark.arm(11);
        FRESH_OPEN.set(Side::A);
        assert!(!on());
        assert!(mark.pending());
        assert_eq!(mark.take(11), Some(true));
    }
}
