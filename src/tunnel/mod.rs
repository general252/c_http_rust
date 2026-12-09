//! Outbound WebSocket tunnel carrying yamux streams.
//!
//! The public entry point is [`start`], called from `chttp_init` once the HTTP
//! listener is ready. The whole feature is disabled when `tunnel_server` is
//! absent or empty.

pub mod connect_line;
mod forward;
mod ws_transport;

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::future::poll_fn;
use futures_util::io::{AsyncRead, AsyncWrite};
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, watch};
use tokio_tungstenite::connect_async;
use yamux::{Config as YamuxConfig, Connection, Mode};

use crate::ffi::config_json::Config;
use crate::handle::Inner;
use ws_transport::{ChannelRead, ChannelWrite};

const HEALTHY_SESSION_MS: u64 = 30_000;

/// Combines the WebSocket reader and writer into one full-duplex byte stream.
struct TunnelIo {
    reader: ChannelRead,
    writer: ChannelWrite,
}

impl AsyncRead for TunnelIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().reader).poll_read(cx, buf)
    }
}

impl AsyncWrite for TunnelIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().writer).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_close(cx)
    }
}

/// Start the background tunnel task. This is a no-op when disabled.
pub fn start(inner: Arc<Inner>, handle: Handle) {
    if inner.config.tunnel_server.is_empty() {
        return;
    }
    tracing::info!(url = %handle_tunnel_url(&inner.config), "outbound tunnel started");
    handle.spawn(run(inner));
}

fn handle_tunnel_url(config: &Config) -> &str {
    &config.tunnel_server
}

async fn run(inner: Arc<Inner>) {
    let mut shutdown = inner.shutdown_tx.subscribe();
    let mut failures = 0u32;

    loop {
        if *shutdown.borrow_and_update() {
            break;
        }

        let started = Instant::now();
        let attempt = failures.saturating_add(1);
        let connected = session_once(&inner, &mut shutdown, attempt).await;
        if *shutdown.borrow_and_update() {
            break;
        }

        if connected && started.elapsed() >= Duration::from_millis(HEALTHY_SESSION_MS) {
            failures = 0;
        }
        let delay = if connected {
            inner.config.tunnel_reconnect_initial()
        } else {
            failures = failures.saturating_add(1);
            backoff(failures, &inner.config)
        };

        tracing::warn!(
            connected,
            failures,
            delay_ms = delay.as_millis() as u64,
            "tunnel session ended, reconnecting"
        );

        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow_and_update() {
                    break;
                }
            }
        }
    }

    tracing::debug!("outbound tunnel stopped");
}

/// Run one WebSocket + yamux session. Returns true if the WebSocket connected.
async fn session_once(
    inner: &Arc<Inner>,
    shutdown: &mut watch::Receiver<bool>,
    attempt: u32,
) -> bool {
    let url = inner.config.tunnel_server.clone();
    let started = Instant::now();
    tracing::debug!(%url, attempt, "tunnel websocket connecting");

    let (ws, _) = match connect_async(url.as_str()).await {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(
                %url,
                attempt,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = %error,
                "tunnel websocket connect failed"
            );
            return false;
        }
    };
    tracing::info!(
        %url,
        attempt,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "tunnel websocket connected"
    );

    let (reader, writer) = ws_transport::spawn_pump(
        ws,
        inner.config.tunnel_ws_frame_max_bytes,
        inner.config.tunnel_ping_interval(),
        shutdown.clone(),
    );
    let io = TunnelIo { reader, writer };
    let mut connection = Connection::new(io, YamuxConfig::default(), Mode::Client);
    let stream_sem = Arc::new(Semaphore::new(inner.config.tunnel_max_streams));
    let mut tasks = Vec::new();

    let outcome = loop {
        tokio::select! {
            biased;
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow_and_update() {
                    break Ok(());
                }
            }
            incoming = poll_fn(|cx| connection.poll_next_inbound(cx)) => {
                match incoming {
                    Some(Ok(stream)) => {
                        let sem = stream_sem.clone();
                        let handler_inner = inner.clone();
                        tasks.push(tokio::spawn(async move {
                            forward::serve(stream, handler_inner, sem).await;
                        }));
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "yamux session error");
                        break Err(());
                    }
                    None => break Ok(()),
                }
            }
        }
        tasks.retain(|task| !task.is_finished());
    };

    let _ = tokio::time::timeout(
        Duration::from_millis(1_000),
        poll_fn(|cx| connection.poll_close(cx)),
    )
    .await;
    for task in tasks {
        task.abort();
    }

    outcome.is_ok()
}

