# 如何阅读 chttp 项目代码

> 本文是阅读本仓库的入口路线。代码里的注释已统一为中文，建议配合 `docs/DESIGN.md`（对外契约）与 `docs/CODE_GUIDE.md`（实现细节）一起看：本文回答“按什么顺序读、读时盯住什么”。

## 0. 三份文档怎么配合

| 文档 | 回答的问题 | 建议阅读时机 |
| --- | --- | --- |
| `README.md` | 这个库怎么用、有哪些 API 和配置 | 第一次接触项目时 |
| `docs/DESIGN.md` | 对 C 承诺了什么（ABI、状态机、超时、JSON schema） | 想知道“行为应该是什么”时 |
| `docs/CODE_GUIDE.md` | 代码如何兑现承诺（模块地图、核心数据结构、关键流程） | 想深入某个实现细节时 |
| `docs/READING_GUIDE.md`（本文） | 按什么顺序把代码串起来 | 准备通读或接手维护时 |

---

## 1. 先把程序跑起来，再读代码

不要从 `src/ffi/config_json.rs` 的 800 多行校验逻辑开始读。先观察一次完整的调用闭环，再回头看代码会轻松很多。

```bash
cargo build --release            # 产出 cdylib / staticlib / rlib
cargo test                       # Rust 单元 + 集成测试
make -C examples run REQUESTS=1  # 启动 echo 示例，处理 1 个请求后退出
```

在另一个终端发起请求：

```bash
curl -v -X POST -d 'hello' http://127.0.0.1:8080/echo/42
```

Windows / MSVC 环境可用：

```bat
cl /nologo /W3 /I. examples\echo.c target\release\chttp.dll.lib /Fe:echo.exe
cl /nologo /W3 /I. tests\c\smoke.c target\release\chttp.dll.lib /Fe:smoke.exe
```

跑通后，把 `examples/echo.c` 的主循环和 `chttp.h` 的常量对照看一遍，先记住 C 侧看到的 8 个导出函数：`chttp_init`、`chttp_free`、`chttp_local_addr`、`chttp_poll_request`、`chttp_get_meta`、`chttp_get_body`、`chttp_discard_request`、`chttp_send_reply`。

---

## 2. 读代码前先记住一句话、三张表、两条时钟

**一句话**：Rust 侧用 axum/hyper 接 HTTP 请求并全量解析；C 侧用阻塞 `poll` 把请求取走，读元信息/body，最后用 `send_reply` 把响应交回 Rust 写出。

**三张表**（都用同一个 `request_id` 关联，但生命周期独立）：

| 表 | 代码位置 | 覆盖区间 |
| --- | --- | --- |
| 队列项 | `src/queue.rs` | 入队 → `poll` 取走 |
| 租约项 | `src/lease.rs` | `poll` 成功 → `get_body` / `discard` / 到期 |
| 等待项 | `src/pending.rs` | 入队前注册 → 响应写出（持有 `oneshot::Sender`） |

**两条时钟**（都基于 `std::time::Instant`）：

- 请求总超时 `request_timeout_ms`：从 handler 收到请求算起，到期回 504。
- 租约超时 `lease_timeout_ms`：从 `poll` 成功算起，到期回 503 `request_abandoned`，且不会超过总超时。

`chttp_poll_request` 的 `timeout_ms` 只是“等队列”的时长，和上面两条无关。这个概念混淆是最常见的误读来源。

---

## 3. 主线：跟随一个请求走完全程

按下面的顺序读，每步只回答一个问题。遇到细节跳转再用编辑器的“转到定义”，不要一开始就横向铺开。

### 第 1 步：FFI 边界长什么样

- `src/lib.rs`：先看 `guarded`——每个导出函数的整个函数体都包在 `catch_unwind` 里，panic 转 `CHTTP_ERR_PANIC`。这是 Rust 1.81+ 之后 `extern "C"` panic 逃逸会 abort 宿主的硬性要求。
- `chttp.h`：对照返回码、`CHTTP_NF_*` 原因码和函数签名。

### 第 2 步：实例怎么启动

- `src/ffi/init.rs`：`chttp_init` 的同步 `bind + listen`、runtime 创建、spawn `accept_loop` 与 janitor；同文件末尾的 `free` 是关闭主流程。
- `src/ffi/config_json.rs`：`Config` 结构和 JSON 校验。`route_patterns` 语法预检、CIDR 白名单、数值范围都在这里。**第一遍只需知道它的产出是 `Config`，不必逐行读校验细节。**

