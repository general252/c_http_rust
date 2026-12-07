# chttp 设计文档

供 C 语言调用的 Rust HTTP 请求代理库

| 项 | 内容 |
|---|---|
| 版本 | 1.6 |
| 日期 | 2026-12-07 |
| 状态 | 设计评审中（未实现） |
| 变更 | v1.6 `chttp_config_t` 移除，`chttp_init` 改为 JSON 字符串入参（`config_json`）；§8.3 定义配置 JSON schema（字段名沿用旧成员名、`listen_addr` 必填、其余可选带默认值、`route_patterns` 支持数组或换行字符串）；§18 补充迁移指南。`CHTTP_ABI_VERSION` 与其余函数签名不变 |
| | v1.5 `get_meta` 输出拆分为 `raw`（线上原始形态：请求行、原始头行、原始方法/目标/版本）与 `parsed`（规范化结果：scheme / authority / path / query / path_params / headers 等）两层，便于调试对账；§8.1 重写 schema，§17 补充迁移指南；`CHTTP_ABI_VERSION` 与函数签名不变 |
| | v1.4 `chttp_send_reply` 移除 `chttp_reply_t`，改为单一 JSON 字符串入参；§8.2 定义完整回复 JSON schema（status / headers / body 文本或 base64 对象、必填与可选、默认值、长度上限）；§16 新增迁移指南。因未发布，`CHTTP_ABI_VERSION` 维持 1 |
| | v1.3 补全元信息：`get_meta` 输出覆盖除 body 外的全部 HTTP 请求内容（新增 `scheme` / `authority` / `path` / `query_string` / `query` / `matched_route` / `path_params`）；`config` 追加 `route_patterns`（换行分隔的路径模式，库内编译并提取路径参数，不做路由策略；未命中照常交付） |
| | v1.2 落实评审改进：`get_request` 拆分为 `get_meta` / `get_body`（body 原始字节直写，取消 JSON 重编码与 base64 膨胀）；新增 `chttp_discard_request`；`NOT_FOUND` 细化原因码（`out_notfound_reason`）；新增 `max_reply_bytes` 与 `send_reply` 连续失败上界（500 `bad_reply`）；明确响应写出阶段超时语义与 `CHTTP_ERR_INTERNAL` / 头条数 / `headers_json` 校验等契约细节。因未实现、无存量使用者，直接修改函数签名，`CHTTP_ABI_VERSION` 维持 1 |
| | v1.1 修订评审意见：明确等待表注册顺序与租约到期唤醒机制，修正 `struct_size` / `out_json_len` / 坏回复等契约矛盾，补充资源上限、状态码约束与非 UTF-8 头值规则 |
| | v1.0 将 v0.9 的“库回调 C”模型改为 **C 主动轮询（poll + get）** 模型，删除 `dispatcher_threads` 与 `on_request` 回调 |

---

## 1. 范围

本文定义库对 C 暴露的二进制接口（ABI）、调用契约、超时语义、线程安全边界与内存所有权规则，作为实现与联调的唯一依据。

设计目标：

- 由 Rust（axum + tokio）接收并解析 HTTP 请求，把请求交给 C 侧业务处理。
- C 侧通过**阻塞轮询**取请求，不依赖回调，不要求 C 提供事件循环。
- 请求与响应跨越 FFI 时不发生所有权转移，不要求 C 猜测 Rust 的分配器。
- 单进程多实例、多线程并发 poll/get/reply 安全。
- 请求体以**原始字节**交付 C（`get_body` 直写调用方缓冲区），不引入 JSON 重编码或 base64 膨胀。
- 元信息（`get_meta`）覆盖除 body 外的全部请求内容：method、scheme、authority、uri、path、query 及其解析结果、**路径参数**、全部 header、HTTP 版本、对端地址；并同时提供**原始层（raw）**与**规范化层（parsed）**以便调试对账。

非目标（v1 明确不做）：

- 请求体流式转发（一律全量缓冲后交付）。
- WebSocket / SSE / 双向流。
- TLS 与 HTTP/2（v1 仅明文 HTTP/1.1，接口预留升级空间）。
- 库内做路由**策略**（分发、404 决策、鉴权、限流）；仅按 `route_patterns` 做纯模式匹配与路径参数提取，未命中模式照常交付（只提供容量与大小上限）。

部署边界：v1 仅明文 HTTP/1.1。跨主机部署时应绑定回环或内网地址，TLS 由上游网关终结；绑定 `0.0.0.0` 意味着所有可达主机都能提交请求。

---

## 2. 总体架构

```text
        C 侧（业务线程池）                 Rust 库（cdylib）
 ┌────────────────────────┐      ┌──────────────────────────────────────────────┐
 │ chttp_poll_request     │─────>│  请求队列（跨线程有界 MPMC，容量 N）          │
 │   ↓ id, body_len       │      │        ▲                                     │
 │ chttp_get_meta(id)     │─────>│  租约表 delivered: id -> payload + TTL        │
 │   ↓ 元信息 JSON         │      │        ▲                                     │
 │ chttp_get_body(id)     │      │  axum handler / tokio runtime                │
 │   ↓ 原始 body 字节      │      │        ▲                                     │
 │ （业务处理）            │      │  等待表 pending: id -> sender + 失败计数     │
 │ chttp_send_reply(id)   │─────>│                                              │
 │ 或 chttp_discard(id)   │      │                                              │
 └────────────────────────┘      └──────────────────────────────────────────────┘
```

四个内部组件：

| 组件 | 作用 |
|---|---|
| axum server | 在 `listen_addr` 上接收 HTTP，解析 head（method / path / query / headers）、全量读取 body、按 `route_patterns` 提取路径参数、生成 `request_id` |
| 请求队列 | 有界 MPMC，handler 非阻塞入队；C 的 `poll` 端阻塞出队 |
| 租约表 | `poll` 出队后暂存，附 TTL；`get_meta` 幂等读取，`get_body` 读取并消费，`discard` 主动放弃 |
| 等待表 | 持有 `oneshot::Sender` 与非法回复计数，**在入队之前**注册；`send_reply` / `discard` 取走并唤醒 handler |

三个表用同一个 `request_id` 关联，但生命周期彼此独立：

- 队列项 = 尚未被取走的请求。
- 租约项 = 已交给 C 但 body 尚未被读取、也未被放弃的请求。
- 等待项 = 已经返回给 HTTP 客户端之前的响应通道。

这样即使 C 拿走请求后处理很久，队列也不会被阻塞；即使 C 不读请求，等待项也会按超时释放。

**创建顺序（唯一正确顺序）**：

1. handler 解析完 head/body、匹配路由、生成 id 后，先获取 `max_inflight` 令牌；拿不到直接回 503 `queue_full`（此时无任何表项）；
2. 把 `oneshot::Sender` 注册进等待表；
3. 再入队（`crossbeam::try_send`）；失败则从等待表取回发送端，回 503 `queue_full`；
4. C 侧 `poll` 成功时才创建租约项。

等待项必须严格覆盖 `[入队, 响应写出]`，租约只覆盖 `[poll, get_body/discard]`。先注册等待项是为了消除“C 在 `poll` 后立刻 `send_reply`、而等待项尚未存在 → 误判 `NOT_FOUND`”的竞态。

---

## 3. 对外 C ABI

### 3.1 完整头文件 `chttp.h`

```c
#ifndef CHTTP_H
#define CHTTP_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ================= 版本与常量 ================= */
#define CHTTP_ABI_VERSION   1u   /* 保留供辅助导出/联调使用；v1.6 起配置不再传入该字段 */
#define CHTTP_ID_MAX_LEN    64      /* 库保证 request_id 长度 < 64，缓冲区需 >= 65 字节 */

/* ================= 返回码 ================= */
typedef int32_t chttp_status_t;
#define CHTTP_OK                    0
#define CHTTP_ERR_INVALID_ARG     (-1)   /* 空指针、长度非法、JSON 非法或字段类型/范围错误 */
#define CHTTP_ERR_INIT_FAILED     (-2)   /* bind 失败、runtime 创建失败 */
#define CHTTP_ERR_NOT_FOUND       (-3)   /* id 未 poll / 已消费 / 已超时 / 客户端断开；细分原因见 CHTTP_NF_* */
#define CHTTP_ERR_SHUTDOWN        (-4)   /* 句柄正在或已经关闭 */
#define CHTTP_ERR_PANIC           (-5)   /* Rust panic 已在 FFI 边界捕获 */
#define CHTTP_ERR_INTERNAL        (-6)   /* 未归类的库内部错误，任何接口都可能返回 */
#define CHTTP_ERR_TIMEOUT         (-7)   /* 轮询超时，无请求可用 */
#define CHTTP_ERR_BUFFER_TOO_SMALL (-8)  /* 输出缓冲不足，out 参数已回填所需大小 */

/* ============ NOT_FOUND 细化原因（out_notfound_reason 回填） ============ */
/* 供 get_meta / get_body / discard / send_reply 的 out_notfound_reason 写入；
   参数可为 NULL（不关心原因）。仅当函数返回 CHTTP_ERR_NOT_FOUND 时写入
   对应原因，其余路径（含成功）置 0。 */
#define CHTTP_NF_UNKNOWN           0   /* 无法归类 */
#define CHTTP_NF_NOT_POLLED        1   /* id 不存在（从未通过 poll 交付） */
#define CHTTP_NF_CONSUMED          2   /* 租约已消费（get_body 或 discard 成功过） */
#define CHTTP_NF_FINALIZED         3   /* 等待项已消费（send_reply 或 discard 成功过） */
#define CHTTP_NF_LEASE_EXPIRED     4   /* 租约到期未 get_body */
#define CHTTP_NF_REQUEST_TIMEOUT   5   /* 请求总超时 */
#define CHTTP_NF_CLIENT_GONE       6   /* HTTP 客户端已断开 */

/* ================= 超时 ================= */
#define CHTTP_TIMEOUT_NONBLOCK ((uint64_t)0)
#define CHTTP_TIMEOUT_INFINITE ((uint64_t)-1)

typedef struct chttp_handle chttp_handle_t;   /* 不透明句柄，由库分配 */

/* ================= 配置 ================= */
/* v1.6 起 init 直接接受 JSON 字符串（schema 见 §8.3）：
   listen_addr 必填，其余可选；不再有 chttp_config_t / CHTTP_CONFIG_MIN_SIZE。 */

/* ================= 回复 ================= */
/* v1.4 起 send_reply 直接接受 JSON 字符串（schema 见 §8.2）：
   status / headers / body 均在 JSON 内表达，不再有 chttp_reply_t 结构体。 */

/* ================= 生命周期 ================= */
/* 配置 JSON（§8.3）：NUL 结尾 UTF-8 字符串，库在 init 期间解析并复制全部配置值 */
int32_t chttp_init(const char *config_json, chttp_handle_t **out_handle);
void    chttp_free(chttp_handle_t *handle);
int32_t chttp_local_addr(chttp_handle_t *handle, char *buf, size_t buf_len);

/* ================= 请求处理 ================= */
int32_t chttp_poll_request(chttp_handle_t *handle,
                           uint64_t       timeout_ms,
                           char          *request_id_buf,
                           size_t         request_id_buf_len,
                           uint64_t      *out_body_len);

/* 元信息 JSON（§8.1）：顶层 request_id + raw（线上原始形态）+ parsed（规范化结果），
   覆盖除 body 外的全部请求内容。幂等，不消费租约。探长：json_buf = NULL 且 json_buf_len = 0 */
int32_t chttp_get_meta(chttp_handle_t *handle,
                       const char     *request_id,
                       char           *json_buf,
                       size_t          json_buf_len,
                       size_t         *out_json_len,
                       int32_t        *out_notfound_reason);

/* 原始 body 字节（无转码）。成功即消费租约。探长：body_buf = NULL 且 body_buf_len = 0 */
int32_t chttp_get_body(chttp_handle_t *handle,
                       const char     *request_id,
                       uint8_t        *body_buf,
                       size_t          body_buf_len,
                       size_t         *out_body_len,
                       int32_t        *out_notfound_reason);

/* 主动放弃：删租约、终结等待项，handler 立即回 503 request_abandoned */
int32_t chttp_discard_request(chttp_handle_t *handle,
                              const char     *request_id,
                              int32_t        *out_notfound_reason);

/* 回复 JSON（§8.2）：NUL 结尾 UTF-8 字符串，库按调用期间借用、内部复制 */
int32_t chttp_send_reply(chttp_handle_t *handle,
                         const char     *request_id,
                         const char     *reply_json,
                         int32_t        *out_notfound_reason);

#ifdef __cplusplus
}
#endif

#endif /* CHTTP_H */
```

