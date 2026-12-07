//! Opaque handle and all shared runtime state.
//!
//! `Inner` is kept behind an `Arc`; every exported function enters through a
//! read gate while `chttp_free` takes the write gate after setting the closing
//! flag. Setting the flag first is what lets a blocked `poll` wake up and
//! release its read lock within 50 ms, avoiding a deadlock with `free`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Runtime;
use tokio::sync::{Semaphore, watch};

use crate::error::{CHTTP_NF_NOT_POLLED, Reason};
use crate::ffi::config_json::Config;
use crate::lease::LeaseEntry;
use crate::pending::PendingEntry;
use crate::queue::QueuedRequest;
use crate::server::route::Routes;

/// Why an id is no longer known, kept briefly for `out_notfound_reason`.
pub struct ReasonRecord {
    pub reason: Reason,
    pub at: Instant,
}

/// All state shared by the FFI entry points and the HTTP server.
pub struct Inner {
    pub config: Config,
    /// Textual local address, used by `chttp_local_addr`.
    pub local_addr: String,
    pub routes: Routes,
    pub queue_tx: Sender<QueuedRequest>,
    pub queue_rx: Receiver<QueuedRequest>,
    /// id -> lease, from a successful poll until the body is read / dropped.
    pub leases: DashMap<String, LeaseEntry>,
    /// id -> waiting handler, from handler registration until the reply.
    pub pending: DashMap<String, PendingEntry>,
    /// In-flight id set used to keep normalized ids unique.
    pub ids: DashMap<String, Instant>,
    /// Short-lived terminal state, for precise NOT_FOUND reasons.
    pub reasons: DashMap<String, ReasonRecord>,
    /// `max_inflight` back-pressure; a permit lives until the response body has
    /// been written (or the connection closed).
    pub sem: Arc<Semaphore>,
    pub(crate) closing: AtomicBool,
    /// Read gate for every FFI call, write gate for `free`.
    pub gate: RwLock<()>,
    /// Broadcast: `true` starts the shutdown sequence for accept loop and
    /// handlers.
    pub shutdown_tx: watch::Sender<bool>,
    /// The tokio runtime, taken out by `chttp_free`.
    pub rt: Mutex<Option<Runtime>>,
}

impl Inner {
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub fn begin_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn record_reason(&self, id: &str, reason: Reason) {
        self.reasons.insert(
            id.to_string(),
            ReasonRecord {
                reason,
                at: Instant::now(),
            },
        );
    }

    pub fn record_reason_if_absent(&self, id: &str, reason: Reason) {
        self.reasons.entry(id.to_string()).or_insert(ReasonRecord {
            reason,
            at: Instant::now(),
        });
    }

    /// Reason code to report for an id that is no longer in the lease table.
    pub fn not_found_reason(&self, id: &str) -> i32 {
        self.reasons
            .get(id)
            .map(|r| r.reason.code())
            .unwrap_or(CHTTP_NF_NOT_POLLED)
    }

    /// Move a request to a terminal state: drop lease and pending entry, keep
    /// the reason for a short while, release the id for reuse.
    pub fn finalize(&self, id: &str, reason: Reason) {
        self.leases.remove(id);
        self.pending.remove(id);
        self.record_reason(id, reason);
        self.ids.remove(id);
    }
}

/// Opaque handle type exposed to C (`typedef struct chttp_handle`).
#[repr(C)]
#[allow(non_camel_case_types)]
pub struct chttp_handle {
    pub inner: Arc<Inner>,
}
