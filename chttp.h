#ifndef CHTTP_H
#define CHTTP_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ================= 版本与常量 ================= */
#define CHTTP_ABI_VERSION   1u   /* ABI 版本标识 */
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
/* 配置通过 JSON 字符串传递（schema 见规范 §8.3） */

/* ================= 回复 ================= */
/* 回复通过 JSON 字符串传递（schema 见规范 §8.2） */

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
