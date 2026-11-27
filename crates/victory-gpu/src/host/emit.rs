//! The immutable tail of a submission. No worker operation reads Shadow:
//! upload bytes, bindings, hash spans and compare reservations are frozen by
//! prepare(). Flight registration remains under Host::submitted before another
//! preparation can start. QUEUE_ORDER is held from reservation to handoff;
//! relay fetches drain under that lock, which the emitter never acquires.

use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::EMIT_WORKER
        .on(*ENV.get_or_init(|| std::env::var_os("VICTORY_EMIT_WORKER").is_some_and(|v| v == "1")))
}

#[derive(Clone, Copy)]
pub(super) enum Reason {
    Settle,
    Flight,
    Readback,
    Present,
    Flip,
}

static WORKER: OnceLock<crate::emit_order::Ordered<Packet>> = OnceLock::new();
static PACKETS: AtomicU64 = AtomicU64::new(0);
static FULL: AtomicU64 = AtomicU64::new(0);
static WAIT_US: AtomicU64 = AtomicU64::new(0);
static DRAINS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static DRAIN_US: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(super) fn check() {
    if let Some(worker) = WORKER.get() {
        if let Err(error) = worker.check() {
            fail(format_args!("emit worker: {error}"));
        }
    }
}

pub(super) fn drain(reason: Reason) {
    if let Some(worker) = WORKER.get() {
        let began = Instant::now();
        let result = worker.drain(worker.tail());
        DRAINS[reason as usize].fetch_add(1, Ordering::Relaxed);
        DRAIN_US[reason as usize].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let Err(error) = result {
            fail(format_args!("emit worker: {error}"));
        }
    }
}

pub(super) fn handoff(packet: Packet) {
    let worker = WORKER.get_or_init(|| {
        // Host is the process's persistent device; submit is entered only
        // after HOST initialization. The worker takes neither submitted,
        // LINE, CARD_WORK nor QUEUE_ORDER, including on errors.
        let host = host().expect("submission has a host");
        crate::emit_order::Ordered::new(4, move |packet: &mut Packet| {
            packet.issue(host).map_err(|e| e.to_string())
        })
        .unwrap_or_else(|e| fail(format_args!("could not start emit worker: {e}")))
    });
    match worker.send(packet) {
        Ok((_, waited)) => {
            PACKETS.fetch_add(1, Ordering::Relaxed);
            if let Some(waited) = waited {
                FULL.fetch_add(1, Ordering::Relaxed);
                WAIT_US.fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
            }
        }
        Err(error) => fail(format_args!("emit worker: {error}")),
    }
}

pub(super) fn line() {
    let Some(worker) = WORKER.get() else {
        return;
    };
    let packets = PACKETS.swap(0, Ordering::Relaxed);
    let full = FULL.swap(0, Ordering::Relaxed);
    let waited = WAIT_US.swap(0, Ordering::Relaxed) as f64 / 1000.0;
    let busy = worker.take_busy().as_secs_f64() * 1000.0;
    let drains = DRAINS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let ms = DRAIN_US
        .each_ref()
        .map(|c| c.swap(0, Ordering::Relaxed) as f64 / 1000.0);
    tracing::info!(
        "emit worker: {packets} packets, busy {busy:.2} ms, full {full} waits / {waited:.2} ms; drains count/ms settle {}/{:.2}, flight {}/{:.2}, readback {}/{:.2}, present {}/{:.2}, flip {}/{:.2}",
        drains[0],
        ms[0],
        drains[1],
        ms[1],
        drains[2],
        ms[2],
        drains[3],
        ms[3],
        drains[4],
        ms[4]
    );
}

/// Held by the flight through GPU completion. The worker releases this lock
/// before signalling the flight fence; landing never needs worker-owned data
/// before that fence. Failed packets remain owned by Ordered's error state.
pub(super) struct Keep {
    pub own: Option<send::Own>,
    pub up: Option<upq::Frozen>,
}

