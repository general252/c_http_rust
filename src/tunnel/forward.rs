//! Per-stream handling: CONNECT handshake, target resolution and raw duplex
//! forwarding between a yamux stream and an outbound TCP connection.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use futures_util::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::handle::Inner;
use crate::tunnel::connect_line::{self, ConnectTarget};

/// Serve one inbound yamux stream. A failure only affects this stream.
pub async fn serve(stream: yamux::Stream, inner: Arc<Inner>, stream_sem: Arc<Semaphore>) {
    let stream_id = stream.id();
    let Ok(permit) = stream_sem.try_acquire_owned() else {
        tracing::warn!(%stream_id, "tunnel stream limit reached, resetting stream");
        drop(stream);
        return;
    };

    if let Err(error) = serve_inner(stream, inner.clone()).await {
        tracing::debug!(%stream_id, %error, "tunnel stream ended with error");
    }
    drop(permit);
}

async fn serve_inner(stream: yamux::Stream, inner: Arc<Inner>) -> Result<(), String> {
    let max_header = inner.config.tunnel_header_max_bytes;
    let mut reader = BufReader::with_capacity(max_header.saturating_add(1), stream);
    let mut line = Vec::with_capacity(max_header.saturating_add(2));

    let handshake = timeout(inner.config.tunnel_handshake_timeout(), async {
        reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| format!("failed to read CONNECT line: {error}"))?;
        let target = connect_line::parse(&line, max_header)
            .map_err(|error| format!("invalid CONNECT line: {}", error.as_str()))?;
        connect_target(&target, &inner).await
    })
    .await
    .map_err(|_| "CONNECT handshake timed out".to_string())??;

    let (tcp, target_host, target_port) = handshake;
    tracing::debug!(host = %target_host, port = target_port, "tunnel target connected");

    // Bytes read past the CRLF belong to the forwarded payload, not to the
    // handshake. BufReader keeps them buffered; flush them first.
    let leftover = reader.buffer().to_vec();
    let tcp = tcp.compat();
    let (mut yamux_read, mut yamux_write) = reader.split();
    let (mut tcp_read, mut tcp_write) = tcp.split();

    if !leftover.is_empty() {
        tcp_write
            .write_all(&leftover)
            .await
            .map_err(|error| format!("failed to write handshake remainder: {error}"))?;
    }

    let mut upstream = futures_util::io::copy(&mut yamux_read, &mut tcp_write);
    let mut downstream = futures_util::io::copy(&mut tcp_read, &mut yamux_write);

    tokio::select! {
        result = &mut upstream => {
            let _ = tcp_write.close().await;
            result
                .map(|_| ())
                .map_err(|error| format!("yamux -> tcp copy failed: {error}"))?;
            let _ = (&mut downstream).await;
        }
        result = &mut downstream => {
            let _ = yamux_write.close().await;
            result
                .map(|_| ())
                .map_err(|error| format!("tcp -> yamux copy failed: {error}"))?;
            let _ = (&mut upstream).await;
        }
    }

    Ok(())
}

/// Resolve a CONNECT target to an outbound TCP connection.
///
/// `port == 0` always means this instance's own HTTP listener; the `host`
/// field is ignored. Unspecified bind addresses are rewritten to loopback.
async fn connect_target(
    target: &ConnectTarget,
    inner: &Inner,
) -> Result<(TcpStream, String, u16), String> {
    if target.port == 0 {
        let local: SocketAddr = inner
            .local_addr
            .parse()
            .map_err(|_| format!("local_addr '{}' is not a socket address", inner.local_addr))?;
        let ip = match local.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        let address = SocketAddr::new(ip, local.port());
        let host = address.ip().to_string();
        if !allowed(inner, &host, address.port()) {
            return Err(format!("target {}:{} is not allowed", host, address.port()));
        }
        let tcp = TcpStream::connect(address)
            .await
            .map_err(|error| format!("failed to connect to local HTTP service: {error}"))?;
        tcp.set_nodelay(true)
            .map_err(|error| format!("failed to set TCP_NODELAY: {error}"))?;
        return Ok((tcp, host, address.port()));
    }

    if !allowed(inner, &target.host, target.port) {
        return Err(format!(
            "target {}:{} is not allowed",
            target.host, target.port
        ));
    }
    let tcp = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|error| {
            format!(
                "failed to connect to {}:{}: {error}",
                target.host, target.port
            )
        })?;
    tcp.set_nodelay(true)
        .map_err(|error| format!("failed to set TCP_NODELAY: {error}"))?;
    Ok((tcp, target.host.clone(), target.port))
}

fn allowed(inner: &Inner, host: &str, port: u16) -> bool {
    if inner.config.tunnel_allow_targets.is_empty() {
        return true;
    }
    inner
        .config
        .tunnel_allow_targets
        .iter()
        .any(|rule| rule.matches(host, port))
}
