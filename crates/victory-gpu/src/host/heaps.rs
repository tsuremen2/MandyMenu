//! Heap timing adapted from pepezin-ai VIctory-NVIDIA (foxhound)
//! 66f7e545e and d2e24b3bc. Round/queue machinery already exists in port 7.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) fn first() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::HEAP_SYNC_FIRST.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_HEAP_SYNC_FIRST").is_some_and(|v| v == "1")
    }))
}

pub(crate) fn at_submit() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::HEAP_SYNC_AT_SUBMIT.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_HEAP_SYNC_AT_SUBMIT").is_some_and(|v| v == "1")
    }))
}

pub(super) fn begin(mark: u64) -> crate::descriptor::SyncedHeaps {
    if mark == 0 { crate::descriptor::begin_sync_heaps() }
    else { crate::descriptor::begin_sync_heaps_after(mark) }
}

pub(super) fn begins_first(late: bool, mark: u64, enabled: bool) -> bool {
    late && mark == 0 && enabled
}

/// A queued round takes precedence. After a wait, neither the queued mark
/// nor a round started before the wait certifies the landing's writes.
pub(super) fn usable_mark(mark: u64, waited: bool) -> u64 {
    if waited { 0 } else { mark }
}

pub(super) static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(super) fn line(seconds: f64) {
    let c = COUNTS.each_ref().map(|n| n.swap(0, Relaxed));
    if c.iter().any(|&n| n != 0) {
        let s = seconds.max(f64::EPSILON);
        tracing::info!("heap timing per second (VICTORY_HEAP_SYNC_FIRST / VICTORY_HEAP_SYNC_AT_SUBMIT): {:.1} rounds begun first, {:.1} fresh rounds after initial waits, {:.1} replaced after later waits", c[0] as f64 / s, c[1] as f64 / s, c[2] as f64 / s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_only_marks_survive_queueing_but_not_an_off_interval() {
        const NAME: &str = "host::heaps::tests::heap_only_marks_survive_queueing_but_not_an_off_interval";
        if std::env::var("VICTORY_HEAP_TIMING_TEST").as_deref() != Ok(NAME) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("VICTORY_HEAP_TIMING_TEST", NAME)
                .env("VICTORY_HEAP_SYNC_EARLY", "0")
                .env("VICTORY_HEAP_SYNC", "1")
                .env("VICTORY_HEAP_SYNC_ASIDE", "1")
                .output().unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        use victory_core::flip::{HEAP_SYNC_AT_SUBMIT, PORT_JOURNAL, Side};
        PORT_JOURNAL.set(Side::A);
        HEAP_SYNC_AT_SUBMIT.set(Side::B);
        drop(begin(0));
        let mark = crate::descriptor::round_after_now();
        assert_ne!(mark, 0);
        drop(begin(mark));
        crate::port_journal::set_mark(mark);
        assert_eq!(crate::port_journal::needed(), mark);
        HEAP_SYNC_AT_SUBMIT.set(Side::A);
        assert_eq!(crate::port_journal::needed(), 0);
        drop(begin(0));
        HEAP_SYNC_AT_SUBMIT.set(Side::B);
        crate::port_journal::after_flip();
        let fresh = crate::port_journal::needed();
        assert!(fresh > mark);
        // An earlier ticket may be abandoned; the later one still waits for
        // its own ordered completion, including all earlier worker rounds.
        begin(fresh).superseded();
        crate::port_journal::prep_wrote();
        let after_write = crate::port_journal::needed();
        assert!(after_write > fresh);
        drop(begin(after_write));
        assert!(!crate::watch::port_journal());
        crate::port_journal::set_mark(0);
        assert_eq!(crate::port_journal::needed(), 0);
    }

    #[test]
    fn timing_precedence_and_waits() {
        assert!(begins_first(true, 0, true));
        assert!(!begins_first(false, 0, true));
        assert!(!begins_first(true, 7, true));
        assert!(!begins_first(true, 0, false));
        assert_eq!(usable_mark(7, false), 7);
        assert_eq!(usable_mark(7, true), 0);
        assert_eq!(usable_mark(0, false), 0);
    }

    #[test]
    fn heap_switches_are_independent_of_journal_sharding() {
        use victory_core::flip::{HEAP_SYNC_AT_SUBMIT, HEAP_SYNC_FIRST, PORT_JOURNAL, Side};
        let _restore = crate::flip::tests::Restore::new(vec![&HEAP_SYNC_AT_SUBMIT, &HEAP_SYNC_FIRST, &PORT_JOURNAL]);
        PORT_JOURNAL.set(Side::A);
        HEAP_SYNC_FIRST.set(Side::A);
        HEAP_SYNC_AT_SUBMIT.set(Side::A);
        assert!(!crate::port_journal::heaps_on());
        HEAP_SYNC_FIRST.set(Side::B);
        assert!(first());
        assert!(!crate::port_journal::heaps_on());
        HEAP_SYNC_AT_SUBMIT.set(Side::B);
        assert!(at_submit() && crate::port_journal::heaps_on());
        assert!(!crate::watch::port_journal());
        HEAP_SYNC_AT_SUBMIT.set(Side::A);
        PORT_JOURNAL.set(Side::B);
        assert!(crate::port_journal::heaps_on());
    }
}
