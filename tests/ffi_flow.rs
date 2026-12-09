//! End-to-end tests driving the exported C ABI from Rust with a raw TCP client.
//!
//! Each test starts a real listener on port 0, sends a real HTTP request from a
//! separate thread and completes the poll → get_meta → get_body → reply loop
//! through the FFI entry points.

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::raw::c_char;
use std::ptr;
use std::thread;
use std::time::Duration;

use chttp::chttp_handle;

#[allow(improper_ctypes)]
unsafe extern "C" {
    fn chttp_init(config_json: *const c_char, out_handle: *mut *mut chttp_handle) -> i32;
    fn chttp_free(handle: *mut chttp_handle);
    fn chttp_local_addr(handle: *mut chttp_handle, buf: *mut c_char, buf_len: usize) -> i32;
    fn chttp_poll_request(
        handle: *mut chttp_handle,
        timeout_ms: u64,
        request_id_buf: *mut c_char,
        request_id_buf_len: usize,
        out_body_len: *mut u64,
    ) -> i32;
    fn chttp_get_meta(
        handle: *mut chttp_handle,
        request_id: *const c_char,
        json_buf: *mut c_char,
        json_buf_len: usize,
        out_json_len: *mut usize,
        out_notfound_reason: *mut i32,
    ) -> i32;
    fn chttp_get_body(
        handle: *mut chttp_handle,
        request_id: *const c_char,
        body_buf: *mut u8,
        body_buf_len: usize,
        out_body_len: *mut usize,
        out_notfound_reason: *mut i32,
    ) -> i32;
    fn chttp_discard_request(
        handle: *mut chttp_handle,
        request_id: *const c_char,
        out_notfound_reason: *mut i32,
    ) -> i32;
    fn chttp_send_reply(
        handle: *mut chttp_handle,
        request_id: *const c_char,
        reply_json: *const c_char,
        out_notfound_reason: *mut i32,
    ) -> i32;
}

const OK: i32 = 0;
const ERR_INVALID_ARG: i32 = -1;
const ERR_NOT_FOUND: i32 = -3;
const ERR_TIMEOUT: i32 = -7;
const ERR_BUFFER_TOO_SMALL: i32 = -8;
const ERR_SHUTDOWN: i32 = -4;

const NF_CONSUMED: i32 = 2;
const NF_FINALIZED: i32 = 3;
const NF_LEASE_EXPIRED: i32 = 4;
const NF_REQUEST_TIMEOUT: i32 = 5;

/// Owns a library instance and frees it on drop.
struct Instance {
    handle: *mut chttp_handle,
    addr: String,
    freed: bool,
}

