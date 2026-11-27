//! Synthetic CPU-side shadows only: no device or game, no GPU opt-in.
//! Each journal integration case runs in its own process. Allocations stay
//! mapped for the process lifetime, as in shadow_nothing_new_tests.
use super::*;
use windows_sys::Win32::System::Memory as mem;

fn isolated(name: &str, configurations: &[(&str, &str, &str)]) -> bool {
    if std::env::var("VICTORY_UNDER_BATCH_TEST").as_deref() == Ok(name) {
        return false;
    }
    for &(threads, words, fused) in configurations {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("shadow::under::tests::{name}"),
                "--nocapture",
            ])
            .env("VICTORY_UNDER_BATCH_TEST", name)
            .env("VICTORY_UNDER_THREADS", threads)
            .env("VICTORY_UNDER_WORDS", words)
            .env("VICTORY_UNDER_FUSED", fused)
            .env("VICTORY_UNDER_WIDE", "1")
            .env("VICTORY_UNDER_BATCH", "0")
            .env("VICTORY_SEND_OWN", "1")
            .env("VICTORY_LIGHT_REFRESH", "1")
            .env("VICTORY_ASK_ONCE", "1")
            .env("VICTORY_POOL_FIT", "0")
            .env("VICTORY_PREPARE_AHEAD", "0")
            .env("VICTORY_NOTHING_NEW_FAST", "0")
            .env("VICTORY_IN_PLACE", "0")
            .env("VICTORY_INPLACE", "0")
            .env("VICTORY_RELAY", "0")
            .env("VICTORY_AB", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "threads={threads} words={words} fused={fused}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    true
}

fn memory(n: usize, watched: bool) -> usize {
    // SAFETY: a fresh allocation kept mapped until this test process exits.
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            n,
            mem::MEM_RESERVE | mem::MEM_COMMIT | if watched { 0x20_0000 } else { 0 },
            mem::PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(at, 0);
    at
}

fn copy(at: usize, n: usize, card: bool, pending: &[(usize, usize)]) -> Arc<Shadow> {
    let shadow = Shadow::unbacked(at as u64, memory(n, false) as *mut u8, n as u64, card);
    *shadow.pending.lock().unwrap() = pending.iter().map(|&(a, e)| (at + a, at + e)).collect();
    shadow.pending_len.store(pending.len(), Ordering::Release);
    shadow.watched.store(1, Ordering::Relaxed);
    if !card {
        *shadow.before.lock().unwrap() = Some(vec![0; n]);
    }
    shadow
}

fn bytes(at: usize, n: usize) -> Vec<u8> {
    // SAFETY: callers pass this test's live mappings after jobs have joined.
    unsafe { std::slice::from_raw_parts(at as *const u8, n) }.to_vec()
}

fn put(at: usize, data: &[u8]) {
    // SAFETY: callers pass this test's mappings with enough room, no readers.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), at as *mut u8, data.len()) };
}

fn compare(a: &Shadow, b: &Shadow) {
    let n = a.len as usize;
    assert_eq!(
        bytes(a.data as usize, n),
        bytes(b.data as usize, n),
        "CPU side"
    );
    assert_eq!(
        *a.before.lock().unwrap(),
        *b.before.lock().unwrap(),
        "reference"
    );
    assert_eq!(
        *a.copied.lock().unwrap(),
        *b.copied.lock().unwrap(),
        "page stamps"
    );
    assert_eq!(a.card_dirty_now(), b.card_dirty_now(), "exact dirty runs");
}

fn serial(spans: &[Span], left: &mut usize) -> Vec<usize> {
    spans
        .iter()
        .enumerate()
        .filter_map(|(i, (s, a, e))| s.merge_under_writes(*a, *e - *a, left).then_some(i))
        .collect()
}

fn remaining(spans: &[Span], stale: &[Span]) -> Vec<usize> {
    stale
        .iter()
        .map(|s| spans.iter().position(|p| Arc::ptr_eq(&p.0, &s.0)).unwrap())
        .collect()
}

#[test]
fn grouping_keeps_transitive_aliases_and_each_shadow_in_order() {
    assert_eq!(
        groups(
            &[10, 11, 12, 13, 14, 10],
            vec![(0, 8, 0), (16, 24, 1), (4, 20, 2), (24, 28, 3), (40, 48, 4),]
        ),
        vec![vec![0, 1, 2, 5], vec![3], vec![4]]
    );
}

