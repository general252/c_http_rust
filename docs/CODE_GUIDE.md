# chttp 代码结构与核心逻辑解读

> 面向希望理解实现细节的开发者。建议先用 `docs/READING_GUIDE.md` 规划通读顺序，再按本文深入细节；配合 `docs/DESIGN.md`（接口规范与调用契约）阅读：规范回答“对外承诺什么”，本文回答“代码如何兑现”。

---

## 1. 整体功能与用途

`chttp` 是一个用 Rust 实现、供 C 语言调用的**HTTP 请求代理库**。Rust 侧（`axum` + `hyper` + `tokio`）负责监听端口、接收并完整解析 HTTP/1.1 请求；C 侧通过一组阻塞式 C ABI 函数（`poll` / `get_meta` / `get_body` / `send_reply` / `discard`）以轮询方式取走请求、读取元信息与原始 body，并写回响应。C 侧无需提供事件循环，也无需跨 FFI 转移内存所有权。

关键定位：

- **边界**：仅明文 HTTP/1.1；不做路由分发策略（仅按 `route_patterns` 提取路径参数），不做鉴权/限流，不做 body 流式转发。
- **数据面**：body 以原始字节直写调用方缓冲区，不经过 JSON/base64 转码；元信息以 JSON 形式输出，含 `raw`（线上原始形态）与 `parsed`（规范化结果）两层。
- **并发模型**：单进程多实例，每实例独立 runtime、队列、租约表与等待表；C 侧可多线程并发 poll/get/reply。

技术栈（`Cargo.toml`）：`axum 0.8`、`hyper 1`（http1 + server）、`tokio`（multi-thread runtime）、`tokio-tungstenite`、`tokio-util`(compat)、`yamux`、`futures-util`、`futures-channel`、`crossbeam-channel`（有界 MPMC）、`dashmap`（并发表）、`matchit`（路由匹配）、`serde_json`、`base64`、`bytes`、`parking_lot`、`uuid`、`tracing`、`form_urlencoded`、`tower`、`http-body-util`。产物包含 `cdylib` / `staticlib` / `rlib` 三种 crate 类型，必须保持 `panic = "unwind"`。

---

## 2. 模块地图

