//! Bridges a WebSocket message stream to the byte-stream interface yamux needs.
//!
//! A dedicated pump task owns the `WebSocketStream`: it turns Binary frames
//! into bytes for [`ChannelRead`], bytes from [`ChannelWrite`] into Binary
//! frames, and answers Ping/Pong/Close without racing other writers.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes};
use futures_channel::mpsc;
use futures_util::io::{AsyncRead, AsyncWrite};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const CHANNEL_DEPTH: usize = 64;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Byte reader fed by incoming WebSocket Binary frames.
pub struct ChannelRead {
    rx: mpsc::Receiver<Bytes>,
    current: Bytes,
}

/// Byte writer whose writes become WebSocket Binary frames.
pub struct ChannelWrite {
    tx: mpsc::Sender<Bytes>,
    pending: Vec<u8>,
    frame_max: usize,
}

/// Spawn the WebSocket pump and return the two halves handed to yamux.
pub fn spawn_pump(
    ws: WsStream,
    frame_max: usize,
    ping_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> (ChannelRead, ChannelWrite) {
    let (in_tx, in_rx) = mpsc::channel(CHANNEL_DEPTH);
    let (out_tx, out_rx) = mpsc::channel(CHANNEL_DEPTH);

    tokio::spawn(async move {
        if let Err(error) = pump(ws, frame_max, ping_interval, &mut shutdown, in_tx, out_rx).await {
            tracing::debug!(%error, "websocket pump stopped");
        }
    });

    (
        ChannelRead {
            rx: in_rx,
            current: Bytes::new(),
        },
        ChannelWrite {
            tx: out_tx,
            pending: Vec::with_capacity(frame_max),
            frame_max,
        },
    )
}

async fn pump(
    ws: WsStream,
    _frame_max: usize,
    ping_interval: Duration,
    shutdown: &mut watch::Receiver<bool>,
    mut in_tx: mpsc::Sender<Bytes>,
    mut out_rx: mpsc::Receiver<Bytes>,
) -> Result<(), String> {
    let (mut sink, mut stream) = ws.split();
    let mut ticker = tokio::time::interval(ping_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    if *shutdown.borrow_and_update() {
        let _ = sink.send(Message::Close(None)).await;
        return Ok(());
    }

    loop {
        tokio::select! {
            result = shutdown.changed() => {
                match result {
                    Ok(()) if *shutdown.borrow_and_update() => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    Ok(()) => continue,
                    Err(_) => break,
                }
            }
            outgoing = out_rx.next() => {
                match outgoing {
                    Some(bytes) => {
                        sink.send(Message::Binary(bytes))
                            .await
                            .map_err(|error| format!("websocket write failed: {error}"))?;
                    }
                    None => break,
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        if in_tx.send(bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        sink.send(Message::Pong(payload))
                            .await
                            .map_err(|error| format!("websocket pong failed: {error}"))?;
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(format!("websocket read failed: {error}")),
                    None => break,
                }
            }
            _ = ticker.tick() => {
                sink.send(Message::Ping(Bytes::new()))
                    .await
                    .map_err(|error| format!("websocket ping failed: {error}"))?;
            }
        }
    }

    Ok(())
}

impl AsyncRead for ChannelRead {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        loop {
            if !this.current.is_empty() {
                let count = this.current.len().min(buf.len());
                buf[..count].copy_from_slice(&this.current[..count]);
                this.current.advance(count);
                return Poll::Ready(Ok(count));
            }

            match Pin::new(&mut this.rx).poll_next(cx) {
                Poll::Ready(Some(bytes)) => {
                    if !bytes.is_empty() {
                        this.current = bytes;
                    }
                }
                Poll::Ready(None) => return Poll::Ready(Ok(0)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl ChannelWrite {
    fn flush_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_empty() {
            return Poll::Ready(Ok(()));
        }
        match Pin::new(&mut self.tx).poll_ready(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    error.to_string(),
                )));
            }
            Poll::Ready(Ok(())) => {}
        }
        let bytes = Bytes::from(std::mem::take(&mut self.pending));
        if let Err(error) = Pin::new(&mut self.tx).start_send(bytes) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                error.to_string(),
            )));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ChannelWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.pending.len() >= this.frame_max {
            match this.flush_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }

        let available = this.frame_max.saturating_sub(this.pending.len());
        let count = buf.len().min(available);
        this.pending.extend_from_slice(&buf[..count]);

        if this.pending.len() >= this.frame_max {
            match this.flush_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().flush_pending(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.flush_pending(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => {}
        }
        this.tx.close_channel();
        Poll::Ready(Ok(()))
    }
}
