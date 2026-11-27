//! CPU stage switches of the `next` line, on this base's line of submissions.
//!
//! On `next` a thread of its own (`victory-prepare`, `VICTORY_STAGES=1`, next
//! 7edb82e0) took the title's queue calls in order and prepared submissions.
//! Here that thread is the line's (`crate::queue::behind`,
//! `VICTORY_ASYNC_SUBMIT=1`, on with `VICTORY_THIN=1`): it is not ported
//! again. What is ported onto it:
//!
//! - `VICTORY_STAGES_SPLIT` ([`split`], ported from next ea976628): prepare a
//!   submission while the flights before it are on the card and being landed,
//!   send it only once they have all landed.
//! - `VICTORY_STAGES_PIN` ([`pin`], ported from next 7edb82e0): the thread
//!   that prepares and the relay's each get a physical core of their own; the
//!   rest of the process the other cores.
//!
//! Both are off by default and can be flipped in a run (`VICTORY_FLIP`,
//! `victory_core::flip`). Neither needs work at the flip's boundary: the
//! split only adds a wait for landings that `Host::settle` already does at
//! that point of a submission (`card_results_low`), and a pinned thread looks
//! at the switch again each time it takes up work ([`repin`]).
//!
//! The per-second line ([`line`]) says how much of the preparing ran beside
//! flights in the air, with either side of the split, so that a flip shows
//! what it gains or loses.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock};

/// Stage 3b (`VICTORY_STAGES_SPLIT=1`; flippable; ported from next
/// ea976628): with late wait, a submission is prepared while the flights
/// before it are on the card and being landed, but nothing of it goes to the
/// card (card-copy sends, its lists) until they have all landed. The
/// per-copy state two submissions in different phases share (pending
/// ranges, shared snapshots, claims) is the flight machinery's; this only
/// takes the card side of the overlap away. Needs `VICTORY_LATE_WAIT` (on
/// with the relay; logged once). [`split_holds`] is where it applies.
pub(crate) fn split() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env = *ENV.get_or_init(|| {
        let on = std::env::var_os("VICTORY_STAGES_SPLIT").is_some_and(|v| v == "1");
        if on && !crate::host::late() {
            tracing::warn!(
                "VICTORY_STAGES_SPLIT needs VICTORY_LATE_WAIT (1-3) or the relay: nothing is held"
            );
        } else {
            tracing::info!(
                on,
                "prepare ahead, send after landing (VICTORY_STAGES_SPLIT)"
            );
        }
        on
    });
    victory_core::flip::STAGES_SPLIT.on(env)
}

/// Whether a submission sent ahead with flights in the air waits for them to
/// land before its first card-side step ([`split`]). Only where submissions
/// are prepared by the line's thread (`VICTORY_ASYNC_SUBMIT`), as next's split
/// was used behind its prepare thread: held on a thread of the title's, the
/// title would wait for the card at each submission.
pub(crate) fn split_holds() -> bool {
    if !split() {
        return false;
    }
    if crate::queue::line_on() {
        return true;
    }
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!("VICTORY_STAGES_SPLIT needs submissions prepared by a thread of ours (VICTORY_ASYNC_SUBMIT=1 or VICTORY_THIN=1): nothing is held");
    });
    false
}

static SPLIT_HELD: AtomicU64 = AtomicU64::new(0);
static SPLIT_WAIT_US: AtomicU64 = AtomicU64::new(0);
static SPLIT_OVERLAP_US: AtomicU64 = AtomicU64::new(0);

/// A submission's send waited `waited_us` for the flights before it to land
/// ([`split`]); its preparation up to then took `prepared_us` with them in
/// the air. (Ported from next ea976628.)
pub(crate) fn split_held(prepared_us: u64, waited_us: u64) {
    SPLIT_HELD.fetch_add(1, Ordering::Relaxed);
    SPLIT_WAIT_US.fetch_add(waited_us, Ordering::Relaxed);
    SPLIT_OVERLAP_US.fetch_add(prepared_us, Ordering::Relaxed);
}

/// Since the last line: submissions sent ahead, those of them prepared with
/// earlier flights in the air all along, and the microseconds of preparing
/// of each kind (all, beside flights).
static PREPARED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A submission sent ahead was prepared (up to its first card-side step) in
/// `us` microseconds, not counting settles; `in_air`: earlier flights were
/// on the card or being landed all that time.
pub(crate) fn prepared(us: u64, in_air: bool) {
    PREPARED[0].fetch_add(1, Ordering::Relaxed);
    PREPARED[2].fetch_add(us, Ordering::Relaxed);
    if in_air {
        PREPARED[1].fetch_add(1, Ordering::Relaxed);
        PREPARED[3].fetch_add(us, Ordering::Relaxed);
    }
}