| 层 | 文件 | 职责 |
|---|---|---|
| ABI 导出 | `src/lib.rs` | 8 个 `extern "C"` 导出函数；统一用 `guarded`（`catch_unwind`）包裹整个函数体，panic 转 `CHTTP_ERR_PANIC`，避免 Rust 1.81+ panic 逃逸导致宿主进程 abort |
| ABI 导出 | `src/ffi/{init,poll,meta,body,discard,reply}.rs` | 每个导出函数对应的实现，负责参数校验、取读写门闸、操作内部状态、回填出参 |
| ABI 工具 | `src/ffi/check.rs` | C 字符串借用（`bytes` / `text`）、探长判定、`write_cstr`（NUL 结尾写入 + 所需长度回填） |
| ABI 工具 | `src/ffi/config_json.rs` | `Config` 结构、配置 JSON 解析与范围校验、`route_patterns` 语法预检 |
| ABI 工具 | `src/ffi/mod.rs` | `not_found` / `not_found_code`：按 `reasons` 表回填 `out_notfound_reason` |
| 状态中心 | `src/handle.rs` | `Inner`（所有共享状态）与不透明句柄 `chttp_handle`；读写门闸、关闭标志、终态原因记录、`finalize` |
| 数据模型 | `src/payload.rs` | `RawParts` / `ParsedParts` / `Payload`；`meta_json` 的 `OnceLock` 惰性缓存 |
| 数据模型 | `src/error.rs` | 所有返回码常量、`NOT_FOUND` 原因码、`Reason` 枚举及其映射 |
| 队列 | `src/queue.rs` | `QueuedRequest` 与有界 `crossbeam-channel` 的创建 |
| 租约 | `src/lease.rs` | `LeaseEntry`（payload + CAS 消费位 + 信号 + deadline）与 1 秒粒度兜底清理 `janitor` |
| 租约信号 | `src/lease_signal.rs` | `LeaseSignal`（基于 `watch`）与 `wait_expiry`：把租约 deadline / 提前消费事件送给 handler |
| 等待表 | `src/pending.rs` | `PendingEntry`（`oneshot::Sender` + 非法回复计数）与 `ReplyMsg` 四种终态消息 |
| 序列化 | `src/json.rs` | 元信息 JSON 的组装（顶层 + `raw` + `parsed`），body 不入 JSON |
| 序列化 | `src/reply_json.rs` | 回复 JSON 的解析与校验 → `ReplyData`（status / headers / body） |
| HTTP 层 | `src/server/mod.rs` | accept 循环、每连接封装（`TeeStream` 记录原始头 + 写出超时）、`ConnService` 适配 axum、shutdown 广播 |
| HTTP 层 | `src/server/handler.rs` | 请求主流程：读取 body、构建 raw/parsed、匹配路由、生成 id、注册等待项、入队、`select!` 等待、写回响应、清理 |
| HTTP 层 | `src/server/head.rs` | `HeadRecorder`：按 TCP 读取字节逐字记录请求头；`parse_head` 拆出请求行与头行 |
| HTTP 层 | `src/server/ids.rs` | `request_id` 规范化：复用合法 `X-Request-Id`、去重加后缀、UUIDv4 兜底，长度恒 ≤ 63 |
| HTTP 层 | `src/server/query.rs` | query string 解析：百分号与 `+` 解码，值恒为数组，重复键累积 |
| HTTP 层 | `src/server/route.rs` | `route_patterns` 编译为 `matchit::Router`、路径参数提取与百分号解码（不把 `+` 当空格） |
| 隧道层 | `src/tunnel/mod.rs` | 后台启停、退避重连、`yamux::Connection(Mode::Client)` 的 accept 循环与 stream 任务管理 |
| 隧道层 | `src/tunnel/ws_transport.rs` | WebSocket Binary 帧与 `AsyncRead/AsyncWrite` 字节流互转；Ping/Pong/Close；出站分片 |
| 隧道层 | `src/tunnel/connect_line.rs` | `CONNECT tcp://host:port\r\n` 首行严格校验 |
| 隧道层 | `src/tunnel/forward.rs` | 单 stream 的 TCP 建连、port 0 本地路由、余量转发与双向 copy |

---

## 3. 核心数据结构

### 3.1 `Inner`（`src/handle.rs`）

所有 FFI 入口与 HTTP server 共享的状态容器，由 `Arc<Inner>` 持有，`chttp_handle` 只是它的不透明外壳：

| 字段 | 含义 |
|---|---|
| `config` / `local_addr` / `routes` | 配置、实际监听地址、编译后的路由表 |
| `queue_tx` / `queue_rx` | 有界 MPMC 队列的两端：handler 用 `try_send`，C 侧用 `recv_timeout` |
| `leases: DashMap<String, LeaseEntry>` | 租约表：`poll` 成功时创建，`get_body` / `discard` / 超时 / 回复时删除 |
| `pending: DashMap<String, PendingEntry>` | 等待表：handler 入队前注册，持有唤醒 handler 的 `oneshot::Sender` |
| `ids: DashMap<String, Instant>` | 在途 id 集合，用于 id 去重与泄漏兜底 |
| `reasons: DashMap<String, ReasonRecord>` | 终态原因的短期留存（janitor 每 60 秒清理过期项），用于精确回填 `NOT_FOUND` 原因 |
| `sem: Arc<Semaphore>` | `max_inflight` 背压；令牌由 `PermitBody` 持有直到响应体写出完成或连接关闭 |
| `closing: AtomicBool` | 关闭标志。先置位再取写锁，使阻塞中的 `poll` 能在 50 ms 内感知并释放读锁，避免与 `free` 死锁 |
| `gate: RwLock<()>` | 读写门闸：每个 FFI 调用取读锁，`free` 取写锁 |
| `shutdown_tx: watch::Sender<bool>` | 向 accept 循环与所有 handler 广播关闭信号 |
| `rt: Mutex<Option<Runtime>>` | tokio runtime，`free` 时取出并关闭 |

