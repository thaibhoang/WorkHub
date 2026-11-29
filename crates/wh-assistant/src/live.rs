//! The text of a running turn as it is written, kept in memory only: the events
//! stay the source of truth and deltas are never recorded.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::broadcast;
use wh_core::ThreadId;

/// How many messages a slow receiver may fall behind before it lags.
pub const CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub enum Live {
    /// A piece of text of content block `index`.
    Delta { index: u64, text: String },
    /// Drop the partial text: the message it belongs to is complete (or abandoned).
    Reset,
}

struct Entry {
    tx: broadcast::Sender<Live>,
    /// Text per block index since the last reset, for late subscribers.
    text: BTreeMap<u64, String>,
}

impl Entry {
    fn new() -> Self {
        Self { tx: broadcast::channel(CAPACITY).0, text: BTreeMap::new() }
    }

    /// The text so far (one delta per block) and everything sent after it.
    fn subscribe(&self) -> (Vec<Live>, broadcast::Receiver<Live>) {
        let snapshot = self.text.iter().map(|(&index, text)| Live::Delta { index, text: text.clone() }).collect();
        (snapshot, self.tx.subscribe())
    }
}

/// One channel per running turn, keyed by thread and turn (`ThreadState::running`).
/// Every change and its send happen under one lock, so a subscriber's snapshot and
/// receiver neither overlap nor leave a gap.
#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<HashMap<(ThreadId, i64), Entry>>>);

impl Hub {
    fn entries(&self) -> MutexGuard<'_, HashMap<(ThreadId, i64), Entry>> {
        self.0.lock().expect("lock")
    }

    /// Open the turn's channel (or keep the one a subscriber made); closed when the
    /// returned guard is dropped.
    pub fn open(&self, id: ThreadId, turn: i64) -> OpenTurn {
        self.entries().entry((id, turn)).or_insert_with(Entry::new);
        OpenTurn { hub: self.clone(), id, turn }
    }

    pub fn delta(&self, id: ThreadId, turn: i64, index: u64, text: &str) {
        if let Some(e) = self.entries().get_mut(&(id, turn)) {
            e.text.entry(index).or_default().push_str(text);
            let _ = e.tx.send(Live::Delta { index, text: text.to_owned() }); // no receivers is fine
        }
    }

    pub fn reset(&self, id: ThreadId, turn: i64) {
        if let Some(e) = self.entries().get_mut(&(id, turn)) {
            e.text.clear();
            let _ = e.tx.send(Live::Reset);
        }
    }

    /// Follow a turn, creating its channel if the service has not opened it yet.
    /// The caller must then check the turn is still running, and `close` it if not.
    pub fn subscribe(&self, id: ThreadId, turn: i64) -> (Vec<Live>, broadcast::Receiver<Live>) {
        self.entries().entry((id, turn)).or_insert_with(Entry::new).subscribe()
    }

    /// Follow a turn again (after lagging); `None` if it is over.
    pub fn resubscribe(&self, id: ThreadId, turn: i64) -> Option<(Vec<Live>, broadcast::Receiver<Live>)> {
        self.entries().get(&(id, turn)).map(Entry::subscribe)
    }

    /// Receivers get what is buffered, then see the channel closed.
    pub fn close(&self, id: ThreadId, turn: i64) {
        self.entries().remove(&(id, turn));
    }

    pub fn is_open(&self, id: ThreadId, turn: i64) -> bool {
        self.entries().contains_key(&(id, turn))
    }
}

/// Closes the turn's channel when dropped (also on panic and abort).
pub struct OpenTurn {
    hub: Hub,
    id: ThreadId,
    turn: i64,
}

impl Drop for OpenTurn {
    fn drop(&mut self) {
        self.hub.close(self.id, self.turn);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::broadcast::error::TryRecvError;

    use super::*;

    fn delta(index: u64, text: &str) -> Live {
        Live::Delta { index, text: text.into() }
    }

    #[test]
    fn hub_keeps_order_and_gives_late_subscribers_the_text_so_far() {
        let (hub, id) = (Hub::default(), ThreadId::new());
        let open = hub.open(id, 1);
        let (snapshot, mut early) = hub.subscribe(id, 1);
        assert!(snapshot.is_empty());
        hub.delta(id, 1, 2, "Hel");
        hub.delta(id, 1, 0, "a");
        hub.delta(id, 1, 2, "lo");
        let (snapshot, _late) = hub.subscribe(id, 1);
        assert_eq!(snapshot, vec![delta(0, "a"), delta(2, "Hello")]);
        hub.reset(id, 1);
        assert!(hub.resubscribe(id, 1).unwrap().0.is_empty());
        for want in [delta(2, "Hel"), delta(0, "a"), delta(2, "lo"), Live::Reset] {
            assert_eq!(early.try_recv(), Ok(want));
        }
        drop(open);
        assert_eq!(early.try_recv(), Err(TryRecvError::Closed));
        assert!(hub.resubscribe(id, 1).is_none() && !hub.is_open(id, 1), "resubscribe never creates");
    }

    #[test]
    fn hub_closing_a_turn_leaves_the_next_one() {
        let (hub, id) = (Hub::default(), ThreadId::new());
        let first = hub.open(id, 1);
        let _second = hub.open(id, 5);
        drop(first);
        assert!(!hub.is_open(id, 1) && hub.is_open(id, 5));
    }
}