/// For the frame-rate line, with late wait: how much preparing overlapped
/// the card per frame, and what the split held.
pub(crate) fn line(frames: f64) {
    let p: Vec<f64> = PREPARED
        .iter()
        .map(|p| p.swap(0, Ordering::Relaxed) as f64)
        .collect();
    let ms = |a: &AtomicU64| a.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames;
    let held = SPLIT_HELD.swap(0, Ordering::Relaxed) as f64 / frames;
    let sw = ms(&SPLIT_WAIT_US);
    let so = ms(&SPLIT_OVERLAP_US);
    if !crate::host::late() || frames <= 0.0 {
        return;
    }
    let on = |b: bool| if b { "on" } else { "off" };
    tracing::info!(
        "preparing beside the card per frame (VICTORY_STAGES_SPLIT {}, VICTORY_STAGES_PIN {}): {:.1} submissions sent ahead, prepared in {:.1} ms; overlapped with earlier flights on the card or being landed {:.1} ms ({:.1} submissions); split: {held:.1} sends held for landing, waited {sw:.1} ms, preparation overlapped {so:.1} ms",
        on(split()),
        on(pinned()),
        p[0] / frames,
        p[2] / 1000.0 / frames,
        p[3] / 1000.0 / frames,
        p[1] / frames,
    );
}

/// `VICTORY_STAGES_PIN=1` (flippable): CPU stage core reservation, read once
/// from the environment.
pub(crate) fn pinned() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env = *ENV.get_or_init(|| {
        let pin = std::env::var_os("VICTORY_STAGES_PIN").is_some_and(|v| v == "1");
        tracing::info!(pin, "CPU stage core reservation (VICTORY_STAGES_PIN)");
        pin
    });
    victory_core::flip::STAGES_PIN.on(env)
}