`finalize(id, reason)` 是统一的终结操作：删除租约与等待项、记录终态原因、释放 id。

### 3.2 `Payload` 与两层元信息（`src/payload.rs`）

- `RawParts`：线上原始形态——请求行、方法 token、request-target、版本 token、`header_lines`。头行保留大小写、顺序、重复项与值中空白，不含 CRLF。由 `HeadRecorder` 逐字捕获（hyper 会把头名小写化，故必须旁路记录原始字节）。
- `ParsedParts`：规范化结果——大写方法、scheme（固定 `http`）、authority、`uri`、原始未解码 `path`、`query_string`、`query`、命中的模式文本与 `path_params`、版本、对端地址、按小写名分组且值恒为数组的 `headers`、`body_len`。
- `Payload`：`id` + 两层元信息 + `body: Bytes` + 总超时 `deadline` + `meta_cache: OnceLock<String>`。元信息 JSON 在首次 `get_meta` 时惰性序列化一次，探长与实取复用同一结果。

### 3.3 租约、信号与等待项

- `LeaseEntry`（`src/lease.rs`）：`payload: Arc<Payload>`、`consumed: AtomicBool`（并发 `get_body` 只能有一个 CAS 成功）、`signal`、`deadline = min(poll_time + lease_timeout, request_deadline)`。
- `LeaseSignal`（`src/lease_signal.rs`）：基于 `tokio::sync::watch`，状态为 `Pending` / `Deadline(Instant)` / `Consumed`。用 `watch` 而非裸 `Notify` 是关键——它保留最新状态，即使 handler 晚订阅也不会丢失 `poll` 写入的 deadline 或 `get_body` 写入的“已消费”。`wait_expiry` 在 `Deadline` 状态上 `sleep_until`，收到状态变更则重评；`Consumed` 后永久 pending（只受总超时约束）。
- `PendingEntry`（`src/pending.rs`）：`Mutex<Option<oneshot::Sender<ReplyMsg>>>` + `bad_replies: AtomicUsize`。`send()` 取走发送端（拿不到说明 handler 已消失，即客户端断开）；`bump_bad_reply()` 实现“连续 3 次非法回复终结请求”。
- `ReplyMsg`：`Reply(ReplyData)` / `Abandoned` / `BadReply` / `ShuttingDown`，决定 handler 写出什么 HTTP 响应。

---

## 4. 关键流程与数据流向

### 4.1 请求状态机

```text
handler（Rust）
  解析 head/body → 匹配路由 → 生成 id
    ├─ 获取 max_inflight 令牌失败 ─────────────→ 503 queue_full
    ├─ 注册 pending（必须早于入队）
    └─ try_send 入队 ──→ QUEUED
                          │
                     poll 成功 ──→ LEASED（写租约表 + set_deadline）
                          │            ├─ get_meta ──→ 幂等，仍 LEASED
                          │            ├─ get_body ──→ FETCHED（CAS 消费租约）
                          │            ├─ discard ──→ 503 request_abandoned
                          │            └─ 租约到期 ──→ 503 request_abandoned
                          │
              send_reply / discard / 总超时 / 客户端断开 / 关闭 ──→ 终态
```

三个表用同一个 `request_id` 关联但生命周期独立：队列项 = 尚未被取走；租约项 = 已交付但 body 未读；等待项 = HTTP 响应通道（覆盖 `[入队, 响应写出]`）。这种拆分使 C 侧处理很久也不会阻塞队列，同时等待项按总超时自行释放。

### 4.2 初始化（`chttp_init` → `src/ffi/init.rs`）

