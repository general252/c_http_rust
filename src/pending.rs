//! `pending`（等待）表条目。
//!
//! 该条目在请求入队*之前*注册，这样紧随 `poll` 之后发出的 `send_reply`
//! 永远不会被误判为 `NOT_FOUND`。
//! 它持有唤醒 HTTP 处理器的 oneshot 发送端。

use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::reply_json::ReplyData;

/// 处理器应写回 HTTP 客户端的内容。
pub enum ReplyMsg {
    /// 来自 `chttp_send_reply` 的已验证回复。
    Reply(ReplyData),
    /// 请求已被放弃（`discard` 或租约到期）。
    Abandoned,
    /// 连续三次无效回复；返回 500 `bad_reply`。
    BadReply,
    /// 库正在关闭。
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

    /// 取出并使用发送端。当处理器已经消失（客户端断开/取消）时
    /// 返回 `false`。
    pub fn send(&self, msg: ReplyMsg) -> bool {
        match self.tx.lock().take() {
            Some(tx) => tx.send(msg).is_ok(),
            None => false,
        }
    }

    /// 记录一组无效的 `send_reply` 参数并返回新的计数。
    pub fn bump_bad_reply(&self) -> usize {
        self.bad_replies.fetch_add(1, Ordering::SeqCst) + 1
    }
}
