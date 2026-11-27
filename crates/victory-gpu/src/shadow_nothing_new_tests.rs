//! Synthetic only: no device, game data or GPU test opt-in. Each integration
//! case has its own process, so other tests cannot change its global journal,
//! flip controller or counters. Test allocations stay mapped, like host::batch.
use super::*;
use crate::nothing_new as fast;
use std::sync::Barrier;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
    VirtualAlloc,
};

fn isolated(name: &str, mode: &str) -> bool {
    if std::env::var("VICTORY_NOTHING_NEW_TEST").as_deref() == Ok(name) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("shadow::nothing_new_tests::{name}"),
            "--nocapture",
        ])
        .env("VICTORY_NOTHING_NEW_TEST", name)
        .env("VICTORY_NOTHING_NEW_FAST", mode)
        .env("VICTORY_LIGHT_REFRESH", "1")
        .env("VICTORY_WATCH_UNWATCHED", "1")
        .env("VICTORY_PAGE_WRITES", "all")
        .env(
            "VICTORY_IN_PLACE",
            if name == "in_place_configuration_uses_locked_checks" {
                "1"
            } else {
                "0"
            },
        )
        .env("VICTORY_INPLACE", "0")
        .env("VICTORY_STRETCH", "0")
        .env("VICTORY_RELAY", "0")
        .env("VICTORY_PREPARE_AHEAD", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));
    true
}

fn memory(len: usize, watched: bool) -> usize {
    // SAFETY: a fresh allocation kept mapped for the test's copies.
    let p = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT | if watched { 0x20_0000 } else { 0 },
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(p, 0);
    p
}

fn views(len: usize) -> [usize; 2] {
    // SAFETY: a fresh section and two views retained for this test process.
    unsafe {
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            len as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        crate::title_memory_section(section as usize, len as u64, true);
        std::array::from_fn(|_| {
            let p = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            assert_ne!(p, 0);
            crate::title_memory_remapped(p, len);
            crate::title_memory_view(p, len, section as usize, 0);
            p
        })
    }
}

fn copy(p: usize, len: usize, card: bool) -> Arc<Shadow> {
    let s = Shadow::unbacked(p as u64, memory(len, false) as *mut u8, len as u64, card);
    s.update(p, len);
    s
}

fn poke(p: usize, value: u32) {
    // SAFETY: aligned dword in the test allocation. A guard fault opens it.
    unsafe { (&*(p as *const std::sync::atomic::AtomicU32)).store(value, Ordering::Release) };
}

fn warm(s: &Shadow, p: usize, len: usize) {
    assert!(s.nothing_new(p, len));
    assert!(
        s.clean.contains(p, p + len, fast::stamp()),
        "guarded range acquired a certificate"
    );
    assert!(s.nothing_new(p, len));
}

#[test]
fn journal_ports_keep_fast_certificates_coherent() {
    if isolated("journal_ports_keep_fast_certificates_coherent", "verify") {
        return;
    }
    use victory_core::flip::{PORT_GUARD, PORT_JOURNAL, WATCH_RESERVATION, ASK_HALVING, Side};
    PORT_GUARD.set(Side::B);
    WATCH_RESERVATION.set(Side::B);
    ASK_HALVING.set(Side::B);
    let [p, _alias] = views(PAGE);
    let s = copy(p, PAGE, false);
    let watched = memory(3 * PAGE, true);
    for side in [Side::A, Side::B, Side::A, Side::B] {
        PORT_JOURNAL.set(side);
        warm(&s, p, PAGE);
        // A landing note alone must retire the atomic certificate, including
        // when written through the new shared journal/part locks.
        let stamp = fast::stamp();
        crate::watch::landed_beside(&[p / 4096], &[(p, 4)]);
        assert!(!fast::unchanged(stamp));
        assert!(!s.nothing_new(p, PAGE));
        s.update(p, PAGE);
        warm(&s, p, PAGE);

        // Reservation asking retains its coverage and indexed lookup under
        // the sharded journal; a write after that asking advances its number.
        poke(watched, 3);
        crate::watch::ask_once(&[(watched, watched + PAGE), (watched + 2 * PAGE, watched + 3 * PAGE)]);
        let (before, _) = crate::watch::writes(watched, watched + PAGE, false).unwrap();
        poke(watched, 4);
        crate::watch::wrote(watched, 4);
        let (after, pages) = crate::watch::writes(watched, watched + PAGE, false).unwrap();
        assert!(after > before);
        assert!(pages.contains(&(watched / PAGE, after)));
        crate::watch::ask_once_end();

        let stamp = fast::stamp();
        crate::watch::wrote(p, 4);
        assert!(!fast::unchanged(stamp), "the no-standing-asking fast path still invalidates");
    }
    assert_eq!(fast::counts()[5], 0, "no atomic/locked verification disagreements");
}