1. 校验 `out_handle` / `config_json` 非空，先把 `*out_handle` 置 `NULL`。
2. `config_json::parse`：长度 ≤ 2 MiB、无原始 NUL、UTF-8、根为对象、`listen_addr` 必填且可解析；数值字段必须是 JSON 整数，`0` 取默认值；`route_patterns` 接受字符串数组或换行字符串，逐项 trim、去空、语法预检（花括号配对、参数名合法且不重复、`{*rest}` 必须在末尾），总字节 ≤ 1 MiB、条数 ≤ 4096。
3. **同步** `TcpListener::bind`（端口 0 由系统分配）并设为非阻塞——`init` 返回时端口已确定。
4. 构建多线程 tokio runtime，在 runtime 上下文内把 listener 注册为 `tokio::net::TcpListener`，取实际 `local_addr`。
5. `Routes::compile` 把模式编译进 `matchit::Router`；创建有界队列、`watch` 关闭通道、`Semaphore`、`Inner`。
6. `init_logging`：`OnceLock` 保证进程级日志只初始化一次，`log_filter` 以首个成功实例为准，后续实例的取值被忽略并告警。
7. 构造 `Router::fallback(handle).with_state(inner)`，spawn `accept_loop` 与 `janitor`，最后 `Box::into_raw` 写出句柄。

失败路径（JSON 非法 / bind 失败 / runtime 创建失败 / 路由编译失败）均不产生可返回的句柄，不留残余任务。

### 4.3 请求入队（`src/server/handler.rs` + `src/server/mod.rs`）

**连接层**（`server/mod.rs`）：每个接受的连接创建一个 `HeadRecorder` 与 `WriteDeadline`，用 `TeeStream` 包裹 `TcpStream`——`poll_read` 时把字节喂给 recorder（仅在“期待请求头”期间记录，读到 `\r\n\r\n` 后停止，handler 结束时 `arm()` 重置以支持 keep-alive）；`poll_write` 时检查写 deadline，超时返回 `TimedOut` 关闭连接。`ConnService` 把对端地址、写 deadline、原始请求头写入 request extensions，把 `hyper::body::Incoming` 转成 axum `Body`，并用 `catch_unwind` 包住 handler（panic → 500 `internal`）。hyper 的 `max_buf_size` 设为 `max_header_bytes + 8192`，头读取超时设为 `max(request_timeout, 1000ms)`，提前兜住超大/挂起的头。

**handler 主流程**（严格顺序）：

1. 计算 `deadline = now + request_timeout`，写入 `WriteDeadline`（同一个 deadline 约束响应写出）。
2. 原始头块超过 `max_header_bytes` → 431 `header_too_large` + `Connection: close`。
3. `read_body` 全量读取 body，超过 `max_body_bytes` → 413 `payload_too_large` 并带 `Connection: close`（body 未读完，连接不复用）。
4. `build_raw`：优先用 `HeadRecorder` 捕获的原始头字节解析（`parse_head` 保留大小写/顺序/重复），捕获失败时回退到 `HeaderMap` 重建。
5. `split_target` 拆分 path / query / authority / 规范化 uri；`routes.matches(path)` 在**未解码路径**上匹配，捕获值再百分号解码；`query::parse_query` 解析查询参数。
6. `ids::normalize`：合法 `X-Request-Id`（`[A-Za-z0-9._-]{1,63}`）复用，冲突时先截断基底再加随机后缀（总长仍 ≤ 63），否则 UUIDv4；结果登记进 `ids`。
7. 关闭中 → 503 `shutting_down`；`sem.try_acquire_owned()` 失败 → 503 `queue_full`。
8. 构造 `Payload` + `LeaseSignal` + `oneshot`，**先** `pending.insert`，**再** `queue_tx.try_send`。入队失败则移除等待项与 id，回 503 `queue_full`。
9. `RequestGuard` 保证 future 被取消（客户端断开）时清理表项并记录 `ClientGone`。
10. `tokio::select!`（`biased`）竞速四路：`rx` 回复消息 / shutdown 广播 / 总超时 `sleep_until(deadline)` / `lease_signal::wait_expiry`。
11. 按 `Outcome` 构造响应：`Reply` → 正常响应；`Abandoned` / `LeaseExpired` → 503 `request_abandoned`；`BadReply` → 500 `bad_reply`；`ShuttingDown` → 503 `shutting_down`；`Timeout` → 504 `upstream_timeout`；`rx` 被 drop → 视关闭状态回 `shutting_down` 或 `request_abandoned`。
12. `cleanup`（删租约/等待项、记录原因、释放 id）、`guard.disarm()`、`with_permit` 把令牌包进 `PermitBody`，直到响应体被写出/丢弃才释放。

