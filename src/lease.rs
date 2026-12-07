//! Lease table entry.
//!
//! A lease exists from a successful `poll` until the body has been read, the
//! request has been abandoned, the lease expired, or the request was replied
//! to. The table itself lives in [`crate::handle::Inner`].

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::lease_signal::LeaseSignal;
use crate::payload::Payload;

pub struct LeaseEntry {
    pub payload: Arc<Payload>,
    /// `false` until a `get_body` wins the compare-and-swap; guarantees that at
    /// most one concurrent reader copies the body out.
    pub consumed: AtomicBool,
    pub signal: Arc<LeaseSignal>,
    /// `min(poll_time + lease_timeout_ms, request_deadline)`.
    pub deadline: Instant,
}

impl LeaseEntry {
    pub fn is_expired(&self, now: Instant) -> bool {
        self.deadline <= now
    }
}

/// Once-per-second housekeeping.
///
/// The handler itself wakes up when the lease expires and writes the 503; this
/// task only removes leftovers (for example when the handler already finished)
/// and prunes stale bookkeeping. It never wakes anybody for timeout purposes.
pub async fn janitor(inner: Arc<crate::handle::Inner>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;
        if inner.is_closing() {
            break;
        }
        let now = Instant::now();

        let expired: Vec<String> = inner
            .leases
            .iter()
            .filter(|entry| entry.is_expired(now))
            .map(|entry| entry.key().clone())
            .collect();
        for id in expired {
            if let Some((_, entry)) = inner.leases.remove(&id) {
                entry.signal.set_consumed();
                inner.record_reason(&id, crate::error::Reason::LeaseExpired);
                if let Some((_, pending)) = inner.pending.remove(&id) {
                    pending.send(crate::pending::ReplyMsg::Abandoned);
                }
                inner.ids.remove(&id);
            }
        }

        // Reasons are only needed briefly after a request reaches a terminal
        // state; keep them for a minute so late FFI calls can still be told why.
        let stale: Vec<String> = inner
            .reasons
            .iter()
            .filter(|record| now.duration_since(record.at) > Duration::from_secs(60))
            .map(|record| record.key().clone())
            .collect();
        for id in stale {
            inner.reasons.remove(&id);
        }

        // Safety net for ids that leaked due to an interrupted request.
        let leaked: Vec<String> = inner
            .ids
            .iter()
            .filter(|entry| now.duration_since(*entry.value()) > Duration::from_secs(300))
            .map(|entry| entry.key().clone())
            .filter(|id| !inner.leases.contains_key(id) && !inner.pending.contains_key(id))
            .collect();
        for id in leaked {
            inner.ids.remove(&id);
        }
    }
}
