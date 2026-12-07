//! Lease signalling between the C side and the waiting HTTP handler.
//!
//! The handler races `rx`, the total timeout and the lease deadline. Instead of
//! a bare `Notify`, a `watch` channel is used: it keeps the latest state, so a
//! deadline (or an early "consumed" notification) written by `poll` /
//! `get_body` is never lost, even if the handler subscribes afterwards.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::watch;

/// Lease state published by the C-facing side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// Request is queued, no lease exists yet.
    Pending,
    /// Lease was created at `poll`; the handler must abandon the request at the
    /// deadline if nothing else happens first.
    Deadline(Instant),
    /// Lease was consumed by `get_body`, so only the total timeout remains.
    Consumed,
}

/// Shared handle used by `poll`, `get_body` and `discard`.
pub struct LeaseSignal {
    tx: watch::Sender<LeaseState>,
}

impl LeaseSignal {
    pub fn new() -> Arc<Self> {
        let (tx, _rx) = watch::channel(LeaseState::Pending);
        Arc::new(Self { tx })
    }

    pub fn subscribe(&self) -> watch::Receiver<LeaseState> {
        self.tx.subscribe()
    }

    pub fn set_deadline(&self, at: Instant) {
        let _ = self.tx.send(LeaseState::Deadline(at));
    }

    pub fn set_consumed(&self) {
        let _ = self.tx.send(LeaseState::Consumed);
    }
}

/// Resolve when the lease expires. Once the lease has been consumed this future
/// never resolves (the request is then bounded by the total timeout only).
pub async fn wait_expiry(mut rx: watch::Receiver<LeaseState>) {
    loop {
        let state = *rx.borrow_and_update();
        match state {
            LeaseState::Consumed => std::future::pending::<()>().await,
            LeaseState::Pending => {
                if rx.changed().await.is_err() {
                    std::future::pending().await
                }
            }
            LeaseState::Deadline(at) => {
                if at <= Instant::now() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(at.into()) => return,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            std::future::pending::<()>().await
                        }
                    }
                }
            }
        }
    }
}