#[test]
fn copy_bound_covers_exact_runs_and_fused_reservations() {
    let mut seed = 0x1234_5678u64;
    for start in 0..8 {
        for lo in start..start + 8 {
            for n in [1usize, 2, 3, 4, 7, 255, 256, 260, 520, PAGE] {
                for words in [false, true] {
                    for pattern in 0..12 {
                        let title: Vec<u8> = (0..n)
                            .map(|i| {
                                seed ^= seed << 13;
                                seed ^= seed >> 7;
                                seed ^= seed << 17;
                                match pattern {
                                    0 => 1,
                                    1 => (i % 2) as u8,
                                    2 => u8::from(i % 264 < 260),
                                    _ => (seed % 3) as u8,
                                }
                            })
                            .collect();
                        let held = vec![0; n];
                        let runs = if words {
                            word_runs(lo, &title, &held)
                        } else {
                            changed_runs(&title, &held)
                        };
                        let copies = runs
                            .iter()
                            .filter(|&&(r, m)| {
                                !words
                                    || m > 256
                                    || !(lo - start + r).is_multiple_of(4)
                                    || !m.is_multiple_of(4)
                            })
                            .count();
                        assert!(
                            copies <= copy_bound(start, lo, n, words),
                            "{start} {lo} {n} {words}: {copies}"
                        );
                        if words
                            && (lo - start).is_multiple_of(4)
                            && lo.is_multiple_of(4)
                            && n.is_multiple_of(4)
                        {
                            assert!(n / 260 + 1 <= copy_bound(start, lo, n, words));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn batch_matches_serial_bytes_runs_edges_and_landing_exclusions() {
    if isolated(
        "batch_matches_serial_bytes_runs_edges_and_landing_exclusions",
        &[
            ("1", "1", "1"),
            ("4", "1", "1"),
            ("4", "1", "0"),
            ("4", "0", "0"),
        ],
    ) {
        return;
    }
    assert!(!on(), "default env value is off");
    victory_core::flip::UNDER_BATCH.set(victory_core::flip::Side::B);
    assert!(on());
    victory_core::flip::UNDER_BATCH.set(victory_core::flip::Side::A);
    assert!(!on(), "final value was not cached");
    let (mut one, mut many) = (Vec::new(), Vec::new());
    for i in 0..24 {
        let n = if i % 3 == 0 { 4 * PAGE } else { PAGE };
        let at = memory(n + PAGE, true) + i % 4;
        let pending = if i % 4 == 0 {
            vec![(1, n - 1), (20, n / 2)]
        } else {
            vec![(0, n / 2 - 4), (n / 2 + 4, n)]
        };
        let card = i % 2 == 0;
        let a = copy(at, n, card, &pending);
        let b = copy(at, n, card, &pending);
        let data: Vec<u8> = (0..n)
            .map(|k| {
                if (64..364).contains(&k) || k % 32 < 4 || k == n - 1 {
                    0x5a
                } else {
                    0
                }
            })
            .collect();
        put(at, &data);
        // Shader writes beside the title's must survive in a PC-side copy.
        if !card {
            for page in 0..n / PAGE {
                put(a.data as usize + page * PAGE + 12, &[0x77; 4]);
                put(b.data as usize + page * PAGE + 12, &[0x77; 4]);
            }
        }
        one.push((a, at, at + n));
        many.push((b, at, at + n));
    }
    let ranges: Vec<_> = one.iter().map(|s| (s.1, s.2)).collect();
    crate::watch::ask_once(&ranges);
    let (mut left_a, mut left_b) = (2_000_000, 2_000_000);
    assert!(serial(&one, &mut left_a).is_empty());
    assert!(merge(many.clone(), &mut left_b).is_empty());
    assert_eq!(left_a, left_b);
    assert_eq!(STATS[4].load(Ordering::Relaxed), 0, "ran the batch path");
    assert!(
        STATS[1].load(Ordering::Relaxed) > 1,
        "multiple independent jobs"
    );
    for ((a, _, _), (b, _, _)) in one.iter().zip(&many) {
        compare(a, b);
        if a.card.is_some() {
            let dirty = a.card_dirty_now();
            assert!(
                dirty.iter().all(|&(a, e)| !(a <= 12 && 12 < e)),
                "unchanged neighbor excluded"
            );
            assert_eq!(a.send_up(9, 0), b.send_up(9, 0));
            let mut skip_a = Vec::new();
            let mut skip_b = Vec::new();
            a.card
                .as_ref()
                .unwrap()
                .sent
                .lock()
                .unwrap()
                .near(8, 0, a.len as usize, &mut skip_a);
            b.card
                .as_ref()
                .unwrap()
                .sent
                .lock()
                .unwrap()
                .near(8, 0, b.len as usize, &mut skip_b);
            assert_eq!(skip_a, skip_b, "exact sent-history exclusions");
            assert_eq!(joined(dirty), joined(skip_b));
        }
    }
    println!(
        "24 shadows: bytes, snapshots, copied stamps, dirty runs, sent exclusions and remaining budget match; threads={}",
        std::env::var("VICTORY_UNDER_THREADS").unwrap()
    );
}

#[test]
fn budget_exhaustion_and_missing_snapshot_match_serial() {
    if isolated(
        "budget_exhaustion_and_missing_snapshot_match_serial",
        &[("4", "1", "1"), ("4", "0", "0")],
    ) {
        return;
    }
    for budget in [0, 1, 2, 4096] {
        let (mut one, mut many) = (Vec::new(), Vec::new());
        for i in 0..8 {
            let at = memory(PAGE, true);
            let a = copy(at, PAGE, i != 7, &[(0, PAGE)]);
            let b = copy(at, PAGE, i != 7, &[(0, PAGE)]);
            if i == 7 {
                *a.before.lock().unwrap() = None;
                *b.before.lock().unwrap() = None;
            }
            put(at + 64, &[0x55; 300]);
            put(at + 512, &[0xaa; 4]);
            one.push((a, at, at + PAGE));
            many.push((b, at, at + PAGE));
        }
        crate::watch::ask_once(&one.iter().map(|s| (s.1, s.2)).collect::<Vec<_>>());
        let (mut a, mut b) = (budget, budget);
        let want = serial(&one, &mut a);
        let got = merge(many.clone(), &mut b);
        assert_eq!(want, remaining(&many, &got), "settle set, budget {budget}");
        assert_eq!(a, b, "budget {budget}");
        for (a, b) in one.iter().zip(&many) {
            compare(&a.0, &b.0);
        }
        crate::watch::ask_once_end();
    }
    assert!(
        STATS[4].load(Ordering::Relaxed) >= 3,
        "conservative budget fallback exercised"
    );
}

#[test]
fn actual_physical_aliases_share_one_ordered_job() {
    if isolated(
        "actual_physical_aliases_share_one_ordered_job",
        &[("4", "1", "1")],
    ) {
        return;
    }
    const N: usize = 64 << 10;
    // SAFETY: a fresh section and two live views retained until process exit.
    let views = unsafe {
        let section = mem::CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            mem::PAGE_READWRITE,
            0,
            N as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        crate::inplace::title_memory_section(section as usize, N as u64, true);
        std::array::from_fn::<_, 2, _>(|_| {
            let at = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, N).Value as usize;
            assert_ne!(at, 0);
            crate::title_memory_remapped(at, N);
            crate::inplace::title_memory_view(at, N, section as usize, 0);
            at
        })
    };
    let (mut one, mut many) = (Vec::new(), Vec::new());
    for &at in &[views[0], views[1], views[0]] {
        one.push((copy(at, PAGE, true, &[(0, PAGE)]), at, at + PAGE));
        many.push((copy(at, PAGE, true, &[(0, PAGE)]), at, at + PAGE));
    }
    put(views[0] + 12, &[3; 4]);
    let plans: Vec<_> = many
        .iter()
        .map(|(s, a, e)| prepare(s, *a, *e).unwrap())
        .collect();
    assert_eq!(jobs(&many, &plans), vec![vec![0, 1, 2]]);
    let (mut a, mut b) = (4096, 4096);
    assert!(serial(&one, &mut a).is_empty());
    assert!(merge(many.clone(), &mut b).is_empty());
    for (a, b) in one.iter().zip(&many) {
        assert_eq!(
            bytes(a.0.data as usize, PAGE),
            bytes(b.0.data as usize, PAGE)
        );
        assert_eq!(a.0.card_dirty_now(), b.0.card_dirty_now());
        // Guarded aliases are asked independently, so their journal stamps
        // advance; both paths certify the same whole pages as copied.
        assert!(a.0.copied.lock().unwrap().iter().all(|&n| n > 0));
        assert!(b.0.copied.lock().unwrap().iter().all(|&n| n > 0));
    }
    assert_eq!(STATS[4].load(Ordering::Relaxed), 0);
    assert_eq!(a, b);
}

#[test]
fn batch_waits_for_reference_exclusion_before_reading_title() {
    if isolated(
        "batch_waits_for_reference_exclusion_before_reading_title",
        &[("4", "1", "1")],
    ) {
        return;
    }
    let at = memory(PAGE, true);
    let shadow = copy(at, PAGE, true, &[(0, PAGE)]);
    put(at, &[1; 4]);
    let merging = shadow.merging.write().unwrap();
    let before = shadow.before.lock().unwrap();
    let s = shadow.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let stale = merge(vec![(s, at, at + PAGE)], &mut 512);
        tx.send(stale.is_empty()).unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(50))
            .is_err()
    );
    // Simulate a landing changing title memory AND its reference while
    // owning the exclusion. Reading title before acquiring it would send 1.
    put(at, &[2; 4]);
    put(shadow.data as usize, &[2; 4]);
    drop(before);
    drop(merging);
    assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
    thread.join().unwrap();
    assert_eq!(bytes(shadow.data as usize, 4), [2; 4]);
    assert!(shadow.card_dirty_now().is_empty());
}

#[test]
fn unreadable_pages_and_unwatched_copies_keep_serial_fallback() {
    if isolated(
        "unreadable_pages_and_unwatched_copies_keep_serial_fallback",
        &[("4", "1", "1")],
    ) {
        return;
    }
    let at = memory(2 * PAGE, true);
    let a = copy(at, 2 * PAGE, true, &[(0, 2 * PAGE)]);
    let b = copy(at, 2 * PAGE, true, &[(0, 2 * PAGE)]);
    put(at + 32, &[9; 4]);
    let mut old = 0;
    // SAFETY: our allocation. Leave its second page mapped but unreadable.
    assert_ne!(
        unsafe { mem::VirtualProtect((at + PAGE) as *const _, PAGE, mem::PAGE_NOACCESS, &mut old) },
        0
    );
    crate::watch::ask_once(&[(at, at + 2 * PAGE)]);
    let one = vec![(a.clone(), at, at + 2 * PAGE)];
    let many = vec![(b.clone(), at, at + 2 * PAGE)];
    let (mut x, mut y) = (4096, 4096);
    assert_eq!(
        serial(&one, &mut x),
        remaining(&many, &merge(many.clone(), &mut y))
    );
    compare(&a, &b);
    assert_eq!(
        a.copied.lock().unwrap()[1],
        0,
        "unreadable page stays untaken"
    );
    assert_eq!(
        STATS[4].load(Ordering::Relaxed),
        0,
        "read failure happened within a batch"
    );
    a.watched.store(NOT_WATCHED, Ordering::Relaxed);
    b.watched.store(NOT_WATCHED, Ordering::Relaxed);
    assert_eq!(
        serial(&one, &mut x),
        remaining(&many, &merge(many.clone(), &mut y))
    );
    compare(&a, &b);
    assert_eq!(x, y);
    assert_eq!(STATS[4].load(Ordering::Relaxed), 1);
}

#[test]
fn landing_keeps_exact_dirty_and_sent_words_after_batch() {
    if isolated(
        "landing_keeps_exact_dirty_and_sent_words_after_batch",
        &[("4", "1", "1")],
    ) {
        return;
    }
    for sent in [false, true] {
        let at = memory(PAGE, true);
        let s = copy(at, PAGE, true, &[(0, PAGE)]);
        put(at + 32, &[0x5a; 4]);
        assert!(merge(vec![(s.clone(), at, at + PAGE)], &mut 512).is_empty());
        assert_eq!(s.card_dirty_now(), [(32, 36)]);
        if sent {
            assert_eq!(s.send_up(9, 0), [(32, 36)]);
        }
        let mut gpu = vec![0u8; PAGE];
        gpu[36..40].fill(0x77);
        let mut notes = crate::land::Notes::default();
        // SAFETY: the fetched bytes live through the landing call; a single
        // declared piece, no GPU resource is used by this CPU-side merge.
        unsafe { s.land_card(&[(0, PAGE, gpu.as_ptr() as usize)], 8, &mut notes) };
        notes.flush();
        assert_eq!(
            bytes(at + 32, 8),
            [0x5a, 0x5a, 0x5a, 0x5a, 0x77, 0x77, 0x77, 0x77]
        );
        assert_eq!(bytes(s.data as usize + 32, 8), bytes(at + 32, 8));
    }
}
