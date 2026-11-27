//! Pending card uploads. Membership is changed only under the card's dirty
//! lock; the queue lock is never held while acquiring a dirty lock.
use super::*;
use std::sync::{OnceLock, Weak};
use std::sync::atomic::AtomicBool;

type Queue = Mutex<Vec<Weak<Shadow>>>;
pub(super) static QUEUE: Queue = Mutex::new(Vec::new());

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::CARD_DIRTY_QUEUE.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_CARD_DIRTY_QUEUE").is_some_and(|v| v == "1")
    }))
}

#[derive(Default)]
pub(super) struct Entry {
    owner: OnceLock<Weak<Shadow>>,
    /// Protected by Card::dirty, including while an entry is in a drain's
    /// private vector. Weak entries do not keep unused copies alive.
    queued: AtomicBool,
}

impl Entry {
    pub(super) fn bind(&self, shadow: &Arc<Shadow>) {
        let _ = self.owner.set(Arc::downgrade(shadow));
    }

    /// Caller holds Card::dirty. Only the first pending producer queues.
    pub(super) fn enqueue(&self, queue: &Queue) {
        // Some test-only, stack-owned shadows have no queue owner.
        let Some(owner) = self.owner.get() else { return };
        if !self.queued.swap(true, Ordering::Relaxed) {
            queue.lock().unwrap_or_else(|e| e.into_inner()).push(owner.clone());
        }
    }
}

pub(super) fn register(shadow: &Arc<Shadow>) {
    shadow.card.as_ref().expect("card copy").queue.bind(shadow);
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(shadow));
}

/// Applied after B is published, under the drained submission boundary.
/// Producers publish under dirty on both sides; a producer that observed A
/// before the flip cannot pass this seed without its ranges being seen.
pub(crate) fn seed() {
    let carded = CARDED.lock().unwrap_or_else(|e| e.into_inner());
    for shadow in carded.iter().filter_map(Weak::upgrade) {
        seed_one(&shadow, &QUEUE);
    }
}

fn seed_one(shadow: &Shadow, queue: &Queue) {
    let card = shadow.card.as_ref().expect("card copy");
    let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
    if card.touched.load(Ordering::Acquire) || !dirty.is_empty() {
        card.queue.enqueue(queue);
    }
}

fn take(shadow: &Shadow, sent_as: u64, fetched: u64, relay: bool) -> Vec<(usize, usize)> {
    let card = shadow.card.as_ref().expect("queued card copy");
    let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
    card.queue.queued.store(false, Ordering::Relaxed);
    card.touched.store(false, Ordering::Release);
    let ranges = joined(std::mem::take(&mut *dirty));
    // The relay sees dirty or numbered sent ranges, never a gap between them.
    if relay {
        let mut sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
        sent.forget(fetched);
        sent.note_joined(sent_as, ranges.clone());
    }
    ranges
}

pub(super) fn drain(sent_as: u64) -> Vec<(Arc<Shadow>, Vec<(usize, usize)>)> {
    #[cfg(feature = "diagnostics")]
    crate::copyfix::add(crate::copyfix::Count::CardScanVisits,
        CARDED.lock().unwrap_or_else(|e| e.into_inner()).len());
    let entries = std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|e| e.into_inner()));
    crate::copyfix::add(crate::copyfix::Count::CardQueueDrained, entries.len());
    let fetched = RELAY_FETCHED.load(Ordering::Acquire);
    entries.into_iter().filter_map(|weak| {
        let shadow = weak.upgrade()?;
        let ranges = take(&shadow, sent_as, fetched, relay());
        (!ranges.is_empty()).then_some((shadow, ranges))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn produce(shadow: &Shadow, queue: &Queue, range: (usize, usize)) {
        let card = shadow.card.as_ref().unwrap();
        let mut dirty = card.dirty.lock().unwrap();
        dirty.push(range);
        card.touched.store(true, Ordering::Release);
        card.queue.enqueue(queue);
    }

    #[test]
    fn producer_during_drain_joins_it_or_queues_the_next_send() {
        let shadow = Shadow::unbacked(0, std::ptr::null_mut(), 128, true);
        let queue = Queue::default();
        produce(&shadow, &queue, (0, 8));
        let entries = std::mem::take(&mut *queue.lock().unwrap());
        assert_eq!(entries.len(), 1);
        // Drain owns the entry but has not locked dirty: join this send.
        std::thread::scope(|s| {
            s.spawn(|| produce(&shadow, &queue, (16, 24))).join().unwrap();
        });
        assert!(queue.lock().unwrap().is_empty());
        assert_eq!(take(&shadow, 7, 0, true), [(0, 8), (16, 24)]);
        // Drain still owns its private entry, but has taken dirty: next send.
        std::thread::scope(|s| {
            s.spawn(|| produce(&shadow, &queue, (32, 40))).join().unwrap();
        });
        assert_eq!(queue.lock().unwrap().len(), 1);
        assert_eq!(take(&shadow, 8, 0, true), [(32, 40)]);
        let card = shadow.card.as_ref().unwrap();
        let mut sent = Vec::new();
        card.sent.lock().unwrap().near(6, 0, 128, &mut sent);
        assert_eq!(joined(sent), [(0, 8), (16, 24), (32, 40)]);
        assert!(card.dirty.lock().unwrap().is_empty());
    }

    #[test]
    fn entering_b_seeds_pending_once_and_keeps_a_racing_producer() {
        let shadow = Shadow::unbacked(0, std::ptr::null_mut(), 128, true);
        let card = shadow.card.as_ref().unwrap();
        card.dirty.lock().unwrap().push((0, 8));
        card.touched.store(true, Ordering::Release);
        let queue = Queue::default();
        std::thread::scope(|s| {
            s.spawn(|| produce(&shadow, &queue, (16, 24)));
            seed_one(&shadow, &queue);
        });
        seed_one(&shadow, &queue);
        assert_eq!(queue.lock().unwrap().len(), 1);
        assert_eq!(take(&shadow, 1, 0, true), [(0, 8), (16, 24)]);
    }
}
