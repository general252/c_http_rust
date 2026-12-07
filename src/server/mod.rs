//! HTTP server plumbing: accept loop, per-connection recording stream and the
//! hyper service adapter that feeds the axum handler.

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

/// Client address, inserted into the request extensions.
#[derive(Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

/// Deadline for writing the response of the current request. hyper owns the
/// write side, so the deadline is published here and enforced by `TeeStream`.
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

/// Resolve once the library starts shutting down.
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

/// Accept connections until shutdown, spawning one task per connection.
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
    // Keep hyper's own limit close to ours so oversized heads are rejected with
    // 431 before they can exhaust memory.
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

/// Service adapter: attaches the raw head and peer address, converts the body
/// type for axum and re-arms the head recorder for keep-alive connections.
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
            // A panic inside the handler must not take the connection or the
            // runtime down silently; answer 500 internal instead.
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

/// TCP stream wrapper that records bytes read while a request head is expected
/// and enforces the response write deadline.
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
        // The response write is bounded by the same deadline as the request.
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
