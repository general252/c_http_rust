# chttp

供 C 语言调用的 Rust HTTP 请求代理库。Rust 侧（axum / hyper + tokio）监听端口并解析 HTTP/1.1 请求，C 侧通过**阻塞轮询**取走请求并返回响应，不需要提供事件循环或回调。

## 特性

- 调用模型：`poll → get_meta → get_body → send_reply / discard`，请求体以原始字节直写调用方缓冲区，不经过 JSON 重编码或 base64 膨胀。
- 元信息：一次 `get_meta` 返回 `raw`（线上原始形态）与 `parsed`（规范化结果）两层 JSON，覆盖除 body 外的全部请求内容，包括 query、路径参数与全部 header。
- 并发与背压：有界 MPMC 请求队列、在途请求上限、租约 TTL 与请求总超时；多实例、多线程并发 poll/get/reply 安全。
- 稳定性：所有导出函数都在 FFI 边界捕获 Rust panic，返回错误码而非终止宿主进程。
- 交付形式：头文件 `chttp.h` + cdylib / staticlib / rlib，供 C/C++ 工程链接。

## 目录结构

| 路径 | 说明 |
| --- | --- |
| `src/` | Rust 库实现：`ffi/` 为 C ABI 层，`server/` 为 axum 服务与请求处理，其余为队列、租约、等待项与 JSON 编解码 |
| `chttp.h` | C ABI 头文件（返回码、错误原因常量与全部导出函数声明） |
| `Makefile` | 顶层构建入口：`build` / `test` / `smoke` / `example` / `run` / `check` |
| `examples/echo.c` | 最小 C 消费者示例：完整演示轮询、读元信息/body、回复与退出 |
| `examples/main.go` | Go 隧道服务器示例：接受 WebSocket + yamux 连接，并开 stream 访问目标 |
| `examples/Makefile` | C 示例构建脚本（Linux/macOS/MinGW，附 MSVC 命令） |
| `examples/README.md` | 两个示例的构建、运行与配合方式 |
| `tests/ffi_flow.rs`、`tests/c/smoke.c` | Rust 集成测试与 C 契约测试 |
| `docs/DESIGN.md` | 接口与实现规范（ABI、状态机、超时、JSON schema、构建交付） |
| `docs/CODE_GUIDE.md` | 代码结构与核心逻辑解读 |

## 快速开始

需要 Rust 1.85+（edition 2024）与 C 编译器（gcc / Clang / MSVC）。

```bash
cargo build --release                 # 产出 target/release 下的动态库与静态库
make -C examples run REQUESTS=1       # 启动 echo 示例，处理 1 个请求后退出
```

在另一个终端发起请求（端口默认为 8080）：

```bash
curl -v -X POST -d 'hello' http://127.0.0.1:8080/echo/42
```

示例中的隧道地址直接写在 `examples/echo.c` 的 config 字面量里：

```c
"\"tunnel_server\":\"ws://127.0.0.1:9000/yamux\","
```

改成实际地址后重新 `make -C examples` 即可；删除该字段即关闭隧道。

MSVC 环境可从 Developer Command Prompt 直接编译示例：

```bat
cl /nologo /W3 /I. examples\echo.c target\release\chttp.dll.lib /Fe:echo.exe
```

C 侧核心循环（完整版本见 `examples/echo.c`）：

```c
chttp_handle_t *h = NULL;
static const char config[] =
    "{\"listen_addr\":\"127.0.0.1:8080\",\"route_patterns\":[\"/echo/{id}\"]}";
if (chttp_init(config, &h) != CHTTP_OK) return 1;

for (;;) {
    char id[CHTTP_ID_MAX_LEN + 1];
    uint64_t body_len = 0;
    int32_t rc = chttp_poll_request(h, 1000, id, sizeof id, &body_len);
    if (rc == CHTTP_ERR_TIMEOUT)  continue;
    if (rc == CHTTP_ERR_SHUTDOWN) break;
    if (rc != CHTTP_OK)           break;

    /* 先用 NULL 缓冲区探长，再取元信息；get_body 成功后消费租约 */
    /* ... 业务处理 ... */

    static const char reply[] = "{\"status\":200,\"body\":\"ok\\n\"}";
    chttp_send_reply(h, id, reply, NULL);
}
chttp_free(h);
```

## API 概览

