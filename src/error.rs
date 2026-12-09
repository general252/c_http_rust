//! C ABI 状态码、`NOT_FOUND` 的详细原因及其映射。

/// 成功。
pub const CHTTP_OK: i32 = 0;
/// 空指针、非法长度、无效 JSON 或类型/范围错误的字段。
pub const CHTTP_ERR_INVALID_ARG: i32 = -1;
/// 绑定或运行时创建失败。
pub const CHTTP_ERR_INIT_FAILED: i32 = -2;
/// 未知/已消耗/已过期/已断开连接的请求 id。
pub const CHTTP_ERR_NOT_FOUND: i32 = -3;
/// `handle` 正在关闭或已经关闭。
pub const CHTTP_ERR_SHUTDOWN: i32 = -4;
/// 在 FFI 边界捕获到了 Rust panic。
pub const CHTTP_ERR_PANIC: i32 = -5;
/// 未分类的库内部错误。
#[allow(dead_code)] // 属于 ABI 的一部分，即使当前实现永远不会发出该错误
pub const CHTTP_ERR_INTERNAL: i32 = -6;
/// `poll` 超时，未获得请求。
pub const CHTTP_ERR_TIMEOUT: i32 = -7;
/// 输出缓冲区过小，所需大小已写入 out 参数。
pub const CHTTP_ERR_BUFFER_TOO_SMALL: i32 = -8;

/// `NOT_FOUND` 原因：未知。
#[allow(dead_code)] // 属于 ABI 的一部分，即使当前实现永远不会发出该错误
pub const CHTTP_NF_UNKNOWN: i32 = 0;
/// `NOT_FOUND` 原因：该 id 从未由 `poll` 交付。
pub const CHTTP_NF_NOT_POLLED: i32 = 1;
/// `NOT_FOUND` 原因：租约已被消耗（`get_body` / `discard`）。
pub const CHTTP_NF_CONSUMED: i32 = 2;
/// `NOT_FOUND` 原因：`pending` 条目已被消耗（`send_reply` / `discard`）。
pub const CHTTP_NF_FINALIZED: i32 = 3;
/// `NOT_FOUND` 原因：租约在 `get_body` 之前已过期。
pub const CHTTP_NF_LEASE_EXPIRED: i32 = 4;
/// `NOT_FOUND` 原因：整个请求已超时。
pub const CHTTP_NF_REQUEST_TIMEOUT: i32 = 5;
/// `NOT_FOUND` 原因：HTTP 客户端已断开。
pub const CHTTP_NF_CLIENT_GONE: i32 = 6;

/// 请求的终止状态，会短暂保留，以便事后发出的 FFI 调用能够报告精确的
/// `NOT_FOUND` 原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NotPolled,
    Consumed,
    Finalized,
    LeaseExpired,
    RequestTimeout,
    ClientGone,
}

impl Reason {
    /// 映射到写入 `out_notfound_reason` 的 `CHTTP_NF_*` 值。
    pub fn code(self) -> i32 {
        match self {
            Reason::NotPolled => CHTTP_NF_NOT_POLLED,
            Reason::Consumed => CHTTP_NF_CONSUMED,
            Reason::Finalized => CHTTP_NF_FINALIZED,
            Reason::LeaseExpired => CHTTP_NF_LEASE_EXPIRED,
            Reason::RequestTimeout => CHTTP_NF_REQUEST_TIMEOUT,
            Reason::ClientGone => CHTTP_NF_CLIENT_GONE,
        }
    }
}