fn backoff(failures: u32, config: &Config) -> Duration {
    let shift = failures.saturating_sub(1).min(20);
    let base_ms = config
        .tunnel_reconnect_initial_ms
        .saturating_mul(1u64 << shift);
    let capped_ms = base_ms.min(config.tunnel_reconnect_max_ms);

    // ±20% jitter, deterministic and dependency-free.
    let jitter_span = capped_ms / 5;
    let tick = ((u64::from(failures) * 2654435761u64) >> 32) % 21;
    let jitter = jitter_span.saturating_mul(tick) / 20;
    Duration::from_millis(capped_ms.saturating_sub(jitter_span).saturating_add(jitter))
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::raw::c_char;
    use std::time::Duration;

    use futures_util::future::poll_fn;
    use futures_util::io::{AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_tungstenite::{MaybeTlsStream, accept_async};

    use crate::handle::chttp_handle;

    use super::*;

    #[tokio::test]
    async fn tunnel_forwards_port_zero_to_own_http_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = listener.local_addr().unwrap().port();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = accept_async(MaybeTlsStream::Plain(socket)).await.unwrap();
            let (reader, writer) =
                ws_transport::spawn_pump(ws, 16 * 1024, Duration::from_secs(30), shutdown_rx);
            let mut connection = Connection::new(
                TunnelIo { reader, writer },
                YamuxConfig::default(),
                Mode::Server,
            );

            let stream = poll_fn(|cx| connection.poll_new_outbound(cx))
                .await
                .unwrap();
            // The yamux Connection must be polled continuously to drive the
            // underlying byte stream; Stream handles share state with it.
            tokio::spawn(async move {
                while let Some(Ok(_)) = poll_fn(|cx| connection.poll_next_inbound(cx)).await {}
            });

            let mut stream = BufReader::new(stream);
            stream
                .write_all(
                    b"CONNECT tcp://ignored:0\r\n\
                      GET /ping HTTP/1.1\r\nHost: tunnel\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            stream.flush().await.unwrap();

            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8_lossy(&response).into_owned()
        });

        let config = format!(
            "{{\"listen_addr\":\"127.0.0.1:0\",\"tunnel_server\":\"ws://127.0.0.1:{ws_port}/yamux\",\
             \"tunnel_reconnect_initial_ms\":20,\"tunnel_reconnect_max_ms\":100}}"
        );
        let config = CString::new(config).unwrap();
        let mut handle: *mut chttp_handle = std::ptr::null_mut();
        let rc = unsafe { crate::chttp_init(config.as_ptr() as *const c_char, &mut handle) };
        assert_eq!(rc, crate::error::CHTTP_OK);

        let handle_bits = handle as usize;
        let responder = std::thread::spawn(move || {
            let handle = handle_bits as *mut chttp_handle;
            let mut id = [0i8; 65];
            let mut body_len = 0u64;
            let rc = unsafe {
                crate::chttp_poll_request(handle, 5_000, id.as_mut_ptr(), id.len(), &mut body_len)
            };
            assert_eq!(rc, crate::error::CHTTP_OK);
            let reply = CString::new(r#"{"status":200,"body":"pong\n"}"#).unwrap();
            let rc = unsafe {
                crate::chttp_send_reply(handle, id.as_ptr(), reply.as_ptr(), std::ptr::null_mut())
            };
            assert_eq!(rc, crate::error::CHTTP_OK);
        });

        let response = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("tunnel test timed out")
            .unwrap();
        responder.join().unwrap();
        tokio::task::spawn_blocking(move || {
            let handle = handle_bits as *mut chttp_handle;
            unsafe { crate::chttp_free(handle) }
        })
        .await
        .unwrap();

        assert!(
            response.starts_with("HTTP/1.1 200"),
            "unexpected response: {response:?}"
        );
        assert!(
            response.contains("pong"),
            "unexpected response: {response:?}"
        );
    }
}
