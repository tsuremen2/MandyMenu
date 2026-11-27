//! Diagnostics only, startup-only `VICTORY_DRAW_CENSUS=1`.
//! Counts recorded API calls, not instances. Indirect empty *records* are
//! read from the clamped GPU arguments at existing list landings, separately
//! from CPU drops. No title bytes, draw decisions, waits or submissions change.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DRAW_CENSUS").is_ok_and(|v| v.trim() == "1"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Command {
    Direct,
    Indexed,
    Indirect,
    IndirectIndexed,
    Mesh,
    IndirectMesh,
    Compute,
    IndirectCompute,
    UnknownIndirect,
}

impl Command {
    pub(crate) fn indirect(kind: u32) -> Self {
        match kind {
            0 => Self::Indirect,
            1 => Self::IndirectIndexed,
            2 | 105 => Self::IndirectCompute,
            10 => Self::IndirectMesh,
            _ => Self::UnknownIndirect,
        }
    }

    fn compute(self) -> bool {
        matches!(self, Self::Compute | Self::IndirectCompute)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Targets {
    pub(crate) colours: u8,
    pub(crate) depth: bool,
    /// 0 unknown/none, 1 1x1, 2 <=512, 3 <=1024, 4 <=2048, 5 full (>2048).
    pub(crate) size: u8,
    /// FNV-1a of ordered resource/view identities and dimensions; run-local.
    pub(crate) signature: u64,
}

pub(crate) fn bucket(width: u64, height: u64) -> u8 {
    match width.max(height) {
        0 => 0,
        1 => 1,
        2..=512 => 2,
        513..=1024 => 3,
        1025..=2048 => 4,
        _ => 5,
    }
}

pub(crate) fn hash_word(hash: &mut u64, word: u64) {
    for b in word.to_le_bytes() {
        *hash = (*hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Group {
    command: Command,
    pipeline: &'static str,
    colours: u8,
    depth: bool,
    size: u8,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Key {
    group: Group,
    targets: Targets,
}

impl Key {
    pub(crate) fn new(command: Command, pipeline: &'static str, targets: Targets) -> Self {
        // Compute has no render targets even if graphics OM state is still bound.
        let targets = if command.compute() {
            Targets::default()
        } else {
            targets
        };
        Self {
            group: Group {
                command,
                pipeline,
                colours: targets.colours,
                depth: targets.depth,
                size: targets.size,
            },
            targets,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    calls: u64,
    submitted: u64,
    no_pipeline: u64,
    other: u64,
    empty_calls: u64,
    empty_records: u64,
    active_records: u64,
    unread: u64,
}

#[derive(Default)]
struct Census {
    groups: BTreeMap<Group, Counts>,
    targets: BTreeMap<Targets, Counts>,
}

impl Census {
    fn add(&mut self, key: Key, mut f: impl FnMut(&mut Counts)) {
        f(self.groups.entry(key.group).or_default());
        if !key.group.command.compute() {
            f(self.targets.entry(key.targets).or_default());
        }
    }
}

fn census() -> &'static Mutex<Census> {
    static CENSUS: OnceLock<Mutex<Census>> = OnceLock::new();
    CENSUS.get_or_init(Mutex::default)
}

/// Owns its key, never borrows draw state. Every early return counts once.
pub(crate) struct Attempt {
    pub(crate) key: Key,
    pub(crate) submitted: bool,
    pub(crate) no_pipeline: bool,
}

impl Attempt {
    pub(crate) fn new(key: Key) -> Self {
        Self {
            key,
            submitted: false,
            no_pipeline: false,
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        census()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(self.key, |n| {
                n.calls += 1;
                n.submitted += u64::from(self.submitted);
                n.no_pipeline += u64::from(!self.submitted && self.no_pipeline);
                n.other += u64::from(!self.submitted && !self.no_pipeline);
            });
    }
}

/// Mapped storage belongs to HostList::query_readback until reset. Stored
/// on that same list, and read only after its existing completion fence.
pub(crate) struct Readback {
    key: Key,
    data: usize,
    stride: u32,
    records: u32,
    count: bool,
}

/// Snapshot the GPU's clamped arguments before a later clamp reuses them.
/// Count-buffer tails are ignored; they may contain old scratch bytes.
pub(crate) fn indirect(
    list: &crate::host::HostList,
    key: Key,
    buffer: &ID3D12Resource,
    offset: u64,
    stride: u32,
    records: u32,
    count: Option<(&ID3D12Resource, u64)>,
) {
    let bytes = u64::from(stride) * u64::from(records);
    // Bound diagnostics allocation; report unavailable, never guess at zeros.
    let back = (bytes <= 16 * 1024 * 1024)
        .then(|| list.query_readback(bytes + 4))
        .flatten();
    let Some((back, at, data)) = back else {
        census()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(key, |n| n.unread += 1);
        return;
    };
    // SAFETY: live buffers, ranges validated by the indirect clamp. Its output
    // is in INDIRECT_ARGUMENT. Restore that exact state for the next command.
    // Count buffers already allow read-only implicit promotion / GENERIC_READ.
    unsafe {
        if bytes != 0 {
            list.list.ResourceBarrier(&[crate::host::transition(
                buffer,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&back, at, buffer, offset, bytes);
            list.list.ResourceBarrier(&[crate::host::transition(
                buffer,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            )]);
        }
        if let Some((count, offset)) = count {
            list.list
                .CopyBufferRegion(&back, at + bytes, count, offset, 4);
        }
    }
    list.census_readback(Readback {
        key,
        data: data as usize,
        stride,
        records,
        count: count.is_some(),
    });
}

fn empty_records(command: Command, bytes: &[u8], stride: usize, records: usize) -> u64 {
    let words = if matches!(command, Command::Indirect | Command::IndirectIndexed) {
        2
    } else {
        3
    };
    bytes
        .chunks_exact(stride)
        .take(records)
        .filter(|record| {
            record[..words * 4]
                .chunks_exact(4)
                .any(|w| w == [0, 0, 0, 0])
        })
        .count() as u64
}

pub(crate) fn landed(backs: &[Readback]) {
    if backs.is_empty() {
        return;
    }
    let mut census = census().lock().unwrap_or_else(|e| e.into_inner());
    for back in backs {
        let bytes = back.stride as usize * back.records as usize;
        // SAFETY: the list's pooled readback still owns this mapping and the
        // existing submission fence completed. Every submission is observed.
        let (data, records) = unsafe {
            let data = back.data as *const u8;
            let count = if back.count {
                data.add(bytes)
                    .cast::<u32>()
                    .read_unaligned()
                    .min(back.records)
            } else {
                back.records
            };
            (std::slice::from_raw_parts(data, bytes), count)
        };
        let empty = if records == 0 {
            0
        } else {
            empty_records(
                back.key.group.command,
                data,
                back.stride as usize,
                records as usize,
            )
        };
        census.add(back.key, |n| {
            n.active_records += u64::from(records);
            n.empty_records += empty;
            n.empty_calls += u64::from(empty == u64::from(records));
        });
    }
}

fn counts(text: &mut String, n: Counts, frames: f64) {
    let f = |n: u64| n as f64 / frames;
    let _ = write!(
        text,
        "calls={:.1},sent={:.1},drop(no-host={:.1},other={:.1}),indirect-empty(calls={:.1},records={:.1}/{:.1}),unread={:.1}",
        f(n.calls),
        f(n.submitted),
        f(n.no_pipeline),
        f(n.other),
        f(n.empty_calls),
        f(n.empty_records),
        f(n.active_records),
        f(n.unread)
    );
}

fn shape(colours: u8, depth: bool, size: u8) -> String {
    format!(
        "{}c+d{}:{}:{}",
        colours,
        u8::from(depth),
        [
            "none/unknown",
            "1x1",
            "<=512",
            "<=1024",
            "<=2048",
            "full>2048"
        ][usize::from(size)],
        if colours == 0 {
            "depth-only/no-colour"
        } else {
            "colour"
        }
    )
}

pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let snapshot = std::mem::take(&mut *census().lock().unwrap_or_else(|e| e.into_inner()));
    let frames = frames.max(1.0);
    let mut text = String::new();
    for (g, n) in snapshot.groups {
        let _ = write!(
            text,
            " [{} {:?} {} ",
            g.pipeline,
            g.command,
            shape(g.colours, g.depth, g.size)
        );
        counts(&mut text, n, frames);
        text.push(']');
    }
    let total: u64 = snapshot.targets.values().map(|n| n.calls).sum();
    let mut top: Vec<_> = snapshot.targets.into_iter().collect();
    top.sort_by(|(ka, a), (kb, b)| b.calls.cmp(&a.calls).then_with(|| ka.cmp(kb)));
    text.push_str(" top12-rt-sets(share-of-graphics-calls):");
    for (t, n) in top.into_iter().take(12) {
        let _ = write!(
            text,
            " [#{:016x} {} {:.1}% ",
            t.signature,
            shape(t.colours, t.depth, t.size),
            100.0 * n.calls as f64 / total.max(1) as f64
        );
        counts(&mut text, n, frames);
        text.push(']');
    }
    tracing::info!(
        "draw census per frame:{text}; indirect-empty is GPU-landed (may lag recording)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_edges_and_non_square_targets() {
        assert_eq!(
            [0, 1, 512, 513, 1024, 1025, 2048, 2049].map(|n| bucket(n, n)),
            [0, 1, 2, 3, 3, 4, 4, 5]
        );
        assert_eq!(bucket(1, 1024), 3);
    }

    #[test]
    fn mesh_and_compute_stay_separate_and_compute_ignores_om() {
        let targets = Targets {
            colours: 4,
            depth: true,
            size: 5,
            signature: 42,
        };
        let mut c = Census::default();
        for command in [
            Command::IndirectMesh,
            Command::IndirectCompute,
            Command::Direct,
            Command::Indexed,
        ] {
            c.add(Key::new(command, "mesh+amplification", targets), |n| {
                n.calls += 1
            });
        }
        assert_eq!(c.groups.len(), 4);
        assert_eq!(c.targets[&targets].calls, 3);
        assert_eq!(
            Key::new(Command::Compute, "compute", targets).targets,
            Targets::default()
        );
        assert_eq!(Command::indirect(105), Command::IndirectCompute);
    }

    #[test]
    fn indirect_count_ignores_old_tail_and_zero_dimensions_are_empty() {
        let data: Vec<u8> = [7u32, 1, 0, 0, 0, 1, 0, 0, 99, 99, 99, 99]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(empty_records(Command::Indirect, &data, 16, 1), 0);
        assert_eq!(empty_records(Command::Indirect, &data, 16, 2), 1);
        assert_eq!(empty_records(Command::IndirectMesh, &data, 16, 2), 2);
    }
}