### 3.2 ABI 约定

- v1.6 起所有入参/出参均为 JSON 字符串（或定宽标量）+ 不透明句柄，配置与回复结构体均已移除；`CHTTP_ABI_VERSION` 保留但不再由调用方传入。
- JSON 兼容性规则（适用于配置与回复）：**字段缺失取默认值、未知字段忽略**（向前/向后兼容），不改变字段语义的增补不提升 `abi_version`；只有破坏性 schema 变更才提升 `abi_version` 并在迁移章节（§16 / §17 / §18）给出步骤。
- 数值参数使用定宽整型与 `size_t`（同架构下宽度一致），JSON 内必须为整数；不出现 Rust `bool`、`enum`、`Option` 跨边界传递。
- 所有字符串为 UTF-8；`request_id`、JSON 输出以 NUL 结尾；body 指针不保证 NUL 结尾，必须用长度。
- 库从不跨 FFI 抛 panic：每个导出函数的**整个函数体**（含裸指针解引用之后的全部逻辑）都包在 `catch_unwind(AssertUnwindSafe(...))` 中，panic 转为 `CHTTP_ERR_PANIC` 并记日志。Rust 1.81 起 `extern "C"` 一旦有 panic 逃逸即 abort，因此不允许任何代码或 `Drop` 运行在守卫之外。
- C 侧不得 `free()` 库返回的任何指针；库也不 `free()` C 传入的指针。
- v1.2 变更说明：因库尚未发布、无存量使用者，本版直接修改了函数签名（`get_request` 拆分为 `get_meta` / `get_body`、新增 `discard` 与 `out_notfound_reason` 参数）。**首次发布后**，任何签名或语义的破坏性变更必须提升 `CHTTP_ABI_VERSION`。
- v1.4 变更说明：同上，直接移除 `chttp_reply_t`、`send_reply` 改为 JSON 入参；`CHTTP_ABI_VERSION` 维持 1。若已按 v1.3 头文件编译过调用方，必须按 §16 迁移。
- v1.6 变更说明：同上，移除 `chttp_config_t`、`init` 改为 JSON 入参；`CHTTP_ABI_VERSION` 维持 1。若已按 v1.5 头文件编译过调用方，必须按 §18 迁移。

---

## 4. 接口详解

### 4.1 `chttp_init`

```c
int32_t chttp_init(const char *config_json, chttp_handle_t **out_handle);
```

语义：解析 `config_json`（格式见 §8.3），校验并应用配置，完成 `bind + listen` 与 runtime/接受任务启动，输出句柄。

| 参数 | 约定 |
|---|---|
| `config_json` | 非空、NUL 结尾的 UTF-8 JSON **对象**，字节长度（不含 NUL）≤ 2 MiB；按调用期间借用，库内解析并复制全部配置值，`init` 返回后 C 可释放。`listen_addr` 必填，其余字段可选；非法 JSON / 字段类型或范围错误 → `INVALID_ARG` |
| `out_handle` | 非空；成功时写入非空句柄，失败时写入 `NULL` |

行为：

- 同步阻塞，返回即表示已完成 `bind + listen` 并 spawn 完 runtime 与接受任务。
- `route_patterns` 推荐用 JSON 数组；也接受换行分隔的字符串（兼容 v1.5 写法）。逐项 trim、跳过空项；模式总字节 ≤ 1 MiB 且条数 ≤ 4096，超限或语法非法（未闭合的 `{`、空参数名、重复参数名等）返回 `INVALID_ARG` 且不创建实例；库在 init 期间编译为内存路由表。
- 支持同进程多实例，各自独立 runtime、端口与队列；进程级日志只初始化一次，**`log_filter` 以首个成功实例为准**，后续实例的取值被忽略（并记一条 warn 日志）。
- 失败不留残余资源：JSON 校验失败、bind 失败或 runtime 创建失败均不产生可返回的句柄。

返回：`CHTTP_OK` / `CHTTP_ERR_INVALID_ARG`（JSON 非法或配置值不合法）/ `CHTTP_ERR_INIT_FAILED`（bind / runtime 失败）。

### 4.2 `chttp_poll_request`

```c
int32_t chttp_poll_request(chttp_handle_t *handle,
                           uint64_t       timeout_ms,
                           char          *request_id_buf,
                           size_t         request_id_buf_len,
                           uint64_t      *out_body_len);
```

语义：从队列中**取走**一个请求，把 id 写入调用方缓冲区，并告知原始 body 字节数。取走的请求进入“租约”状态，等待 `get_meta` / `get_body` 读取，或 `discard` 放弃。

| 参数 | 约定 |
|---|---|
| `timeout_ms` | `0` = 非阻塞；`UINT64_MAX` = 无限等待；其他 = 最长等待毫秒数 |
| `request_id_buf` | 调用方分配，库只写，不保留指针 |
| `request_id_buf_len` | 必须 ≥ `CHTTP_ID_MAX_LEN + 1`（65），否则 `INVALID_ARG` 且**不消费任何请求** |
| `out_body_len` | 非空；成功时写入原始 body 字节数（可为 0） |

返回：

| 返回码 | 含义 |
|---|---|
| `CHTTP_OK` | 取到请求，id 与 body_len 已回填 |
| `CHTTP_ERR_TIMEOUT` | 超时且无请求 |
| `CHTTP_ERR_SHUTDOWN` | 句柄正在关闭 / 已关闭 |
| `CHTTP_ERR_INVALID_ARG` | 参数非法（含缓冲区过小） |
| `CHTTP_ERR_PANIC` | 内部 panic 被捕获 |
| `CHTTP_ERR_INTERNAL` | 未归类的库内部错误（任何接口都可能返回，见 §7） |

超时实现：`deadline = now + timeout`，循环执行 `recv_timeout(min(剩余时间, 50ms))`；每轮检查关闭标志，保证 `free` 后 50 ms 内唤醒。使用单调时钟，不受系统时间跳变影响；虚假唤醒通过循环重新计算剩余时间处理。

多线程并发 `poll` 安全，每个请求只交付给一个调用者；有 N 个 poll 线程时**不保证严格 FIFO**。

`poll` 成功是租约项的创建点：出队后立即写入租约表并登记租约到期时间，同时唤醒 handler 的租约计时分支（见 §6）。`poll` 本身不触碰等待项，因此 C 可以在 `poll` 之后直接 `send_reply` 或 `discard`，而不读取任何数据。

### 4.3 `chttp_get_meta`

```c
int32_t chttp_get_meta(chttp_handle_t *handle,
                       const char     *request_id,
                       char           *json_buf,
                       size_t          json_buf_len,
                       size_t         *out_json_len,
                       int32_t        *out_notfound_reason);
```

语义：按 id 读取请求**元信息**，输出为 `request_id` + `raw` + `parsed` 三层结构（格式见 §8.1）：`raw` 为线上原始形态（请求行、原始头行、原始方法/目标/版本），供调试与抓包对账；`parsed` 为规范化结果（scheme、authority、path、query、path_params、headers 等），供业务使用；两层共同覆盖除 body 外的全部请求内容。序列化为 JSON 写入调用方缓冲区。**不消费租约、幂等**：同一 id 可重复调用，首次调用序列化并缓存，之后直接回缓存。函数不阻塞、不跨线程等待。

两阶段取数（探长与实取等价对待）：

1. `json_buf = NULL && json_buf_len = 0` → 探长模式，返回 `CHTTP_ERR_BUFFER_TOO_SMALL`，`*out_json_len` = 所需字符串长度（**不含**结尾 NUL），租约保持不变；
2. `json_buf` 非 NULL 但长度不足 → 同样返回 `CHTTP_ERR_BUFFER_TOO_SMALL` 并回填 `*out_json_len`，租约保持不变，增大缓冲后可重试；
3. 长度足够（`need + 1` 字节）→ `CHTTP_OK`，写 NUL 结尾 JSON，`*out_json_len` = 字符串长度。

| 参数 | 约定 |
|---|---|
| `request_id` | 非空、NUL 结尾、长度 1..63；只读借用 |
| `json_buf` | 可 NULL（仅当 `json_buf_len == 0`） |
| `out_json_len` | 非空；`CHTTP_OK` / `CHTTP_ERR_BUFFER_TOO_SMALL` 时写入长度，其余路径置 0 |
| `out_notfound_reason` | 可 NULL；仅 `NOT_FOUND` 时写入 `CHTTP_NF_*`，其余路径置 0 |

