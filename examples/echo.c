/*
 * echo.c — minimal chttp consumer.
 *
 * Usage: echo [port] [max_requests]
 *   port          listen port (default 8080, 0 lets the OS choose)
 *   max_requests  stop after N requests (0 = run until Ctrl+C)
 *
 * The tunnel server is written directly into the config literal in main();
 * remove the tunnel_server field there to disable the outbound tunnel.
 *
 * Build (make):
 *   make -C examples            # or: make -C examples run REQUESTS=1
 * Build (MSVC):
 *   cl /nologo /W3 /I. examples\echo.c target\release\chttp.dll.lib
 * Build (gcc / MinGW):
 *   gcc -I. examples/echo.c -Ltarget/release -lchttp -o echo.exe
 */

#ifdef _MSC_VER
/* localtime() is safe here (single-threaded example); silence MSVC C4996. */
#  define _CRT_SECURE_NO_WARNINGS
#endif

#include "chttp.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static const char *reason_text(int32_t reason)
{
    switch (reason) {
    case CHTTP_NF_NOT_POLLED:      return "not polled";
    case CHTTP_NF_CONSUMED:        return "lease consumed";
    case CHTTP_NF_FINALIZED:       return "already finalized";
    case CHTTP_NF_LEASE_EXPIRED:   return "lease expired";
    case CHTTP_NF_REQUEST_TIMEOUT: return "request timed out";
    case CHTTP_NF_CLIENT_GONE:     return "client gone";
    default:                       return "unknown";
    }
}

int main(int argc, char **argv)
{
    int port = (argc > 1) ? atoi(argv[1]) : 8080;
    int max_requests = (argc > 2) ? atoi(argv[2]) : 0;

    char config[512];
    snprintf(config, sizeof config,
             "{\"listen_addr\":\"127.0.0.1:%d\","
             "\"tunnel_server\":\"ws://127.0.0.1:9000/yamux\","
             "\"route_patterns\":[\"/echo/{id}\"],"
             "\"queue_capacity\":64,\"max_inflight\":128,"
             "\"request_timeout_ms\":30000,\"lease_timeout_ms\":5000}",
             port);

    chttp_handle_t *h = NULL;
    int32_t rc = chttp_init(config, &h);
    if (rc != CHTTP_OK) {
        fprintf(stderr, "chttp_init failed: %d\n", rc);
        return 1;
    }

    char addr[128];
    if (chttp_local_addr(h, addr, sizeof addr) == CHTTP_OK) {
        printf("listening on http://%s\n", addr);
    }
    fflush(stdout);

    int served = 0;
    for (;;) {
        char id[CHTTP_ID_MAX_LEN + 1];
        uint64_t body_len = 0;

        rc = chttp_poll_request(h, 1000, id, sizeof id, &body_len);
        if (rc == CHTTP_ERR_TIMEOUT) {
            continue;
        }
        if (rc == CHTTP_ERR_SHUTDOWN) {
            break;
        }
        if (rc != CHTTP_OK) {
            fprintf(stderr, "chttp_poll_request failed: %d\n", rc);
            break;
        }

        /* Metadata: probe for the size, then fetch it. */
        size_t need = 0;
        rc = chttp_get_meta(h, id, NULL, 0, &need, NULL);
        if (rc != CHTTP_ERR_BUFFER_TOO_SMALL) {
            fprintf(stderr, "get_meta probe failed: %d\n", rc);
            chttp_discard_request(h, id, NULL);
            continue;
        }

        char *meta = (char *)malloc(need + 1);
        if (meta == NULL) {
            chttp_discard_request(h, id, NULL);
            continue;
        }
        size_t meta_len = 0;
        rc = chttp_get_meta(h, id, meta, need + 1, &meta_len, NULL);
        if (rc != CHTTP_OK) {
            fprintf(stderr, "get_meta failed: %d\n", rc);
            free(meta);
            chttp_discard_request(h, id, NULL);
            continue;
        }

        /* Body: length is already known from poll, no probe needed. */
        uint8_t *body = (uint8_t *)malloc(body_len ? (size_t)body_len : 1);
        if (body == NULL) {
            free(meta);
            chttp_discard_request(h, id, NULL);
            continue;
        }
        size_t body_read = 0;
        int32_t reason = 0;
        rc = chttp_get_body(h, id, body, (size_t)body_len, &body_read, &reason);
        if (rc != CHTTP_OK) {
            fprintf(stderr, "get_body failed: %d (%s)\n", rc, reason_text(reason));
            free(meta);
            free(body);
            continue;
        }

        // printf("--- request %s (body_len=%llu) ---\n%s\n", id, (unsigned long long)body_len, meta);
        if (body_read > 0) {
            // printf("body: %.*s\n", (int)body_read, (const char *)body);
        }
        fflush(stdout);

        /* Reply with a text body that carries the current local time.
           `{}` would be a 200 with an empty body. */
        char reply_json[512];
        time_t now = time(NULL);
        struct tm *tmv = localtime(&now);
        if (tmv != NULL) {
            snprintf(reply_json, sizeof reply_json,
                     "{\"status\":200,"
                     "\"headers\":{\"content-type\":\"text/plain; charset=utf-8\"},"
                     "\"body\":\"ok: handled by C at "
                     "%04d-%02d-%02d %02d:%02d:%02d\\n\"}",
                     tmv->tm_year + 1900, tmv->tm_mon + 1, tmv->tm_mday,
                     tmv->tm_hour, tmv->tm_min, tmv->tm_sec);
        } else {
            snprintf(reply_json, sizeof reply_json,
                     "{\"status\":200,"
                     "\"headers\":{\"content-type\":\"text/plain; charset=utf-8\"},"
                     "\"body\":\"ok: handled by C\\n\"}");
        }

        reason = 0;
        rc = chttp_send_reply(h, id, reply_json, &reason);
        if (rc != CHTTP_OK) {
            fprintf(stderr, "send_reply failed: %d (%s)\n", rc, reason_text(reason));
        }

        free(meta);
        free(body);

        served++;
        if (max_requests > 0 && served >= max_requests) {
            break;
        }
    }

    chttp_free(h);
    printf("stopped after %d request(s)\n", served);
    return 0;
}
