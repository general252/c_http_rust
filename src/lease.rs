//! 租约表条目。
//!
//! 租约从 `poll` 成功开始存在，直到 `body` 被读取、请求被放弃、
//! 租约过期或请求已回复为止。
//! 表本身位于 [`crate::handle::Inner`] 中。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::lease_signal::LeaseSignal;
use crate::payload::Payload;

pub struct LeaseEntry {
    pub payload: Arc<Payload>,
    /// 在 `get_body` 的比较并交换成功之前为 `false`；保证至多一个并发读取者
    /// 复制 `body`。
    pub consumed: AtomicBool,
    pub signal: Arc<LeaseSignal>,
    /// 截止时间：`min(poll_time + lease_timeout_ms, request_deadline)`。
    pub deadline: Instant,
}

impl LeaseEntry {
    pub fn is_expired(&self, now: Instant) -> bool {
        self.deadline <= now
    }
}

/// 每秒一次的清理维护。
///
/// 处理器自身会在租约到期时唤醒并写入 503；本任务只清理遗留项
/// （例如处理器已经结束的情况）并修剪过期的簿记。
/// 它不会为了超时而唤醒任何人。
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

        // 请求进入终止状态后，原因只需短暂保留；保留一分钟，
        // 以便迟到的 FFI 调用仍能获知原因。
        let stale: Vec<String> = inner
            .reasons
            .iter()
            .filter(|record| now.duration_since(record.at) > Duration::from_secs(60))
            .map(|record| record.key().clone())
            .collect();
        for id in stale {
            inner.reasons.remove(&id);
        }

        // 针对因请求中断而泄漏的 id 的安全网。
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