返回：`CHTTP_OK` / `CHTTP_ERR_BUFFER_TOO_SMALL` / `CHTTP_ERR_NOT_FOUND` / `CHTTP_ERR_INVALID_ARG` / `CHTTP_ERR_SHUTDOWN` / `CHTTP_ERR_PANIC` / `CHTTP_ERR_INTERNAL`。

探长与实取之间，租约可能到期或请求总超时；此时实取返回 `CHTTP_ERR_NOT_FOUND`（原因 `LEASE_EXPIRED` / `REQUEST_TIMEOUT`），调用方按“请求已作废”处理即可，不必重试。

### 4.4 `chttp_get_body`

```c
int32_t chttp_get_body(chttp_handle_t *handle,
                       const char     *request_id,
                       uint8_t        *body_buf,
                       size_t          body_buf_len,
                       size_t         *out_body_len,
                       int32_t        *out_notfound_reason);
```

语义：按 id 读取**原始 body 字节**（与网络收到的字节一致，无任何转码）直写调用方缓冲区。**读取成功即消费租约**：同一 id 第二次调用返回 `NOT_FOUND`（原因 `CHTTP_NF_CONSUMED`）。函数不阻塞、不跨线程等待。

- 长度已知：`body_len` 由 `poll` 的 `out_body_len` 与 `get_meta` 的 JSON 告知，正常流程无需探长，按 `body_len` 分配一次缓冲即可。
- 两阶段语义与 `get_meta` 一致：`body_buf = NULL && body_buf_len = 0` → `BUFFER_TOO_SMALL` 回填所需字节数（body 不是字符串，**无 NUL 结尾**）；缓冲不足同码、不消费租约、可重试。
- `body_len == 0` 时探长与实取合一：任意合法调用（含 `NULL, 0`）返回 `CHTTP_OK`、`*out_body_len = 0` 并消费租约。

| 参数 | 约定 |
|---|---|
| `request_id` | 非空、NUL 结尾、长度 1..63 |
| `body_buf` | 可 NULL（仅当 `body_buf_len == 0`） |
| `out_body_len` | 非空；`CHTTP_OK` / `CHTTP_ERR_BUFFER_TOO_SMALL` 时写入长度，其余路径置 0 |
| `out_notfound_reason` | 可 NULL；仅 `NOT_FOUND` 时写入 |

返回：同 `chttp_get_meta`。

并发保护：同一 id 的并发 `get_body`，通过租约项上的原子 CAS 抢占，只有一个线程返回 `CHTTP_OK`，其余返回 `NOT_FOUND`。

### 4.5 `chttp_discard_request`

```c
int32_t chttp_discard_request(chttp_handle_t *handle,
                              const char     *request_id,
                              int32_t        *out_notfound_reason);
```

语义：主动放弃一个已 `poll` 的请求：删除租约项（body 与元信息缓存随即释放），取走等待项并唤醒 handler 立即回 `503 {"error":"request_abandoned"}`。适用于 C 侧缓冲分配失败、路由拒绝等场景，不必等租约超时兜底。函数不阻塞。

- `request_id` 必须来自一次成功的 `poll`，且租约未被消费（`get_body` 成功或此前 `discard` 成功均算消费）。
- 成功返回 `CHTTP_OK`；此后对该 id 的 `get_meta` / `get_body` / `send_reply` 均返回 `NOT_FOUND`（原因 `CONSUMED` / `FINALIZED`）。
- 返回：`CHTTP_OK` / `CHTTP_ERR_NOT_FOUND` / `CHTTP_ERR_INVALID_ARG` / `CHTTP_ERR_SHUTDOWN` / `CHTTP_ERR_PANIC` / `CHTTP_ERR_INTERNAL`。

### 4.6 `chttp_send_reply`

```c
int32_t chttp_send_reply(chttp_handle_t *handle, const char *request_id,
                         const char     *reply_json,
                         int32_t        *out_notfound_reason);
```

语义：按 id 找到等待项，`remove` 后解析 `reply_json`（格式见 §8.2），通过 `oneshot` 把回复交给 handler，由 handler 写出 HTTP 响应。不再接受任何 C 结构体参数。

| 参数 | 约定 |
|---|---|
| `request_id` | 来自一次成功的 `poll`；只读借用，库内复制 |
| `reply_json` | 非空、NUL 结尾的 UTF-8 JSON **对象**；按调用期间借用，库内解析并复制出 header/body；`{}` 表示 200 空响应。非法 JSON 返回 `INVALID_ARG` 且不消费等待项 |
| `out_notfound_reason` | 可 NULL；仅 `NOT_FOUND` 时写入 `CHTTP_NF_*`，其余路径置 0 |

规则：

- 任意线程可调用，可在读取 body 之前、之后或完全不读取（也可改用 `discard` 放弃）。
- **回复成功后立即删除该 id 的租约项**：body 与缓存的元信息随之释放，不再等请求总超时，避免“已回复但内存仍被占住”。
- 同一 id 只有第一次成功；重复回复、超时后回复、客户端断开后回复均返回 `NOT_FOUND`（原因见 `out_notfound_reason`），属正常业务分支，C 侧不应视为致命错误。
- 头字段由库接管：`content-length` / `transfer-encoding` / `connection` 被忽略并告警；未指定 `content-type` 且 body 非空时默认 `text/plain; charset=utf-8`；头名/头值含 CR/LF 直接判非法（防响应拆分）。
- 参数校验失败（`INVALID_ARG`）时**不消费等待项、不写任何响应**，客户端继续等待后续成功回复或超时收尾。**失败上界**：同一 id 连续第 3 次 `INVALID_ARG` 时，库消费等待项并立即回 `500 {"error":"bad_reply"}`（同时删除租约项），此后该 id 一律 `NOT_FOUND`，避免 C 侧持续传错参导致客户端挂满 `request_timeout_ms`。
- 响应写出：handler 收到回复后组装响应并写出，写出阶段受该请求总超时的同一 deadline 约束（超时或写失败则关闭连接并记日志）；`max_inflight` 令牌在**响应写出完成或连接关闭后**释放。

### 4.7 `chttp_free`

```c
void chttp_free(chttp_handle_t *handle);
```

- `NULL` 安全直接返回；非 NULL 只能调用一次，重复调用为未定义行为（文档约束）。
- 流程：置关闭标志 → 停止 accept → 队列中未分发的请求回 503（遍历队列，用已注册的等待项发 503）→ 等待在途请求至多 `shutdown_timeout_ms` → 剩余等待项回 503 → 丢弃租约表 → 关闭 runtime。
- 阻塞到资源释放完毕；期间所有 `poll` 在 50 ms 内返回 `SHUTDOWN`。
- 禁止的情形：在 `poll` / `get_meta` / `get_body` / `discard` / `send_reply` 尚未返回时从其他线程调用 `free`（内部有读写门闸，会等读锁释放，逻辑上安全但会阻塞）；在 `free` 内部触发的代码路径中重入；对同一句柄重复 `free`。

### 4.8 `chttp_local_addr`

```c
int32_t chttp_local_addr(chttp_handle_t *handle, char *buf, size_t buf_len);
```

`listen_addr` 端口填 0 时用于取实际监听地址。缓冲区不足返回 `BUFFER_TOO_SMALL` 并回填所需长度（`buf_len = 0, buf = NULL` 为探长模式）。

---

## 5. 调用顺序与状态机

### 5.1 每个请求的状态

```text
  handler 阶段（Rust）                                C 侧阶段
  ────────────────────────────────────────────────────────────────────────────
  解析 head / body、匹配路由
    ├─ 注册 pending（等待表）          ← 必须早于入队
    ├─ try_send 失败 / 超 max_inflight ───────────────> 503 queue_full
    └─ 入队 ──> QUEUED

                    poll 成功 ──> LEASED ──get_meta──（幂等，仍为 LEASED）
                                    ├── get_body ──> FETCHED
                                    ├── discard ───> 503 request_abandoned
                                    └── 租约到期 ───> 503 request_abandoned
                        （LEASED / FETCHED 超总超时 ──> 504 upstream_timeout）
```

终态与出口：

| 当前状态 | 触发 | 客户端收到 | C 侧可见 |
|---|---|---|---|
| QUEUED / LEASED / FETCHED | `send_reply` 成功 | 正常响应 | `OK` |
| LEASED / FETCHED | 请求总超时 | 504 `upstream_timeout` | `get_meta` / `get_body` / `send_reply` 返回 `NOT_FOUND`（`REQUEST_TIMEOUT`） |
| LEASED | 租约到期 | 503 `request_abandoned` | `get_meta` / `get_body` 返回 `NOT_FOUND`（`LEASE_EXPIRED`） |
| LEASED | `discard` 成功 | 503 `request_abandoned` | 后续调用返回 `NOT_FOUND`（`CONSUMED` / `FINALIZED`） |
| 任意 | 客户端断开 | 无 | `send_reply` 返回 `NOT_FOUND`（`CLIENT_GONE`） |
| 任意 | `free` 期间在途 | 503 `shutting_down` | `poll` 返回 `SHUTDOWN` |
| LEASED / FETCHED | `send_reply` 连续 3 次非法 | 500 `bad_reply` | 第 3 次返回 `INVALID_ARG`，此后 `NOT_FOUND` |

### 5.2 正常时序

```text
C 线程                     库                                    HTTP handler
  │  poll(timeout)          │                                        │
  │────────────────────────>│ 队列出队 -> 租约表(带 TTL)              │
  │<────────────────────────│ OK(id, body_len)                       │
  │  get_meta(id)           │                                        │
  │────────────────────────>│ 租约表命中 -> 序列化元信息（缓存）        │
  │<────────────────────────│ OK(meta json)                          │
  │  get_body(id)           │                                        │
  │────────────────────────>│ 租约表命中 -> 直写原始字节 -> CAS 消费    │
  │<────────────────────────│ OK(body)                                │
  │ （业务处理，可跨线程）    │                                        │
  │  send_reply(id, reply)  │                                        │
  │────────────────────────>│ 等待表 remove -> oneshot.send           │
  │<────────────────────────│ OK                                      │
  │                         │───────────────────────────────────────>│ 组装响应写回
```

### 5.3 必须满足的顺序规则

