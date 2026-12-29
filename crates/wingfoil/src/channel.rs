//! The channel layer: cross-thread / cross-process value transport with a
//! typed [`Message`] envelope, ported onto the Op model (Phase 3).
//!
//! A channel is opened with [`channel`](crate::fluent::SourceOps::channel),
//! which returns a source [`Stream`](crate::fluent::Stream) plus a clonable
//! [`ChannelSender`]. The sender is moved to another thread (or async task);
//! each `send` wakes the realtime kernel, so the graph ticks on arrival —
//! the same waker mechanism as an external source, but carrying the richer
//! envelope so producers can also signal end-of-stream and, crucially,
//! **propagate an error**: a [`Message::Error`] makes the receiver's next
//! cycle fail, aborting the run with context (this is why the channel layer
//! needed fallible `cycle` from Phase 0.1 first).
//!
//! Channels run in **both** modes: realtime (each `send` wakes the kernel, and
//! a cycle emits a [`Burst`](crate::Burst) of every value that arrived since
//! the last one) and historical (timestamped [`send_at`](ChannelSender::send_at)
//! values are collected and replayed deterministically at their graph
//! timestamps, same-instant values grouped into one burst). Delivery is a
//! **burst** — every value, grouped by instant — never latest-wins and never
//! dropped; the busy-poll `poll` source is the lossless *one-value-per-cycle*
//! alternative.

use std::sync::Arc;

use wingfoil::NanoTime;

/// The wire envelope carried between a [`ChannelSender`] and its paired
/// receiver source. This is the **in-process** envelope and carries no wire
/// framing of its own: each cross-process adapter owns its serialization (zmq
/// encodes its own byte-compatible `WireMessage`; kafka moves raw payloads).
#[derive(Debug)]
pub enum Message<T> {
    /// A value with no explicit timestamp: in realtime it ticks on arrival; in
    /// a historical replay it is delivered at the run's `start_time` (not "the
    /// current time"). Use [`ValueAt`](Message::ValueAt) to stamp an explicit
    /// replay time.
    Value(T),
    /// A value stamped with an explicit time: in a historical run it is
    /// replayed deterministically at `time` (same-instant values grouped into
    /// one burst); in realtime the timestamp is ignored and it behaves as
    /// [`Message::Value`], ticking on arrival.
    ValueAt(T, NanoTime),
    /// A progress marker carrying no value — lets a receiving graph advance
    /// even when this channel ticks less often than its other inputs.
    Checkpoint(NanoTime),
    /// No more messages will be sent; the receiver may shut down cleanly.
    EndOfStream,
    /// An error to propagate into the receiving graph: the receiver's next
    /// cycle returns it, aborting the run with context.
    Error(Arc<anyhow::Error>),
}

impl<T: Clone> Clone for Message<T> {
    fn clone(&self) -> Self {
        match self {
            Message::Value(v) => Message::Value(v.clone()),
            Message::ValueAt(v, t) => Message::ValueAt(v.clone(), *t),
            Message::Checkpoint(t) => Message::Checkpoint(*t),
            Message::EndOfStream => Message::EndOfStream,
            Message::Error(e) => Message::Error(e.clone()),
        }
    }
}

impl<T: PartialEq> PartialEq for Message<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Message::Value(a), Message::Value(b)) => a == b,
            (Message::ValueAt(a, ta), Message::ValueAt(b, tb)) => a == b && ta == tb,
            (Message::Checkpoint(a), Message::Checkpoint(b)) => a == b,
            (Message::EndOfStream, Message::EndOfStream) => true,
            // Errors never compare equal (matching the legacy envelope).
            _ => false,
        }
    }
}

/// The sending half of a channel — either the unbounded `mpsc::Sender` or the
/// bounded `mpsc::SyncSender`. Both have an infallible-until-disconnected `send`;
/// the bounded one **blocks** when the buffer is full (that block *is* the
/// back-pressure). Kept private; callers see only [`ChannelSender`].
pub(crate) enum Tx<T> {
    Unbounded(std::sync::mpsc::Sender<Message<T>>),
    Bounded(std::sync::mpsc::SyncSender<Message<T>>),
}

impl<T> Clone for Tx<T> {
    fn clone(&self) -> Self {
        match self {
            Tx::Unbounded(s) => Tx::Unbounded(s.clone()),
            Tx::Bounded(s) => Tx::Bounded(s.clone()),
        }
    }
}

impl<T> Tx<T> {
    fn send(&self, message: Message<T>) -> bool {
        match self {
            Tx::Unbounded(s) => s.send(message).is_ok(),
            // Blocks here when the buffer is full — the graph-facing sink or the
            // producer thread waits until the consuming graph drains.
            Tx::Bounded(s) => s.send(message).is_ok(),
        }
    }
}

/// The write end of a [`channel`](crate::fluent::SourceOps::channel).
/// Clone-able and `Send`, so it can be moved to any thread or async task.
/// Every method wakes the paired receiver's kernel.
pub struct ChannelSender<T> {
    tx: Tx<T>,
    waker: wingfoil::KernelWaker,
    index: usize,
}

impl<T> Clone for ChannelSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            waker: self.waker.clone(),
            index: self.index,
        }
    }
}

impl<T> ChannelSender<T> {
    pub(crate) fn new(tx: Tx<T>, waker: wingfoil::KernelWaker, index: usize) -> Self {
        Self { tx, waker, index }
    }

    fn deliver(&self, message: Message<T>) -> bool {
        self.tx.send(message) && self.waker.wake(self.index)
    }

    /// Send a value (realtime) or a value at the current time (historical).
    /// Returns false once the receiver is gone.
    pub fn send(&self, value: T) -> bool {
        self.deliver(Message::Value(value))
    }

    /// Send a value stamped with an explicit graph time. In a **historical**
    /// run the receiver replays it deterministically at `time` on the graph
    /// clock (the timestamped `(NanoTime, T)` shape of legacy
    /// `produce_async`); in realtime the timestamp is ignored. Producers
    /// driving a historical replay send timestamped values, then [`close`](Self::close).
    pub fn send_at(&self, value: T, time: NanoTime) -> bool {
        self.deliver(Message::ValueAt(value, time))
    }

    /// Propagate an error into the receiving graph: the receiver's next cycle
    /// fails, aborting the run.
    pub fn send_error(&self, error: anyhow::Error) -> bool {
        self.deliver(Message::Error(Arc::new(error)))
    }

    /// [`send_error`](Self::send_error) that does not wait on a full buffer
    /// once `give_up` is set: for a report made as the receiving run may be
    /// winding down, having stopped reading, with whoever sets `give_up` about
    /// to wait on this thread. Returns whether the error was delivered.
    pub(crate) fn send_error_unless(
        &self,
        error: anyhow::Error,
        give_up: &std::sync::atomic::AtomicBool,
    ) -> bool {
        use std::sync::mpsc::TrySendError;
        let Tx::Bounded(tx) = &self.tx else {
            return self.send_error(error);
        };
        let mut message = Message::Error(Arc::new(error));
        loop {
            match tx.try_send(message) {
                Ok(()) => return self.waker.wake(self.index),
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => message = back,
            }
            if give_up.load(std::sync::atomic::Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A progress marker with no value.
    pub fn checkpoint(&self, time: NanoTime) -> bool {
        self.deliver(Message::Checkpoint(time))
    }

    /// Signal end-of-stream: no more values will be sent.
    pub fn close(&self) -> bool {
        self.deliver(Message::EndOfStream)
    }
}