struct Hash {
    buffer: ID3D12Resource,
    before: ID3D12Resource,
    size: u32,
    span: crate::shadow::CardSpan,
    at: u32,
    mode: u32,
}

pub(super) struct Recording {
    sync: Option<Prelude>,
    check: Option<Prelude>,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    differs: ID3D12Resource,
    targets: Vec<send::Target>,
    hashes: Vec<Hash>,
    compares: Vec<Hash>,
    looks: Option<upcheck::Frozen>,
    keep: Arc<Mutex<Keep>>,
}

impl Recording {
    unsafe fn hashes(&self, list: &ID3D12GraphicsCommandList, hashes: &[Hash]) {
        // SAFETY: the caller owns this open list; GPU resources/spans were
        // captured while preparing, and are kept until the flight lands.
        unsafe {
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetComputeRootUnorderedAccessView(3, self.differs.GetGPUVirtualAddress());
            for h in hashes {
                list.SetComputeRootShaderResourceView(1, h.buffer.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(2, h.before.GetGPUVirtualAddress());
                card_pass(list, &h.span, h.size, h.at, h.mode);
            }
        }
    }

    fn record(&self, host: &Host) -> windows::core::Result<()> {
        let keep = self.keep.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: these allocators/lists are exclusive to this packet and
        // only returned to CARD_WORK after GPU completion. No Shadow reads.
        unsafe {
            if let Some((allocator, list)) = &self.sync {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                if let Some(looks) = &self.looks {
                    looks.record(list);
                }
                if let Some(own) = &keep.own {
                    if let Some(up) = &keep.up {
                        up.send(&host.queue, own.source().0)?;
                    }
                    own.record_frozen(
                        host,
                        list,
                        &self.targets,
                        keep.up.as_ref().and_then(upq::Frozen::bounce),
                    );
                }
                self.hashes(list, &self.hashes);
                list.Close()?;
                // Preserve the separate upload ExecuteCommandLists call.
                host.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            }
            if let Some((allocator, list)) = &self.check {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
                self.hashes(list, &self.compares);
                list.Close()?;
            }
        }
        Ok(())
    }
}

pub(super) struct Packet {
    pub recording: Option<Recording>,
    pub lists: Vec<Option<ID3D12CommandList>>,
    pub cuts: Vec<usize>,
    /// Optional comparison call after title-buffer state decay, before the fence.
    pub check: Option<[Option<ID3D12CommandList>; 1]>,
    pub fence: u64,
    pub late: bool,
    #[cfg(feature = "diagnostics")]
    pub stamp: Option<usize>,
}

impl Packet {
    fn issue(&mut self, host: &Host) -> windows::core::Result<()> {
        if let Some(recording) = &self.recording {
            recording.record(host)?;
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        // SAFETY: closed lists, kept by the packet and registered flight;
        // the reserved fence value follows exactly the existing call cuts.
        unsafe {
            for range in crate::emit_order::call_ranges(&self.cuts, self.lists.len()) {
                host.queue.ExecuteCommandLists(&self.lists[range]);
            }
            if let Some(check) = &self.check {
                host.queue.ExecuteCommandLists(check);
            }
            if !self.late {
                host.card_sent();
            }
            host.queue.Signal(&host.fence, self.fence)?;
            if self.late {
                awake::sent(&host.device);
                host.card_sent();
            }
            host.device.GetDeviceRemovedReason()?;
        }
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, self.fence, self.stamp);
        Ok(())
    }
}

/// Freeze all mutable preparation state, reserve compare results and hold the
/// queue-order gate until handoff. The worker never takes this gate: a relay
/// fetch can hold it while draining the prefix that precedes that fetch.
pub(super) fn prepare(
    host: &Host,
    declared: &[Declared],
    picked: &crate::picked::Ranges,
    flown: bool,
) -> (
    Option<CardPlan>,
    Option<Recording>,
    Option<std::sync::MutexGuard<'static, u64>>,
) {
    if !crate::shadow::cards() {
        return (None, None, None);
    }
    let declared: Vec<Declared> = declared
        .iter()
        .filter(|(shadow, _)| shadow.carded())
        .cloned()
        .collect();
    let declared = if crate::picked::lands() {
        crate::picked::with(declared, &picked.written)
    } else {
        declared
    };
    let looked: Vec<&crate::picked::Range> = picked
        .looked
        .iter()
        .filter(|l| !declared.iter().any(|(s, _)| Arc::ptr_eq(s, &l.0)))
        .collect();
    let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
    let sent_as = match order.as_mut() {
        Some(order) => {
            **order += 1;
            **order
        }
        None => 0,
    };
    let mut dirty = crate::shadow::card_dirty(sent_as);
    if declared.is_empty() && dirty.is_empty() && looked.is_empty() {
        return (None, None, order);
    }
    let mut work_guard = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work_guard.as_mut() else {
        return (None, None, order);
    };
    let mut whole = Vec::new();
    for shadow in declared
        .iter()
        .map(|d| &d.0)
        .chain(looked.iter().map(|l| &l.0))
    {
        if shadow.card_make_before(|size| {
            let before = host.uav_buffer(crate::shadow::card_hash_bytes(size))?;
            name(&before, || {
                "title buffer on the card, hashes of its pieces".into()
            });
            Some(before)
        }) {
            whole.push(shadow.clone());
            if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                dirty.push((shadow.clone(), Vec::new()));
            }
        }
    }
    // The worker must never fall back to reading mutable staging. Even when
    // SEND_OWN=0, enabled emission uses owned bytes. Allocation failure is
    // reported here before any packet can be issued.
    let own = send::take(host, &dirty);
    if own.is_none() && dirty.iter().any(|(_, r)| r.iter().any(|(a, b)| a < b)) {
        fail(format_args!("could not freeze emit worker upload bytes"));
    }
    let joins = rehash_runs() || own.is_some();
    let (frozen_looks, looks) = match upcheck::on()
        .then(|| upcheck::freeze(host, &dirty))
        .flatten()
    {
        Some((frozen, looks)) => (Some(frozen), Some(looks)),
        None => (None, None),
    };
    let targets = dirty
        .iter()
        .map(|(shadow, _)| send::Target {
            buffer: shadow.buffer.clone(),
            hashed: shadow
                .card_sides()
                .is_some_and(|(_, before, _)| before.is_some()),
            looked: looks.as_ref().is_some_and(|l| l.hold(shadow)),
        })
        .collect();
    let mut hashes = Vec::new();
    for (shadow, ranges) in &dirty {
        let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
        for &(a, b) in ranges {
            crate::port::ring_traffic(
                crate::port::Traffic::Sent,
                shadow.span().0 + a as u64,
                (b - a) as u64,
            );
        }
        crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
        crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
        let (Some((_, Some(before), _)), size) = (shadow.card_sides(), shadow.card_hash_size())
        else {
            continue;
        };
        let runs = if whole.iter().any(|s| Arc::ptr_eq(s, shadow)) {
            vec![shadow.card_run(0, usize::MAX)]
        } else {
            let mut runs: Vec<crate::shadow::CardSpan> = Vec::new();
            for run in ranges.iter().map(|&(a, b)| shadow.card_run(a, b)) {
                match runs.last_mut() {
                    Some(last) if joins && (last.first, last.pieces) == (run.first, run.pieces) => {
                        last.to = last.to.max(run.to)
                    }
                    _ => runs.push(run),
                }
            }
            runs
        };
        let runs = if joins {
            crate::shadow::joined_piece_runs(runs)
        } else {
            runs
        };
        CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
        CARD_PASSES[1].fetch_add(
            runs.iter().map(|r| u64::from(r.pieces)).sum::<u64>(),
            Ordering::Relaxed,
        );
        hashes.extend(runs.into_iter().map(|span| Hash {
            buffer: shadow.buffer.clone(),
            before: before.clone(),
            size: size as u32,
            span,
            at: 0,
            mode: 0,
        }));
    }
    let up = if frozen_looks.is_none() && upq::on() {
        own.as_ref().and_then(|o| upq::freeze(host, o.source().1))
    } else {
        None
    };
    let keep = Arc::new(Mutex::new(Keep { own, up }));
    let sync = if dirty.is_empty() {
        None
    } else {
        Some(
            work.sync
                .pop()
                .or_else(|| host.make_prelude())
                .unwrap_or_else(|| fail(format_args!("no emit worker upload list"))),
        )
    };
    let mut plan = CardPlan {
        ranges: Vec::new(),
        check: None,
        _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
        lists: sync.iter().cloned().map(|s| (false, s)).collect(),
        sent_as,
        looks,
        sends: None,
        up: None,
        emitted: Some(keep.clone()),
    };
    // Each byte once, as the copy-back joins the declared ranges. The
    // results go behind those of plans still in the air.
    let mut at = work.taken;
    for (shadow, ranges) in &declared {
        let mut sorted = ranges.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        let twin = shadow
            .card_sides()
            .is_some_and(|(_, before, _)| before.is_some());
        for (from, to) in spans {
            let Some(span) = shadow.card_span(from, to) else {
                continue;
            };
            let compared = twin && u64::from(at + span.pieces) * 4 <= work.differs.2;
            plan.ranges.push(CardRange {
                shadow: shadow.clone(),
                declared: (from, to),
                span,
                at,
                compared,
                picked: false,
            });
            if compared {
                at += span.pieces;
            }
        }
    }
    for (shadow, from, len) in looked {
        let twin = shadow
            .card_sides()
            .is_some_and(|(_, before, _)| before.is_some());
        if let Some(span) = shadow.card_span(*from, from + len)
            && twin
            && u64::from(at + span.pieces) * 4 <= work.differs.2
        {
            plan.ranges.push(CardRange {
                shadow: shadow.clone(),
                declared: (*from, from + len),
                span,
                at,
                compared: true,
                picked: true,
            });
            at += span.pieces;
        }
    }
    work.taken = at;