impl Instance {
    fn start(config: &str) -> Self {
        let config = CString::new(config).unwrap();
        let mut handle: *mut chttp_handle = ptr::null_mut();
        let rc = unsafe { chttp_init(config.as_ptr(), &mut handle) };
        assert_eq!(rc, OK, "chttp_init failed");
        assert!(!handle.is_null());

        let mut addr_buf = [0 as c_char; 128];
        let rc = unsafe { chttp_local_addr(handle, addr_buf.as_mut_ptr(), addr_buf.len()) };
        assert_eq!(rc, OK, "chttp_local_addr failed");
        let addr = unsafe { std::ffi::CStr::from_ptr(addr_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        Self {
            handle,
            addr,
            freed: false,
        }
    }

    fn free_now(&mut self) {
        if !self.freed {
            unsafe { chttp_free(self.handle) };
            self.freed = true;
        }
    }

    /// Send a raw HTTP request on a background thread, returning the full
    /// response once the connection is closed.
    fn request_raw(&self, raw: Vec<u8>) -> thread::JoinHandle<Vec<u8>> {
        let addr = self.addr.clone();
        thread::spawn(move || {
            let mut stream = TcpStream::connect(&addr).expect("connect failed");
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            stream.write_all(&raw).expect("write failed");
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out);
            out
        })
    }

    fn request(&self, raw: Vec<u8>) -> thread::JoinHandle<String> {
        let handle = self.request_raw(raw);
        thread::spawn(move || String::from_utf8_lossy(&handle.join().unwrap()).into_owned())
    }

    fn poll(&self, timeout_ms: u64) -> (i32, String, u64) {
        let mut id_buf = [0 as c_char; 65];
        let mut body_len = 0u64;
        let rc = unsafe {
            chttp_poll_request(
                self.handle,
                timeout_ms,
                id_buf.as_mut_ptr(),
                id_buf.len(),
                &mut body_len,
            )
        };
        let id = if rc == OK {
            unsafe { std::ffi::CStr::from_ptr(id_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        } else {
            String::new()
        };
        (rc, id, body_len)
    }

    fn meta(&self, id: &str) -> (i32, String, i32) {
        let id = CString::new(id).unwrap();
        let mut need = 0usize;
        let mut reason = 0i32;
        let rc = unsafe {
            chttp_get_meta(
                self.handle,
                id.as_ptr(),
                ptr::null_mut(),
                0,
                &mut need,
                &mut reason,
            )
        };
        if rc != ERR_BUFFER_TOO_SMALL {
            return (rc, String::new(), reason);
        }
        let mut buf = vec![0 as c_char; need + 1];
        let mut written = 0usize;
        let rc = unsafe {
            chttp_get_meta(
                self.handle,
                id.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
                &mut reason,
            )
        };
        let text = if rc == OK {
            String::from_utf8_lossy(unsafe {
                std::slice::from_raw_parts(buf.as_ptr() as *const u8, written)
            })
            .into_owned()
        } else {
            String::new()
        };
        (rc, text, reason)
    }

    fn body(&self, id: &str) -> (i32, Vec<u8>, i32) {
        let id = CString::new(id).unwrap();
        let mut need = 0usize;
        let mut reason = 0i32;
        let rc = unsafe {
            chttp_get_body(
                self.handle,
                id.as_ptr(),
                ptr::null_mut(),
                0,
                &mut need,
                &mut reason,
            )
        };
        if rc == OK {
            return (rc, Vec::new(), reason);
        }
        if rc != ERR_BUFFER_TOO_SMALL {
            return (rc, Vec::new(), reason);
        }
        let mut buf = vec![0u8; need.max(1)];
        let mut written = 0usize;
        let rc = unsafe {
            chttp_get_body(
                self.handle,
                id.as_ptr(),
                buf.as_mut_ptr(),
                need,
                &mut written,
                &mut reason,
            )
        };
        buf.truncate(written);
        (rc, buf, reason)
    }

    fn reply(&self, id: &str, json: &str) -> (i32, i32) {
        let id = CString::new(id).unwrap();
        let json = CString::new(json).unwrap();
        let mut reason = 0i32;
        let rc = unsafe { chttp_send_reply(self.handle, id.as_ptr(), json.as_ptr(), &mut reason) };
        (rc, reason)
    }

    fn discard(&self, id: &str) -> (i32, i32) {
        let id = CString::new(id).unwrap();
        let mut reason = 0i32;
        let rc = unsafe { chttp_discard_request(self.handle, id.as_ptr(), &mut reason) };
        (rc, reason)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.free_now();
    }
}

fn json(s: &str) -> serde_json::Value {
    serde_json::from_str(s).expect("invalid json")
}

const GET_WITH_ROUTE: &str = "GET /users/42/orders?page=2&tag=a&tag=b HTTP/1.1\r\n\
     Host: 127.0.0.1\r\n\
     X-Request-Id: trace-42\r\n\
     X-Custom-Case: Value\r\n\
     X-Dup: a\r\n\
     X-Dup: b\r\n\
     Connection: close\r\n\r\n";

const BASE_CONFIG: &str = r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":8000,"lease_timeout_ms":4000,"route_patterns":["/users/{id}/orders"]}"#;

#[test]
fn metadata_and_body_roundtrip() {
    let instance = Instance::start(BASE_CONFIG);
    let client = instance.request(
        b"POST /users/42/orders?page=2&tag=a&tag=b HTTP/1.1\r\n\
          Host: 127.0.0.1\r\n\
          X-Request-Id: trace-42\r\n\
          X-Custom-Case: Value\r\n\
          X-Dup: a\r\n\
          X-Dup: b\r\n\
          Content-Length: 11\r\n\
          Connection: close\r\n\r\n\
          hello world"
            .to_vec(),
    );

    let (rc, id, body_len) = instance.poll(5000);
    assert_eq!(rc, OK);
    assert_eq!(id, "trace-42");
    assert_eq!(body_len, 11);

    let (rc, meta_text, reason) = instance.meta(&id);
    assert_eq!(rc, OK, "meta failed reason={reason}");
    // The JSON returned to C is pretty-printed (indented), not compact.
    assert!(
        meta_text.contains("\n  \""),
        "meta is not formatted: {meta_text}"
    );
    let meta = json(&meta_text);
    assert_eq!(meta["request_id"], "trace-42");
    assert_eq!(meta["parsed"]["method"], "POST");
    assert_eq!(meta["parsed"]["scheme"], "http");
    assert_eq!(meta["parsed"]["authority"], "127.0.0.1");
    assert_eq!(meta["parsed"]["path"], "/users/42/orders");
    assert_eq!(meta["parsed"]["query_string"], "page=2&tag=a&tag=b");
    assert_eq!(meta["parsed"]["query"]["tag"][0], "a");
    assert_eq!(meta["parsed"]["query"]["tag"][1], "b");
    assert_eq!(meta["parsed"]["matched_route"], "/users/{id}/orders");
    assert_eq!(meta["parsed"]["path_params"]["id"], "42");
    assert_eq!(meta["parsed"]["body_len"], 11);
    assert_eq!(meta["parsed"]["headers"]["x-dup"][0], "a");
    assert_eq!(meta["parsed"]["headers"]["x-dup"][1], "b");
    assert_eq!(meta["parsed"]["headers"]["x-custom-case"][0], "Value");
    assert!(meta["parsed"]["peer_addr"].as_str().unwrap().contains(':'));

    // Raw layer preserves case, order and duplicates.
    assert_eq!(
        meta["raw"]["request_line"],
        "POST /users/42/orders?page=2&tag=a&tag=b HTTP/1.1"
    );
    let lines = meta["raw"]["header_lines"].as_array().unwrap();
    assert!(lines.iter().any(|line| line == "X-Custom-Case: Value"));
    let dup_positions: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.as_str().unwrap().starts_with("X-Dup:"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(dup_positions, vec![dup_positions[0], dup_positions[0] + 1]);

    // Meta is idempotent.
    let (rc, meta2, _) = instance.meta(&id);
    assert_eq!(rc, OK);
    assert_eq!(meta, json(&meta2));

    let (rc, body, _) = instance.body(&id);
    assert_eq!(rc, OK);
    assert_eq!(body, b"hello world");

    // A second read is rejected.
    let (rc, _, reason) = instance.body(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_CONSUMED);

    let (rc, reason) = instance.reply(
        &id,
        r#"{"status":200,"headers":{"content-type":"application/json"},"body":"{\"ok\":true}"}"#,
    );
    assert_eq!(rc, OK, "reply failed reason={reason}");

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("{\"ok\":true}"), "{response}");
    assert!(response.to_lowercase().contains("application/json"));
}

#[test]
fn poll_times_out_without_requests() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":2000,"lease_timeout_ms":1000}"#,
    );
    let (rc, _, _) = instance.poll(150);
    assert_eq!(rc, ERR_TIMEOUT);

    // Non-blocking poll also times out.
    let (rc, _, _) = instance.poll(0);
    assert_eq!(rc, ERR_TIMEOUT);
}

#[test]
fn reply_without_reading_body() {
    let instance = Instance::start(BASE_CONFIG);
    let client = instance.request(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(5000);
    assert_eq!(rc, OK);

    let (rc, _) = instance.reply(&id, "{}");
    assert_eq!(rc, OK);

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    // Terminal state is reported precisely.
    let (rc, _, reason) = instance.meta(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_FINALIZED);

    let (rc, reason) = instance.reply(&id, "{}");
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_FINALIZED);
}

#[test]
fn discard_abandons_the_request() {
    let instance = Instance::start(BASE_CONFIG);
    let client = instance.request(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(5000);
    assert_eq!(rc, OK);
    let (rc, _) = instance.discard(&id);
    assert_eq!(rc, OK);

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("request_abandoned"), "{response}");

    let (rc, _, reason) = instance.meta(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_CONSUMED);

    let (rc, _) = instance.discard(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
}

#[test]
fn lease_expiry_returns_503() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":6000,"lease_timeout_ms":120}"#,
    );
    let client = instance.request(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(5000);
    assert_eq!(rc, OK);
    // Never read the body: the lease must expire.
    thread::sleep(Duration::from_millis(500));

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("request_abandoned"), "{response}");

