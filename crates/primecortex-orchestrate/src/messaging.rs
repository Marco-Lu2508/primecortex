//! Inter-agent messaging for parallel waves (Hermes/Prime-style
//! subagent messaging, built as in-process library primitives).
//!
//! A [`MessageBus`] owns one bounded channel per registered child.
//! The parent (or a sibling, via the bus handle returned by
//! [`run_wave_spawned`](super::wave::run_wave_spawned)) can:
//! - `steer(label, text)` — queue a steering note to a running child.
//!   The child drains its inbox before each model round (see
//!   `wave::run_child`) and folds notes into its history as user
//!   messages, so the *next* model call sees the steer. Honest limit:
//!   steering takes effect between model rounds, not mid-stream.
//! - `broadcast(text)` — queue the same note to every registered child.
//! - `send(from, to, text)` — sibling-to-sibling message (recorded on
//!   the bus log and queued to the target's inbox).
//!
//! Every message is appended to an in-memory bus log
//! ([`MessageBus::log`]) so hosts can display a wave transcript
//! (CLI `wave` prints it). Channels are bounded: a full inbox makes
//! the send fail honestly instead of blocking the sender or growing
//! memory without bound. No network, no persistence — this is an
//! in-process bus for one wave run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::mpsc;

/// One message travelling on the bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusMessage {
    /// Sender label (`"parent"` for the wave owner, a child label for
    /// sibling messages).
    pub from: String,
    /// Target label (`"broadcast"` when sent to every child).
    pub to: String,
    /// Message text.
    pub text: String,
    /// Sequence number (monotonic per bus, assigned at send time).
    pub seq: u64,
}

/// Bounded inbox capacity per child.
pub const INBOX_CAPACITY: usize = 64;

/// Result of a bus send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusSend {
    /// Queued to the named child's inbox.
    Delivered,
    /// Queued to every registered child's inbox (count = children hit).
    Broadcast {
        /// Number of inboxes that accepted the message.
        delivered: usize,
    },
    /// Unknown target label (never registered / already finished).
    UnknownChild,
    /// Target inbox is full; the message was dropped, not queued.
    InboxFull,
    /// Channel closed (child finished and dropped its receiver).
    Closed,
    /// The bus lock is poisoned (a thread panicked while holding
    /// it). Reported as an error instead of panicking the caller.
    LockPoisoned,
}

/// Shared bus state (senders + log).
struct BusInner {
    senders: HashMap<String, mpsc::Sender<BusMessage>>,
    log: Vec<BusMessage>,
    next_seq: u64,
}

/// A messaging bus for one wave (or any long-running child set).
/// Clone-cheap handle: clones share the same underlying channels, log
/// and sequence counter.
#[derive(Clone)]
pub struct MessageBus {
    inner: Arc<Mutex<BusInner>>,
}

impl Default for MessageBus {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for MessageBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageBus")
            .field("children", &self.children())
            .finish_non_exhaustive()
    }
}

