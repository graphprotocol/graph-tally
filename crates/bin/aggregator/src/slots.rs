//! A fixed number of slots, handed to waiting requests newest first, with a bounded queue.
//!
//! Under overload, every waiting request has a client deadline running. Served in arrival order,
//! the request that gets a slot is always the one nearest its deadline, so its client tends to
//! give up mid-way and almost nothing completes. Served newest first, it has most of its deadline
//! left, and the oldest wait until their clients give up, before any work is spent on them.
//!
//! A request that finds the queue full evicts the oldest waiting one, which is refused at once:
//! it is the one least likely to be served in time.
//!
//! The cost is fairness: while a queue persists, even below capacity, the oldest waiting requests
//! are passed over until it empties, they are evicted, or their clients or the request timeout
//! end them.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use tokio::sync::oneshot;

pub(crate) struct Slots {
    state: Mutex<State>,
    max_waiting: usize,
}

struct State {
    free: usize,
    /// Oldest first. A request is sent its slot, or `None` when evicted.
    waiting: VecDeque<oneshot::Sender<Option<Slot>>>,
}

/// A slot, held until dropped.
pub(crate) struct Slot(Option<Arc<Slots>>);

impl Slots {
    pub(crate) fn new(count: usize, max_waiting: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                free: count,
                waiting: VecDeque::new(),
            }),
            max_waiting,
        })
    }

    /// Waits for a slot, or returns `None` when refused: evicted by newer requests, or at once if
    /// no request may wait. Dropping the future gives up the place in the queue.
    pub(crate) async fn acquire(self: &Arc<Self>) -> Option<Slot> {
        let (slot, evicted) = {
            let mut state = self.state.lock().unwrap();
            if state.free > 0 {
                state.free -= 1;
                return Some(Slot(Some(self.clone())));
            }
            // Drops the requests that gave up, so the queue holds only live ones.
            state.waiting.retain(|waiting| !waiting.is_closed());
            if self.max_waiting == 0 {
                return None;
            }
            let evicted = if state.waiting.len() >= self.max_waiting {
                state.waiting.pop_front()
            } else {
                None
            };
            let (tx, rx) = oneshot::channel();
            state.waiting.push_back(tx);
            (rx, evicted)
        };
        if let Some(evicted) = evicted {
            let _ = evicted.send(None);
        }
        slot.await
            .expect("a waiting request is only dropped once it has given up")
    }

    /// Whether a request asking for a slot now would find the queue full.
    pub(crate) fn is_full(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.waiting.retain(|waiting| !waiting.is_closed());
        state.free == 0 && state.waiting.len() >= self.max_waiting
    }

    /// The number of requests waiting.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.waiting.iter().filter(|w| !w.is_closed()).count()
    }

    /// Hands a released slot to the newest live waiting request, or frees it.
    fn release(self: Arc<Self>) {
        let mut slots = self;
        loop {
            let newest = {
                let mut state = slots.state.lock().unwrap();
                match state.waiting.pop_back() {
                    Some(newest) => newest,
                    None => {
                        state.free += 1;
                        return;
                    }
                }
            };
            // Sent outside the lock: a slot whose receiver is dropped unread releases itself.
            match newest.send(Some(Slot(Some(slots)))) {
                Ok(()) => return,
                // That request gave up; offer the slot to the next newest.
                Err(slot) => {
                    slots = slot
                        .and_then(|mut slot| slot.0.take())
                        .expect("the slot just sent")
                }
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(slots) = self.0.take() {
            slots.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{pin::pin, task::Poll};

    use futures_util::poll;

    use super::Slots;

    #[tokio::test]
    async fn newest_waiting_request_gets_the_slot() {
        let slots = Slots::new(1, usize::MAX);
        let held = slots.acquire().await.unwrap();
        let mut older = pin!(slots.acquire());
        let mut newer = pin!(slots.acquire());
        assert!(poll!(&mut older).is_pending());
        assert!(poll!(&mut newer).is_pending());

        drop(held);
        let Poll::Ready(Some(_slot)) = poll!(&mut newer) else {
            panic!("the newest waiting request did not get the slot");
        };
        assert!(poll!(&mut older).is_pending());
    }

    #[tokio::test]
    async fn a_request_that_gave_up_is_skipped() {
        let slots = Slots::new(1, usize::MAX);
        let held = slots.acquire().await.unwrap();
        let mut older = pin!(slots.acquire());
        assert!(poll!(&mut older).is_pending());
        {
            let mut newer = pin!(slots.acquire());
            assert!(poll!(&mut newer).is_pending());
        }

        drop(held);
        assert!(matches!(poll!(&mut older), Poll::Ready(Some(_))));
    }

    /// The slot reaches a request that gives up before receiving it, and passes on.
    #[tokio::test]
    async fn a_slot_sent_to_a_request_that_gives_up_is_passed_on() {
        let slots = Slots::new(1, usize::MAX);
        let held = slots.acquire().await.unwrap();
        let mut older = pin!(slots.acquire());
        assert!(poll!(&mut older).is_pending());
        {
            let mut newer = pin!(slots.acquire());
            assert!(poll!(&mut newer).is_pending());
            drop(held);
        }

        assert!(matches!(poll!(&mut older), Poll::Ready(Some(_))));
    }

    #[tokio::test]
    async fn released_slots_are_free_again() {
        let slots = Slots::new(2, 0);
        drop((slots.acquire().await, slots.acquire().await));
        let _all = (
            slots.acquire().await.unwrap(),
            slots.acquire().await.unwrap(),
        );
        assert!(slots.acquire().await.is_none(), "no request may wait");
    }

    #[tokio::test]
    async fn a_full_queue_refuses_its_oldest_request() {
        let slots = Slots::new(1, 1);
        let held = slots.acquire().await.unwrap();
        assert!(!slots.is_full());
        let mut older = pin!(slots.acquire());
        assert!(poll!(&mut older).is_pending());
        assert!(slots.is_full());

        let mut newer = pin!(slots.acquire());
        assert!(poll!(&mut newer).is_pending());
        assert!(matches!(poll!(&mut older), Poll::Ready(None)));

        drop(held);
        assert!(matches!(poll!(&mut newer), Poll::Ready(Some(_))));
    }
}