#[test]
fn atomic_checks_do_not_take_copy_locks() {
    if isolated("atomic_checks_do_not_take_copy_locks", "1") {
        return;
    }
    let [p, _] = views(2 * PAGE);
    let s = copy(p, 2 * PAGE, false);
    warm(&s, p, 2 * PAGE);
    let before = fast::counts();
    let pending = s.pending.lock().unwrap();
    let copied = s.copied.lock().unwrap();
    let ranged = s.ranged.lock().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let check = s.clone();
    let thread = std::thread::spawn(move || {
        let mut runs = 10;
        send.send((
            check.nothing_new(p + 100, PAGE),
            check.stale_under_writes(p, PAGE),
            check.merge_under_writes(p, PAGE, &mut runs),
            runs,
        ))
        .unwrap();
    });
    let answer = receive.recv_timeout(std::time::Duration::from_secs(2));
    // Release even on failure, so a regression reports rather than hangs.
    drop((ranged, copied, pending));
    thread.join().unwrap();
    assert_eq!(answer.unwrap(), (true, false, false, 10));
    assert!(fast::counts()[0] > before[0]);
    assert!(fast::counts()[2] >= before[2] + 2);
}

#[test]
fn concurrent_guard_and_alias_writers_are_never_missed() {
    if isolated(
        "concurrent_guard_and_alias_writers_are_never_missed",
        "verify",
    ) {
        return;
    }
    let [p, alias] = views(2 * PAGE);
    let s = copy(p, 2 * PAGE, false);
    let begin = Barrier::new(3);
    let done = Barrier::new(3);
    std::thread::scope(|scope| {
        for (page, at) in [(0, p), (1, alias + PAGE)] {
            let (begin, done) = (&begin, &done);
            scope.spawn(move || {
                for round in 1..=400 {
                    begin.wait();
                    poke(at, round + page);
                    done.wait();
                }
            });
        }
        for round in 1..=400 {
            warm(&s, p, 2 * PAGE);
            begin.wait();
            // Race both writers, then require a miss after both stores.
            for _ in 0..8 {
                s.nothing_new(p, 2 * PAGE);
            }
            done.wait();
            assert!(
                !s.nothing_new(p, 2 * PAGE),
                "missed completed writes in round {round}"
            );
            assert!(s.update(p, 2 * PAGE) > 0);
            // SAFETY: both writers wait for the next round; the copy is ours.
            unsafe {
                assert_eq!(*(s.data as *const u32), round);
                assert_eq!(*(s.data.add(PAGE) as *const u32), round + 1);
            }
        }
    });
    let c = fast::counts();
    assert!(c[4] >= 400, "verify actually compared the answers");
    assert_eq!(c[5], 0, "no verification disagreements");
    println!(
        "400 rounds, two concurrent writers: verified {}, disagreements {}, raced {}",
        c[4], c[5], c[6]
    );
}