1. handler 必须在入队**之前**注册等待项；`poll` 只能在入队**之后**建租约。顺序颠倒会造成“回复早到 → 误判 `NOT_FOUND`”。
2. `get_meta` / `get_body` / `discard` / `send_reply` 的 `request_id` 必须来自同一次成功的 `poll_request`，且该 id 未被消费（`get_body` 与 `discard` 消费租约，`send_reply` 与 `discard` 消费等待项，`get_meta` 幂等不消费）。
3. `get_body` 必须早于**租约到期**；`send_reply` / `discard` 必须早于**请求总超时**。租约上限被总超时截断。
4. 允许跳过 `get_meta` / `get_body` 直接 `send_reply`（例如仅凭 id 拒绝请求），或直接 `discard` 放弃；终结后租约随等待项一起删除，不残留到总超时。
5. 同一个 id：`get_body` 最多成功一次；`send_reply` 最多成功一次；`discard` 最多成功一次。

---

## 6. 超时体系

两条独立时钟，全部基于 `std::time::Instant`：

| 时钟 | 起点 | 时长 | 到期后果 |
|---|---|---|---|
| 请求总超时 | handler 收到请求 | `request_timeout_ms` | handler 返回 504；等待项与租约项同时失效（后续 `get_meta` / `get_body` / `reply` 均 `NOT_FOUND`，原因 `REQUEST_TIMEOUT`） |
| 租约超时 | `poll` 成功 | `lease_timeout_ms` | 租约项删除，handler 返回 503 `{"error":"request_abandoned"}`；`get_meta` / `get_body` 返回 `NOT_FOUND`（原因 `LEASE_EXPIRED`） |

补充规则：

- 租约超时从不超过请求总超时：`min(poll_time + lease_timeout_ms, request_deadline)`。
- `poll_request` 的 `timeout_ms` 是“等队列”的时长，与上面两条无关，可以为无限。
- 客户端断开（handler 的 `rx` future 被 drop）时，等待项与租约项立即失效，无需等超时；C 后续 `send_reply` 返回 `NOT_FOUND`。
- 响应写出阶段受总超时的同一 deadline 约束（见 §4.6）：写出超时或写失败（客户端断开）时关闭连接并记日志，`max_inflight` 令牌在写出完成或连接关闭后释放。
- **租约到期的唤醒路径**（缺了它 handler 只能等到总超时才醒）：租约项创建时带 `LeaseSignal { deadline: AtomicU64, notify: tokio::sync::Notify }`；`poll` 写入 deadline 后 `notify_one()`；handler 的 `select!` 在 `rx` / 总超时 / 租约 `sleep_until` 三路中竞速，先到者胜，落败分支立即 drop。
- 清理由两部分完成：handler 的 `select!` 分支在超时发生时写响应并删掉自己那条记录；1 秒粒度的清理任务只做兜底删除（handler 已提前结束但租约/等待项残留），**不承担唤醒职责**。

---

## 7. 参数校验

| 接口 | 检查项 | 返回 | 是否消费状态 |
|---|---|---|---|
| `init` | `config_json` / `out_handle` 为 NULL | `INVALID_ARG` | — |
| | `config_json` 不是合法 JSON、根不是对象、含原始 NUL 字节或超过 2 MiB | `INVALID_ARG` | — |
| | `listen_addr` 缺失 / 类型非 string / 为空或无法解析 | `INVALID_ARG` / `INIT_FAILED` | — |
| | 数值字段类型非整数、或超出 §8.3 的取值范围 | `INVALID_ARG` | — |
| | `route_patterns` 类型非 array/string、元素非 string、语法非法，或超过 1 MiB / 4096 条 | `INVALID_ARG` | — |
| | bind 失败 / runtime 创建失败 | `INIT_FAILED` | — |
| `poll` | `handle` / `request_id_buf` / `out_body_len` 为 NULL | `INVALID_ARG` | 否 |
| | `request_id_buf_len < 65` | `INVALID_ARG` | 否 |
| | 句柄已关闭 | `SHUTDOWN` | 否 |
| `get_meta` | `handle` / `request_id` / `out_json_len` 为 NULL | `INVALID_ARG` | 否 |
| | id 为空串或长度 > 63 | `INVALID_ARG` | 否 |
| | `json_buf == NULL && json_buf_len != 0` | `INVALID_ARG` | 否 |
| | id 不存在 / 已终结 / 已过期 / 已关闭 | `NOT_FOUND` + 原因 | 否（幂等） |
| | 缓冲区不足（探长或实取） | `BUFFER_TOO_SMALL` + 回填长度 | 否，可重试 |
| `get_body` | `handle` / `request_id` / `out_body_len` 为 NULL | `INVALID_ARG` | 否 |
| | id 为空串或长度 > 63 | `INVALID_ARG` | 否 |
| | `body_buf == NULL && body_buf_len != 0` | `INVALID_ARG` | 否 |
| | id 不存在 / 已消费 / 已过期 / 已关闭 | `NOT_FOUND` + 原因 | 否（仅成功消费） |
| | 缓冲区不足 | `BUFFER_TOO_SMALL` + 回填长度 | 否，可重试 |
| `discard` | `handle` / `request_id` 为 NULL | `INVALID_ARG` | 否 |
| | id 为空串或长度 > 63 | `INVALID_ARG` | 否 |
| | id 不存在 / 已消费 / 已超时 / 断开 | `NOT_FOUND` + 原因 | 否 |
| `send_reply` | `handle` / `request_id` / `reply_json` 为 NULL | `INVALID_ARG` | 否（计入失败计数） |
| | `reply_json` 不是合法 JSON、或根不是对象、或含原始 NUL 字节 | `INVALID_ARG` | 否（计入） |
| | `reply_json` 字节长度超过 `max_reply_bytes * 4/3 + max_header_bytes + 64 KiB` | `INVALID_ARG` | 否（计入） |
| | `status` 存在但类型非整数，或不在 `0` / `200..599`（拒绝 1xx） | `INVALID_ARG` | 否（计入） |
| | `headers` 存在但非对象 / value 非 string 或 string 数组 / 数组含非 string / 名或值含 CR/LF；或序列化后超过 `max_header_bytes` | `INVALID_ARG` | 否（计入） |
| | `body` 存在但类型非 string / object / null；object 缺 `encoding` / `data` 或 `encoding != "base64"`；base64 非法；解码/UTF-8 编码后超过 `max_reply_bytes`（`status` 为 204/304 时本项不校验） | `INVALID_ARG` | 否（计入） |
| | 同一 id 连续第 3 次 `INVALID_ARG` | 第 3 次仍返回 `INVALID_ARG`，随后等待项被消费、客户端收 500 `bad_reply` | 是 |
| | id 不存在 / 已回复 / 超时 / 断开 | `NOT_FOUND` + 原因 | 否 |

`request_id` 规范化在入队前完成一次：上游 `X-Request-Id` 若匹配 `[A-Za-z0-9._-]{1,63}` 则复用（重复时追加随机后缀；追加前若原 id 过长则先截断原始部分，保证总长仍 ≤ 63），否则生成 UUIDv4；因此库保证 id 长度恒 ≤ 63。注意这条去重规则需要一个跨请求的在途 id 集合（全局竞争点），是否保留见 §15 #12。

补充约定：

- 头字段条数 v1 不单独设限，由 `max_header_bytes` 总字节上限约束（HTTP 解析器自身的条数上限兜底）。
- `CHTTP_ERR_INTERNAL` 表示无法归类的库内部错误（元信息序列化失败、内部结构不一致等），**任何导出接口都可能返回**，调用方应记日志并按致命错误处理。

---

## 8. 数据格式

### 8.1 请求元信息 JSON（`get_meta` 输出）

输出分为 **raw（线上原始形态，便于调试/对账）** 与 **parsed（规范化结果，供业务使用）** 两层；`request_id` 提到顶层便于对账。两层共同覆盖除 body 外的全部 HTTP 请求内容。

```json
{
  "request_id": "8f14e45f-ceea-467e-b1b2-1c0f0d1e2a3b",
  "raw": {
    "request_line": "GET /users/42/orders?page=2&tag=a&tag=b HTTP/1.1",
    "method": "GET",
    "request_target": "/users/42/orders?page=2&tag=a&tag=b",
    "http_version": "HTTP/1.1",
    "header_lines": [
      "Host: 127.0.0.1:8080",
      "Accept: application/json",
      "Cookie: a=1; b=2"
    ]
  },
  "parsed": {
    "method": "GET",
    "scheme": "http",
    "authority": "127.0.0.1:8080",
    "uri": "/users/42/orders?page=2&tag=a&tag=b",
    "path": "/users/42/orders",
    "query_string": "page=2&tag=a&tag=b",
    "query": {"page": ["2"], "tag": ["a", "b"]},
    "matched_route": "/users/{id}/orders",
    "path_params": {"id": "42"},
    "http_version": "HTTP/1.1",
    "peer_addr": "127.0.0.1:52344",
    "headers": {
      "host": ["127.0.0.1:8080"],
      "accept": ["application/json"],
      "cookie": ["a=1; b=2"]
    },
    "body_len": 0
  }
}
```

顶层字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `request_id` | string | 与 `poll` 返回一致，便于 C 侧对账 |
| `raw` | object | 线上原始形态，见下表；仅用于调试与抓包对账 |
| `parsed` | object | 规范化结果，见下表；业务逻辑应只依赖此层 |

`raw` 层字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `request_line` | string | 原始请求行：`method SP request-target SP HTTP-version`，**不含**结尾 CRLF |
| `method` | string | 方法 token 原样（线上字节，UTF-8 有损替换） |
| `request_target` | string | 线上 request-target 原样（可为 origin-form / absolute-form / asterisk-form） |
| `http_version` | string | 版本 token 原样（如 `HTTP/1.1`） |
| `header_lines` | `array<string>` | 原始头行数组，每行 `"Name: Value"`，**保留名称大小写、出现顺序、重复项与值中的空白**，不含 CRLF；非 UTF-8 字节按 `U+FFFD` 替换（逐字节保真方案见 §15 #22） |