impl MessageBus {
    /// A fresh, empty bus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BusInner {
                senders: HashMap::new(),
                log: Vec::new(),
                next_seq: 0,
            })),
        }
    }

    fn lock_inner(&self) -> Result<MutexGuard<'_, BusInner>, BusSend> {
        self.inner.lock().map_err(|_| BusSend::LockPoisoned)
    }

    /// Register a child and return its inbox receiver. Registering the
    /// same label again replaces the previous sender (the old receiver
    /// then sees its channel close once the old sender drops).
    ///
    /// # Errors
    /// [`BusSend::LockPoisoned`] when the bus lock is poisoned; the
    /// child simply gets no inbox in that case (callers may substitute
    /// a detached channel, as `wave` does).
    pub fn register(
        &self,
        label: impl Into<String>,
    ) -> Result<mpsc::Receiver<BusMessage>, BusSend> {
        let label = label.into();
        let (tx, rx) = mpsc::channel(INBOX_CAPACITY);
        let mut inner = self.lock_inner()?;
        inner.senders.insert(label, tx);
        Ok(rx)
    }

    /// Remove a child's sender (called when the child finishes, so
    /// later sends report [`BusSend::UnknownChild`] instead of queuing
    /// into a dead inbox).
    ///
    /// # Errors
    /// [`BusSend::LockPoisoned`] when the bus lock is poisoned.
    pub fn unregister(&self, label: &str) -> Result<(), BusSend> {
        let mut inner = self.lock_inner()?;
        inner.senders.remove(label);
        Ok(())
    }

    /// Labels of currently registered children (insertion order is not
    /// guaranteed; sorted for stable display). Empty when the bus
    /// lock is poisoned.
    #[must_use]
    pub fn children(&self) -> Vec<String> {
        let Ok(inner) = self.lock_inner() else {
            return Vec::new();
        };
        let mut labels: Vec<String> = inner.senders.keys().cloned().collect();
        labels.sort();
        labels
    }

    /// Snapshot of every message ever sent on this bus (in send order).
    /// Empty when the bus lock is poisoned.
    #[must_use]
    pub fn log(&self) -> Vec<BusMessage> {
        match self.lock_inner() {
            Ok(inner) => inner.log.clone(),
            Err(_) => Vec::new(),
        }
    }

    fn stamp(&self, from: &str, to: &str, text: &str) -> Result<BusMessage, BusSend> {
        let mut inner = self.lock_inner()?;
        let seq = inner.next_seq;
        inner.next_seq += 1;
        Ok(BusMessage {
            from: from.to_owned(),
            to: to.to_owned(),
            text: text.to_owned(),
            seq,
        })
    }

    fn record(&self, msg: BusMessage) -> Result<(), BusSend> {
        let mut inner = self.lock_inner()?;
        inner.log.push(msg);
        Ok(())
    }

    fn sender_for(&self, label: &str) -> Result<Option<mpsc::Sender<BusMessage>>, BusSend> {
        let inner = self.lock_inner()?;
        Ok(inner.senders.get(label).cloned())
    }

    /// Send `text` from `from` to the child named `label`. Non-blocking:
    /// a full inbox reports [`BusSend::InboxFull`], a finished child
    /// reports [`BusSend::Closed`]/[`BusSend::UnknownChild`].
    pub fn send(&self, from: &str, label: &str, text: &str) -> BusSend {
        let tx = match self.sender_for(label) {
            Ok(Some(tx)) => tx,
            Ok(None) => return BusSend::UnknownChild,
            Err(e) => return e,
        };
        let msg = match self.stamp(from, label, text) {
            Ok(msg) => msg,
            Err(e) => return e,
        };
        match tx.try_send(msg.clone()) {
            Ok(()) => match self.record(msg) {
                Ok(()) => BusSend::Delivered,
                Err(e) => e,
            },
            Err(mpsc::error::TrySendError::Full(_)) => BusSend::InboxFull,
            Err(mpsc::error::TrySendError::Closed(_)) => BusSend::Closed,
        }
    }

    /// Steer one running child. Convenience wrapper over
    /// [`send`](Self::send) with sender `"parent"`.
    pub fn steer(&self, label: &str, text: &str) -> BusSend {
        self.send("parent", label, text)
    }

    /// Send `text` from `from` to every registered child. Returns how
    /// many inboxes accepted it; full/closed inboxes are skipped (the
    /// message is still logged once, as `to = "broadcast"`).
    pub fn broadcast(&self, from: &str, text: &str) -> BusSend {
        let labels = self.children();
        let mut delivered = 0usize;
        for label in &labels {
            if let Ok(Some(tx)) = self.sender_for(label)
                && tx
                    .try_send(BusMessage {
                        from: from.to_owned(),
                        to: label.clone(),
                        text: text.to_owned(),
                        seq: 0, // replaced by the stamped copy below
                    })
                    .is_ok()
            {
                delivered += 1;
            }
        }
        let msg = match self.stamp(from, "broadcast", text) {
            Ok(msg) => msg,
            Err(e) => return e,
        };
        match self.record(msg) {
            Ok(()) => BusSend::Broadcast { delivered },
            Err(e) => e,
        }
    }

    /// Drain all currently-queued messages for one child without
    /// blocking (used by the wave child loop between model rounds).
    pub fn drain_now(rx: &mut mpsc::Receiver<BusMessage>) -> Vec<BusMessage> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            out.push(msg);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn steer_reaches_the_named_child_only() {
        let bus = MessageBus::new();
        let mut rx_a = bus.register("a").expect("register a");
        let mut rx_b = bus.register("b").expect("register b");
        assert_eq!(bus.steer("a", "focus on tests"), BusSend::Delivered);
        assert_eq!(bus.steer("nope", "hi"), BusSend::UnknownChild);
        let got_a = MessageBus::drain_now(&mut rx_a);
        let got_b = MessageBus::drain_now(&mut rx_b);
        assert_eq!(got_a.len(), 1);
        assert_eq!(got_a[0].from, "parent");
        assert_eq!(got_a[0].to, "a");
        assert_eq!(got_a[0].text, "focus on tests");
        assert!(got_b.is_empty());
        let log = bus.log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].seq, 0);
    }

    #[tokio::test]
    async fn sibling_send_and_broadcast_are_logged() {
        let bus = MessageBus::new();
        let mut rx_a = bus.register("a").expect("register a");
        let mut rx_b = bus.register("b").expect("register b");
        assert_eq!(bus.send("a", "b", "found it"), BusSend::Delivered);
        match bus.broadcast("parent", "wrap up") {
            BusSend::Broadcast { delivered } => assert_eq!(delivered, 2),
            other => panic!("expected broadcast, got {other:?}"),
        }
        let got_b = MessageBus::drain_now(&mut rx_b);
        assert_eq!(got_b.len(), 2);
        assert_eq!(got_b[0].from, "a");
        assert_eq!(got_b[1].text, "wrap up");
        let got_a = MessageBus::drain_now(&mut rx_a);
        assert_eq!(got_a.len(), 1);
        assert_eq!(got_a[0].text, "wrap up");
        assert_eq!(bus.log().len(), 2);
        // Broadcast copies carry the stamped sequence of the logged
        // broadcast message only for the log entry; inbox copies keep
        // seq 0 (documented: seq identifies log order, inbox copies
        // are per-child deliveries).
        bus.unregister("a").expect("unregister a");
        assert_eq!(bus.steer("a", "late"), BusSend::UnknownChild);
    }

    #[tokio::test]
    async fn full_inbox_reports_instead_of_blocking() {
        let bus = MessageBus::new();
        let mut rx = bus.register("x").expect("register x");
        for i in 0..INBOX_CAPACITY {
            assert_eq!(bus.steer("x", &format!("m{i}")), BusSend::Delivered);
        }
        assert_eq!(bus.steer("x", "overflow"), BusSend::InboxFull);
        let drained = MessageBus::drain_now(&mut rx);
        assert_eq!(drained.len(), INBOX_CAPACITY);
        // After draining there is room again.
        assert_eq!(bus.steer("x", "fits now"), BusSend::Delivered);
    }

    #[tokio::test]
    async fn closed_receiver_reports_closed() {
        let bus = MessageBus::new();
        let rx = bus.register("gone").expect("register gone");
        drop(rx);
        assert_eq!(bus.steer("gone", "anyone?"), BusSend::Closed);
    }

    #[test]
    fn poisoned_lock_is_reported_not_panicked() {
        let bus = MessageBus::new();
        let _rx = bus.register("a").expect("register a");
        let bus2 = bus.clone();
        let poisoned = std::thread::spawn(move || {
            let _guard = bus2.inner.lock().expect("lock inside thread");
            panic!("intentional poison for test");
        })
        .join();
        assert!(poisoned.is_err(), "poisoning thread must panic");
        assert_eq!(bus.steer("a", "hi"), BusSend::LockPoisoned);
        assert_eq!(bus.broadcast("parent", "hi"), BusSend::LockPoisoned);
        assert!(matches!(bus.register("b"), Err(BusSend::LockPoisoned)));
        assert!(bus.children().is_empty());
        assert!(bus.log().is_empty());
    }
}