    let (rc, _, reason) = instance.meta(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_LEASE_EXPIRED);
}

#[test]
fn total_timeout_returns_504() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":250,"lease_timeout_ms":4000}"#,
    );
    let client = instance.request(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(2000);
    assert_eq!(rc, OK);
    thread::sleep(Duration::from_millis(600));

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 504"), "{response}");
    assert!(response.contains("upstream_timeout"), "{response}");

    let (rc, _, reason) = instance.meta(&id);
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_REQUEST_TIMEOUT);
}

#[test]
fn three_invalid_replies_terminate_with_500() {
    let instance = Instance::start(BASE_CONFIG);
    let client = instance.request(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(5000);
    assert_eq!(rc, OK);

    assert_eq!(instance.reply(&id, "not json").0, ERR_INVALID_ARG);
    assert_eq!(instance.reply(&id, r#"{"status":100}"#).0, ERR_INVALID_ARG);
    assert_eq!(instance.reply(&id, r#"{"headers":[]}"#).0, ERR_INVALID_ARG);

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    assert!(response.contains("bad_reply"), "{response}");

    let (rc, reason) = instance.reply(&id, "{}");
    assert_eq!(rc, ERR_NOT_FOUND);
    assert_eq!(reason, NF_FINALIZED);
}

#[test]
fn base64_body_and_multi_value_headers() {
    let instance = Instance::start(BASE_CONFIG);
    let client = instance.request_raw(GET_WITH_ROUTE.as_bytes().to_vec());

    let (rc, id, _) = instance.poll(5000);
    assert_eq!(rc, OK);
    let (rc, _) = instance.reply(
        &id,
        r#"{"status":200,"headers":{"set-cookie":["a=1","b=2"],"x-trace":"t"},
            "body":{"encoding":"base64","data":"AAEC/w=="}}"#,
    );
    assert_eq!(rc, OK);

    let response = client.join().unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("no header/body separator");
    let head = String::from_utf8_lossy(&response[..split]);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(head.matches("set-cookie").count(), 2, "{head}");
    assert!(head.to_lowercase().contains("content-length: 4"), "{head}");
    // The decoded bytes are not valid UTF-8 and must not be transcoded.
    assert_eq!(&response[split + 4..], &[0x00, 0x01, 0x02, 0xff]);
}

#[test]
fn body_too_large_returns_413() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","max_body_bytes":4,"request_timeout_ms":3000,"lease_timeout_ms":1000}"#,
    );
    let client = instance.request(
        b"POST /big HTTP/1.1\r\nHost: x\r\nContent-Length: 8\r\nConnection: close\r\n\r\n12345678"
            .to_vec(),
    );

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert!(response.contains("payload_too_large"), "{response}");

    let (rc, _, _) = instance.poll(200);
    assert_eq!(rc, ERR_TIMEOUT);
}

#[test]
fn header_too_large_returns_431() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","max_header_bytes":96,"request_timeout_ms":3000}"#,
    );
    let request = format!(
        "GET /x HTTP/1.1\r\nHost: x\r\nX-Big: {}\r\nConnection: close\r\n\r\n",
        "a".repeat(200)
    );
    let client = instance.request(request.into_bytes());

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 431"), "{response}");
    assert!(response.contains("header_too_large"), "{response}");
}

