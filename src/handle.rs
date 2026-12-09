//! 不透明的 `handle` 及所有共享运行时状态。
//!
//! `Inner` 保存在 `Arc` 之后；每个导出函数都会通过读门进入，
//! 而 `chttp_free` 会在设置关闭标志后获取写门。
//! 先设置标志才能让被阻塞的 `poll` 唤醒并在 50 ms 内释放读锁，
//! 从而避免与 `free` 死锁。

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

/// id 不再被识别的原因，会短暂保留以供 `out_notfound_reason` 使用。
pub struct ReasonRecord {
    pub reason: Reason,
    pub at: Instant,
}

/// 由 FFI 入口点和 HTTP 服务器共享的所有状态。
pub struct Inner {
    pub config: Config,
    /// 文本形式的本地地址，供 `chttp_local_addr` 使用。
    pub local_addr: String,
    pub routes: Routes,
    pub queue_tx: Sender<QueuedRequest>,
    pub queue_rx: Receiver<QueuedRequest>,
    /// id -> 租约，从 `poll` 成功直到 `body` 被读取/丢弃。
    pub leases: DashMap<String, LeaseEntry>,
    /// id -> 等待中的处理器，从处理器注册直到回复为止。
    pub pending: DashMap<String, PendingEntry>,
    /// 在途 id 集合，用于保证规范化 id 的唯一性。
    pub ids: DashMap<String, Instant>,
    /// 短寿命的终止状态，用于提供精确的 `NOT_FOUND` 原因。
    pub reasons: DashMap<String, ReasonRecord>,
    /// `max_inflight` 背压；许可会一直持有，直到响应 `body` 写入完毕
    /// （或连接已关闭）。
    pub sem: Arc<Semaphore>,
    pub(crate) closing: AtomicBool,
    /// 每次 FFI 调用的读门，`free` 的写门。
    pub gate: RwLock<()>,
    /// 广播：`true` 会为 accept 循环和处理器
    /// 启动关闭序列。
    pub shutdown_tx: watch::Sender<bool>,
    /// tokio 运行时，由 `chttp_free` 取出。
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

    /// 对已不在租约表中的 id 应报告的原因码。
    pub fn not_found_reason(&self, id: &str) -> i32 {
        self.reasons
            .get(id)
            .map(|r| r.reason.code())
            .unwrap_or(CHTTP_NF_NOT_POLLED)
    }

    /// 将请求移至终止状态：丢弃租约和 `pending` 条目，短时间保留原因，
    /// 释放 id 以供复用。
    pub fn finalize(&self, id: &str, reason: Reason) {
        self.leases.remove(id);
        self.pending.remove(id);
        self.record_reason(id, reason);
        self.ids.remove(id);
    }
}

/// 暴露给 C 的不透明 handle 类型（`typedef struct chttp_handle`）。
#[repr(C)]
#[allow(non_camel_case_types)]
pub struct chttp_handle {
    pub inner: Arc<Inner>,
}