> **顺序要点**：等待项必须先于入队注册。否则 C 侧在 `poll` 后立即 `send_reply` 时等待项尚不存在，会被误判为 `NOT_FOUND`。

### 4.4 C 侧取请求与读数据

**`poll`（`src/ffi/poll.rs`）**

- 参数校验：`handle` / `request_id_buf` / `out_body_len` 非空，`request_id_buf_len ≥ 65`；非法时**不消费任何请求**。
- 超时语义：`0` 非阻塞，`u64::MAX` 无限，其他为单调时钟 deadline（`checked_add` 溢出时按无限处理）。循环中用 `min(剩余时间, 50ms)` 调用 `recv_timeout`，每轮检查 `closing`，故 `free` 后 50 ms 内唤醒；虚假唤醒靠重算剩余时间处理。
- 出队后的三道检查：句柄关闭 → 丢弃并回 `SHUTDOWN`；请求已过总 deadline → 清理并继续 poll；等待项已不存在（客户端断开）→ 记录 `ClientGone` 并继续 poll。
- 通过检查后创建 `LeaseEntry`（deadline 取 `min(now + lease_timeout, payload.deadline)`），调用 `signal.set_deadline` 唤醒 handler 的租约计时分支，写 id 与 `out_body_len`，返回 `OK`。

**`get_meta`（`src/ffi/meta.rs`）**：查租约表 → `payload.meta_json()`（惰性序列化 + 缓存）→ 探长（`NULL, 0`）或缓冲不足返回 `BUFFER_TOO_SMALL` 并回填所需长度 → 足够则 `write_cstr` 写 NUL 结尾 JSON，返回 `OK`。**不消费租约，幂等**。

**`get_body`（`src/ffi/body.rs`）**：查租约表 → `need = body.len()`。body 为空时探长与实取合一，CAS 抢占成功后删除租约并返回 `OK`（`out_body_len = 0`）；非空时探长/缓冲不足返回 `BUFFER_TOO_SMALL` 且不消费；缓冲足够则 CAS 抢占（`compare_exchange(false, true)`，并发下只有一个成功，其余返回 `NOT_FOUND` / `CONSUMED`），`copy_nonoverlapping` 直写原始字节，删除租约、`signal.set_consumed()`、记录 `Consumed`，返回 `OK`。**body 无 NUL 结尾，必须按长度使用**。

### 4.5 回复、放弃与终结

**`send_reply`（`src/ffi/reply.rs` + `src/reply_json.rs`）**

1. 校验 id；等待项不存在时按 `not_found` 返回（正常业务分支）。
2. `reply_json::parse`：`status`（`0` 等价 200，允许 `200..=599`，拒绝 1xx/浮点/字符串）；`headers`（string 或 string 数组，空数组抑制该头；名/值含 CR/LF 判非法；`content-length` / `transfer-encoding` / `connection` 由库接管并忽略告警；序列化后超 `max_header_bytes` 判非法）；`body`（文本 UTF-8 或 `{"encoding":"base64","data":"..."}`，解码后超 `max_reply_bytes` 判非法；204/304 忽略 body）。非空 body 且未提供 `content-type` 时补默认 `text/plain; charset=utf-8`。JSON 总长上限为 `max_reply_bytes * 4/3 + max_header_bytes + 64 KiB`。
3. 参数非法：`INVALID_ARG` 且不消费等待项，但 `bump_bad_reply()` 计数；连续第 3 次时移除等待项并发 `BadReply`（客户端收 500 `bad_reply`），同时删租约、记 `Finalized`、释放 id。
4. 合法：`pending.remove` → `entry.send(ReplyMsg::Reply(data))`；若发送失败（handler 已消失）记录 `ClientGone` 并返回 `NOT_FOUND`；成功则立即删租约、记 `Finalized`、释放 id，返回 `OK`。handler 收到消息后 `build_reply` 写出 HTTP 响应。