#[test]
fn malformed_arguments_are_rejected() {
    let instance = Instance::start(BASE_CONFIG);
    let id = CString::new("x").unwrap();
    let mut len = 0usize;
    let mut reason = 0i32;

    // Buffer too small for a request id must not consume a request.
    let rc = unsafe {
        chttp_poll_request(
            instance.handle,
            0,
            ptr::null_mut(),
            65,
            &mut 0u64 as *mut u64,
        )
    };
    assert_eq!(rc, ERR_INVALID_ARG);

    let rc = unsafe {
        chttp_get_meta(
            instance.handle,
            id.as_ptr(),
            ptr::null_mut(),
            8,
            &mut len,
            &mut reason,
        )
    };
    assert_eq!(rc, ERR_INVALID_ARG);

    let rc = unsafe {
        chttp_poll_request(
            instance.handle,
            0,
            ptr::null_mut(),
            10,
            &mut 0u64 as *mut u64,
        )
    };
    assert_eq!(rc, ERR_INVALID_ARG);

    let long_id = CString::new("a".repeat(64)).unwrap();
    let rc = unsafe {
        chttp_get_meta(
            instance.handle,
            long_id.as_ptr(),
            ptr::null_mut(),
            0,
            &mut len,
            &mut reason,
        )
    };
    assert_eq!(rc, ERR_INVALID_ARG);
}