### 第 3 步：连接层如何把原始字节交给 handler

- `src/server/mod.rs`：accept 循环、`TeeStream`（读时喂给 `HeadRecorder`、写时检查 deadline）、`ConnService` 如何把对端地址和原始头写进 request extensions。
- `src/server/head.rs`：原始请求头按 TCP 字节逐字记录，因为 hyper 会把头名小写化，元信息的 `raw` 层必须旁路捕获。

### 第 4 步：handler 主流程（最关键的一屏）

- `src/server/handler.rs` 的 `handle`：读 body → 构建 `raw`/`parsed` → 匹配路由 → 生成 id → 获取 `max_inflight` 令牌 → **先注册等待项，再入队** → `select!` 竞速（回复 / 关闭 / 总超时 / 租约到期）→ 写响应 → 清理。
- 读的时候在纸上画一下 `select!` 的四条分支，以及每条分支最终给客户端什么状态码。

### 第 5 步：解析辅助模块

- `src/server/query.rs`：query 解析，`+` 转空格、值恒为数组。
- `src/server/route.rs`：`matchit` 路由匹配，基于**未解码**路径匹配，捕获值再百分号解码。
- `src/server/ids.rs`：`X-Request-Id` 复用、冲突去重、UUIDv4 兜底，长度恒 ≤ 63。

### 第 6 步：请求内容如何表示与序列化

- `src/payload.rs`：`RawParts` / `ParsedParts` / `Payload`，以及 `meta_json` 的 `OnceLock` 惰性缓存。
- `src/json.rs`：元信息 JSON 顶层 `{request_id, raw, parsed}` 的组装。body **不进 JSON**，由 `get_body` 直写调用方缓冲区。

### 第 7 步：从队列到租约

- `src/queue.rs`：有界 MPMC 通道，handler 侧 `try_send`，C 侧 `recv_timeout`。
- `src/ffi/poll.rs`：出队后的三道检查（关闭 / 总超时 / 客户端已断开），通过后创建 `LeaseEntry` 并唤醒 handler 的租约计时分支。
- 注意 `poll` 用 `min(剩余时间, 50ms)` 循环，因此 `free` 时能在 50 ms 内感知关闭。

### 第 8 步：并发原语（理解正确性的核心）

- `src/lease.rs`：`LeaseEntry.consumed` 的原子 CAS 保证同一 id 只有一个 `get_body` 成功；janitor 只做兜底回收，不承担唤醒职责。
- `src/lease_signal.rs`：基于 `watch` 的租约信号。`watch` 会保留最新状态，所以即使 handler 晚订阅，也不会丢失 `poll` 写入的 deadline 或 `get_body` 写入的“已消费”。
- `src/pending.rs`：`oneshot::Sender` + 非法回复计数；连续 3 次非法回复会终结请求并回 500 `bad_reply`。

### 第 9 步：读取与回复

- `src/ffi/meta.rs`、`src/ffi/body.rs`：探长协议（`NULL, 0` → `BUFFER_TOO_SMALL` 回填所需长度）与 CAS 消费；`get_meta` 幂等，`get_body` 成功即消费且 body 无 NUL 结尾。
- `src/ffi/reply.rs`、`src/reply_json.rs`：回复 JSON 的校验与复制，`status` / `headers` / `body`（文本或 base64）的规则；回复成功后立即删租约。
- `src/ffi/discard.rs`：主动放弃，handler 立即回 503 `request_abandoned`。

### 第 10 步：共享状态与错误码

- `src/handle.rs`：`Inner` 是所有 FFI 入口和 server 共享的状态容器；`gate` 读写门闸 + `closing` 原子标志保证 `free` 不与阻塞中的 `poll` 死锁；`finalize` 是统一终结操作。
- `src/error.rs`、`src/ffi/mod.rs`：返回码常量、`Reason` 枚举与 `CHTTP_NF_*` 原因回填。

### 第 11 步：关闭流程

- 回到 `src/ffi/init.rs` 的 `free`：置关闭标志 → 广播 `shutdown_tx` → 排空队列 → 等 `max_inflight` 令牌归还（上限 `shutdown_timeout_ms`）→ 关闭 runtime。期间所有 `poll` 返回 `SHUTDOWN`。