`parsed` 层字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `method` | string | 方法名规范化（大写，如 `GET` / `POST`） |
| `scheme` | string | v1 固定 `"http"`（TLS 为非目标；字段保留以兼容未来版本） |
| `authority` | string / null | 请求目标为 absolute-form 时取其 authority，否则取 `Host` 头；均缺失时为 `null` |
| `uri` | string | 规范化 request-target：origin-form / absolute-form 均取 path + `?` + query；asterisk-form 为 `"*"`；不做解码 |
| `path` | string | 原始**未解码**路径部分；`%2F` 不视为段分隔符（见下方匹配规则） |
| `query_string` | string | `?` 之后的原始字符串；无查询时为 `""`（字段不省略） |
| `query` | object | 解析后的查询参数对象：键百分号解码、`+` 解码为空格；value **一律为数组**，重复键按出现顺序累积，无值键（`?flag`）为 `[""]`；无查询时为 `{}` |
| `matched_route` | string / null | 命中的 `route_patterns` 模式文本；未配置模式或未命中时为 `null` |
| `path_params` | object | 命中模式的捕获段：`{name}` 捕获单段、`{*rest}` 捕获剩余多段；值做百分号解码；未命中时为 `{}` |
| `http_version` | string | `"HTTP/1.1"`（hyper 实际解析结果） |
| `peer_addr` | string | 客户端 `ip:port`；非请求行内容，仅存在于 `parsed` |
| `headers` | object | 键一律小写（`http::HeaderMap` 规范化）；value **一律为数组**，消除单值/多值歧义；值按 UTF-8 解码，HTTP 允许的 obs-text 等非法字节替换为 `U+FFFD`（不逐字节保留，见 §15 #10）；`Cookie` 不单独解析，原样保留以便 C 自行处理（见 §15 #18） |
| `body_len` | number | 原始 body 字节数（与 `poll` 的 `out_body_len` 相同）；body 已读完才可得，仅存在于 `parsed` |

路径参数匹配规则：

- 匹配在入队前完成一次，基于**原始（未解码）路径**逐段比较，大小写敏感；`%2F` 因此不会改变段边界，避免编码绕过。
- 静态段优先于参数段（`matchit` 语义）；同一层同时存在 `{name}` 与 `{*rest}` 时，单段参数优先。
- 捕获值再做百分号解码（非法 `%` 序列保留原字面量；解码后非 UTF-8 以 `U+FFFD` 替换）。
- 未命中任何模式**不改变交付行为**：请求照常入队，`matched_route` 为 `null`、`path_params` 为 `{}`，由 C 决定如何处理（库不做路由策略）。

边界说明：v1 不暴露 HTTP/1.1 trailer 字段（随 body 一同到达，且不属于 head 内容，见 §15 #19）；除 body 与 trailer 外，`raw` + `parsed` 覆盖请求的全部内容。`raw.header_lines` 与 `parsed.headers` 的差异（大小写、顺序、重复键合并）是刻意保留的，方便定位“线上实际收到什么”与“业务实际看到什么”之间的偏差。

body 本体**不进入 JSON**：原始字节经 `chttp_get_body` 直写调用方缓冲区（§4.4），不存在 JSON 重序列化（键序丢失、CPU/内存翻倍）与 base64 ×4/3 膨胀。元信息 JSON 现含 `raw` 与 `parsed` 两份，大小约为 head + URI 的 2 倍量级；探长模式返回真实 `need`，调用方不应按 `max_header_bytes` 静态估算。序列化在第一次 `get_meta` 时惰性执行并缓存，避免对无人读取的请求做无谓序列化。

### 8.2 回复 JSON（`send_reply` 输入）

`reply_json` 是调用方分配的 **NUL 结尾 UTF-8 字符串**，根节点必须是 JSON 对象；库仅在调用期间借用并按调用时长度解析，内部复制出 header 与 body，返回后 C 可立即释放。所有字段均可选；字段缺失按默认值处理，未知字段忽略（可记 debug 日志）。不使用 `abi_version` / `struct_size` / `reserved0`，schema 演进规则见 §3.2。

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `status` | JSON 整数 | 否 | `200` | `0` 为兼容旧调用的别名，等价于 `200`（v1.4 起不推荐）；否则必须落在 `200..599`。`1xx`、浮点数、字符串一律 `INVALID_ARG` |
| `headers` | JSON 对象 | 否 | `{}` | 键为头名（大小写不敏感，库统一小写规范化），value 为 **string 或 string 数组**（数组用于 `set-cookie` 等多值头；空数组表示该头不写出）。含 CR/LF 的名或值判非法；`content-length` / `transfer-encoding` / `connection` 由库接管，传入则忽略并告警；序列化后超过 `max_header_bytes` 判非法 |
| `body` | string / object / `null` | 否 | `null`（空 body） | 见下方「body 的两种表示」；`status` 为 `204` / `304` 时整个字段被忽略（含内容合法性校验），按空实体写出 |

**body 的两种表示（嵌套结构）**

1. **文本**：`body` 为 JSON string，body 字节即该字符串的 UTF-8 编码（不含结尾 NUL）。适用于 JSON、XML、纯文本等。
2. **二进制**：`body` 为 JSON object，形如 `{"encoding": "base64", "data": "..."}`：
   - `encoding`：必填 string，且必须精确为 `"base64"`（标准字母表、带 padding、不含空白/换行，RFC 4648 §4）。
   - `data`：必填 string，为 body 字节的标准 base64 文本；解码后长度不得超过 `max_reply_bytes`。
   - object 内出现其他键按未知字段忽略；缺任一必填键或 `encoding` 取其他值 → `INVALID_ARG`。

**长度与编码约束**

- `reply_json` 字节长度（不含结尾 NUL）上限为 `max_reply_bytes * 4/3 + max_header_bytes + 64 KiB`，超限时在解析前直接返回 `INVALID_ARG`；该上限由既有配置推导，不新增配置字段。
- 解码/UTF-8 编码后的 body 字节数上限为 `max_reply_bytes`；base64 文本本身受上一行总长度上限约束。
- JSON 文本必须是合法 UTF-8，且**不得含原始 NUL 字节**（会截断 C 字符串）；body 中需要 `0x00` 时用 JSON 转义 `\u0000` 表示。
- 字符串中的引号、反斜杠与控制字符必须按 JSON 规则转义；C 侧可用既有 JSON 构建库或 `snprintf` 生成。

**示例**

最小响应（200，空 body）：

```json
{}
```

文本/JSON body 与多值头（等价于旧 `status=200` + `headers_json` + 文本 body）：

```json
{
  "status": 200,
  "headers": {
    "content-type": "application/json; charset=utf-8",
    "set-cookie": ["a=1; Path=/", "b=2; Path=/"],
    "x-trace-id": "abc"
  },
  "body": "{\"ok\":true}"
}
```

二进制 body（例如 PNG 片段）：

```json
{
  "status": 200,
  "headers": {"content-type": "image/png"},
  "body": {"encoding": "base64", "data": "iVBORw0KGgoAAAANSUhEUg=="}
}
```

204 空响应（body 字段可任意存在，库忽略）：

```json
{"status": 204, "body": "ignored"}
```

一致性说明：`headers` 的“string 或 string 数组”表示与 §8.1 请求元信息输出**完全一致**，C 侧可用同一套 JSON 读写辅助函数处理请求与回复；JSON 字符串的借用/复制语义与 `request_id` 入参一致（§9.2），不引入新的释放接口。base64 分支有约 ×4/3 体积与编解码开销；若后续需要大二进制回复的零拷贝通路，按 §9.2 增加成对 buffer 接口，而不是在 ABI 中重新引入结构体。

### 8.3 配置 JSON（`chttp_init` 输入）

`config_json` 是 NUL 结尾的 UTF-8 字符串，根节点必须是 JSON 对象；库在 init 期间借用并按调用时长度解析，复制全部配置值后返回，C 可立即释放。字段名沿用 v1.5 `chttp_config_t` 成员名，便于迁移。除 `listen_addr` 外全部可选；数值字段必须是 JSON 整数（不接受浮点、字符串、bool、null），带默认值的字段填 `0` 表示取默认值。未知字段忽略。

| 字段 | 类型 | 必填 | 默认 | 范围与说明 |
|---|---|---|---|---|
| `listen_addr` | string | 是 | 无 | `"127.0.0.1:8080"` / `"0.0.0.0:8080"` / `"[::]:8080"`；端口 `0` 由系统分配 |
| `log_filter` | string / null | 否 | `null` | `null` 表示库默认过滤级别；进程级只取首个成功实例的值（§4.1） |
| `worker_threads` | integer | 否 | `0`（CPU 核数） | `0` = 自动；显式值需在 `1..1024` |
| `queue_capacity` | integer | 否 | `1024` | `1..1,000,000` |
| `max_inflight` | integer | 否 | `queue_capacity * 2` | `1..10,000,000` |
| `request_timeout_ms` | integer | 否 | `30000` | `0` = 默认；显式值 `1..86,400,000`（24 小时） |
| `lease_timeout_ms` | integer | 否 | `5000` | `0` = 默认；显式值 > 0，实际生效值被总超时截断（§6） |
| `max_body_bytes` | integer | 否 | `8388608`（8 MiB） | `0` = 默认；显式值 > 0，超限回 413 |
| `max_header_bytes` | integer | 否 | `65536`（64 KiB） | `0` = 默认；显式值 > 0，超限回 431，同时作为回复头上限 |
| `shutdown_timeout_ms` | integer | 否 | `5000` | `0` = 默认；显式值 > 0 |
| `max_reply_bytes` | integer | 否 | `8388608`（8 MiB） | `0` = 默认；显式值 > 0，回复 body 解码后上限（§8.2） |
| `route_patterns` | `array<string>` / string | 否 | `[]` | 推荐数组；string 按 `\n` 拆分以兼容 v1.5 换行写法；语法与上限见 §4.1 |

示例（完整配置）：

```json
{
  "listen_addr": "127.0.0.1:8080",
  "log_filter": "info",
  "worker_threads": 4,
  "queue_capacity": 256,
  "max_inflight": 512,
  "request_timeout_ms": 30000,
  "lease_timeout_ms": 5000,
  "max_body_bytes": 1048576,
  "max_header_bytes": 65536,
  "shutdown_timeout_ms": 5000,
  "max_reply_bytes": 1048576,
  "route_patterns": ["/echo/{id}", "/users/{id}/orders/{order_id}"]
}
```

最小配置（其余字段取默认值）：

```json
{"listen_addr": "127.0.0.1:8080"}
```

一致性说明：与 §8.2 相同——字段缺失取默认、未知字段忽略、严格 JSON 整数、NUL 结尾 UTF-8、库只借用不接管所有权。`abi_version` / `struct_size` / `reserved0` 不再传入；`CHTTP_ABI_VERSION` 保留供辅助导出与联调（§15 #16）。配置 JSON 与回复 JSON 均不新增释放接口。

---

## 9. 线程安全与内存所有权

### 9.1 线程安全矩阵