#[test]
fn local_addr_roundtrip() {
    let instance = Instance::start("{\"listen_addr\":\"127.0.0.1:0\"}");
    assert!(instance.addr.starts_with("127.0.0.1:"));

    let mut small = [0 as c_char; 4];
    let rc = unsafe { chttp_local_addr(instance.handle, small.as_mut_ptr(), small.len()) };
    assert_eq!(rc, ERR_BUFFER_TOO_SMALL);
}

#[test]
fn free_wakes_blocked_poll() {
    let mut instance = Instance::start(BASE_CONFIG);
    let handle_addr = instance.handle as usize;

    let poller = thread::spawn(move || {
        let handle = handle_addr as *mut chttp_handle;
        let mut id_buf = [0 as c_char; 65];
        let mut body_len = 0u64;
        unsafe {
            chttp_poll_request(
                handle,
                10_000,
                id_buf.as_mut_ptr(),
                id_buf.len(),
                &mut body_len,
            )
        }
    });

    thread::sleep(Duration::from_millis(150));
    instance.free_now();
    assert_eq!(poller.join().unwrap(), ERR_SHUTDOWN);
}

#[test]
fn concurrent_polling_delivers_each_request_once() {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    const TOTAL: usize = 40;
    const POLLERS: usize = 4;

    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":30000,"lease_timeout_ms":10000,
            "queue_capacity":256,"max_inflight":256}"#,
    );
    let handle_addr = instance.handle as usize;
    let seen = Arc::new(Mutex::new(HashSet::new()));
    let done = Arc::new(AtomicUsize::new(0));

    let mut pollers = Vec::new();
    for _ in 0..POLLERS {
        let seen = seen.clone();
        let done = done.clone();
        pollers.push(thread::spawn(move || {
            let handle = handle_addr as *mut chttp_handle;
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut handled = 0usize;
            while Instant::now() < deadline && done.load(Ordering::SeqCst) < TOTAL {
                let mut id_buf = [0 as c_char; 65];
                let mut body_len = 0u64;
                let rc = unsafe {
                    chttp_poll_request(
                        handle,
                        200,
                        id_buf.as_mut_ptr(),
                        id_buf.len(),
                        &mut body_len,
                    )
                };
                if rc == ERR_TIMEOUT {
                    continue;
                }
                assert_eq!(rc, OK, "poll failed");
                let id = unsafe { std::ffi::CStr::from_ptr(id_buf.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();

                // Metadata reads are safe from any thread.
                let mut need = 0usize;
                let id_c = CString::new(id.clone()).unwrap();
                let rc = unsafe {
                    chttp_get_meta(
                        handle,
                        id_c.as_ptr(),
                        ptr::null_mut(),
                        0,
                        &mut need,
                        ptr::null_mut(),
                    )
                };
                assert_eq!(rc, ERR_BUFFER_TOO_SMALL);
                let mut meta = vec![0 as c_char; need + 1];
                let mut written = 0usize;
                let rc = unsafe {
                    chttp_get_meta(
                        handle,
                        id_c.as_ptr(),
                        meta.as_mut_ptr(),
                        meta.len(),
                        &mut written,
                        ptr::null_mut(),
                    )
                };
                assert_eq!(rc, OK);

                let reply = CString::new("{\"status\":200,\"body\":\"ok\"}").unwrap();
                let rc = unsafe {
                    chttp_send_reply(handle, id_c.as_ptr(), reply.as_ptr(), ptr::null_mut())
                };
                assert_eq!(rc, OK, "reply failed for {id}");

                seen.lock().unwrap().insert(id);
                done.fetch_add(1, Ordering::SeqCst);
                handled += 1;
            }
            handled
        }));
    }

    let clients: Vec<_> = (0..TOTAL)
        .map(|index| {
            let request =
                format!("GET /conc/{index} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            instance.request_raw(request.into_bytes())
        })
        .collect();

    for client in clients {
        let response = client.join().unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&response)
        );
    }

    let handled: usize = pollers.into_iter().map(|poll| poll.join().unwrap()).sum();
    assert_eq!(handled, TOTAL);
    let unique = seen.lock().unwrap().len();
    assert_eq!(unique, TOTAL, "an id was delivered more than once");
}