### 第 12 步（可选第二主线）：出站 yamux 隧道

隧道不经过 C ABI，也不占 `max_inflight`，可以放到最后读：

1. `src/tunnel/mod.rs`：后台启停、指数退避重连、`yamux::Connection(Mode::Client)` 的 accept 循环。
2. `src/tunnel/ws_transport.rs`：WebSocket Binary 帧与 `AsyncRead/AsyncWrite` 字节流互转、Ping/Pong、出站分片。
3. `src/tunnel/connect_line.rs`：`CONNECT tcp://host:port\r\n` 首行严格校验。
4. `src/tunnel/forward.rs`：单条 stream 的 TCP 建连；`port == 0` 时连接本实例的 HTTP 地址；双向透传与半关闭。

### 第 13 步：把测试当可执行规范

- `tests/ffi_flow.rs`：起真实 listener，用裸 TCP 客户端走完整 ABI 闭环，覆盖探长、租约过期、discard、重复回复等路径。
- `tests/c/smoke.c`：C 契约测试，演示从 C 视角如何检查每次返回码。

---

## 4. 实用的阅读技巧

- **先追 id，再追状态**：一个 `request_id` 串起队列、租约、等待三张表；看到 `remove` / `insert` / `finalize` 就停下来确认生命周期。
- **用关键字跳转**：`pending.insert`、`try_send`、`compare_exchange`、`set_deadline`、`select!`、`begin_closing`、`PermitBody` 是骨架性符号。
- **关注“谁分配谁释放”**：跨 FFI 只借出指针，库内复制；C 只释放自己的缓冲区，`chttp_handle` 只能由 `chttp_free` 释放。
- **别在细节里迷路**：`src/ffi/config_json.rs` 与 `src/reply_json.rs` 的大段代码是防御性校验，第一遍只需看数据结构和入口函数。
- **对照规范验证理解**：读到一个行为后，到 `docs/DESIGN.md` 搜对应章节，确认自己没有把实现细节误当成对外承诺。
- **注意构建约束**：`Cargo.toml` 必须保留 `panic = "unwind"`，改成 `abort` 会绕过 FFI 边界的 panic 捕获。

---

## 5. 读完后用这些问题自检

1. 一个请求从 HTTP 进入到客户端收到响应，三张表分别在哪一刻创建、在哪一刻删除？
2. 为什么等待项必须在入队**之前**注册？如果反了，C 侧 `poll` 后立刻 `send_reply` 会发生什么？
3. `poll` 的 `timeout_ms`、`lease_timeout_ms`、`request_timeout_ms` 三者分别约束什么？
4. 为什么 `LeaseSignal` 用 `watch` 而不是裸 `Notify`？
5. `get_body` 并发调用时，如何保证只有一个线程成功？`get_meta` 为什么可以重复调用？
6. 回复 JSON 非法时等待项为何不立即消费？连续 3 次非法为什么又要终结请求？
7. `max_inflight` 令牌在哪个时刻获取、哪个时刻释放？和 `queue_capacity` 的区别是什么？
8. 隧道里 `port == 0` 的 CONNECT 请求最终连到哪儿？为什么它不受 `max_inflight` 限制？

答案都可以在 `docs/CODE_GUIDE.md` 的对应章节找到。

---

## 6. 常见误读提醒

- `get_meta` **不消费**租约；`get_body` 成功才消费，且 body **无 NUL 结尾**。
- `raw` 层保留原始大小写/顺序/重复头，`parsed` 层是小写名 + 数组值的规范化结果；两者差异是刻意保留的。
- 路由未命中不改变交付行为，库不做鉴权、限流或 404 策略。
- 隧道流量与入站队列是两条独立数据面；远端不可达不会影响 `chttp_init` 成功。
- `CHTTP_ERR_NOT_FOUND` 是正常业务分支，配合 `out_notfound_reason` 判断是未轮询、已消费、租约过期、总超时还是客户端断开。

---

## 7. 文档索引

| 想做什么 | 去哪里 |
| --- | --- |
| 快速上手、看配置示例 | `README.md` |
| 查 ABI、状态机、超时、JSON schema 的准确契约 | `docs/DESIGN.md` |
| 查某个模块/函数/数据结构的实现细节 | `docs/CODE_GUIDE.md` |
| 制定通读顺序、自检是否理解 | `docs/READING_GUIDE.md`（本文） |
