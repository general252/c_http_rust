//! Pending (waiting) table entry.
//!
//! The entry is registered *before* the request is enqueued so that a
//! `send_reply` issued immediately after `poll` can never be misclassified as
//! `NOT_FOUND`. It owns the oneshot sender that wakes the HTTP handler.

use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::reply_json::ReplyData;

/// What the handler should write back to the HTTP client.
pub enum ReplyMsg {
    /// A validated reply from `chttp_send_reply`.
    Reply(ReplyData),
    /// The request was abandoned (discard or lease expiry).
    Abandoned,
    /// Three consecutive invalid replies; respond 500 `bad_reply`.
    BadReply,
    /// The library is shutting down.
    ShuttingDown,
}

pub struct PendingEntry {
    tx: Mutex<Option<oneshot::Sender<ReplyMsg>>>,
    bad_replies: AtomicUsize,
}

impl PendingEntry {
    pub fn new(tx: oneshot::Sender<ReplyMsg>) -> Self {
        Self {
            tx: Mutex::new(Some(tx)),
            bad_replies: AtomicUsize::new(0),
        }
    }

    /// Take and use the sender. Returns `false` when the handler is already
    /// gone (client disconnect / cancellation).
    pub fn send(&self, msg: ReplyMsg) -> bool {
        match self.tx.lock().take() {
            Some(tx) => tx.send(msg).is_ok(),
            None => false,
        }
    }

    /// Count one invalid `send_reply` argument set and return the new count.
    pub fn bump_bad_reply(&self) -> usize {
        self.bad_replies.fetch_add(1, Ordering::SeqCst) + 1
    }
}