**`discard`（`src/ffi/discard.rs`）**：删除租约（失败则 `not_found`），`signal.set_consumed()` 停止租约计时，取走等待项并发 `ReplyMsg::Abandoned`，记录 `Consumed`，释放 id，返回 `OK`。客户端收到 503 `request_abandoned`。

**`janitor`（`src/lease.rs`）**：每秒兜底清理——删除过期租约并通知 handler 回 503、清理 60 秒前的终态原因、清理 300 秒前既无租约也无等待项的泄漏 id。它**不承担唤醒职责**（唤醒由 `LeaseSignal` 完成），只做残留回收。

### 4.6 关闭（`chttp_free`）

1. `Box::from_raw` 取回句柄，**先** `begin_closing()` 置关闭标志，**再**取 `gate.write()`。
2. `shutdown_tx.send(true)`：停止 accept 循环并唤醒所有等待中的 handler。
3. 排空队列：对每项取等待项发 `ShuttingDown`（客户端 503），删租约/id，记录 `Finalized`。
4. 从 `rt` 取出 runtime，`block_on` 轮询 `sem.available_permits()`，等待在途响应写出完成，上限 `shutdown_timeout_ms`。
5. 对仍残留的等待项逐一发 `ShuttingDown`（尽力而为），随后 `runtime.shutdown_timeout(200ms)`，`drop(boxed)`。

期间所有 `poll` 在 50 ms 内返回 `SHUTDOWN`。禁止在其他 API 未返回时从别的线程调用 `free`、重入或重复 `free`。

---

## 5. 导出 API 的参数与返回值

所有导出函数位于 `src/lib.rs`，签名与宏定义见 `chttp.h`；下表给出与实现直接相关的要点。

| 函数 | 关键入参 | 出参 / 返回 | 实现要点 |
|---|---|---|---|
| `chttp_init` | `config_json`（NUL 结尾 UTF-8 JSON）、`out_handle` | 成功写句柄并返回 `OK`；失败写 `NULL` | 同步 bind + listen + spawn；`INVALID_ARG` / `INIT_FAILED` |
| `chttp_free` | `handle`（`NULL` 安全） | 无返回 | 阻塞直到资源释放；重复调用为未定义行为 |
| `chttp_local_addr` | `handle`、`buf`、`buf_len` | 写入实际监听地址 | 端口 0 时使用；`NULL, 0` 为探长；不足返回 `BUFFER_TOO_SMALL` |
| `chttp_poll_request` | `timeout_ms`、`request_id_buf`（≥ 65 字节）、`out_body_len` | 写 id 与 body 长度 | `OK` / `TIMEOUT` / `SHUTDOWN` / `INVALID_ARG`；成功即建租约 |
| `chttp_get_meta` | `request_id`（1..63）、`json_buf`、`out_json_len`、`out_notfound_reason` | 写元信息 JSON（NUL 结尾） | 幂等；`NULL, 0` 探长；不足回填长度；不消费租约 |
| `chttp_get_body` | `request_id`、`body_buf`、`out_body_len`、`out_notfound_reason` | 写原始 body 字节（无 NUL） | 成功消费租约；并发仅一个成功；不足不消费可重试 |
| `chttp_discard_request` | `request_id`、`out_notfound_reason` | `OK` / `NOT_FOUND` | 删租约 + 唤醒 handler 回 503 `request_abandoned` |
| `chttp_send_reply` | `request_id`、`reply_json`、`out_notfound_reason` | `OK` / `INVALID_ARG` / `NOT_FOUND` | 解析并复制回复；成功删租约；连续 3 次非法终结请求 |

返回值常量定义在 `src/error.rs`：`OK=0`、`INVALID_ARG=-1`、`INIT_FAILED=-2`、`NOT_FOUND=-3`、`SHUTDOWN=-4`、`PANIC=-5`、`INTERNAL=-6`、`TIMEOUT=-7`、`BUFFER_TOO_SMALL=-8`。`NOT_FOUND` 的细分原因由 `Reason` 映射为 `CHTTP_NF_*`（`NOT_POLLED` / `CONSUMED` / `FINALIZED` / `LEASE_EXPIRED` / `REQUEST_TIMEOUT` / `CLIENT_GONE`），写入 `out_notfound_reason`（该指针可为 `NULL`；仅 `NOT_FOUND` 时写入，其余路径置 0）。`INTERNAL` 是 ABI 保留码，当前实现不会主动产生，调用方仍应视为致命错误。