thread_local! {
    /// This thread's role in the reservation, if it has one.
    static ROLE: Cell<Option<&'static str>> = const { Cell::new(None) };
    /// Whether this thread's reservation is in force (as far as it could be).
    static APPLIED: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread is the one of `role` ("prepare": the line's thread;
/// "relay": the thread that lands flights): with `VICTORY_STAGES_PIN` it
/// runs on a physical core of its own ([`repin`]).
pub(crate) fn pin(role: &'static str) {
    ROLE.set(Some(role));
    repin();
}

/// Puts the calling thread's reservation in force, or takes it away, as
/// the switch says now. Nothing for a thread without a role, or where the
/// switch has not changed since the last look (a relaxed load and a
/// thread-local).
pub(crate) fn repin() {
    let Some(role) = ROLE.get() else {
        return;
    };
    let want = pinned();
    if want == APPLIED.get() {
        return;
    }
    // (Before trying: a reservation that fails is not tried again until
    // the switch changes.)
    APPLIED.set(want);
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
    let Some(reservation) = reservation() else {
        return;
    };
    process_default(reservation, want);
    let ids: &[u32] = if want {
        match reservation.roles.iter().find(|(r, _)| *r == role) {
            Some((_, ids)) => ids,
            None => return,
        }
    } else {
        // What it asked for before: the fast cores, where there are slow
        // ones (`crate::cores`), else no selection of its own.
        crate::cores::fast_sets()
    };
    // SAFETY: these CPU-set IDs came from Windows and remain in the static
    // reservation (or are none); the pseudo handle names the calling thread.
    let ok = unsafe {
        SetThreadSelectedCpuSets(
            GetCurrentThread(),
            if ids.is_empty() {
                std::ptr::null()
            } else {
                ids.as_ptr()
            },
            ids.len() as u32,
        )
    };
    if ok == 0 {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| tracing::warn!(role, error = %std::io::Error::last_os_error(), "CPU stage thread CPU-set selection failed"));
    } else {
        tracing::debug!(role, pinned = want, "CPU stage thread CPU-set selection");
    }
}

/// The cores reserved, by role, and the sets left for the rest.
struct Reservation {
    roles: Vec<(&'static str, Vec<u32>)>,
    rest: Vec<u32>,
}

/// Made once, at the first thread with a role that asks for it.
fn reservation() -> Option<&'static Reservation> {
    static RESERVATION: OnceLock<Option<Reservation>> = OnceLock::new();
    RESERVATION
        .get_or_init(|| {
            let sets = match cpu_sets() {
                Ok(sets) => sets,
                Err(e) => {
                    tracing::warn!(error = %e, "CPU stage core reservation could not read CPU sets");
                    return None;
                }
            };
            // (Next also had "submit" for its sending thread, VICTORY_STAGES=2;
            // here the line's thread sends what it prepared.)
            let mut roles = Vec::new();
            if crate::queue::line_on() {
                roles.push("prepare");
            }
            if crate::host::relay() {
                roles.push("relay");
            }
            if roles.is_empty() {
                tracing::warn!("CPU stage core reservation: no thread of ours prepares submissions or lands them: off");
                return None;
            }
            let topology: Vec<_> = sets.iter().map(|&(group, core, id, _, class)| (group, core, id, class)).collect();
            let Some((reserved, rest)) = reserve(&topology, &roles) else {
                tracing::warn!("CPU stage core reservation would leave fewer than four cores: off");
                return None;
            };
            let left = topology
                .iter()
                .filter(|(_, _, id, _)| rest.contains(id))
                .map(|&(group, core, _, _)| (group, core))
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            for (role, ids) in &reserved {
                let cores: Vec<_> = sets.iter().filter(|(_, _, id, _, _)| ids.contains(id)).copied().collect();
                tracing::info!(role, ?cores, cores_left = left, "CPU stage core reserved (group, core, set, logical, class)");
            }
            Some(Reservation { roles: reserved, rest })
        })
        .as_ref()
}

/// The process's default sets: the cores not reserved while pinned, none
/// (all) while not. Whichever thread with a role sees the switch change
/// first does it.
fn process_default(reservation: &Reservation, pinned: bool) {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
    static SET: Mutex<bool> = Mutex::new(false);
    let mut set = SET.lock().unwrap_or_else(|e| e.into_inner());
    if *set == pinned {
        return;
    }
    let ids: &[u32] = if pinned { &reservation.rest } else { &[] };
    // SAFETY: the IDs are live CPU-set IDs read from Windows (or none, which
    // clears the selection) and the count describes the slice. The pseudo
    // handle names this process.
    let ok = unsafe {
        SetProcessDefaultCpuSets(
            GetCurrentProcess(),
            if ids.is_empty() {
                std::ptr::null()
            } else {
                ids.as_ptr()
            },
            ids.len() as u32,
        )
    };
    if ok == 0 {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| tracing::warn!(error = %std::io::Error::last_os_error(), "CPU stage process CPU-set selection failed"));
        return;
    }
    *set = pinned;
}