| 函数 | 可并发 | 说明 |
|---|---|---|
| `chttp_init` | 是（不同 `out_handle`） | 内部无共享可变状态 |
| `chttp_poll_request` | 是 | 多线程轮询，每请求单次交付；不保证 FIFO |
| `chttp_get_meta` | 是 | 幂等读取，不消费租约 |
| `chttp_get_body` | 是 | 同一 id 并发只有一个成功 |
| `chttp_discard_request` | 是 | 同一 id 首次生效 |
| `chttp_send_reply` | 是 | 任意线程、任意时刻；同一 id 首次生效 |
| `chttp_free` | 否 | 与其他调用互斥，建议由所有者线程调用 |
| `chttp_local_addr` | 是（只读） | |

实现保障：句柄为 `Arc<Inner>`，每个导出函数进入时取读门闸，`free` 取写门闸；关闭标志为原子量，先置位再取写锁，避免与阻塞中的 `poll` 死锁。

### 9.2 所有权规则

核心原则：**谁分配谁释放；跨边界只借出，不转移。**

| 数据 | 分配方 | 有效范围 | C 侧义务 |
|---|---|---|---|
| `chttp_handle_t*` | Rust | `init` → `free` | 只能由 `chttp_free` 释放，禁止 `free()` |
| `config_json`（入参） | C | 仅 `init` 调用期间 | NUL 结尾 UTF-8 字符串；库内解析并复制全部配置值，`init` 返回后 C 可释放 |
| `request_id_buf` 内容 | C 分配，Rust 写 | 调用方缓冲区 | 自行管理；库不留指针 |
| 元信息 JSON 输出 | C 分配，Rust 写 | 调用方缓冲区 | 同上；幂等，不消费租约 |
| body 输出 | C 分配，Rust 写原始字节 | 调用方缓冲区 | 成功即消费租约 |
| `request_id`（入参） | C | 单次调用 | 库内复制；调用返回后 C 可释放 |
| `reply_json`（入参） | C | 单次调用 | NUL 结尾 UTF-8 字符串；库内解析并复制出 HeaderMap / Bytes；返回后 C 可释放 |
| 库内 payload / 租约项 | Rust | 队列 → 租约 → 消费 | 调用方永远拿不到库内指针 |

推论：

- 整个请求路径（poll / get_meta / get_body / discard / reply）**不需要任何 free 接口**，也不存在“谁释放字符串”的问题。
- 不存在跨分配器释放（MSVC CRT 差异、静态链接 Rust 分配器都不会踩坑）。
- `get_body` 的数据面是“直写调用方缓冲区的一次拷贝、零转码”；若将来需要完全零拷贝（免去这一次拷贝），再单独增加 `chttp_bytes_alloc` / `chttp_bytes_free` 成对接口，而不是复用 `malloc`/`free`。

---

## 10. 异常路径与 HTTP 状态映射

| 场景 | 返回 client | 状态码 | C 侧可见 |
|---|---|---|---|
| 队列满 / 超过 `max_inflight` | `503 {"error":"queue_full"}` | 503 | `poll` 拿不到该请求 |
| body 超过 `max_body_bytes` | `413 {"error":"payload_too_large"}` | 413 | 同上；库 drain 掉已读字节，keep-alive 连接可复用 |
| header 超过 `max_header_bytes` | `431 {"error":"header_too_large"}` | 431 | 同上；若 hyper 无法按 431 收尾，则降级为直接关闭连接并记录日志 |
| poll 后租约到期未 get_body | `503 {"error":"request_abandoned"}` | 503 | `get_meta` / `get_body` 返回 `NOT_FOUND`（`LEASE_EXPIRED`） |
| C 主动 `discard` | `503 {"error":"request_abandoned"}` | 503 | 后续调用 `NOT_FOUND`（`CONSUMED` / `FINALIZED`） |
| 总超时未 reply | `504 {"error":"upstream_timeout"}` | 504 | `get_*` / `reply` 返回 `NOT_FOUND`（`REQUEST_TIMEOUT`） |
| 客户端提前断开 | 无 | — | `send_reply` 返回 `NOT_FOUND` |
| `free` 期间在途 | `503 {"error":"shutting_down"}` | 503 | `poll` 返回 `SHUTDOWN` |
| 库内部 panic | `500 {"error":"internal"}` | 500 | 当前调用返回 `PANIC` |
| 回复 JSON 非法 / 解码后 body 超限 / 头超限 | 不写响应，客户端继续等待（等待项保留可重试） | — | `send_reply` 返回 `INVALID_ARG`，计入失败上界 |
| 同一 id 连续 3 次非法回复 | `500 {"error":"bad_reply"}` | 500 | 第 3 次返回 `INVALID_ARG`，此后 `NOT_FOUND` |

所有错误响应都带 `request_id` 字段（若已知），并写一条带同一 id 的 `tracing` 日志，便于 C 侧对账。

---

## 11. Rust 内部结构

```text
Cargo.toml            crate-type = ["cdylib", "staticlib"]，panic = "unwind"
build.rs              （可选）cbindgen 生成 chttp.h
src/
  lib.rs              extern "C" 导出，统一 catch_unwind 包装
  ffi/
    check.rs          JSON 合法性、字段类型/范围、空指针与长度校验
    init.rs           chttp_init / chttp_free / chttp_local_addr
    config_json.rs    配置 JSON 解析与校验（§8.3）
    poll.rs           chttp_poll_request
    meta.rs           chttp_get_meta（幂等 + 缓存）
    body.rs           chttp_get_body（直写原始字节 + CAS 消费）
    discard.rs        chttp_discard_request
    reply.rs          chttp_send_reply（JSON 解析、含非法回复计数）
  handle.rs           Arc<Inner> + 读写门闸 + 关闭标志
  server/
    mod.rs            axum Router、serve、graceful shutdown
    handler.rs        解析 head/body、匹配路由、注册等待项 → 入队 → select(rx / 总超时 / 租约到期) → 组装响应
    route.rs          route_patterns 编译（matchit）与 path_params 提取
    query.rs          query_string 解析（百分号解码、`+`、数组值）
    ids.rs            request_id 规范化与去重
  queue.rs            crossbeam bounded MPMC（try_send / recv_timeout）
  lease.rs            租约表：DashMap<id, LeasedRequest> + CAS 抢占 + TTL 清理 + 回复即删
  lease_signal.rs     LeaseSignal（deadline + Notify），把租约到期事件送给 handler
  pending.rs          等待表：DashMap<id, PendingEntry（oneshot::Sender + 非法回复计数）>
  json.rs             元信息序列化（raw 请求行/头行 + parsed 规范化字段；body 不编码）
  reply_json.rs       回复 JSON 解析与校验（status / headers / body 文本或 base64）
  error.rs            错误码映射与日志
```

依赖：`axum`、`tokio`(rt-multi-thread, net, sync, time, macros)、`http`、`bytes`、`crossbeam-channel`、`dashmap`、`serde`、`serde_json`、`uuid`、`matchit`、`form_urlencoded`、`base64`、`tracing`、`tracing-subscriber`、`parking_lot`。

关键实现点：

- 队列使用 `crossbeam-channel::bounded`：handler 侧 `try_send` 非阻塞（可安全在 async 上下文调用），C 侧 `recv_timeout` 天然支持超时；不用 `tokio::mpsc`（其阻塞接收不支持超时）。
- `config_json` 在 `init` 调用栈内用 `serde_json` 解析为内部 `Config` 结构，所有字符串（含 `route_patterns` 元素）复制入库；解析失败不创建任何 runtime 或 listener。
- handler 在 `try_send` 成功后只 await，不持锁、不占线程；注册等待项在前、入队在后（顺序见 §2），`select!` 在 `rx` / 总超时 / 租约到期 / 关闭信号间竞速。
- 路径匹配与查询解析在入队前完成一次：`route_patterns` 于 `init` 编译为 `matchit::Router`，按原始（未解码）路径匹配、捕获值再百分号解码；`query_string` 用 `form_urlencoded` 解析为“键 → 数组”。开销只与 URI 长度相关、不随 body 增长，结果随 payload 缓存供 `get_meta` 复用。
- `raw.header_lines` 在 handler 解析阶段保留（名称大小写、顺序、重复项与值中空白），不经过 `HeaderMap` 的小写规范化；`raw` 与 `parsed` 由同一份缓存各序列化一次，探长与实取复用同一结果。
- 响应体用 `bytes::Bytes` 组装，避免多次拷贝；`reply_json` 在 FFI 调用栈内解析一次，header/body 各复制一次进 `HeaderMap` / `Bytes`，base64 分支解码时直接生成最终字节，不再二次拷贝。
- 元信息序列化直接写调用方缓冲区：探长用“只计数”的 `io::Write` 适配器，实取用 `&mut [u8]` 适配器，避免 `serde_json::to_vec` 产生中间 `Vec` 再整体拷贝一次；`get_body` 直写字节，无转码、无中间缓冲。
- `max_inflight` 在入队前用信号量获取、响应写出完成或连接关闭后释放（见 §4.6）；它与 `queue_capacity` 共同构成背压（内存估算见 §12）。
- `#[unsafe(no_mangle)] extern "C"` 函数内不出现 `?` 直接返回，统一转错误码并记日志；edition 2024 起 `no_mangle` 必须包在 `unsafe(...)` 中。

---

## 12. 配置默认值（JSON 字段，schema 见 §8.3）

| 字段 | 默认 | 说明 |
|---|---|---|
| `listen_addr` | 无（必填） | 缺失或为空返回 `INVALID_ARG`；端口 0 由系统分配 |
| `worker_threads` | CPU 核数 | tokio 多线程 runtime；多实例部署时建议显式调小 |
| `queue_capacity` | 1024 | 队列满即 503，形成背压 |
| `max_inflight` | `queue_capacity * 2` | 在途请求信号量（已入队 + 已交付未回复），防并发放大 |
| `request_timeout_ms` | 30000 | 覆盖“等 C 处理 + 回写” |
| `lease_timeout_ms` | 5000 | 覆盖“poll 到 get_body” |
| `max_body_bytes` | 8 MiB | 超限 413 |
| `max_header_bytes` | 64 KiB | 超限 431；同时作为回复头的大小上限 |
| `shutdown_timeout_ms` | 5000 | `free` 阻塞上限 |
| `max_reply_bytes` | 8 MiB | 回复 JSON 中 body 解码/UTF-8 编码后的字节上限，超限 `INVALID_ARG`（计入失败上界）；JSON 文本上限按 `max_reply_bytes * 4/3 + max_header_bytes + 64 KiB` 推导；v1.2 新增，v1.4 起约束对象改为 JSON 内 body |
| `route_patterns` | `[]`（不提取路径参数） | JSON 数组或换行字符串；库内编译，未命中不影响交付；v1.6 起推荐数组写法 |