**探长协议**（`src/ffi/check.rs`）：`get_meta` / `get_body` / `local_addr` 均支持 `buf == NULL && len == 0` 探长，返回 `BUFFER_TOO_SMALL` 并通过长度出参回填所需大小；`NULL` 配非零长度则 `INVALID_ARG`。`get_meta` 的长度不含结尾 NUL，需分配 `need + 1`；`get_body` 按 `need` 分配且无 NUL。

---

## 6. 超时、并发与内存约定

### 6.1 两条独立时钟（均基于 `std::time::Instant`）

| 时钟 | 起点 | 配置 | 到期后果 |
|---|---|---|---|
| 请求总超时 | handler 收到请求 | `request_timeout_ms`（默认 30 s） | handler 回 504；租约/等待项失效，后续 C 调用返回 `NOT_FOUND`（`REQUEST_TIMEOUT`） |
| 租约超时 | `poll` 成功 | `lease_timeout_ms`（默认 5 s），实际取 `min(poll + 租约时长, 总 deadline)` | 租约删除，handler 回 503 `request_abandoned`；`get_*` 返回 `NOT_FOUND`（`LEASE_EXPIRED`） |

`poll_request` 的 `timeout_ms` 只表示“等队列”的时长，与上述两条无关。响应写出受总 deadline 的同一约束（`WriteDeadline` + `TeeStream`）。`max_inflight` 令牌在响应体写出完成或连接关闭后才释放。

### 6.2 并发边界

- `gate` 读写门闸：所有 FFI 入口取读锁，`free` 取写锁；`closing` 原子量先置位，使阻塞的 `poll` 能快速释放读锁。
- 队列为 `crossbeam-channel::bounded`：handler 侧 `try_send` 非阻塞（可在 async 上下文安全调用），C 侧 `recv_timeout` 天然支持超时；多线程 poll 不保证严格 FIFO，但每个请求只交付一次。
- `get_body` 通过 `LeaseEntry.consumed` 的原子 CAS 保证同一 id 只有一个线程成功；`send_reply` / `discard` 通过 `pending.remove` 保证只生效一次。
- `reasons` 表保留终态原因约 60 秒，供迟到的 FFI 调用给出精确 `NOT_FOUND` 原因；之后由 janitor 清理。

### 6.3 内存与所有权

**谁分配谁释放；跨边界只借出、不转移。** `chttp_handle` 只能由 `chttp_free` 释放；`config_json` / `reply_json` / `request_id` 仅在调用期间借用，库内复制后 C 可立即释放；所有输出缓冲区（`request_id_buf` / `json_buf` / `body_buf`）由 C 分配、Rust 直写，库不保留指针。整个请求路径不需要任何额外的 free 接口，也不存在跨分配器释放问题。

---

## 7. 使用注意事项与依赖关系

### 7.1 C 侧必须遵守的约束

1. `poll` 的 id 缓冲区至少 65 字节；元信息按探长返回的 `need + 1` 分配；body 按 `poll` 返回的 `body_len`（或探长结果）分配，**不要假定有结尾 NUL**。
2. 同一 id 的调用顺序：`get_body` 最多成功一次，`send_reply` 最多成功一次，`discard` 最多成功一次，`get_meta` 可重复。允许跳过读取直接回复或放弃。`get_body` 必须早于租约到期，`send_reply` / `discard` 必须早于总超时。
3. `send_reply` 返回 `NOT_FOUND`（重复回复、超时、客户端断开）是正常业务分支，不是致命错误；返回 `INVALID_ARG` 时等待项仍保留可重试，但连续 3 次会终结请求。
4. `free` 只能由所有者线程调用一次，不要在其他 API 未返回时并发调用，也不要在 `free` 触发的路径中重入；`NULL` 句柄可直接传给 `free`。
5. 进程级日志只初始化一次：多实例时仅第一个成功实例的 `log_filter` 生效。

