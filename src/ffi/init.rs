//! `chttp_init`、`chttp_free` 和 `chttp_local_addr`。

use std::net::SocketAddr;
use std::os::raw::c_char;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Semaphore, watch};

use crate::error::{CHTTP_ERR_INIT_FAILED, CHTTP_ERR_INVALID_ARG, CHTTP_ERR_SHUTDOWN};
use crate::ffi::check;
use crate::ffi::config_json;
use crate::handle::{Inner, chttp_handle};
use crate::pending::ReplyMsg;
use crate::queue;
use crate::server;
use crate::server::route::Routes;

/// 进程级日志只初始化一次，使用第一个成功创建的实例的
/// 过滤器。
static LOG_INIT: OnceLock<()> = OnceLock::new();

/// 创建库实例。见 DESIGN §4.1。
pub unsafe fn init(config_json_ptr: *const c_char, out_handle: *mut *mut chttp_handle) -> i32 {
    if out_handle.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    unsafe { *out_handle = std::ptr::null_mut() };
    if config_json_ptr.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }

    let raw = unsafe { std::ffi::CStr::from_ptr(config_json_ptr) }.to_bytes();
    let config = match config_json::parse(raw) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("chttp: invalid configuration: {error}");
            return CHTTP_ERR_INVALID_ARG;
        }
    };

    let addr: SocketAddr = match config.listen_addr.parse() {
        Ok(addr) => addr,
        Err(_) => return CHTTP_ERR_INVALID_ARG,
    };

    // `bind` 同步执行，这样调用方在 `init` 返回时即可知道端口；
    // 端口 0 表示让操作系统自行选择。
    let std_listener = match std::net::TcpListener::bind(addr) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("chttp: bind {addr} failed: {error}");
            return CHTTP_ERR_INIT_FAILED;
        }
    };
    if std_listener.set_nonblocking(true).is_err() {
        eprintln!("chttp: failed to switch the listener to non-blocking mode");
        return CHTTP_ERR_INIT_FAILED;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(config.worker_threads)
        .thread_name("chttp-worker")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("chttp: failed to create the tokio runtime: {error}");
            return CHTTP_ERR_INIT_FAILED;
        }
    };

    let listener = {
        let _enter = runtime.enter();
        match tokio::net::TcpListener::from_std(std_listener) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("chttp: failed to register the listener: {error}");
                return CHTTP_ERR_INIT_FAILED;
            }
        }
    };

    let local_addr = listener
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| config.listen_addr.clone());

    let routes = match Routes::compile(config.route_patterns.clone()) {
        Ok(routes) => routes,
        Err(error) => {
            eprintln!("chttp: {error}");
            return CHTTP_ERR_INVALID_ARG;
        }
    };

    let (queue_tx, queue_rx) = queue::channel(config.queue_capacity);
    let (shutdown_tx, _) = watch::channel(false);
    let sem = Arc::new(Semaphore::new(config.max_inflight));
    let handle = runtime.handle().clone();

    let inner = Arc::new(Inner {
        config,
        local_addr,
        routes,
        queue_tx,
        queue_rx,
        leases: DashMap::new(),
        pending: DashMap::new(),
        ids: DashMap::new(),
        reasons: DashMap::new(),
        sem,
        closing: AtomicBool::new(false),
        gate: RwLock::new(()),
        shutdown_tx,
        rt: Mutex::new(Some(runtime)),
    });

    init_logging(inner.config.log_filter.as_deref());

    let router = axum::Router::new()
        .fallback(server::handler::handle)
        .with_state(inner.clone());
    handle.spawn(server::accept_loop(inner.clone(), listener, router));
    handle.spawn(crate::lease::janitor(inner.clone()));
    crate::tunnel::start(inner.clone(), handle.clone());

    tracing::info!(
        addr = %inner.local_addr,
        queue_capacity = inner.config.queue_capacity,
        max_inflight = inner.config.max_inflight,
        routes = inner.config.route_patterns.len(),
        "chttp instance started"
    );

    let boxed = Box::new(chttp_handle { inner });
    unsafe { *out_handle = Box::into_raw(boxed) };
    crate::error::CHTTP_OK
}

/// 关闭实例并释放所有资源。`NULL` 是空操作。
pub unsafe fn free(handle: *mut chttp_handle) {
    if handle.is_null() {
        return;
    }
    let boxed = unsafe { Box::from_raw(handle) };
    let inner = boxed.inner.clone();

    // 在获取写锁之前先设置标志：被阻塞的 `poll` 会在 50 ms 内观察到它，
    // 并释放其读锁。
    inner.begin_closing();

    {
        let _write_guard = inner.gate.write();

        // 1. 停止接收循环并唤醒所有等待中的处理器。
        let _ = inner.shutdown_tx.send(true);

        // 2. 仍在队列中的请求已有注册的 `pending` 条目；让
        //    它们的处理器回复 503 `shutting_down`。
        while let Ok(item) = inner.queue_rx.try_recv() {
            if let Some((_, pending)) = inner.pending.remove(&item.id) {
                pending.send(ReplyMsg::ShuttingDown);
            }
            inner.leases.remove(&item.id);
            inner.ids.remove(&item.id);
            inner.record_reason(&item.id, crate::error::Reason::Finalized);
        }

        // 3. 等待（有界）直到在途响应写入完成，即
        //    所有 `max_inflight` 许可都已归还。
        if let Some(runtime) = inner.rt.lock().take() {
            let timeout = inner.config.shutdown_timeout();
            runtime.block_on(async {
                let deadline = tokio::time::Instant::now() + timeout;
                while inner.sem.available_permits() < inner.config.max_inflight {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });

            // 4. 所有仍在等待的请求都会尽力给出 503 响应。
            let remaining: Vec<String> = inner
                .pending
                .iter()
                .map(|entry| entry.key().clone())
                .collect();
            for id in remaining {
                if let Some((_, pending)) = inner.pending.remove(&id) {
                    pending.send(ReplyMsg::ShuttingDown);
                }
                inner.leases.remove(&id);
                inner.ids.remove(&id);
            }

            // 5. 关闭运行时。
            runtime.shutdown_timeout(Duration::from_millis(200));
        }
    }

    drop(boxed);
    tracing::info!("chttp instance stopped");
}

/// 将实际监听地址复制到调用方缓冲区。
pub unsafe fn local_addr(handle: *mut chttp_handle, buf: *mut c_char, buf_len: usize) -> i32 {
    if handle.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    if inner.is_closing() {
        return CHTTP_ERR_SHUTDOWN;
    }

    match unsafe { check::write_cstr(buf, buf_len, &inner.local_addr) } {
        Ok(()) => crate::error::CHTTP_OK,
        Err(_) => crate::error::CHTTP_ERR_BUFFER_TOO_SMALL,
    }
}

fn init_logging(filter: Option<&str>) {
    if LOG_INIT.set(()).is_ok() {
        let directive = filter.unwrap_or("info");
        let env_filter = tracing_subscriber::EnvFilter::try_new(directive)
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .try_init();
    } else if filter.is_some() {
        tracing::warn!("chttp: logging already initialized, log_filter ignored");
    }
}
