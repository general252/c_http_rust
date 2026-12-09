//! 跨线程请求队列。
//!
//! 使用有界 `crossbeam-channel`，因为 HTTP 处理器必须无阻塞地入队
//! （在异步上下文中安全），而 C 侧需要带超时的阻塞接收。
//! `tokio::mpsc` 两者都不支持。

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};

use crate::lease_signal::LeaseSignal;
use crate::payload::Payload;

/// 已完整解析、等待 `chttp_poll_request` 取走的请求。
pub struct QueuedRequest {
    pub id: String,
    pub payload: Arc<Payload>,
    /// 当租约截止时间被设置或租约被提前消耗时
    /// 唤醒处理器。
    pub signal: Arc<LeaseSignal>,
}

pub fn channel(capacity: usize) -> (Sender<QueuedRequest>, Receiver<QueuedRequest>) {
    crossbeam_channel::bounded(capacity.max(1))
}
