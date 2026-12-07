/*
 * smoke.c — C contract test for chttp.
 *
 * Starts a real instance, sends one HTTP request from a background thread,
 * completes poll -> get_meta -> get_body -> send_reply through the public ABI
 * and verifies the response and the error paths.
 *
 * Build (MSVC):
 *   cl /nologo /W3 /I. tests\c\smoke.c target\release\chttp.dll.lib
 * Build (gcc / MinGW):
 *   gcc -I. tests/c/smoke.c -Ltarget/release -lchttp -o smoke.exe
 */

#include "chttp.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#  define WIN32_LEAN_AND_MEAN
#  include <winsock2.h>
#  include <ws2tcpip.h>
#  include <windows.h>
typedef SOCKET sock_t;
typedef HANDLE thread_t;
#  define THREAD_RET DWORD WINAPI
#  define close_socket closesocket
#  define thread_create(handle, fn, arg) \
        (*(handle) = CreateThread(NULL, 0, (fn), (arg), 0, NULL))
#  define thread_join(handle) \
        (WaitForSingleObject((handle), 15000), CloseHandle(handle))
#else
#  include <arpa/inet.h>
#  include <netinet/in.h>
#  include <pthread.h>
#  include <sys/socket.h>
#  include <unistd.h>
typedef int sock_t;
typedef pthread_t thread_t;
#  define THREAD_RET void *
#  define INVALID_SOCKET (-1)
#  define close_socket close
#  define thread_create(handle, fn, arg) pthread_create((handle), NULL, (fn), (arg))
#  define thread_join(handle) pthread_join((handle), NULL)
#endif

static int g_port = 0;
static char g_response[8192];

static THREAD_RET client_thread(void *arg)
{
    (void)arg;
    sock_t sock;
    struct sockaddr_in addr;
    char request[256];
    int sent = 0;

    memset(g_response, 0, sizeof g_response);

    sock = socket(AF_INET, SOCK_STREAM, 0);
    if (sock == INVALID_SOCKET) {
        return 0;
    }
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons((unsigned short)g_port);
    addr.sin_addr.s_addr = inet_addr("127.0.0.1");

    if (connect(sock, (struct sockaddr *)&addr, sizeof addr) != 0) {
        close_socket(sock);
        return 0;
    }

    snprintf(request, sizeof request,
             "GET /echo/42?tag=a&tag=b HTTP/1.1\r\n"
             "Host: 127.0.0.1\r\n"
             "Connection: close\r\n\r\n");
    if (send(sock, request, (int)strlen(request), 0) > 0) {
        sent = 1;
    }
    if (sent) {
        int total = 0;
        for (;;) {
            int n = recv(sock, g_response + total,
                         (int)(sizeof g_response - 1 - (size_t)total), 0);
            if (n <= 0) {
                break;
            }
            total += n;
            if ((size_t)total >= sizeof g_response - 1) {
                break;
            }
        }
        g_response[total] = '\0';
    }

    close_socket(sock);
    return 0;
}

static int fail(const char *what, int32_t rc)
{
    fprintf(stderr, "FAIL: %s (rc=%d)\n", what, (int)rc);
    return 1;
}

int main(void)
{
    chttp_handle_t *h = NULL;
    int32_t rc;
    char addr[128];
    const char *colon;
    thread_t client;
    char id[CHTTP_ID_MAX_LEN + 1];
    uint64_t body_len = 0;
    size_t need = 0;
    size_t meta_len = 0;
    size_t body_read = 0;
    int32_t reason = 0;
    char *meta = NULL;

#ifdef _WIN32
    WSADATA wsa;
    if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) {
        fprintf(stderr, "FAIL: WSAStartup\n");
        return 1;
    }
