# 示例

`examples/` 下有 C 与 Go 两个示例，分别对应 chttp 的两端：

| 文件 | 说明 |
| --- | --- |
| `echo.c` | C 侧消费者：初始化实例、轮询请求、读元信息与 body、回复、退出 |
| `main.go` | Go 侧隧道服务器：接受 chttp 的出站 WebSocket + yamux 连接，并主动开 stream 访问目标 |
| `Makefile` | C 示例的构建与运行脚本 |

## C 示例：echo

需要先构建库（在仓库根目录执行 `make`，或 `cargo build --release`），然后：

```bash
make                      # 生成 echo，自动链接 ../target/release 下的库
make run                  # 监听 127.0.0.1:8080
make run REQUESTS=1       # 处理 1 个请求后退出
make run PORT=9090        # 换端口
```

另一个终端发起请求：

```bash
curl -v -X POST -d 'hello' http://127.0.0.1:8080/echo/42
```

隧道地址写在 `echo.c` 顶部的 config 字面量里（默认 `ws://127.0.0.1:9000/yamux`），改写后重新 `make` 即可；删除 `tunnel_server` 字段则关闭隧道。`make` 通过 `LIBDIR=` 可指定其他库目录，MSVC 编译命令见 `Makefile` 末尾注释。

## Go 示例：隧道服务器

`main.go` 实现 chttp 隧道协议的服务端：

- 在 `:9000/yamux` 提供 WebSocket 端点，每条连接以 yamux 服务器身份建立 session；
- 需要访问目标时调用 `OpenStream("tcp://host:port")`，向新 stream 写入一行 `CONNECT tcp://host:port\r\n`，之后该 stream 就是到目标的原始字节通道；
- 示例在第一条隧道连上后启动一个循环，每 5 秒通过隧道向 `180.76.199.86:443` 发起 HTTPS GET 并打印响应体。

要求 Go 1.26+。首次构建先拉取依赖：

```bash
go mod tidy
go run main.go                      # 直接运行
go build -o tunnel-server main.go   # 或构建可执行文件
```

目录里还有 C 源码（`echo.c`），所以 `go build .` / `go run .` 会报 `C source files not allowed`；按上面的方式显式指定 `main.go` 即可。

配合 chttp 使用：先启动 `main.go`，再以配置 `"tunnel_server":"ws://127.0.0.1:9000/yamux"` 启动 C 示例：

```bash
go run main.go                       # 终端 1：隧道服务器
make -C examples run REQUESTS=1      # 终端 2（仓库根目录）：C 示例
```

`main.go` 里的目标 IP 与签名 URL 都是演示占位值（签名可能过期），实际使用时替换为自己的地址；示例为方便演示关闭了 TLS 证书校验，生产环境应恢复校验。