**内存最坏估算**：入侧 `max_inflight × max_body_bytes`（`max_inflight` 已覆盖“队列中”与“已交付未回复”两部分）；响应写出期间请求体与回复体并存，保守按 `max_inflight × (max_body_bytes + max_reply_bytes)` 叠加估算。租约项与等待项引用同一份 `Bytes`，不重复计算；v1.2 起 body 原始字节直写、无 body 序列化缓存与 base64 膨胀，元信息缓存含 `raw` 与 `parsed` 两份、约为 head + URI 的 2 倍量级（`max_header_bytes` + 请求行长度）。默认值下 2048 × 16 MiB ≈ 32 GiB，`max_body_bytes` / `max_reply_bytes` 调大时必须同步调小 `max_inflight`。

生产参考配置（JSON）：

```json
{"listen_addr":"0.0.0.0:8080","queue_capacity":256,"max_inflight":512,
 "max_body_bytes":1048576,"max_reply_bytes":1048576,
 "route_patterns":["/echo/{id}"]}
```

→ 保守内存约 1 GiB。

---

## 13. 构建与交付

- `cargo build --release` 产出 `chttp.dll` + `chttp.dll.lib` + `chttp.lib`（MSVC）或 `libchttp.so` / `libchttp.a`（Linux）。
- 头文件 `chttp.h` 随库分发；可用 `cbindgen` 生成并与手写版本对比，防止漂移。
- 必须保留 `panic = "unwind"`：`panic = "abort"` 会绕过 `catch_unwind`，直接终止宿主进程。
- MSVC 下 staticlib 须与宿主工程的运行库一致（`/MT` ↔ `crt-static = true`，`/MD` ↔ `crt-static = false`），否则出现 CRT 符号冲突；cdylib 无此约束。
- 建议交付一个 `examples/echo.c`，演示 poll → get → reply 主循环与退出；示例必须检查每次调用的返回码（含探长路径）。

C 侧最小主循环：

```c
chttp_handle_t *h = NULL;
static const char config_json[] =
    "{\"listen_addr\":\"127.0.0.1:8080\","
    "\"route_patterns\":[\"/echo/{id}\"]}";
if (chttp_init(config_json, &h) != CHTTP_OK) return 1;

for (;;) {
    char     id[CHTTP_ID_MAX_LEN + 1];
    uint64_t body_len = 0;
    int32_t  rc = chttp_poll_request(h, 1000, id, sizeof id, &body_len);
    if (rc == CHTTP_ERR_TIMEOUT)  continue;
    if (rc == CHTTP_ERR_SHUTDOWN) break;
    if (rc != CHTTP_OK)           break;

    size_t need = 0;
    /* 探长：返回 BUFFER_TOO_SMALL 才算命中，租约保持不变 */
    if (chttp_get_meta(h, id, NULL, 0, &need, NULL) != CHTTP_ERR_BUFFER_TOO_SMALL)
        continue;
    char *meta = malloc(need + 1);
    if (!meta) { chttp_discard_request(h, id, NULL); continue; }
    if (chttp_get_meta(h, id, meta, need + 1, &need, NULL) != CHTTP_OK) { free(meta); continue; }

    uint8_t *body = malloc(body_len ? (size_t)body_len : 1);
    if (!body) { free(meta); chttp_discard_request(h, id, NULL); continue; }
    size_t n = 0;
    if (chttp_get_body(h, id, body, (size_t)body_len, &n, NULL) != CHTTP_OK) {
        free(meta); free(body); continue;
    }

    /* 业务处理 meta / body ... */

    static const char reply_json[] = "{\"status\":200,"
                                     "\"headers\":{\"content-type\":[\"application/json\"]},"
                                     "\"body\":\"{\\\"ok\\\":true}\"}";
    if (chttp_send_reply(h, id, reply_json, NULL) != CHTTP_OK) { /* 记日志 */ }
    free(meta); free(body);
}
chttp_free(h);
```

---

## 14. 测试计划

| 层级 | 内容 |
|---|---|
| 单元测试 | 队列背压、租约 TTL 与 CAS 抢占、id 规范化去重、配置与回复 JSON 校验（类型/范围/未知字段）、元信息 JSON 序列化（`raw` / `parsed` 一致性、query / path_params）、`send_reply` 失败上界、错误码映射 |
| 集成测试（Rust） | 起真实 listener，用 `reqwest` 发请求，测试进程内直接调导出函数完成 poll/get/reply 闭环 |
| 契约测试（C） | `tests/c/smoke.c` 用 gcc/cl.exe 编译链接，覆盖：`chttp_init` 最小/完整配置 JSON、正常闭环（poll → get_meta → get_body → reply）、poll 超时、租约过期、discard、重复 reply、连续非法回复终结、回复 JSON 解析（文本 / base64 / 未知字段）、free 时唤醒 |
| 并发测试 | 8 poll 线程 × 200 请求，校验每个 id 恰好交付一次、无重复响应 |
| 异常测试 | 配置 JSON 非法（语法 / 根 / `listen_addr` 缺失 / 类型 / 范围 / `route_patterns`）、413 / 431 / 503 / 504 / 500 `bad_reply` 路径、回复 JSON 非法（语法 / 根 / status / headers / base64 / 超限）、客户端中途断开、free 时在途请求 |
| 契约边界 | reply-before-body 竞态（poll 后立刻 reply / discard）、租约到期唤醒、探长与实取之间超时（get_meta / get_body）、非 UTF-8 头值、路径参数边界（原始路径匹配、`%2F` 不分割、未命中模式、`{*rest}` 通配）、`raw.header_lines` 大小写/顺序/重复项保留 |
| 竞态检测 | Linux 下 TSAN；FFI 包装层跑 Miri（不覆盖真实 listener） |
| 性能基准 | req/s 与 p99，body 取 8 KiB / 1 MiB 两档，与直连 axum 对比并存档 |
| 内存 | Linux 下 ASan + LSan；Windows 下 CRT 调试堆 / Application Verifier |

---

## 15. 待确认事项

| # | 问题 | 当前默认 |
|---|---|---|
| 1 | body 编码是否接受 `json / utf8 / base64` 三态？是否改为只支持 JSON、非 JSON 入口 415？ | 已随 v1.2 取消：body 不再编码进 JSON，原始字节交付，问题消失 |
| 2 | 是否增加 `chttp_discard_request(handle, id)`（poll 后主动放弃，立即回 503）？ | 已采纳（v1.2，见 §4.5） |
| 3 | 是否接受两阶段探长模式，还是改为库分配指针 + `chttp_free_buffer`？ | 已定稿：`get_meta` / `get_body` 均沿用探长模式 |
| 4 | `headers` value 一律数组是否可接受？ | 是 |
| 5 | `poll` 是否只返回 `request_id` + `body_len`，还是补 `method` / `uri` / 到达时间？ | 只返回前两项（完整头信息经 `get_meta` 获取，见 §8.1） |
| 6 | 监听方式：库自己 bind TCP（当前设计），还是由 C/上游 yamux 提供连接后交给 hyper 服务？ | 自行 bind；**该决策决定 §2 server 组件形态，建议优先确认** |
| 7 | `request_id` 来源：复用上游 header 还是总是生成 UUID？ | 有合法 `X-Request-Id` 则复用 |
| 8 | 是否需要 TLS / HTTP/2？ | v1 不做 |
| 9 | 目标平台是否只需 Windows MSVC？是否需要 C++ 直接包含？ | 头文件带 `extern "C"`，跨平台 |
| 10 | 非 UTF-8 头值（obs-text）是否需要逐字节保留？ | 否，UTF-8 有损替换为 `U+FFFD` |
| 11 | `get` 是否拆成 `chttp_get_meta` + `chttp_get_body`，避免 JSON 重序列化与 base64 膨胀？ | 已采纳（v1.2，见 §4.3 / §4.4） |
| 12 | 内部 id 是否改为 `uint64_t` 单调 token（JSON 内仍放 UUID），以去掉 `X-Request-Id` 去重表与 65 字节缓冲约束？ | 保持字符串 id |
| 13 | 是否引入 `max_inflight_bytes`，把容量约束从“请求数”改为“字节预算”？ | 不引入，靠 §12 公式约束 |
| 14 | 回复头是否改为扁平数组 `[["name","value"], ...]`，省掉每条回复的 JSON 解析？ | 保持 JSON 对象 |
| 15 | 多实例是否共享同一个 tokio runtime（避免 N × `worker_threads` 线程）？ | 各自独立 |
| 16 | 是否补充 `chttp_strerror(int32_t)` 与 `chttp_abi_version(void)` 两个辅助导出？ | 建议加，确认后补入头文件 |
| 17 | 路径模式是否需要正则/类型约束（如 `{id:\d+}`），是否需要 `{*rest}` 通配？ | 仅 `{name}` 与 `{*rest}`，不做正则约束；匹配基于原始未解码路径（§8.1） |
| 18 | 是否需要把 `Cookie` 头解析为独立 `cookies` 对象？ | 否：`Cookie` 原样保留在 `headers` 中，由 C 自行解析 |
| 19 | 是否需要暴露 HTTP/1.1 trailer 字段？ | 否：v1 不暴露（随 body 到达），如需另加 `get_trailers` |
| 20 | 回复 JSON 解析失败是否立即回 400？ | 否：计入失败上界，第 3 次非法回 500 `bad_reply`（与 v1.3 行为一致） |
| 21 | 大二进制回复是否需要零拷贝通路（避免 base64 ×4/3）？ | v1 不做；按 §9.2 追加成对 buffer 接口，不重新引入结构体 |
| 22 | `raw.header_lines` 是否需要逐字节保真（非 UTF-8 头值 base64）？ | 否：UTF-8 有损替换为 `U+FFFD`；如需逐字节保真另加 `header_lines_base64` 字段 |
| 23 | 配置 JSON 是否支持从文件/环境变量加载？ | 否：由调用方读出后作为字符串传入，库只接受 NUL 结尾 UTF-8 |

---

## 16. 迁移指南：v1.3 → v1.4（`send_reply` JSON 化）

