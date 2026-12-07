//! Cross-thread request queue.
//!
//! A bounded `crossbeam-channel` is used because the HTTP handler must enqueue
//! without blocking (safe from an async context) while the C side needs a
//! blocking receive with a timeout. `tokio::mpsc` supports neither.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};

use crate::lease_signal::LeaseSignal;
use crate::payload::Payload;

/// A fully parsed request waiting to be picked up by `chttp_poll_request`.
pub struct QueuedRequest {
    pub id: String,
    pub payload: Arc<Payload>,
    /// Wakes the handler when the lease deadline is set or the lease is
    /// consumed early.
    pub signal: Arc<LeaseSignal>,
}

pub fn channel(capacity: usize) -> (Sender<QueuedRequest>, Receiver<QueuedRequest>) {
    crossbeam_channel::bounded(capacity.max(1))
}
