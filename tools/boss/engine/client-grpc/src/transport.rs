//! A single tonic incoming stream carries Unix and TLS connections.

use crate::auth_interceptor::{LocalPeerClass, TransportIdentity};
use boss_engine_utils::host::{effective_uid, unix_peer_cred};
use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use futures::{
    StreamExt,
    stream::{BoxStream, FuturesUnordered},
};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, UnixListener},
};
use tokio_rustls::TlsAcceptor;
use tonic::transport::server::Connected;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub(crate) struct Connection {
    io: Box<dyn Io>,
    identity: TransportIdentity,
}

impl Connected for Connection {
    type ConnectInfo = TransportIdentity;
    fn connect_info(&self) -> Self::ConnectInfo {
        self.identity.clone()
    }
}

impl AsyncRead for Connection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.io).poll_shutdown(cx)
    }
}

pub(crate) fn local(
    listener: UnixListener,
    classify: Arc<dyn Fn(i32) -> LocalPeerClass + Send + Sync>,
) -> BoxStream<'static, io::Result<Connection>> {
    Box::pin(async_stream::try_stream! {
        loop {
            let (socket, _) = listener.accept().await?;
            let Ok(credentials) = unix_peer_cred(&socket) else { continue; };
            let Some(pid) = credentials.pid else { continue; };
            if credentials.uid != effective_uid() { continue; }
            let peer_class = classify(pid);
            yield Connection { io: Box::new(socket), identity: TransportIdentity::LocalUnix { credentials, peer_class } };
        }
    })
}

pub(crate) fn remote(
    listener: TcpListener,
    tls: TlsAcceptor,
    flags: Arc<FeatureFlagsStore>,
    fixture: bool,
) -> BoxStream<'static, io::Result<Connection>> {
    Box::pin(async_stream::stream! {
        let mut handshakes = FuturesUnordered::new();
        let Some(mut changes) = flags.subscribe(CLIENT_NETWORK_API_FLAG) else {
            yield Err(io::Error::other("client network flag is unavailable"));
            return;
        };
        loop {
            tokio::select! {
                biased;
                _ = changes.changed() => { handshakes.clear(); },
                accepted = listener.accept() => {
                    let (socket, peer) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => { yield Err(error); return; }
                    };
                    if !flags.is_enabled(CLIENT_NETWORK_API_FLAG) { continue; }
                    if !crate::tailscale::allowed_ip(peer.ip(), fixture) {
                        tracing::warn!(%peer, "client_peer_outside_tailnet");
                        continue;
                    }
                    handshakes.push(tls.accept(socket));
                }
                Some(result) = handshakes.next(), if !handshakes.is_empty() => {
                    if !flags.is_enabled(CLIENT_NETWORK_API_FLAG) { continue; }
                    match result {
                        Ok(socket) => yield Ok(Connection { io: Box::new(socket), identity: TransportIdentity::RemoteTls }),
                        Err(error) => tracing::debug!(%error, "client TLS handshake rejected"),
                    }
                }
            }
        }
    })
}
