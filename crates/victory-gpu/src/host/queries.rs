//! Host query recording and read-back, from Marvisak/VIctory PR #159 (r4tedx).
use super::*;

pub(super) fn is_timestamp(what: crate::queue::Written) -> bool {
    matches!(
        what,
        crate::queue::Written::Query {
            answer: crate::query::Answer::HostTimestamp(_),
            ..
        }
    )
}

/// This branch can omit a whole list after Close runs out of memory. Its
/// read-back memory was never written by the GPU: deliver stand-ins.
pub(super) fn for_list(list: &HostList, what: crate::queue::Written) -> crate::queue::Written {
    match what {
        crate::queue::Written::Query { kind, .. } if list.broken.load(Ordering::Relaxed) => {
            crate::queue::Written::Query {
                answer: crate::query::Answer::select(kind, None),
                kind,
            }
        }
        what => what,
    }
}

/// All landing paths use the same ordered writes and the same calibration
/// taken before any stand-in timestamp in their batch is delivered.
pub(super) fn write(what: crate::queue::Written, at: usize, bytes: usize, clock: Option<&Clock>) {
    use crate::query::Answer;
    use crate::queue::Written;
    let what = match (what, clock) {
        (
            Written::Query {
                answer: Answer::HostTimestamp(raw),
                kind,
            },
            Some(clock),
        ) => {
            // SAFETY: a completed resolve into mapped list-owned read-back memory.
            let raw = unsafe { (raw as *const u64).read_volatile() };
            Written::Query {
                answer: Answer::CalibratedTimestamp(clock.convert(raw)),
                kind,
            }
        }
        (what, _) => what,
    };
    what.write(at as *mut u8, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_queries_use_the_title_clock_and_clamp_to_now() {
        let clock = Clock {
            gpu: 100,
            at: 1_000,
            frequency: 10_000_000,
            now: 2_000,
        };
        assert_eq!(clock.convert(99), 990);
        assert_eq!(clock.convert(150), 1_500);
        assert_eq!(clock.convert(300), 2_000);
        let earlier = Clock {
            gpu: 100,
            at: 10,
            frequency: 10_000_000,
            now: 100,
        };
        assert_eq!(earlier.convert(0), 0);
        let raw = 150u64;
        let what = crate::queue::Written::Query {
            answer: crate::query::Answer::HostTimestamp(std::ptr::from_ref(&raw) as usize),
            kind: crate::query::TIMESTAMP,
        };
        let mut bytes = [0xeeu8; 10];
        write(what, bytes[1..].as_mut_ptr() as usize, 8, Some(&clock));
        assert_eq!(u64::from_le_bytes(bytes[1..9].try_into().unwrap()), 1_500);
        assert_eq!((bytes[0], bytes[9]), (0xee, 0xee));
    }
}

/// A list's read-back memory ([`HostList::readback`]): mapped chunks of
/// [`READBACK_CHUNK`] bytes (buffer, CPU address), the one being filled and
/// the bytes of it handed out.
#[derive(Default)]
pub(super) struct Readback {
    chunks: Vec<(ID3D12Resource, usize)>,
    pub(super) current: usize,
    pub(super) used: u64,
}

/// 8,192 occlusion results, or 744 of pipeline statistics.
const READBACK_CHUNK: u64 = 64 << 10;

/// A host GPU timestamp `gpu` taken when the title's GPU clock read `at`,
/// the host's ticks per second, and the title's clock when taken.
pub(super) struct Clock {
    gpu: u64,
    at: i128,
    frequency: u64,
    now: u64,
}

impl Clock {
    /// A host GPU timestamp on the title's clock: never past the time it
    /// was read, so bottom-of-pipe timestamps written after stay later.
    fn convert(&self, raw: u64) -> u64 {
        let ticks = i128::from(crate::queue::TIMESTAMP_FREQUENCY);
        let since = (i128::from(raw) - i128::from(self.gpu)) * ticks / i128::from(self.frequency);
        (self.at + since).clamp(0, i128::from(self.now)) as u64
    }
}

impl HostList {
    /// Begins query `index` of `heap` (occlusion or statistics, never a
    /// timestamp) unless it is running in the list already. Whether it
    /// began.
    pub(crate) fn begin_query(&self, heap: &ID3D12QueryHeap, kind: u32, index: u32) -> bool {
        let mut queries = self.queries.lock().unwrap_or_else(|e| e.into_inner());
        if kind == crate::query::TIMESTAMP
            || queries.iter().any(|(h, _, i, _)| h == heap && *i == index)
        {
            return false;
        }
        let kind = D3D12_QUERY_TYPE(kind as i32);
        // SAFETY: an open list and a live heap, kept until the list is reset.
        unsafe { self.list.BeginQuery(heap, kind, index) };
        queries.push((heap.clone(), kind, index, false));
        drop(queries);
        self.keep(heap);
        true
    }

    /// Ends query `index` of `heap`: a timestamp is taken; another query
    /// ends only if it began in this list, as the type it began as. The
    /// type it ended as, if it did and its result is the host's to give: an
    /// occlusion query with a draw inside that the host did not run counts
    /// too few samples, and a title would cull by it what the draw shows.
    pub(crate) fn end_query(&self, heap: &ID3D12QueryHeap, kind: u32, index: u32) -> Option<u32> {
        let (kind, missed) = if kind == crate::query::TIMESTAMP {
            (D3D12_QUERY_TYPE(kind as i32), false)
        } else {
            let mut queries = self.queries.lock().unwrap_or_else(|e| e.into_inner());
            let at = queries
                .iter()
                .position(|(h, _, i, _)| h == heap && *i == index)?;
            let (_, kind, _, missed) = queries.swap_remove(at);
            (kind, missed)
        };
        // SAFETY: an open list and a live heap, kept until the list is reset.
        unsafe { self.list.EndQuery(heap, kind, index) };
        self.keep(heap);
        let occlusion = matches!(
            kind.0 as u32,
            crate::query::OCCLUSION | crate::query::BINARY_OCCLUSION
        );
        (!(missed && occlusion)).then_some(kind.0 as u32)
    }

    /// A draw the title recorded was not run on the host (no pipeline yet,
    /// a shader that does not translate, ...): the queries running around
    /// it did not see it.
    pub(crate) fn missed_draw(&self) {
        for q in self
            .queries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
        {
            q.3 = true;
        }
    }

    /// `len` bytes of read-back memory (8-byte aligned) until the list is
    /// reset, for what its query resolves write: the buffer, the offset in
    /// it and the CPU pointer, read once the list has run. The buffers are
    /// the list's own copy destinations, whatever the title's commands do
    /// with its buffers' states. Chunks are reused after a reset; a resolve
    /// too big for one gets a buffer of its own until then.
    pub(crate) fn query_readback(&self, len: u64) -> Option<(ID3D12Resource, u64, *const u8)> {
        let host = host()?;
        let len = len.max(1).checked_next_multiple_of(8)?;
        if len > READBACK_CHUNK {
            let (buffer, data) = host.readback_buffer(len)?;
            name(&buffer, || format!("list read-back {len:#x}"));
            self.keep(&buffer);
            return Some((buffer, 0, data.cast_const()));
        }
        let mut r = self.readback.lock().unwrap_or_else(|e| e.into_inner());
        if r.chunks.get(r.current).is_some() && len > READBACK_CHUNK - r.used {
            (r.current, r.used) = (r.current + 1, 0);
        }
        if r.current == r.chunks.len() {
            let (buffer, data) = host.readback_buffer(READBACK_CHUNK)?;
            name(&buffer, || format!("list read-back {READBACK_CHUNK:#x}"));
            r.chunks.push((buffer, data as usize));
        }
        let (buffer, mapped) = &r.chunks[r.current];
        let result = (
            buffer.clone(),
            r.used,
            (mapped + r.used as usize) as *const u8,
        );
        r.used += len;
        Some(result)
    }
}

impl Host {
    /// A mapped read-back buffer of `size` bytes: a copy destination the
    /// CPU reads once the GPU has written it.
    fn readback_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a read-back buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, size, "no read-back buffer");
                None
            }
        }
    }

    /// How host GPU timestamps map onto the title's GPU clock
    /// ([`crate::queue::Written::GpuTimestamp`]): the queue's calibration
    /// of its timestamps against the CPU's performance counter, which
    /// `Instant` reads too.
    pub(super) fn query_clock(&self) -> Option<Clock> {
        use windows_sys::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let (mut gpu, mut cpu, mut now, mut cpu_frequency) = (0, 0, 0, 0);
        // SAFETY: plain queries into our locals.
        let frequency = unsafe {
            let frequency = self.queue.GetTimestampFrequency().ok()?;
            self.queue.GetClockCalibration(&mut gpu, &mut cpu).ok()?;
            QueryPerformanceCounter(&mut now);
            QueryPerformanceFrequency(&mut cpu_frequency);
            frequency
        };
        let title_now = crate::queue::gpu_clock();
        let ticks = i128::from(crate::queue::TIMESTAMP_FREQUENCY);
        // The title's clock when the host GPU's read `gpu`.
        let since = (i128::from(now) - i128::from(cpu)) * ticks / i128::from(cpu_frequency.max(1));
        (frequency > 0).then_some(Clock {
            gpu,
            at: i128::from(title_now) - since,
            frequency,
            now: title_now,
        })
    }
}