#endif

    /* ---- init (full config) ---- */
    rc = chttp_init("{\"listen_addr\":\"127.0.0.1:0\","
                    "\"log_filter\":\"warn\","
                    "\"worker_threads\":2,"
                    "\"queue_capacity\":8,"
                    "\"max_inflight\":16,"
                    "\"request_timeout_ms\":8000,"
                    "\"lease_timeout_ms\":4000,"
                    "\"max_body_bytes\":1048576,"
                    "\"max_header_bytes\":65536,"
                    "\"shutdown_timeout_ms\":2000,"
                    "\"max_reply_bytes\":1048576,"
                    "\"route_patterns\":[\"/echo/{id}\"]}",
                    &h);
    if (rc != CHTTP_OK) {
        return fail("chttp_init", rc);
    }

    /* ---- invalid configuration must not create an instance ---- */
    {
        chttp_handle_t *bad = (chttp_handle_t *)0x1;
        rc = chttp_init("{\"worker_threads\":1}", &bad);
        if (rc != CHTTP_ERR_INVALID_ARG || bad != NULL) {
            chttp_free(h);
            return fail("chttp_init(missing listen_addr)", rc);
        }
    }

    /* ---- local address ---- */
    memset(addr, 0, sizeof addr);
    rc = chttp_local_addr(h, addr, sizeof addr);
    if (rc != CHTTP_OK) {
        chttp_free(h);
        return fail("chttp_local_addr", rc);
    }
    colon = strrchr(addr, ':');
    if (colon == NULL) {
        chttp_free(h);
        return fail("local address has no port", 0);
    }
    g_port = atoi(colon + 1);
    if (g_port <= 0) {
        chttp_free(h);
        return fail("invalid local port", 0);
    }
    printf("listening on %s\n", addr);

    /* ---- too-small id buffer is rejected without consuming a request ---- */
    {
        char tiny[8];
        uint64_t zero = 0;
        rc = chttp_poll_request(h, 0, tiny, sizeof tiny, &zero);
        if (rc != CHTTP_ERR_INVALID_ARG) {
            chttp_free(h);
            return fail("chttp_poll_request(short buffer)", rc);
        }
    }

    /* ---- normal round trip ---- */
    if (thread_create(&client, client_thread, NULL) == 0) {
        chttp_free(h);
        return fail("create client thread", 0);
    }

    rc = chttp_poll_request(h, 5000, id, sizeof id, &body_len);
    if (rc != CHTTP_OK) {
        chttp_free(h);
        return fail("chttp_poll_request", rc);
    }
    if (body_len != 0) {
        chttp_free(h);
        return fail("unexpected body length", (int32_t)body_len);
    }

    /* Probe mode reports the required size and keeps the lease. */
    rc = chttp_get_meta(h, id, NULL, 0, &need, NULL);
    if (rc != CHTTP_ERR_BUFFER_TOO_SMALL || need == 0) {
        chttp_free(h);
        return fail("chttp_get_meta(probe)", rc);
    }

    meta = (char *)malloc(need + 1);
    if (meta == NULL) {
        chttp_free(h);
        return fail("malloc(meta)", 0);
    }
    rc = chttp_get_meta(h, id, meta, need + 1, &meta_len, NULL);
    if (rc != CHTTP_OK) {
        free(meta);
        chttp_free(h);
        return fail("chttp_get_meta", rc);
    }
    if (strstr(meta, "\"request_id\": \"") == NULL ||
        strstr(meta, "/echo/{id}") == NULL ||
        strstr(meta, "\"path\": \"/echo/42\"") == NULL ||
        strstr(meta, "\"tag\"") == NULL ||
        strstr(meta, "\"query_string\": \"tag=a&tag=b\"") == NULL ||
        strstr(meta, "\"raw\"") == NULL) {
        fprintf(stderr, "meta json: %s\n", meta);
        free(meta);
        chttp_free(h);
        return fail("meta content", 0);
    }

    /* Empty body: probe and real read are the same and consume the lease. */
    rc = chttp_get_body(h, id, NULL, 0, &body_read, &reason);
    if (rc != CHTTP_OK || body_read != 0) {
        free(meta);
        chttp_free(h);
        return fail("chttp_get_body(empty)", rc);
    }

    /* The lease is consumed now. */
    rc = chttp_get_body(h, id, NULL, 0, &body_read, &reason);
    if (rc != CHTTP_ERR_NOT_FOUND || reason != CHTTP_NF_CONSUMED) {
        free(meta);
        chttp_free(h);
        return fail("chttp_get_body(second read)", rc);
    }

    /* Reply with a text body. */
    reason = 0;
    rc = chttp_send_reply(h, id,
                          "{\"status\":200,"
                          "\"headers\":{\"content-type\":\"text/plain\"},"
                          "\"body\":\"hello from C\"}",
                          &reason);
    if (rc != CHTTP_OK) {
        free(meta);
        chttp_free(h);
        return fail("chttp_send_reply", rc);
    }

    /* Duplicate reply is a normal NOT_FOUND. */
    rc = chttp_send_reply(h, id, "{}", &reason);
    if (rc != CHTTP_ERR_NOT_FOUND || reason != CHTTP_NF_FINALIZED) {
        free(meta);
        chttp_free(h);
        return fail("chttp_send_reply(duplicate)", rc);
    }

    /* Invalid reply JSON is rejected (three times terminate the request, but the
       request is already finalized here, so this is NOT_FOUND instead). */
    rc = chttp_send_reply(h, id, "not json", &reason);
    if (rc != CHTTP_ERR_NOT_FOUND) {
        free(meta);
        chttp_free(h);
        return fail("chttp_send_reply(after finalize)", rc);
    }

    thread_join(client);
    if (strstr(g_response, "HTTP/1.1 200") == NULL ||
        strstr(g_response, "hello from C") == NULL) {
        fprintf(stderr, "response: %s\n", g_response);
        free(meta);
        chttp_free(h);
        return fail("HTTP response", 0);
    }

    /* Unknown id -> NOT_FOUND / NOT_POLLED. */
    rc = chttp_discard_request(h, "does-not-exist", &reason);
    if (rc != CHTTP_ERR_NOT_FOUND || reason != CHTTP_NF_NOT_POLLED) {
        free(meta);
        chttp_free(h);
        return fail("chttp_discard_request(unknown)", rc);
    }

    free(meta);
    chttp_free(h);

#ifdef _WIN32
    WSACleanup();
#endif
    printf("PASS\n");
    return 0;
}