### 7.2 配置与容量注意

- 配置 JSON 字段缺失取默认、数值 `0` 取默认、未知字段忽略；所有数值必须是 JSON 整数。`listen_addr` 必填。
- `max_inflight`（默认 `queue_capacity * 2`）是“已入队 + 已交付未回复”的总量上限，与 `queue_capacity` 共同构成背压。
- 内存最坏估算约 `max_inflight × (max_body_bytes + max_reply_bytes)`；默认值下约 32 GiB，调大 body/reply 上限时必须同步调小 `max_inflight`，生产示例见 `docs/DESIGN.md` §12。
- `route_patterns` 未命中不改变交付行为：请求照常入队，只是 `matched_route = null` / `path_params = {}`；库不做路由策略。匹配基于未解码路径（`%2F` 不分割段），静态段优先于参数段。
- 明文 HTTP/1.1 仅限；跨主机部署应绑定回环/内网并由上游网关终结 TLS，绑定 `0.0.0.0` 意味着所有可达主机都能提交请求。

### 7.3 构建与依赖

- `cargo build --release` 产出 `chttp.dll` + `.lib`（MSVC）或 `libchttp.so` / `libchttp.a`（Linux）；头文件 `chttp.h` 随库分发。
- 必须保留 `panic = "unwind"`；`panic = "abort"` 会绕过 `catch_unwind` 直接终止宿主进程。
- edition 2024 下 `#[unsafe(no_mangle)]` 必须显式标注；每个导出函数的整个函数体都在 `catch_unwind(AssertUnwindSafe(...))` 内，不允许任何逻辑或 `Drop` 运行在守卫之外。
- MSVC 静态库需与宿主工程 CRT 一致（`/MT` ↔ `crt-static = true`，`/MD` ↔ `crt-static = false`）；cdylib 无此约束。
- 所有响应头中 `content-length` / `transfer-encoding` / `connection` 由库接管，传入会被忽略并告警；头名/值含 CR/LF 直接判非法（防响应拆分）。
- 错误响应统一带 `request_id`（body 与 `x-request-id` 头），并写一条同 id 的 `tracing` 日志，便于 C 侧对账；状态码映射表见 `docs/DESIGN.md` §10。

---

## 8. 快速定位索引

| 想理解的问题 | 从哪看起 |
|---|---|
| 导出函数如何防 panic | `src/lib.rs` 的 `guarded` |
| 实例如何启动/关闭 | `src/ffi/init.rs` 的 `init` / `free` |
| 一个请求如何被解析入队 | `src/server/handler.rs` 的 `handle` |
| 原始头如何被逐字捕获 | `src/server/head.rs` + `src/server/mod.rs` 的 `TeeStream` |
| poll 如何做到 50 ms 感知关闭 | `src/ffi/poll.rs` 的循环 + `src/handle.rs` 的 `begin_closing` |
| 租约到期如何唤醒 handler | `src/lease_signal.rs` + `src/server/handler.rs` 的 `select!` |
| get_body 如何防并发重复读取 | `src/ffi/body.rs` 的 `compare_exchange` |
| 回复 JSON 如何校验 | `src/reply_json.rs` 的 `parse` |
| 元信息 JSON 如何生成 | `src/json.rs` + `src/payload.rs` 的 `meta_json` |
| 错误码与原因码映射 | `src/error.rs` + `src/ffi/mod.rs` 的 `not_found` |
| 出站隧道如何启动/重连 | `src/tunnel/mod.rs` 的 `start` / `run` / `session_once` |
| CONNECT 首行如何校验 | `src/tunnel/connect_line.rs` 的 `parse` |
| port 0 如何路由到本地 HTTP | `src/tunnel/forward.rs` 的 `connect_target` |
| WebSocket 帧如何变成 yamux 字节流 | `src/tunnel/ws_transport.rs` 的 `spawn_pump` |
