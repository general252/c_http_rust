//! HTTP 服务器基础设施：accept 循环、每个连接的记录流，
//! 以及向 axum handler 提供请求数据的 hyper 服务适配器。

pub mod handler;
pub mod head;
pub mod ids;
pub mod query;
pub mod route;

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use futures_util::FutureExt;
use http::Request;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tower::ServiceExt;

use crate::handle::Inner;
use head::{HeadRecorder, RawHead};

/// 客户端地址，插入到请求 extensions 中。
#[derive(Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

/// 当前请求响应的写入截止时间。写入端由 hyper 持有，
/// 因此在此发布截止时间，并由 `TeeStream` 强制执行。
#[derive(Clone)]
pub struct WriteDeadline(pub Arc<parking_lot::Mutex<Option<std::time::Instant>>>);

impl WriteDeadline {
    fn new() -> Self {
        Self(Arc::new(parking_lot::Mutex::new(None)))
    }

    pub fn set(&self, deadline: std::time::Instant) {
        *self.0.lock() = Some(deadline);
    }

    pub fn clear(&self) {
        *self.0.lock() = None;
    }

    fn expired(&self) -> bool {
        match *self.0.lock() {
            Some(deadline) => std::time::Instant::now() > deadline,
            None => false,
        }
    }
}

/// 当库开始关闭时完成（resolve）。
pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    loop {
        match rx.changed().await {
            Ok(()) => {
                if *rx.borrow_and_update() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// 接受连接直到关闭，每个连接生成一个任务。
pub async fn accept_loop(inner: Arc<Inner>, listener: TcpListener, router: Router) {
    let mut shutdown = inner.shutdown_tx.subscribe();
    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((socket, peer)) => spawn_connection(inner.clone(), router.clone(), socket, peer),
                    Err(error) => {
                        if inner.is_closing() {
                            break;
                        }
                        tracing::warn!(%error, "accept failed");
                    }
                }
            }
        }
    }
    tracing::debug!("accept loop stopped");
}

fn spawn_connection(inner: Arc<Inner>, router: Router, socket: TcpStream, peer: SocketAddr) {
    let _ = socket.set_nodelay(true);
    let recorder = HeadRecorder::new(inner.config.max_header_bytes);
    let write_deadline = WriteDeadline::new();
    let service = ConnService {
        router,
        recorder: recorder.clone(),
        write_deadline: write_deadline.clone(),
        peer,
    };
    let io = TeeStream {
        inner: socket,
        recorder,
        write_deadline,
    };

    let mut builder = http1::Builder::new();
    // 让 hyper 自身的限制与我们的限制接近，这样过大的请求头会在耗尽内存之前
    // 被以 431 拒绝。
    builder.max_buf_size(inner.config.max_header_bytes.saturating_add(8192).max(8192));
    builder.header_read_timeout(Some(Duration::from_millis(
        inner.config.request_timeout_ms.max(1000),
    )));
    builder.timer(TokioTimer::new());

    tokio::spawn(async move {
        if let Err(error) = builder.serve_connection(TokioIo::new(io), service).await {
            tracing::debug!(%peer, %error, "connection ended");
        }
    });
}

/// 服务适配器：附加原始请求头和对端地址，为 axum 转换 body 类型，
/// 并为 keep-alive 连接重新启用请求头记录器。
#[derive(Clone)]
struct ConnService {
    router: Router,
    recorder: Arc<HeadRecorder>,
    write_deadline: WriteDeadline,
    peer: SocketAddr,
}

impl hyper::service::Service<Request<Incoming>> for ConnService {
    type Response = axum::response::Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, mut req: Request<Incoming>) -> Self::Future {
        req.extensions_mut().insert(PeerAddr(self.peer));
        req.extensions_mut().insert(self.write_deadline.clone());
        if let Some(head) = self.recorder.take_head() {
            req.extensions_mut().insert(RawHead(head));
        }

        let (parts, body) = req.into_parts();
        let req = Request::from_parts(parts, axum::body::Body::new(body));
        let router = self.router.clone();
        let recorder = self.recorder.clone();

        Box::pin(async move {
            // handler 内部的 panic 不应让连接或运行时静默崩溃；
            // 改为返回 500 internal 响应。
            let response = match AssertUnwindSafe(router.oneshot(req)).catch_unwind().await {
                Ok(Ok(response)) => response,
                Ok(Err(never)) => match never {},
                Err(_) => {
                    tracing::error!("panic caught inside the request handler");
                    handler::internal_error_response()
                }
            };
            recorder.arm();
            Ok(response)
        })
    }
}

/// TCP 流包装器，在预期请求头时记录读取到的字节，
/// 并强制执行响应写入截止时间。
struct TeeStream {
    inner: TcpStream,
    recorder: Arc<HeadRecorder>,
    write_deadline: WriteDeadline,
}

impl AsyncRead for TeeStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            let filled = buf.filled();
            if filled.len() > before {
                this.recorder.push(&filled[before..]);
            }
        }
        result
    }
}

impl AsyncWrite for TeeStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // 响应写入受与请求相同的截止时间约束。
        if this.write_deadline.expired() {
            tracing::warn!("response write deadline exceeded, closing the connection");
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "response write deadline exceeded",
            )));
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}
