//! C 侧与等待中的 HTTP 处理器之间的租约信号通知。
//!
//! 处理器会在 `rx`、总超时和租约截止时间之间进行竞速。这里没有使用裸 `Notify`，
//! 而是使用 `watch` 通道：它会保留最新状态，因此由 `poll` / `get_body`
//! 写入的截止时间（或提前发出的 "consumed" 通知）永远不会丢失，
//! 即使处理器随后才订阅。

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::watch;

/// 由 C 侧发布的租约状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// 请求已入队，尚未存在租约。
    Pending,
    /// 租约在 `poll` 时创建；如果没有其他情况先发生，
    /// 处理器必须在截止时间放弃该请求。
    Deadline(Instant),
    /// 租约已被 `get_body` 消耗，因此只剩下总超时限制。
    Consumed,
}

/// 由 `poll`、`get_body` 和 `discard` 使用的共享句柄。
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

/// 在租约到期时完成。一旦租约被消耗，该 future 将永远不会完成
/// （此时请求仅受总超时限制）。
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