| 函数 | 作用 |
| --- | --- |
| `chttp_init` / `chttp_free` | 用 JSON 配置创建实例 / 关闭并释放实例 |
| `chttp_local_addr` | 获取实际监听地址（端口传 0 时由系统分配） |
| `chttp_poll_request` | 阻塞轮询一个请求，返回 `request_id` 与 body 长度 |
| `chttp_get_meta` | 读取请求元信息 JSON，幂等、不消费租约；支持 NULL 缓冲区探长 |
| `chttp_get_body` | 读取原始 body 字节，成功即消费租约；支持 NULL 缓冲区探长 |
| `chttp_discard_request` | 主动放弃请求，HTTP 侧立即回 503 `request_abandoned` |
| `chttp_send_reply` | 用 JSON 字符串回复请求并终结等待项 |

错误码（`CHTTP_OK`、`CHTTP_ERR_TIMEOUT`、`CHTTP_ERR_NOT_FOUND`、`CHTTP_ERR_BUFFER_TOO_SMALL` 等）及 `CHTTP_NF_*` 细化原因见 `chttp.h`。`NOT_FOUND` 可通过 `out_notfound_reason` 区分未轮询、租约过期、请求超时、客户端断开等情形。

## 数据格式

配置 JSON（`chttp_init` 输入）最小形式：

```json
{"listen_addr": "127.0.0.1:8080"}
```

全部字段、类型、取值范围与默认值见 `docs/DESIGN.md` §8.3；常用可调项包括 `queue_capacity`（默认 1024）、`max_inflight`（默认 `queue_capacity * 2`）、`request_timeout_ms`（默认 30000）、`lease_timeout_ms`（默认 5000）、`max_body_bytes` / `max_reply_bytes`（默认 8 MiB）与 `route_patterns`。设置非空的 `tunnel_server` 可开启出站 yamux 隧道。

回复 JSON（`chttp_send_reply` 输入）全部字段可选，未知字段忽略：

```json
{
  "status": 200,
  "headers": {"content-type": "application/json; charset=utf-8"},
  "body": "{\"ok\":true}"
}
```

二进制 body 使用 `{"encoding":"base64","data":"..."}` 表示；二进制与文本 body 的完整规则见 `docs/DESIGN.md` §8.2。`get_meta` 输出的元信息 JSON 结构见 `docs/DESIGN.md` §8.1。

## 出站 yamux 隧道

配置 `tunnel_server`（例如 `ws://127.0.0.1:9000/yamux`）后，实例在 HTTP 监听就绪后会在后台建立一条 WebSocket 连接，并以 yamux 客户端身份接收服务器打开的 stream。每条 stream 的第一行必须是 `CONNECT tcp://host:port\r\n`；校验通过后库主动连接目标并双向透传原始字节。`port` 为 `0` 时忽略 `host`，固定连接本实例自身的 HTTP 监听地址。

隧道完全由配置驱动，不增加 C ABI；远端不可达不会让 `chttp_init` 失败，后台按指数退避重连。当前版本只支持 `ws://`，不支持 `wss://`。可用 `tunnel_allow_targets` 限制允许连接的主机/端口/CIDR，留空表示放行全部。更多字段见 `docs/DESIGN.md` §8.3。

配套的服务端示例见 `examples/main.go`：在 `:9000/yamux` 接受 WebSocket，以 yamux 服务器身份开 stream，向 stream 写入 `CONNECT tcp://host:port\r\n` 后双向透传。构建与运行方式见 `examples/README.md`。

## 测试

```bash
cargo test                            # Rust 单元与集成测试
cargo build --release
gcc -I. tests/c/smoke.c -Ltarget/release -lchttp -o smoke.exe   # C 契约测试（gcc / MinGW）
```

MSVC 编译 C 契约测试：

```bat
cl /nologo /W3 /I. tests\c\smoke.c target\release\chttp.dll.lib /Fe:smoke.exe
```

## 限制与注意事项

- HTTP 入站仅支持明文 HTTP/1.1；不支持 TLS、HTTP/2、WebSocket / SSE，请求体全量缓冲后再交付。出站隧道另见上一节。
- 路由仅做模式匹配与路径参数提取，分发、鉴权、限流等策略由 C 侧实现；未命中模式不影响请求交付。
- 库返回的指针/字符串不得由 C 释放；调用方只需释放自己分配的缓冲区。
- `Cargo.toml` 必须保留 `panic = "unwind"`，改用 `abort` 会绕过 FFI 边界的 panic 捕获。
- 跨主机部署时建议绑定回环或内网地址，由上游网关终结 TLS；绑定 `0.0.0.0` 意味着所有可达主机都能提交请求。

## 许可

MIT