**影响范围**：仅 `chttp_send_reply` 的第三个参数与回复表达方式；`init` / `poll` / `get_meta` / `get_body` / `discard` / `free` / `local_addr` 的签名、返回码、超时与线程安全规则均不变。头文件移除 `chttp_reply_t` 与 `CHTTP_REPLY_MIN_SIZE`，任何引用这两个符号的 C 代码都无法直接编译，必须按本节迁移。`CHTTP_ABI_VERSION` 仍为 1（库未发布）。

**字段映射**

| v1.3 `chttp_reply_t` | v1.4 回复 JSON | 说明 |
|---|---|---|
| `abi_version` / `struct_size` / `reserved0` | 无 | 删除；schema 演进改为“缺失取默认、未知忽略”，见 §3.2 |
| `status = 200` | `"status": 200` 或省略 | 默认即 200；`0` 仍兼容但标记弃用 |
| `status = 204/304` | `"status": 204/304` | body 字段同样被忽略 |
| `headers_json`（JSON 字符串） | `"headers": <该 JSON 对象>` | 原字符串就是对象文本，直接作为 `headers` 的值嵌入，无需改头文件结构 |
| `body` + `body_len`（文本/任意字节） | `"body": "<文本>"` 或 `{"encoding":"base64","data":"..."}` | 文本需按 JSON 转义；二进制需 base64 编码，有 ×4/3 开销（见 §8.2） |
| `body = NULL, body_len = 0` | 省略 `body` 或 `"body": null` | 空响应 |
| 返回值 / `out_notfound_reason` | 不变 | 失败上界（连续 3 次 `INVALID_ARG` → 500 `bad_reply`）不变 |

**迁移前（v1.3）**

```c
static const char payload[] = "{\"ok\":true}";
chttp_reply_t rep = {0};
rep.abi_version  = CHTTP_ABI_VERSION;
rep.struct_size  = sizeof(rep);
rep.status       = 200;
rep.headers_json = "{\"content-type\":[\"application/json\"]}";
rep.body         = (const uint8_t *)payload;
rep.body_len     = sizeof(payload) - 1;
chttp_send_reply(h, id, &rep, NULL);
```

**迁移后（v1.4）**

```c
static const char reply_json[] = "{\"status\":200,"
                                 "\"headers\":{\"content-type\":[\"application/json\"]},"
                                 "\"body\":\"{\\\"ok\\\":true}\"}";
chttp_send_reply(h, id, reply_json, NULL);
```

**迁移步骤**

1. 删除所有 `chttp_reply_t` 变量及其 `abi_version` / `struct_size` / `reserved0` 赋值。
2. 把原 `headers_json` 字符串内容作为 `headers` 字段值嵌入新的 JSON 文本（示例中即原样平铺）。
3. 把原 `body` / `body_len`：文本改写为 JSON 字符串并转义引号、反斜杠、控制字符；二进制先 base64 编码，改写为 `{"encoding":"base64","data":"..."}`。不要手工拼接未转义的用户数据，使用项目已有的 JSON 构建函数。
4. 调用改为 `chttp_send_reply(h, id, reply_json, out_reason)`；`reply_json` 不必堆分配，静态/栈上 NUL 结尾字符串即可，返回后即可复用。
5. 为 `INVALID_ARG` 增加新分支：现在除头和 body 超限外，**JSON 语法错误、根节点非对象、`status` 类型错误、base64 非法**也会返回 `INVALID_ARG`；调用方应记录完整 `reply_json` 的生成上下文以便对账。连续 3 次错误客户端会收到 500 `bad_reply`。
6. 调整任何按 `sizeof(chttp_reply_t)` 做的缓冲区/兼容性判断；回复侧不再有 `struct_size` 概念。
7. 重新编译并跑 §14 契约测试（C 侧 smoke.c）与新增的回复 JSON 用例。

**已知取舍**：v1.3 的 body 指针可传任意二进制且无编码开销；v1.4 统一 JSON 后二进制需 base64，带来约 ×4/3 体积与编解码 CPU 开销。若回复大二进制是常态，请在 §15 #21 上反馈，以便增加与 `get_body` 对称的成对 buffer 接口，而不是回退到结构体。

---

## 17. 迁移指南：v1.4 → v1.5（`get_meta` 分层）

**影响范围**：仅 `get_meta` 输出 JSON 的结构；函数签名、探长/实取两步流程、返回码、缓存与租约语义、其他接口均不变。v1.4 的头文件与库二进制仍可链接（无 ABI 变化），但按扁平字段解析元信息的 C 代码会读不到数据，必须按本节调整。

**字段映射**

| v1.4 顶层字段 | v1.5 位置 | 说明 |
|---|---|---|
| `request_id` | 仍为顶层 | 不变 |
| `method` / `http_version` | `raw` + `parsed` 各一份 | `raw` 为线上原样，`parsed` 为规范化结果；值通常相同，名称大小写可能不同 |
| `uri` / `query_string` / `path` | `parsed` | 规范化语义不变；`raw.request_target` 提供线上原样 request-target |
| `query` / `path_params` / `matched_route` | `parsed` | 解析结果不变 |
| `scheme` / `authority` / `peer_addr` / `body_len` | `parsed` | 不变 |
| `headers` | `parsed.headers` | 规范化结果（小写键、数组值）不变；`raw.header_lines` 新提供原始头行 |
| 无对应项 | `raw.request_line` / `raw.header_lines` | 新增，仅用于调试与抓包对账 |

**迁移步骤**

1. JSON 解析代码从根节点直接取字段，改为先取 `parsed` 对象再取原字段（例如 C 侧 `json_object_get(root, "parsed")` 一层）。
2. 调试/日志代码可改为读取 `raw.request_line` 与 `raw.header_lines`，直接打印线上收到的原始形态；业务逻辑不要依赖 `raw`。
3. `out_json_len` 的探长用法不变；由于 JSON 新增两层对象，探长返回的 `need` 会增大，务必继续按 `need + 1` 分配（不要按 `max_header_bytes` 估算）。
4. 如使用固定深度的 JSON 解析器，确认支持顶层 → `raw`/`parsed` → 字段的两层嵌套（最大深度 2）。
5. 重新编译并跑 §14 契约测试，重点验证 `raw.header_lines` 的顺序/大小写/重复项与 `parsed.headers` 的小写合并结果符合预期。

**兼容性说明**：`CHTTP_ABI_VERSION` 保持 1，头文件与导出函数签名未变；v1.5 属于 JSON schema 的**嵌套化重构**，按 §3.2 的规则本应视作破坏性变更，因库尚未发布而直接改版。若后续已发布版本需要再次调整 schema，必须提升 `CHTTP_ABI_VERSION` 并提供类似本节的迁移指南。

---

## 18. 迁移指南：v1.5 → v1.6（`chttp_init` JSON 化）

**影响范围**：仅 `chttp_init` 的第一个参数；`poll` / `get_meta` / `get_body` / `discard` / `send_reply` / `free` / `local_addr` 的签名与行为不变。头文件移除 `chttp_config_t` 与 `CHTTP_CONFIG_MIN_SIZE`，任何引用这两个符号的调用方代码都必须改写。`CHTTP_ABI_VERSION` 保持 1（库未发布）。

**字段映射**（JSON 字段名与旧结构体成员一一对应）

| v1.5 `chttp_config_t` | v1.6 配置 JSON | 说明 |
|---|---|---|
| `abi_version` / `struct_size` / `reserved0` | 无 | 删除；版本不再由调用方传入，未知字段按 §8.3 忽略 |
| `listen_addr` | `"listen_addr"`（string，必填） | 值不变 |
| `log_filter` | `"log_filter"`（string / null） | `NULL` → `null` 或省略；`""` 仍为有效字符串 |
| `worker_threads` | `"worker_threads"`（integer） | `0` 仍表示自动 |
| `queue_capacity` | `"queue_capacity"`（integer） | 同上 |
| `max_inflight` | `"max_inflight"`（integer） | 同上 |
| `request_timeout_ms` / `lease_timeout_ms` | 同名 integer | `0` 仍表示取默认值 |
| `max_body_bytes` / `max_header_bytes` / `shutdown_timeout_ms` / `max_reply_bytes` | 同名 integer | 同上；声明默认值单位为字节/毫秒 |
| `route_patterns`（换行字符串） | `"route_patterns"`（array<string>，推荐） | 原换行字符串仍可作为 string 传入并兼容拆分；推荐改为数组 |
| 失败返回 | `INVALID_ARG` 覆盖 JSON 非法/类型/范围错误；`INIT_FAILED` 仍为 bind/runtime 失败 | 需在调用方区分处理 |

**迁移前（v1.5）**

```c
chttp_config_t cfg = {0};
cfg.abi_version = CHTTP_ABI_VERSION;
cfg.struct_size = sizeof(cfg);
cfg.listen_addr = "127.0.0.1:8080";
cfg.queue_capacity = 256;
cfg.route_patterns = "/echo/{id}";
chttp_handle_t *h = NULL;
if (chttp_init(&cfg, &h) != CHTTP_OK) return 1;
```

**迁移后（v1.6）**

```c
static const char config_json[] =
    "{\"listen_addr\":\"127.0.0.1:8080\","
    "\"queue_capacity\":256,"
    "\"route_patterns\":[\"/echo/{id}\"]}";
chttp_handle_t *h = NULL;
if (chttp_init(config_json, &h) != CHTTP_OK) return 1;
```

**迁移步骤**

1. 删除 `chttp_config_t` 变量、`abi_version` / `struct_size` / `reserved0` 赋值及任何 `sizeof(cfg)` 判断。
2. 按 §8.3 构造 JSON：先写必填 `listen_addr`，再按需写数值字段；未显式写的字段自动取默认值，不必再填 `0`。
3. `route_patterns` 由换行字符串改为字符串数组（原字符串写法仍兼容，但数组更易读且不需要转义换行）。
4. 修改调用为 `chttp_init(config_json, &h)`；`config_json` 可为静态/栈上字符串，`init` 返回后即可复用或释放，库已复制全部配置。
5. 为 `INVALID_ARG` 增加新分支：JSON 语法错误、根非对象、`listen_addr` 缺失/格式错、数值类型或范围错误、`route_patterns` 非法均返回该码；`INIT_FAILED` 仍只表示 bind/runtime 失败。
6. 重新编译并跑 §14 契约测试（最小配置、完整配置、非法配置三类用例）。

**兼容性说明**：v1.6 是配置入口的破坏性变更，因库尚未发布而直接改版，ABI 版本维持 1；按 §3.2，后续已发布版本再有破坏性变更必须提升 `CHTTP_ABI_VERSION`。