    let check = if plan.ranges.iter().any(|r| r.compared) {
        let check = work
            .check
            .pop()
            .or_else(|| host.make_prelude())
            .unwrap_or_else(|| fail(format_args!("no emit worker compare list")));
        plan.check = Some(
            check
                .1
                .cast()
                .unwrap_or_else(|e| fail(format_args!("emit compare list: {e}"))),
        );
        plan.lists.push((true, check.clone()));
        Some(check)
    } else {
        None
    };
    let mut compares = Vec::new();
    for r in plan.ranges.iter().filter(|r| r.compared) {
        let (Some((_, Some(before), _)), size) = (r.shadow.card_sides(), r.shadow.card_hash_size())
        else {
            continue;
        };
        compares.push(Hash {
            buffer: r.shadow.buffer.clone(),
            before,
            size: size as u32,
            span: r.span,
            at: r.at,
            mode: if flown && !r.picked { 2 } else { 1 },
        });
        let (lo, _) = r.shadow.card_hashed(r.span.first);
        let (_, hi) = r.shadow.card_hashed(r.span.first + r.span.pieces - 1);
        crate::port::ring_traffic(
            crate::port::Traffic::ComparedGpu,
            r.shadow.span().0 + lo as u64,
            (hi - lo) as u64,
        );
        CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
    }
    work.out += 1;
    let recording = Recording {
        sync,
        check,
        root: work.root.clone(),
        pso: work.pso.clone(),
        differs: work.differs.0.clone(),
        targets,
        hashes,
        compares,
        looks: frozen_looks,
        keep,
    };
    (Some(plan), Some(recording), order)
}
