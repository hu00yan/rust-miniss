//! TLS support via rustls.
//!
//! Provides [`TlsStream`] for making HTTPS connections over [`AsyncTcpStream`].
//!
//! # Example
//!
//! ```rust,no_run
//! use rust_miniss::net::AsyncTcpStream;
//! use rust_miniss::tls::TlsStream;
//!
//! # async fn example() {
//! let addr: std::net::SocketAddr = "1.1.1.1:443".parse().unwrap();
//! let tcp = AsyncTcpStream::connect(addr).await.unwrap();
//! let tls = TlsStream::connect("cloudflare-dns.com", tcp).await.unwrap();
//! # }
//! ```

use crate::compat::FuturesAsyncReadCompatExt;
use crate::net::AsyncTcpStream;
use rustls::pki_types::ServerName;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

/// A TLS-encrypted stream over any asynchronous transport `S`.
pub struct TlsStream<S = AsyncTcpStream> {
    inner: Compat<tokio_rustls::client::TlsStream<Compat<S>>>,
}

impl<S> TlsStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    /// Performs a TLS handshake over the given stream.
    ///
    /// Uses the bundled Mozilla/WebPKI root certificates for server verification.
    pub async fn connect(domain: &str, stream: S) -> io::Result<Self> {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let config = default_client_config(root_store)?;

        Self::connect_with_config(domain, stream, config).await
    }

    /// Performs a TLS handshake with a custom [`rustls::ClientConfig`].
    pub async fn connect_with_config(
        domain: &str,
        stream: S,
        config: rustls::ClientConfig,
    ) -> io::Result<Self> {
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let domain_name = ServerName::try_from(domain.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let compat_stream = stream.compat();
        let tls_stream = connector
            .connect(domain_name, compat_stream)
            .await
            .map_err(io::Error::other)?;

        Ok(Self {
            inner: tls_stream.compat(),
        })
    }

    /// Returns a reference to the inner transport stream and TLS session.
    pub fn get_ref(&self) -> (&S, &rustls::ClientConnection) {
        let (compat_s, session) = self.inner.get_ref().get_ref();
        (compat_s.get_ref(), session)
    }

    /// Consumes the `TlsStream`, returning the inner transport stream.
    pub fn into_inner(self) -> S {
        self.inner.into_inner().into_inner().0.into_inner()
    }
}

impl<S> futures::io::AsyncRead for TlsStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S> futures::io::AsyncWrite for TlsStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// A server-side TLS stream over any asynchronous transport `S`.
///
/// The accepting twin of [`TlsStream`]: a server completes the client's
/// handshake with its [`rustls::ServerConfig`] and then reads and writes
/// plaintext through the same `futures::io` traits. Used by
/// [`crate::HttpServer::tls`] (crate feature `tls`).
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `TlsAcceptor::accept` assembles one TLS session over the socket | `TlsServerStream::accept_with_config` runs the handshake on the shard, then `AsyncRead`/`AsyncWrite` carry plaintext | the handshake future is async like the client leg; `HttpServer::tls` bounds it | `test_net::integration_http::hyper_compat::http_server_tls_serves_and_drains_inflight_requests` |
///
/// Architecture audit: shard-local stream wrapper only (no shared state,
/// locks, atomics, runtime creation, blocking calls, or cross-core traffic).
pub struct TlsServerStream<S = AsyncTcpStream> {
    inner: Compat<tokio_rustls::server::TlsStream<Compat<S>>>,
}

impl<S> TlsServerStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    /// Performs the server side of a TLS handshake over `stream` with `config`.
    pub async fn accept_with_config(
        stream: S,
        config: Arc<rustls::ServerConfig>,
    ) -> io::Result<Self> {
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let compat_stream = stream.compat();
        let tls_stream = acceptor
            .accept(compat_stream)
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            inner: tls_stream.compat(),
        })
    }

    /// Returns a reference to the inner transport stream and TLS session.
    pub fn get_ref(&self) -> (&S, &rustls::ServerConnection) {
        let (compat_s, session) = self.inner.get_ref().get_ref();
        (compat_s.get_ref(), session)
    }

    /// Consumes the `TlsServerStream`, returning the inner transport stream.
    pub fn into_inner(self) -> S {
        self.inner.into_inner().into_inner().0.into_inner()
    }
}

impl<S> futures::io::AsyncRead for TlsServerStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S> futures::io::AsyncWrite for TlsServerStream<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

#[doc(hidden)]
pub fn default_client_config(
    root_store: rustls::RootCertStore,
) -> io::Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)
        .map(|builder| {
            builder
                .with_root_certificates(root_store)
                .with_no_client_auth()
        })
}