#[test]
fn invalidations_partial_ranges_pending_and_flips_verify() {
    if isolated(
        "invalidations_partial_ranges_pending_and_flips_verify",
        "verify",
    ) {
        return;
    }
    let [p, alias] = views(3 * PAGE);
    let s = copy(p, 3 * PAGE, false);
    warm(&s, p, 3 * PAGE);

    // Changes while off are still invalidations when switched back on.
    victory_core::flip::NOTHING_NEW_FAST.set(victory_core::flip::Side::A);
    poke(alias + PAGE, 7);
    victory_core::flip::NOTHING_NEW_FAST.set(victory_core::flip::Side::B);
    assert!(!s.nothing_new(p, 3 * PAGE));
    s.update(p, 3 * PAGE);
    warm(&s, p, 3 * PAGE);

    // Kernel writes invalidate before opening and cannot become clean while
    // the write is outstanding, including through a different mapping.
    let writing = crate::watch::kernel_writing(alias, PAGE);
    assert!(!s.clean.contains(p, p + PAGE, fast::stamp()));
    poke(alias, 11);
    s.update(p, PAGE);
    assert!(!crate::watch::published(p, p + PAGE));
    drop(writing);
    s.update(p, 3 * PAGE);
    warm(&s, p, 3 * PAGE);

    crate::watch::title_memory_written(p + PAGE, PAGE, true);
    assert!(!s.nothing_new(p, 3 * PAGE));
    s.update(p, 3 * PAGE);
    warm(&s, p, 3 * PAGE);

    crate::watch::landing(p, 4);
    poke(p, 19);
    assert!(!s.nothing_new(p, 3 * PAGE));
    s.update(p, 3 * PAGE);
    warm(&s, p, 3 * PAGE);
    crate::watch::landed_beside(&[p / 4096], &[(p, 4)]);
    assert!(!s.nothing_new(p, 3 * PAGE));
    s.update(p, 3 * PAGE);

    for card in [false, true] {
        let c = copy(p, 3 * PAGE, card);
        warm(&c, p, 3 * PAGE);
        c.writing(p, PAGE);
        c.writing(p, PAGE);
        assert_eq!(c.pending_len.load(Ordering::Acquire), 1);
        c.writing(p + PAGE, PAGE);
        assert_eq!(c.pending_len.load(Ordering::Acquire), 2);
        take_snapshots();
        assert!(!c.nothing_new(p, PAGE));
        poke(p + 64, 31);
        let mut runs = usize::MAX;
        assert!(!c.merge_under_writes(p, PAGE, &mut runs));
        c.copy_back_done(&[(p, p + PAGE)]);
        assert_eq!(c.pending_len.load(Ordering::Acquire), 1);
        c.copy_back_done(&[(p + PAGE, p + 2 * PAGE)]);
        assert_eq!(c.pending_len.load(Ordering::Acquire), 0);
        assert!(!c.stale_under_writes(p, 3 * PAGE));
    }

    // A certificate for the middle of a page must not certify its ends.
    let partial = Shadow::unbacked(
        p as u64,
        memory(3 * PAGE, false) as *mut u8,
        (3 * PAGE) as u64,
        false,
    );
    partial.update(p + 100, 200);
    warm(&partial, p + 100, 200);
    assert!(!partial.nothing_new(p, PAGE));

    s.update(p, 3 * PAGE);
    warm(&s, p, 3 * PAGE);
    crate::ahead::written(p, PAGE);
    assert!(!s.clean.contains(p, p + PAGE, fast::stamp()));
    warm(&s, p, 3 * PAGE);
    crate::ahead::copy_landed(&s, 0, PAGE);
    assert!(!s.clean.contains(p, p + PAGE, fast::stamp()));
    warm(&s, p, 3 * PAGE);
    crate::watch::title_memory_remapped(p, PAGE);
    assert!(!s.nothing_new(p, PAGE));

    // Dedicated private guards use the same invalidation machinery.
    let private = memory(PAGE, false);
    let private_copy = copy(private, PAGE, false);
    warm(&private_copy, private, PAGE);
    poke(private, 91);
    assert!(!private_copy.nothing_new(private, PAGE));

    // A native write watch needs its ordinary asking; never cache it.
    let native = memory(PAGE, true);
    let native_copy = copy(native, PAGE, false);
    crate::watch::ask_once(&[(native, native + PAGE)]);
    native_copy.update(native, PAGE);
    assert!(native_copy.nothing_new(native, PAGE));
    assert!(
        !native_copy
            .clean
            .contains(native, native + PAGE, fast::stamp())
    );
    crate::watch::ask_once_end();
    poke(native, 15);
    assert!(!native_copy.nothing_new(native, PAGE));

    let c = fast::counts();
    assert!(c[4] > 0);
    assert_eq!(c[5], 0);
    println!(
        "writer paths and flips: verified {}, disagreements {}",
        c[4], c[5]
    );
}

#[test]
fn in_place_configuration_uses_locked_checks() {
    if isolated("in_place_configuration_uses_locked_checks", "verify") {
        return;
    }
    let [p, _] = views(PAGE);
    let s = copy(p, PAGE, false);
    assert!(crate::inplace::placing());
    let before = fast::counts();
    assert!(s.nothing_new(p, PAGE));
    assert!(s.nothing_new(p, PAGE));
    assert!(!s.clean.contains(p, p + PAGE, fast::stamp()));
    assert_eq!(fast::counts()[0], before[0]);
    assert_eq!(fast::counts()[1], before[1] + 2);
    crate::watch::landed_in_place(p, PAGE);
    assert!(!s.nothing_new(p, PAGE));
    assert_eq!(fast::counts()[5], 0);
}