/// Reserves whole physical cores, highest group and core first, leaving at
/// least four physical cores for threads without their own CPU-set selection.
/// (Ported from next 7edb82e0; here the cores of the fastest efficiency class
/// come first, where a processor has two kinds, as `crate::cores` keeps the
/// threads a frame waits for on them.)
fn reserve(
    sets: &[(u16, u8, u32, u8)],
    roles: &[&'static str],
) -> Option<(Vec<(&'static str, Vec<u32>)>, Vec<u32>)> {
    let mut cores: BTreeMap<(u8, u16, u8), Vec<u32>> = BTreeMap::new();
    for &(group, core, id, class) in sets {
        cores.entry((class, group, core)).or_default().push(id);
    }
    if cores.len() < roles.len() + 4 {
        return None;
    }
    let reserved = roles
        .iter()
        .map(|&role| (role, cores.pop_last().unwrap().1))
        .collect();
    Some((reserved, cores.into_values().flatten().collect()))
}

/// Reads variable-size Windows CPU-set records, retaining the logical index
/// for the reservation log as well as the group, physical core, set ID and
/// efficiency class. (Ported from next 7edb82e0, with the class added.)
fn cpu_sets() -> std::io::Result<Vec<(u16, u8, u32, u8, u8)>> {
    use windows_sys::Win32::System::SystemInformation::{
        CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0;
    // SAFETY: the first call only fills the required size; the process handle
    // is a pseudo handle and the information buffer is deliberately absent.
    unsafe {
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0)
    };
    if bytes == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // u64 storage gives the information structures their required alignment.
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8)];
    let capacity = bytes;
    // SAFETY: the aligned buffer holds at least capacity bytes, and bytes is
    // a valid out pointer. Windows writes only within the supplied capacity.
    if unsafe {
        GetSystemCpuSetInformation(
            buffer.as_mut_ptr().cast(),
            capacity,
            &mut bytes,
            GetCurrentProcess(),
            0,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut sets = Vec::new();
    let mut at = 0usize;
    let len = (bytes.min(capacity)) as usize;
    while at + 8 <= len {
        // SAFETY: at least the Size and Type fields are within the buffer.
        // Later records may have a different size, so reads are unaligned.
        let (size, kind) = unsafe {
            let p = buffer.as_ptr().cast::<u8>().add(at);
            (
                p.cast::<u32>().read_unaligned() as usize,
                p.add(4).cast::<i32>().read_unaligned(),
            )
        };
        if size < 8 || size > len - at {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid CPU-set record size",
            ));
        }
        if kind == CpuSetInformation && size >= std::mem::size_of::<SYSTEM_CPU_SET_INFORMATION>() {
            // SAFETY: this complete record is a CpuSetInformation union arm,
            // and its size was checked against the buffer and structure.
            let set = unsafe {
                buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<SYSTEM_CPU_SET_INFORMATION>()
                    .read_unaligned()
                    .Anonymous
                    .CpuSet
            };
            sets.push((
                set.Group,
                set.CoreIndex,
                set.Id,
                set.LogicalProcessorIndex,
                set.EfficiencyClass,
            ));
        }
        at += size;
    }
    Ok(sets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_whole_cores_from_highest_down() {
        let sets: Vec<_> = (0..16).map(|i| (0, (i / 2) as u8, 256 + i, 0)).collect();
        let (reserved, rest) = reserve(&sets, &["prepare", "relay", "submit"]).unwrap();
        assert_eq!(
            reserved,
            [
                ("prepare", vec![270, 271]),
                ("relay", vec![268, 269]),
                ("submit", vec![266, 267])
            ]
        );
        assert_eq!(rest, (256..266).collect::<Vec<_>>());
    }

    #[test]
    fn reserve_leaves_four_cores() {
        let sets: Vec<_> = (0..12).map(|i| (0, (i / 2) as u8, 256 + i, 0)).collect();
        assert!(reserve(&sets, &["prepare", "relay", "submit"]).is_none());
        assert!(reserve(&sets, &["prepare", "relay"]).is_some());
    }

    #[test]
    fn reserve_uses_the_highest_group_first() {
        let sets: Vec<_> = (0..8)
            .map(|i| ((i / 4) as u16, (i % 4) as u8, 256 + i, 0))
            .collect();
        let (reserved, rest) = reserve(&sets, &["prepare", "relay", "submit"]).unwrap();
        assert_eq!(
            reserved,
            [
                ("prepare", vec![263]),
                ("relay", vec![262]),
                ("submit", vec![261])
            ]
        );
        assert_eq!(rest, (256..261).collect::<Vec<_>>());
    }

    /// A Ryzen 7 5800X3D: eight cores of two threads each, all alike.
    #[test]
    fn reserve_two_of_eight_alike_cores() {
        let sets: Vec<_> = (0..16).map(|i| (0, (i & !1) as u8, 256 + i, 0)).collect();
        let (reserved, rest) = reserve(&sets, &["prepare", "relay"]).unwrap();
        assert_eq!(
            reserved,
            [("prepare", vec![270, 271]), ("relay", vec![268, 269])]
        );
        assert_eq!(rest, (256..268).collect::<Vec<_>>());
    }

    /// An i9-12900K: eight fast cores of two threads (class 1), then eight
    /// slow ones of one (class 0), whose core numbers are higher.
    #[test]
    fn reserve_takes_fast_cores_before_higher_slow_ones() {
        let fast = (0..16u32).map(|i| (0u16, (i & !1) as u8, 256 + i, 1u8));
        let slow = (16..24u32).map(|i| (0u16, i as u8, 256 + i, 0u8));
        let sets: Vec<_> = fast.chain(slow).collect();
        let (reserved, rest) = reserve(&sets, &["prepare", "relay"]).unwrap();
        assert_eq!(
            reserved,
            [("prepare", vec![270, 271]), ("relay", vec![268, 269])]
        );
        assert!(rest.iter().all(|id| !(268..272).contains(id)));
        assert_eq!(rest.len(), 20);
    }

    #[test]
    fn cpu_sets_are_read() {
        let sets = cpu_sets().unwrap();
        assert!(!sets.is_empty());
    }

    #[test]
    fn a_thread_without_a_role_is_left_alone() {
        repin();
        assert!(ROLE.get().is_none());
        assert!(!APPLIED.get());
    }
}
