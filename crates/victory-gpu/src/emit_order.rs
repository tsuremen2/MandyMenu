//! CPU-only bounded, ordered issuance. Completion means issued, not GPU done.
//! A failed packet and its successors stay owned until the caller handles the
//! error: a failed queue operation may already have put resources on the GPU.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Keep every ExecuteCommandLists boundary, including empty/repeated cuts.
pub(crate) fn call_ranges(
    cuts: &[usize],
    len: usize,
) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    cuts.iter().copied().chain([len]).scan(0, |from, to| {
        let range = *from..to;
        *from = to;
        Some(range)
    })
}

struct State<T> {
    queue: VecDeque<(u64, T)>,
    next: u64,
    completed: u64,
    error: Option<String>,
    failed: Option<T>,
    closed: bool,
    busy: Duration,
    #[cfg(test)]
    blocked_senders: usize,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
    capacity: usize,
}

pub(crate) struct Ordered<T> {
    shared: Arc<Shared<T>>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Ordered<T> {
    pub(crate) fn new(
        capacity: usize,
        mut issue: impl FnMut(&mut T) -> Result<(), String> + Send + 'static,
    ) -> std::io::Result<Self> {
        assert!(capacity > 0);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                next: 0,
                completed: 0,
                error: None,
                failed: None,
                closed: false,
                busy: Duration::ZERO,
                #[cfg(test)]
                blocked_senders: 0,
            }),
            changed: Condvar::new(),
            capacity,
        });
        let work = shared.clone();
        let thread = std::thread::Builder::new()
            .name("victory-emitter".into())
            .spawn(move || {
                loop {
                    let (ticket, mut packet) = {
                        let mut state = work.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(packet) = state.queue.pop_front() {
                                work.changed.notify_all();
                                break packet;
                            }
                            if state.closed {
                                return;
                            }
                            state = work.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let began = Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        issue(&mut packet)
                    }))
                    .unwrap_or_else(|_| Err("emitter panicked while issuing a packet".into()));
                    let mut state = work.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.busy += began.elapsed();
                    match result {
                        Ok(()) => state.completed = ticket,
                        Err(error) => {
                            state.error = Some(error);
                            state.failed = Some(packet);
                            work.changed.notify_all();
                            return;
                        }
                    }
                    work.changed.notify_all();
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Returns the ticket, and time blocked specifically by a full channel.
    pub(crate) fn send(&self, packet: T) -> Result<(u64, Option<Duration>), String> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut began = None;
        while state.queue.len() == self.shared.capacity && state.error.is_none() {
            began.get_or_insert_with(Instant::now);
            #[cfg(test)]
            {
                state.blocked_senders += 1;
                self.shared.changed.notify_all();
            }
            state = self
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            {
                state.blocked_senders -= 1;
            }
        }
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        state.next += 1;
        let ticket = state.next;
        state.queue.push_back((ticket, packet));
        self.shared.changed.notify_all();
        Ok((ticket, began.map(|t| t.elapsed())))
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.error.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn tail(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next
    }

    /// Drain only the captured prefix; newer producers cannot extend this wait.
    pub(crate) fn drain(&self, ticket: u64) -> Result<(), String> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.completed < ticket && state.error.is_none() {
            state = self
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.error.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn take_busy(&self) -> Duration {
        std::mem::take(
            &mut self
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .busy,
        )
    }
}

impl<T> Drop for Ordered<T> {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn wait_for_blocked<T>(worker: &Ordered<T>) {
        let state = worker.shared.state.lock().unwrap();
        let (state, timeout) = worker
            .shared
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |s| s.blocked_senders == 0)
            .unwrap();
        assert!(!timeout.timed_out() && state.blocked_senders > 0);
    }

    #[test]
    fn call_boundaries_include_empty_parts_and_the_final_compare() {
        assert_eq!(
            call_ranges(&[0, 2, 2, 5], 7).collect::<Vec<_>>(),
            vec![0..0, 0..2, 2..2, 2..5, 5..7]
        );
        assert_eq!(call_ranges(&[], 0).collect::<Vec<_>>(), vec![0..0]);
        assert_eq!(call_ranges(&[], 3).collect::<Vec<_>>(), vec![0..3]);
    }

    #[test]
    fn failed_packet_wakes_a_producer_blocked_on_the_full_channel() {
        let (began, read) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let worker = Arc::new(
            Ordered::new(1, move |_: &mut u8| {
                began.send(()).unwrap();
                gate.recv().unwrap();
                Err("device removed".into())
            })
            .unwrap(),
        );
        worker.send(1).unwrap();
        read.recv().unwrap();
        worker.send(2).unwrap();
        let producer = worker.clone();
        let blocked = std::thread::spawn(move || producer.send(3));
        wait_for_blocked(&worker);
        release.send(()).unwrap();
        assert_eq!(blocked.join().unwrap().unwrap_err(), "device removed");
    }

    #[test]
    fn relay_gate_covers_reservation_through_handoff_and_drain() {
        let (issued, read) = mpsc::channel();
        let worker = Arc::new(
            Ordered::new(4, move |n: &mut u8| {
                issued.send(*n).unwrap();
                Ok(())
            })
            .unwrap(),
        );
        let order = Arc::new(Mutex::new(0u64));
        let mut reservation = order.lock().unwrap();
        *reservation += 1;
        let fetch_order = order.clone();
        let fetch_worker = worker.clone();
        let fetch = std::thread::spawn(move || {
            let order = fetch_order.lock().unwrap();
            fetch_worker.drain(fetch_worker.tail()).unwrap();
            assert_eq!(read.recv().unwrap(), 7);
            *order
        });
        // The fetch cannot drain an empty channel and observe reservation 1.
        worker.send(7).unwrap();
        drop(reservation);
        assert_eq!(fetch.join().unwrap(), 1);
    }

    #[test]
    fn frozen_packets_preserve_calls_and_drain_only_the_requested_prefix() {
        let (seen, read) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let worker = Ordered::new(4, move |calls: &mut Vec<Vec<u8>>| {
            for call in calls {
                seen.send(call.clone()).unwrap();
            }
            gate.recv().unwrap();
            Ok(())
        })
        .unwrap();
        let mut bytes = vec![1, 2];
        let first = worker.send(vec![bytes.clone(), vec![3]]).unwrap().0;
        bytes.fill(9);
        let second = worker.send(vec![bytes]).unwrap().0;
        assert_eq!(read.recv().unwrap(), [1, 2]);
        assert_eq!(read.recv().unwrap(), [3]);
        release.send(()).unwrap();
        worker.drain(first).unwrap();
        assert_eq!(read.recv().unwrap(), [9, 9]);
        // The second packet is still blocked, but the first drain returned.
        release.send(()).unwrap();
        worker.drain(second).unwrap();
    }

    #[test]
    fn full_channel_blocks_then_wakes_without_reordering() {
        let (seen, read) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let worker = Arc::new(
            Ordered::new(1, move |n: &mut u8| {
                seen.send(*n).unwrap();
                gate.recv().unwrap();
                Ok(())
            })
            .unwrap(),
        );
        worker.send(1).unwrap();
        assert_eq!(read.recv().unwrap(), 1);
        worker.send(2).unwrap();
        let (sent, sent_read) = mpsc::channel();
        let producer = worker.clone();
        let thread = std::thread::spawn(move || {
            sent.send(producer.send(3)).unwrap();
        });
        wait_for_blocked(&worker);
        assert!(sent_read.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(read.recv().unwrap(), 2);
        let (ticket, waited) = sent_read.recv().unwrap().unwrap();
        assert!(waited.is_some());
        release.send(()).unwrap();
        assert_eq!(read.recv().unwrap(), 3);
        release.send(()).unwrap();
        worker.drain(ticket).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn failure_reaches_drains_and_the_next_call_and_keeps_unissued_work() {
        let (release, gate) = mpsc::channel();
        let worker = Ordered::new(4, move |n: &mut u8| {
            gate.recv().unwrap();
            Err(format!("signal failed for {n}"))
        })
        .unwrap();
        worker.send(1).unwrap();
        let last = worker.send(2).unwrap().0;
        release.send(()).unwrap();
        assert_eq!(worker.drain(last).unwrap_err(), "signal failed for 1");
        assert!(worker.check().is_err());
        assert!(worker.send(3).is_err());
        let state = worker.shared.state.lock().unwrap();
        assert_eq!(state.failed, Some(1));
        assert_eq!(state.queue.front(), Some(&(last, 2)));
        assert_eq!(state.completed, 0);
    }

    #[test]
    fn panic_wakes_waiters_and_is_reported() {
        let worker = Ordered::new(1, |_: &mut ()| -> Result<(), String> {
            panic!("driver wrapper")
        })
        .unwrap();
        let ticket = worker.send(()).unwrap().0;
        assert!(worker.drain(ticket).unwrap_err().contains("panicked"));
    }
}