#[test]
fn back_pressure_answers_queue_full() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":8000,"lease_timeout_ms":4000,
            "queue_capacity":1,"max_inflight":1}"#,
    );

    let clients: Vec<_> = (0..3)
        .map(|index| {
            let request =
                format!("GET /bp/{index} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            instance.request_raw(request.into_bytes())
        })
        .collect();

    thread::sleep(Duration::from_millis(300));

    // The first request is waiting for a reply; the other two were rejected.
    let (rc, id, _) = instance.poll(3000);
    assert_eq!(rc, OK);
    assert_eq!(instance.reply(&id, "{}").0, OK);

    let mut full = 0;
    let mut ok = 0;
    for client in clients {
        let response = client.join().unwrap();
        let text = String::from_utf8_lossy(&response);
        if text.contains("queue_full") {
            full += 1;
        } else if text.starts_with("HTTP/1.1 200") {
            ok += 1;
        }
    }
    assert_eq!(full, 2, "expected two rejected requests");
    assert_eq!(ok, 1);
}

#[test]
fn unmatched_route_is_still_delivered() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":5000,"lease_timeout_ms":2000,
            "route_patterns":["/only/{id}"]}"#,
    );
    let client = instance
        .request(b"GET /other/path?x=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec());

    let (rc, id, _) = instance.poll(3000);
    assert_eq!(rc, OK);
    let (rc, meta, _) = instance.meta(&id);
    assert_eq!(rc, OK);
    let meta = json(&meta);
    assert!(meta["parsed"]["matched_route"].is_null());
    assert_eq!(meta["parsed"]["path_params"], serde_json::json!({}));
    assert_eq!(meta["parsed"]["path"], "/other/path");

    assert_eq!(instance.reply(&id, "{}").0, OK);
    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

#[test]
fn client_disconnect_before_reply_reports_not_found() {
    use std::net::Shutdown;

    let instance = Instance::start(BASE_CONFIG);
    let mut stream = TcpStream::connect(&instance.addr).unwrap();
    stream
        .write_all(b"GET /users/1/orders HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();

    let (rc, id, _) = instance.poll(3000);
    assert_eq!(rc, OK);

    // The request is already leased; the client goes away before the reply.
    stream.shutdown(Shutdown::Both).ok();
    drop(stream);
    thread::sleep(Duration::from_millis(300));

    let (rc, reason) = instance.reply(&id, "{}");
    assert_eq!(rc, ERR_NOT_FOUND, "a closed client must not accept a reply");
    assert_eq!(reason, 6, "expected CHTTP_NF_CLIENT_GONE");
}

#[test]
fn free_answers_inflight_requests_with_503() {
    let mut instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":8000,"lease_timeout_ms":4000,
            "shutdown_timeout_ms":3000}"#,
    );
    let client = instance
        .request(b"GET /inflight HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec());

    let (rc, _id, _) = instance.poll(3000);
    assert_eq!(rc, OK);

    // Shutdown must wake the waiting handler, which answers 503 shutting_down.
    instance.free_now();

    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("shutting_down"), "{response}");
}

/// Read exactly one HTTP/1.1 response (headers + `content-length` body).
fn read_http_response(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("read head");
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map(|value| value.trim().parse().expect("content-length"))
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read body");
    buf.extend_from_slice(&body);
    buf
}

#[test]
fn keep_alive_reuses_the_connection_and_records_the_next_head() {
    let instance = Instance::start(
        r#"{"listen_addr":"127.0.0.1:0","request_timeout_ms":5000,"lease_timeout_ms":3000}"#,
    );
    let addr = instance.addr.clone();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(&addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .write_all(b"GET /first HTTP/1.1\r\nHost: x\r\nX-First: 1\r\n\r\n")
            .expect("write first");
        let first = read_http_response(&mut stream);
        stream
            .write_all(b"GET /second HTTP/1.1\r\nHost: x\r\nX-Second: 2\r\n\r\n")
            .expect("write second");
        let second = read_http_response(&mut stream);
        (first, second)
    });

    for expected_path in ["/first", "/second"] {
        let (rc, id, _) = instance.poll(3000);
        assert_eq!(rc, OK);
        let (rc, meta, _) = instance.meta(&id);
        assert_eq!(rc, OK);
        let meta = json(&meta);
        assert_eq!(meta["parsed"]["path"], expected_path);
        if expected_path == "/second" {
            // The raw head of the second request must be captured as well.
            assert_eq!(meta["raw"]["header_lines"][1], "X-Second: 2");
        }
        assert_eq!(instance.reply(&id, r#"{"body":"ok"}"#).0, OK);
    }

    let (first, second) = client.join().unwrap();
    assert!(
        String::from_utf8_lossy(&first).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&first)
    );
    assert!(
        String::from_utf8_lossy(&second).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&second)
    );
}
