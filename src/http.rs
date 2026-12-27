//! HTTP request and response handling for the miniss runtime.
//!
//! This module provides high-level HTTP abstractions built on top of the async TCP functionality.
//! It supports basic HTTP/1.1 request parsing and response generation.

use crate::grpc::{
    assert_not_on_worker_shard, drain_started_cores, DoneGuard, DEFAULT_DRAIN_TIMEOUT,
};
use crate::hyper_rt::MinissHyperTimer;
use crate::multicore::MultiCoreRuntime;
use crate::net::AsyncTcpStream;
use futures::io::{AsyncRead, AsyncWrite};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::Service as HyperService;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::io::IoSlice;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str;
use std::sync::Arc;
use std::time::Duration;

const MAX_HTTP_HEADER_SIZE: usize = 64 * 1024;
/// Maximum accepted request body size (8 MiB).
const MAX_HTTP_BODY_SIZE: usize = 8 * 1024 * 1024;

/// HTTP request method
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    GET,
    POST,
    PUT,
    DELETE,
    HEAD,
    OPTIONS,
    PATCH,
    Other(String),
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Method::GET => write!(f, "GET"),
            Method::POST => write!(f, "POST"),
            Method::PUT => write!(f, "PUT"),
            Method::DELETE => write!(f, "DELETE"),
            Method::HEAD => write!(f, "HEAD"),
            Method::OPTIONS => write!(f, "OPTIONS"),
            Method::PATCH => write!(f, "PATCH"),
            Method::Other(method) => write!(f, "{method}"),
        }
    }
}

impl From<&str> for Method {
    fn from(method: &str) -> Self {
        if method == "GET" {
            Method::GET
        } else if method == "POST" {
            Method::POST
        } else if method == "PUT" {
            Method::PUT
        } else if method == "DELETE" {
            Method::DELETE
        } else if method == "HEAD" {
            Method::HEAD
        } else if method == "OPTIONS" {
            Method::OPTIONS
        } else if method == "PATCH" {
            Method::PATCH
        } else {
            Method::Other(method.to_string())
        }
    }
}

/// HTTP status code
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCode(pub u16);

impl StatusCode {
    pub const OK: StatusCode = StatusCode(200);
    pub const NOT_FOUND: StatusCode = StatusCode(404);
    pub const INTERNAL_SERVER_ERROR: StatusCode = StatusCode(500);
    pub const BAD_REQUEST: StatusCode = StatusCode(400);

    #[inline]
    fn reason_phrase(self) -> &'static str {
        match self.0 {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Unknown",
        }
    }

    #[inline]
    fn wire_len(self) -> usize {
        let digits = match self.0 {
            0..=9 => 1,
            10..=99 => 2,
            100..=999 => 3,
            1000..=9999 => 4,
            _ => 5,
        };
        digits + 1 + self.reason_phrase().len()
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.0, self.reason_phrase())
    }
}

/// HTTP request
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub version: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn new(method: Method, path: String) -> Self {
        Self {
            method,
            path,
            version: "HTTP/1.1".to_string(),
            headers: HashMap::with_capacity(8),
            body: Vec::new(),
        }
    }

    /// Parse HTTP request from bytes. Bodies are limited to 8 MiB.
    pub fn parse(data: &[u8]) -> io::Result<Self> {
        let header_end = find_header_end(data).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete HTTP headers: missing CRLF delimiter",
            )
        })?;
        if header_end > MAX_HTTP_HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP headers exceed the maximum size",
            ));
        }
        let header = &data[..header_end];
        let body_start = if header_end < data.len() {
            header_end + 4
        } else {
            data.len()
        };
        let body = &data[body_start..];
        if body.len() > MAX_HTTP_BODY_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request body exceeds the maximum size",
            ));
        }
        let request_str = str::from_utf8(header)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 in headers"))?;
        let declared_body_len = content_length(header)?;
        if body.len() != declared_body_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request body length does not match Content-Length",
            ));
        }
        let mut lines = request_str.lines();

        // Parse request line
        let request_line = lines
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Empty request"))?;

        let mut parts = request_line.split_whitespace();
        let method_str = parts
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid request line"))?;
        let path = parts
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid request line"))?;
        let version = parts
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid request line"))?;
        if parts.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid request line",
            ));
        }
        if !is_valid_header_name(method_str) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid HTTP method token",
            ));
        }
        if version != "HTTP/1.1" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unsupported HTTP version",
            ));
        }

        let method = Method::from(method_str);
        let path = path.to_string();
        let version = version.to_string();

        // Parse headers
        let mut headers = HashMap::with_capacity(8);

        for line in lines {
            if line.is_empty() {
                break;
            }

            let Some(colon_pos) = line.find(':') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid HTTP header",
                ));
            };
            let mut name = line[..colon_pos].to_owned();
            if !is_valid_header_name(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid HTTP header name",
                ));
            }
            name.make_ascii_lowercase();
            let raw_value = &line[colon_pos + 1..];
            if !is_valid_header_value(raw_value) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid HTTP header value",
                ));
            }
            let value = raw_value.trim().to_string();
            headers.insert(name, value);
        }

        let body = body.to_vec();

        Ok(Request {
            method,
            path,
            version,
            headers,
            body,
        })
    }
}

/// HTTP response
#[derive(Debug, Clone)]
pub struct Response {
    pub status: StatusCode,
    pub version: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    content_length: Option<usize>,
}

impl Response {
    pub fn new(status: StatusCode) -> Self {
        Self {
            status,
            version: "HTTP/1.1".to_string(),
            headers: HashMap::with_capacity(8),
            body: Vec::new(),
            content_length: None,
        }
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        let body_bytes = body.into();
        self.content_length = Some(body_bytes.len());
        self.body = body_bytes;
        self
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        if name.eq_ignore_ascii_case("content-length") {
            // The wire length always reflects the body actually serialized.
            self.content_length = Some(self.body.len());
        } else if is_valid_response_header(name, value) {
            self.headers
                .insert(name.to_ascii_lowercase(), value.to_string());
        }
        self
    }

    fn build_headers(&self) -> SmallVec<[u8; 512]> {
        // This response type only supports HTTP/1.1; never serialize arbitrary public input here.
        let version = if self.version == "HTTP/1.1" {
            self.version.as_str()
        } else {
            "HTTP/1.1"
        };
        let header_bytes: usize = self
            .headers
            .iter()
            .filter(|(name, value)| is_valid_response_header(name, value))
            .map(|(name, value)| name.len() + value.len() + 4)
            .sum();
        let content_length = self.body.len();
        let has_content_length = self.content_length.is_some()
            || self
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("content-length"));
        let mut len_buf = itoa::Buffer::new();
        let mut status_buf = itoa::Buffer::new();
        let content_length_bytes = if has_content_length {
            len_buf.format(content_length).len()
        } else {
            0
        };
        let fixed_bytes = b"server: miniss/1.0\r\n".len() + content_length_bytes;
        let mut response = SmallVec::<[u8; 512]>::with_capacity(
            version.len() + 1 + self.status.wire_len() + fixed_bytes + header_bytes + 2,
        );
        response.extend_from_slice(version.as_bytes());
        response.extend_from_slice(b" ");
        response.extend_from_slice(status_buf.format(self.status.0).as_bytes());
        response.extend_from_slice(b" ");
        response.extend_from_slice(self.status.reason_phrase().as_bytes());
        response.extend_from_slice(b"\r\n");
        response.extend_from_slice(b"server: miniss/1.0\r\n");
        if has_content_length {
            response.extend_from_slice(b"content-length: ");
            response.extend_from_slice(len_buf.format(content_length).as_bytes());
            response.extend_from_slice(b"\r\n");
        }

        for (name, value) in &self.headers {
            if !is_valid_response_header(name, value) {
                continue;
            }
            response.extend_from_slice(name.as_bytes());
            response.extend_from_slice(b": ");
            response.extend_from_slice(value.as_bytes());
            response.extend_from_slice(b"\r\n");
        }

        response.extend_from_slice(b"\r\n");
        response
    }

    fn serialize_headers(&self) -> Vec<u8> {
        self.build_headers().into_vec()
    }

    /// Convert response to bytes for sending over TCP
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut response = self.serialize_headers();
        response.extend_from_slice(&self.body);
        response
    }
}

/// HTTP server connection handler generic over any asynchronous byte stream.
pub struct HttpConnection<S = AsyncTcpStream> {
    stream: S,
    read_buf: Vec<u8>,
}

impl<S> HttpConnection<S>
where
    S: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin,
{
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            read_buf: Vec::with_capacity(4096),
        }
    }

    /// Returns a shared reference to the underlying stream.
    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    /// Returns a mutable reference to the underlying stream.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// Consumes the connection, returning the inner stream and buffered bytes.
    pub fn into_inner(self) -> (S, Vec<u8>) {
        (self.stream, self.read_buf)
    }

    /// Read and parse HTTP request from the connection
    pub async fn read_request(&mut self) -> io::Result<Request> {
        // Bytes of `read_buf` already scanned without finding the terminator.
        // The watermark advances right after each scan that comes up empty: a
        // terminator can then only start within the last three bytes of what
        // is currently buffered, so the next scan resumes there instead of
        // rescanning the whole accumulated buffer (quadratic in body size).
        let mut scanned = 0usize;
        loop {
            let header_end = find_header_end_from(&self.read_buf, scanned);
            scanned = scanned.max(self.read_buf.len().saturating_sub(3));
            if let Some(header_end) = header_end {
                if header_end > MAX_HTTP_HEADER_SIZE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "HTTP headers exceed the maximum size",
                    ));
                }
                let body_len = content_length(&self.read_buf[..header_end])?;
                let request_len = header_end
                    .checked_add(4)
                    .and_then(|length| length.checked_add(body_len))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "HTTP request is too large")
                    })?;
                if self.read_buf.len() >= request_len {
                    let request = Request::parse(&self.read_buf[..request_len]);
                    self.read_buf.drain(..request_len);
                    return request;
                }
            } else {
                // No complete delimiter yet, but malformed LF/CR line endings
                // can still be rejected without waiting for more bytes or EOF.
                validate_crlf_prefix(&self.read_buf)?;
            }

            if self.read_buf.len() > MAX_HTTP_HEADER_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP headers exceed the maximum size",
                ));
            }

            let mut buffer = [0u8; 4096];
            let n = futures::io::AsyncReadExt::read(&mut self.stream, &mut buffer).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before a complete HTTP request",
                ));
            }
            self.read_buf.extend_from_slice(&buffer[..n]);
        }
    }

    /// Send HTTP response to the connection
    pub async fn send_response(&mut self, response: Response) -> io::Result<()> {
        let header = response.build_headers();
        write_all_slices(&mut self.stream, &header, &response.body).await
    }
}

/// Write an HTTP response's head and body fully.
///
/// This is a response detail, not a stream capability: the only caller is
/// [`HttpConnection::send_response`], and "write a head, then a body" is the
/// shape HTTP/1.1 needs. It uses `writev(2)` when both parts are still
/// outstanding, so the common one-syscall response stays one syscall.
async fn write_all_slices<S>(stream: &mut S, first: &[u8], second: &[u8]) -> io::Result<()>
where
    S: futures::io::AsyncWrite + Unpin,
{
    let mut first = first;
    let mut second = second;

    while !first.is_empty() || !second.is_empty() {
        let n = if second.is_empty() {
            futures::future::poll_fn(|cx| AsyncWrite::poll_write(Pin::new(&mut *stream), cx, first))
                .await?
        } else if first.is_empty() {
            futures::future::poll_fn(|cx| {
                AsyncWrite::poll_write(Pin::new(&mut *stream), cx, second)
            })
            .await?
        } else {
            let bufs = [IoSlice::new(first), IoSlice::new(second)];
            futures::future::poll_fn(|cx| {
                AsyncWrite::poll_write_vectored(Pin::new(&mut *stream), cx, &bufs)
            })
            .await?
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "write_all_slices wrote zero bytes",
            ));
        }

        let first_len = first.len();
        if n < first_len {
            first = &first[n..];
            continue;
        }

        first = &[];
        let remaining = n - first_len;
        if remaining >= second.len() {
            second = &[];
        } else {
            second = &second[remaining..];
        }
    }

    Ok(())
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    find_header_end_from(buffer, 0)
}

/// Search for the `\r\n\r\n` terminator starting at `start`.
///
/// `start` may be up to three bytes before the previous scan's end so a
/// terminator split across two reads is still found; callers pass
/// `len.saturating_sub(3)` as the resume point.
fn find_header_end_from(buffer: &[u8], start: usize) -> Option<usize> {
    let start = start.min(buffer.len());
    buffer[start..]
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|offset| offset + start)
}

fn content_length(headers: &[u8]) -> io::Result<usize> {
    validate_crlf_line_endings(headers)?;
    let text = str::from_utf8(headers)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP headers"))?;
    let mut parsed = None;
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid HTTP header",
            ));
        };
        if !is_valid_header_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid HTTP header name",
            ));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length")
            })?;
            if let Some(previous) = parsed {
                if previous != length {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "conflicting Content-Length headers",
                    ));
                }
            }
            if length > MAX_HTTP_BODY_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP request body exceeds the maximum size",
                ));
            }
            parsed = Some(length);
        } else if name.eq_ignore_ascii_case("transfer-encoding") && !value.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Transfer-Encoding is unsupported",
            ));
        }
    }
    Ok(parsed.unwrap_or(0))
}

fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte) || byte >= 0x80)
}

fn is_valid_response_header(name: &str, value: &str) -> bool {
    !name.eq_ignore_ascii_case("content-length")
        // This serializer does not apply chunk framing, so never emit a
        // Transfer-Encoding header that conflicts with its generated length.
        && !name.eq_ignore_ascii_case("transfer-encoding")
        && is_valid_header_name(name)
        && is_valid_header_value(value)
}

fn validate_crlf_line_endings(headers: &[u8]) -> io::Result<()> {
    validate_crlf_prefix(headers)?;
    if headers.last() == Some(&b'\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP headers must use CRLF line endings",
        ));
    }
    Ok(())
}

fn validate_crlf_prefix(headers: &[u8]) -> io::Result<()> {
    for (index, byte) in headers.iter().copied().enumerate() {
        let valid_lf = byte != b'\n' || index > 0 && headers[index - 1] == b'\r';
        // A trailing CR may be the first byte of a CRLF split across reads.
        let valid_cr = byte != b'\r' || headers.get(index + 1).is_none_or(|next| *next == b'\n');
        if !valid_lf || !valid_cr {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP headers must use CRLF line endings",
            ));
        }
    }
    Ok(())
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            matches!(
                byte,
                b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'!'
                    | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
        })
}

/// Simple HTTP server trait for handling requests
pub trait HttpHandler: Send + Sync + 'static {
    fn handle(&self, request: Request) -> impl std::future::Future<Output = Response> + Send;
}

/// Basic echo handler that returns the request details
pub struct EchoHandler;

impl HttpHandler for EchoHandler {
    async fn handle(&self, request: Request) -> Response {
        let body = format!(
            "Method: {}\nPath: {}\nVersion: {}\nHeaders: {:#?}\nBody: {}\n",
            request.method,
            request.path,
            request.version,
            request.headers,
            String::from_utf8_lossy(&request.body)
        );

        Response::new(StatusCode::OK)
            .with_header("content-type", "text/plain")
            .with_body(body)
    }
}

/// Static file/text handler
pub struct StaticHandler {
    content: Arc<str>,
    content_type: Arc<str>,
}

impl StaticHandler {
    pub fn new(content: impl Into<String>, content_type: impl Into<String>) -> Self {
        Self {
            content: Arc::<str>::from(content.into()),
            content_type: Arc::<str>::from(content_type.into()),
        }
    }
}

impl HttpHandler for StaticHandler {
    fn handle(&self, _request: Request) -> impl std::future::Future<Output = Response> + Send {
        let content = self.content.clone();
        let content_type = self.content_type.clone();

        async move {
            Response::new(StatusCode::OK)
                .with_header("content-type", content_type.as_ref())
                .with_body(content.as_bytes())
        }
    }
}

// ---------------------------------------------------------------------------
// HttpServer facade
// ---------------------------------------------------------------------------

/// Handle to a running [`HttpServer`], enabling graceful shutdown.
///
/// Dropping the handle signals shutdown (non-blocking). To wait for the drain
/// to complete, use [`HttpServerHandle::shutdown_with_timeout`] (blocking,
/// control plane) or await [`HttpServerHandle::wait_stopped`] (async).
///
/// The shape mirrors [`crate::grpc::MinissServerHandle`], so an HTTP service
/// and a gRPC service have the same lifecycle vocabulary.
pub struct HttpServerHandle {
    addr: SocketAddr,
    stop_tx: tokio::sync::broadcast::Sender<()>,
    /// Completion ownership covers accept loops and every connection task.
    /// The watch closes only after all of their futures have dropped.
    done_rx: tokio::sync::watch::Receiver<()>,
}

impl HttpServerHandle {
    /// Returns the concrete local address the server is listening on.
    ///
    /// If the configured address used port 0, the ephemeral port is resolved
    /// once at startup and every shard binds that same concrete port; this
    /// method then returns the resolved address, never `:0`.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signals all worker cores to stop accepting new connections and to drain
    /// in-flight connections within the configured `drain_timeout`.
    ///
    /// Non-blocking: a connection finishes its in-flight response and then its
    /// connection task exits; a connection that overruns the window is closed.
    /// Use [`Self::shutdown_with_timeout`] (blocking) or await
    /// [`Self::wait_stopped`] (async) to wait for the drain.
    pub fn shutdown(&self) {
        let _ = self.stop_tx.send(());
    }

    /// Signals shutdown and then blocks until every accept loop and connection
    /// task has exited, or `timeout` elapses. Returns `true` only when the
    /// server drained before the deadline. Idempotent.
    ///
    /// Blocks the calling thread for at most `timeout`; must not be called
    /// from a worker shard thread (its own connection task could not make
    /// progress, so the wait could never observe it exit). Async callers
    /// should prefer `shutdown()` followed by awaiting [`Self::wait_stopped`]
    /// under [`crate::timer::timeout`].
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Graceful server shutdown | Stop accepting, `http1::Connection::graceful_shutdown()` on each connection, bounded connection grace, completion watch closes after every task drops | Blocking control-plane wait bounded by `timeout`; workers keep polling meanwhile | `test_net::integration_http::hyper_compat::http_server_serves_and_drains_inflight_requests` |
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        assert_not_on_worker_shard("HttpServerHandle::shutdown_with_timeout");
        self.shutdown();
        drain_started_cores(&self.done_rx, timeout)
    }

    /// Resolves once every accept loop and connection task has exited — after
    /// a runtime shutdown (e.g. `install_graceful_signal_handler`), after
    /// [`Self::shutdown`], or once every accept loop terminated on its own.
    ///
    /// Waker-driven and non-blocking: safe to await from any thread, including
    /// a worker shard.
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Server completion | Watch closes only after all server futures dropped | Waker-driven; no blocking wait | `test_net::integration_http::hyper_compat::http_server_serves_and_drains_inflight_requests` (completion via `shutdown_with_timeout`; mechanism pinned by `hyper_rt::tests::scoped_child_holds_completion_until_cancelled`) |
    pub async fn wait_stopped(&self) {
        let mut done = self.done_rx.clone();
        while done.changed().await.is_ok() {}
    }
}

impl Drop for HttpServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Per-shard HTTP server counters (AGENTS.md MUST #3, MUST #6): shard-local
/// thread-locals written by the accept loop / connection tasks running on the
/// shard and folded into `CoreMetricsSnapshot` at the existing publication
/// boundary. No shared state, locks, atomics, or cross-core traffic.
pub(crate) mod stats {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct HttpShardStats {
        /// Connection tasks started on this shard's listener(s).
        pub(crate) connections_accepted: u64,
        /// Connections whose graceful shutdown completed inside the drain
        /// window (they drained rather than being cut off).
        pub(crate) connections_drained: u64,
        /// Gauge: connection tasks currently alive on this shard.
        pub(crate) connections_active: usize,
        /// HTTP/2 connections evicted by the handshake deadline (findings #70).
        pub(crate) handshake_deadline_evictions: u64,
    }

    thread_local! {
        static SHARD_HTTP_STATS: Cell<HttpShardStats> = const {
            Cell::new(HttpShardStats {
                connections_accepted: 0,
                connections_drained: 0,
                connections_active: 0,
                handshake_deadline_evictions: 0,
            })
        };
    }

    fn update(change: impl FnOnce(&mut HttpShardStats)) {
        SHARD_HTTP_STATS.with(|cell| {
            let mut stats = cell.get();
            change(&mut stats);
            cell.set(stats);
        });
    }

    /// Records one HTTP/2 connection evicted by the handshake deadline
    /// (findings #70). Owner shard only.
    pub(crate) fn handshake_deadline_evicted() {
        update(|stats| {
            stats.handshake_deadline_evictions =
                stats.handshake_deadline_evictions.saturating_add(1);
        });
    }

    /// Records one connection task start (accepted + active). Owner shard only.
    pub(crate) fn connection_started() {
        update(|stats| {
            stats.connections_accepted = stats.connections_accepted.saturating_add(1);
            stats.connections_active = stats.connections_active.saturating_add(1);
        });
    }

    /// Records one graceful drain completion. Owner shard only.
    pub(crate) fn connection_drained() {
        update(|stats| {
            stats.connections_drained = stats.connections_drained.saturating_add(1);
        });
    }

    /// Records one connection task end (active back down). Owner shard only.
    pub(crate) fn connection_finished() {
        update(|stats| {
            stats.connections_active = stats.connections_active.saturating_sub(1);
        });
    }

    /// Counts one connection task for its whole lifetime (executor task →
    /// drop): creation records accepted + active, drop records finished.
    pub(crate) struct ConnectionGuard;

    impl ConnectionGuard {
        pub(crate) fn new() -> Self {
            connection_started();
            ConnectionGuard
        }
    }

    impl Drop for ConnectionGuard {
        fn drop(&mut self) {
            connection_finished();
        }
    }

    /// Control-plane read for the shard's `CollectMetrics` handler (worker
    /// threads only; each runtime's workers are fresh, so counters never leak
    /// across runtimes).
    pub(crate) fn snapshot() -> HttpShardStats {
        SHARD_HTTP_STATS.with(|cell| cell.get())
    }
}

/// Bound on the server-side TLS handshake (`HttpServer::tls`): a peer that
/// opens a connection and never completes the handshake is closed after this
/// window instead of holding the connection until shutdown.
#[cfg(feature = "tls")]
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// One accepted connection's transport: plain TCP, or a server-side TLS
/// stream when the `tls` feature is on and the server was built with
/// [`HttpServer::tls`]. One concrete type so the accept loop hands HTTP/1.1
/// and HTTP/2 connections to Hyper without duplicating the loop per transport.
enum HttpIo {
    Plain(Box<AsyncTcpStream>),
    #[cfg(feature = "tls")]
    Tls(Box<crate::tls::TlsServerStream<AsyncTcpStream>>),
}

impl futures::io::AsyncRead for HttpIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut [u8],
    ) -> std::task::Poll<io::Result<usize>> {
        match self.get_mut() {
            HttpIo::Plain(stream) => AsyncRead::poll_read(Pin::new(stream.as_mut()), cx, buf),
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => AsyncRead::poll_read(Pin::new(stream.as_mut()), cx, buf),
        }
    }
}

impl futures::io::AsyncWrite for HttpIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        match self.get_mut() {
            HttpIo::Plain(stream) => AsyncWrite::poll_write(Pin::new(stream.as_mut()), cx, buf),
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => AsyncWrite::poll_write(Pin::new(stream.as_mut()), cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            HttpIo::Plain(stream) => AsyncWrite::poll_flush(Pin::new(stream.as_mut()), cx),
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => AsyncWrite::poll_flush(Pin::new(stream.as_mut()), cx),
        }
    }

    fn poll_close(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            HttpIo::Plain(stream) => AsyncWrite::poll_close(Pin::new(stream.as_mut()), cx),
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => AsyncWrite::poll_close(Pin::new(stream.as_mut()), cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> std::task::Poll<io::Result<usize>> {
        match self.get_mut() {
            HttpIo::Plain(stream) => {
                AsyncWrite::poll_write_vectored(Pin::new(stream.as_mut()), cx, bufs)
            }
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => {
                AsyncWrite::poll_write_vectored(Pin::new(stream.as_mut()), cx, bufs)
            }
        }
    }
}

impl hyper::rt::Read for HttpIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        // SAFETY: `ReadBufCursor` exposes the unwritten tail of Hyper's buffer
        // as a writable chunk for the duration of this call.
        let raw = unsafe { buf.as_mut() };
        // SAFETY: same region; `raw.len()` is its exact capacity.
        let target =
            unsafe { std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<u8>(), raw.len()) };
        let outcome = match self.get_mut() {
            HttpIo::Plain(stream) => AsyncRead::poll_read(Pin::new(stream.as_mut()), cx, target),
            #[cfg(feature = "tls")]
            HttpIo::Tls(stream) => AsyncRead::poll_read(Pin::new(stream.as_mut()), cx, target),
        };
        match outcome {
            std::task::Poll::Ready(Ok(n)) => {
                // SAFETY: the read initialized exactly `n` bytes of the tail.
                unsafe {
                    buf.advance(n);
                }
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Err(err)) => std::task::Poll::Ready(Err(err)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl hyper::rt::Write for HttpIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        AsyncWrite::poll_write(self, cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        AsyncWrite::poll_flush(self, cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        AsyncWrite::poll_close(self, cx)
    }

    fn is_write_vectored(&self) -> bool {
        // Plain TCP keeps the vectored write path Hyper already used; TLS
        // writes one record at a time through its own `poll_write`.
        matches!(self, HttpIo::Plain(_))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> std::task::Poll<io::Result<usize>> {
        AsyncWrite::poll_write_vectored(self, cx, bufs)
    }
}

/// Serves one accepted HTTP/1.1 connection until it ends or is drained.
async fn serve_http1_connection<S, B>(
    io: HttpIo,
    service: S,
    mut stop_rx: tokio::sync::broadcast::Receiver<()>,
    drain_timeout: Duration,
) where
    S: HyperService<hyper::Request<Incoming>, Response = hyper::Response<B>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: hyper::body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut builder = http1::Builder::new();
    builder.keep_alive(true);
    builder.timer(MinissHyperTimer);
    let mut conn = Box::pin(builder.serve_connection(io, service));
    tokio::select! {
        _ = conn.as_mut() => {}
        _ = stop_rx.recv() => {
            conn.as_mut().graceful_shutdown();
            tokio::select! {
                _ = conn.as_mut() => {
                    stats::connection_drained();
                }
                _ = crate::timer::sleep(drain_timeout) => {
                    tracing::warn!(
                        "HTTP connection drain window exceeded; closing connection"
                    );
                }
            }
        }
    }
}

/// Serves one accepted HTTP/2 (h2c prior-knowledge) connection until it ends
/// or is drained. The builder and executor mirror the gRPC server: Hyper's
/// child tasks are scoped to this connection (they hold the completion watch
/// open until they drop and are cancelled when the connection task exits),
/// and the client's mandatory preface is gated by a bounded handshake
/// deadline (findings #70).
#[allow(clippy::too_many_arguments)]
async fn serve_h2c_connection<S, B>(
    io: HttpIo,
    service: S,
    runtime: Arc<MultiCoreRuntime>,
    done: tokio::sync::watch::Sender<()>,
    mut stop_rx: tokio::sync::broadcast::Receiver<()>,
    drain_timeout: Duration,
) where
    S: HyperService<hyper::Request<Incoming>, Response = hyper::Response<B>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: hyper::body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(());
    // `MinissLocalHyperExecutor::scoped`: Hyper's HTTP/2 child tasks carry
    // the service future, which the `HttpServer` contract allows to be
    // `!Send` (shard-local state), so the executor must admit `!Send` tasks
    // onto the owning shard; the scope keeps the completion watch open until
    // those child futures drop, exactly like the gRPC server.
    let executor = crate::hyper_rt::MinissLocalHyperExecutor::scoped(runtime, done, cancel_rx);
    let builder = crate::grpc::configured_grpc_builder(executor);
    // Observe the client's mandatory first frame so an unfinished handshake
    // can be bounded (findings #70).
    let (io, handshake) =
        crate::hyper_rt::gate_http2_handshake(io, crate::hyper_rt::HandshakeRole::Server);
    let mut conn = Box::pin(builder.serve_connection(io, service));
    let cancel = cancel_tx;
    tokio::select! {
        result = conn.as_mut() => {
            if let Err(error) = result {
                tracing::debug!(error = %error, "HTTP/2 connection ended with error");
            }
        }
        _ = stop_rx.recv() => {
            conn.as_mut().graceful_shutdown();
            tokio::select! {
                _ = conn.as_mut() => {
                    stats::connection_drained();
                }
                _ = crate::timer::sleep(drain_timeout) => {
                    tracing::warn!(
                        "HTTP/2 connection drain window exceeded; closing connection"
                    );
                }
            }
        }
        _ = crate::hyper_rt::handshake_deadline_expired(
            &handshake,
            crate::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
        ) => {
            stats::handshake_deadline_evicted();
            tracing::warn!(
                deadline = ?crate::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
                "HTTP/2 handshake did not complete within the handshake deadline; closing the connection (findings #70)"
            );
        }
    }
    drop(cancel);
}

/// High-level builder for a thread-per-core HTTP server on Hyper 1.x:
/// HTTP/1.1 by default, HTTP/2 cleartext with prior knowledge via
/// [`Self::http2`], and TLS termination via [`Self::tls`] (feature `tls`).
///
/// The runtime owns the listener lifecycle — one `SO_REUSEPORT` listener per
/// worker core, the bounded startup handshake, port-0 resolution, graceful
/// drain and shutdown — while the user owns **only** the service:
///
/// ```no_run
/// use std::cell::RefCell;
/// use std::convert::Infallible;
/// use std::net::SocketAddr;
/// use std::rc::Rc;
/// use std::time::Duration;
/// use bytes::Bytes;
/// use http_body_util::Full;
/// use hyper::body::Incoming;
/// use hyper::service::service_fn;
/// use hyper::{Request, Response};
/// use rust_miniss::{HttpServer, MultiCoreRuntime};
///
/// # let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
/// let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
/// let server = HttpServer::new(runtime.clone(), addr)
///     .drain_timeout(Duration::from_secs(5))
///     .serve(|| {
///         // Runs once per shard, on that shard's thread: no Send, no lock.
///         let hits = Rc::new(RefCell::new(0u64));
///         service_fn(move |_req: Request<Incoming>| {
///             let hits = hits.clone();
///             async move {
///                 *hits.borrow_mut() += 1;
///                 Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
///             }
///         })
///     })
///     .unwrap();
/// let bound = server.local_addr();
/// # let _ = bound;
/// server.shutdown_with_timeout(Duration::from_secs(5));
/// ```
///
/// The `factory` produces one cloneable service per shard; each accepted
/// connection serves with a clone, and connection tasks stay on the accepting
/// shard (`spawn_local`). The service does **not** need to be `Send`: a
/// closure holding an `Rc<RefCell<_>>`, a `rust_miniss::sync` primitive or
/// any other shard-local state is accepted as-is. Hyper's connection timer is
/// wired to [`MinissHyperTimer`], so `http1::Builder`'s header-read timeout
/// runs on the shard's timer wheel instead of a Tokio reactor.
///
/// Routing, JSON, middleware and static-file policy are deliberately left to
/// the user (or a framework built on Hyper); this type only ends the
/// "copy the accept loop and drain bookkeeping into every service" phase.
pub struct HttpServer {
    runtime: Arc<MultiCoreRuntime>,
    addr: SocketAddr,
    drain_timeout: Duration,
    h2c: bool,
    #[cfg(feature = "tls")]
    tls: Option<Arc<rustls::ServerConfig>>,
}

impl HttpServer {
    /// Creates a new HTTP/1.1 server builder bound to the given runtime and
    /// listen address.
    pub fn new(runtime: Arc<MultiCoreRuntime>, addr: SocketAddr) -> Self {
        Self {
            runtime,
            addr,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            h2c: false,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }

    /// Configures the maximum drain window for in-flight connections during
    /// shutdown (default 5 s).
    pub fn drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Serve HTTP/2 in cleartext with prior knowledge (h2c) instead of
    /// HTTP/1.1. Every accepted connection is handed to Hyper's
    /// `http2::Builder` with the same configuration the gRPC server uses
    /// (256 concurrent streams, 1 MiB windows, keep-alive pings) and a scoped
    /// [`MinissHyperExecutor`]; the client's mandatory preface is bounded by
    /// the HTTP/2 handshake deadline (findings #70).
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | HTTP/2 server with prior knowledge (`h2c`) | Each accepted connection runs one `http2::Connection` on the accepting shard; Hyper child tasks are scoped to the connection | none — connections are served asynchronously; drain is the same bounded graceful shutdown as HTTP/1.1 | `test_net::integration_http::hyper_compat::http_server_http2_serves_and_drains_inflight_requests` |
    pub fn http2(mut self) -> Self {
        self.h2c = true;
        self
    }

    /// Serve TLS (HTTPS): every accepted connection completes a server-side
    /// TLS handshake with `config` before Hyper sees the plaintext stream.
    /// The handshake runs inside the connection task (never on the accept
    /// loop) and is bounded by a 5 s window, so a stalled peer cannot hold
    /// the listener or the descriptor past it.
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Terminating TLS in front of an HTTP server | `TlsServerStream` handshake over the accepted `AsyncTcpStream`, then the same HTTP/1.1 (or `http2()`) connection path | handshake is async on the accepting shard and bounded by 5 s; never blocks the accept loop | `test_net::integration_http::hyper_compat::http_server_tls_serves_and_drains_inflight_requests` (feature `tls`) |
    /// | HTTP/2 over TLS (`.http2().tls(config)`) | h2 prior-knowledge framing inside the TLS session; the caller's `ServerConfig` carries ALPN `h2` | same bounded handshake and drain as the TLS row | `test_net::integration_http::hyper_compat::http_server_tls_http2_serves_and_drains_inflight_requests` (feature `tls`) |
    #[cfg(feature = "tls")]
    pub fn tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Starts one `SO_REUSEPORT` accept loop per worker core.
    ///
    /// `factory` is called once per core on that core's worker thread, so every
    /// shard gets an independent service stack (the whole point of
    /// thread-per-core: shard-local state needs no synchronization). It must
    /// be `Send + Sync` because the recipe is shipped to each shard; the
    /// service it builds is **not** required to be `Send`.
    ///
    /// Blocks the caller for the bounded startup handshake (per-core accept
    /// loop delivery plus the binding + readiness ACK from each core, 5 s
    /// overall deadline). Must not be called from a worker shard thread. If a
    /// later shard fails to spawn or bind, every already-started shard is
    /// signalled to stop and drained within the drain window before the error
    /// is returned; no listener task is leaked.
    ///
    /// A configured port of 0 is resolved once on the calling thread and every
    /// shard binds that concrete port; [`HttpServerHandle::local_addr`] returns
    /// the resolved address.
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | One listener for the process | One `SO_REUSEPORT` listener per core, kernel-dispatched connection affinity (MUST #7) | Startup blocks the control plane for the bounded handshake; connections are served asynchronously | `test_net::integration_http::hyper_compat::http_server_serves_and_drains_inflight_requests` (factory runs once per shard; port 0 resolved once) |
    /// | A shared `Send + Sync` service | A per-shard factory built on the worker thread; service may hold `!Send` state | none — same connection path | compile-time: `http_server_serves_and_drains_inflight_requests` uses an `Rc<Cell<_>>` service |
    /// | Hyper server graceful shutdown | Bounded drain hook via [`HttpServerHandle`] | Control-plane wait bounded by the caller's timeout; workers keep polling for the whole drain | same test (in-flight slow request completes before `shutdown_with_timeout` returns) |
    pub fn serve<F, S, B>(&self, factory: F) -> io::Result<HttpServerHandle>
    where
        F: Fn() -> S + Send + Sync + 'static,
        S: HyperService<hyper::Request<Incoming>, Response = hyper::Response<B>> + Clone + 'static,
        S::Future: 'static,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        B: hyper::body::Body + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        assert_not_on_worker_shard(
            "HttpServer::serve (startup handshake blocks the calling thread)",
        );
        let cores = self.runtime.cpu_count();
        if cores == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "runtime has 0 cores",
            ));
        }

        // Resolve port 0 exactly once so every shard joins the same concrete
        // port (same rule as MinissGrpcServer::serve).
        let (bind_addr, mut prebound) = if self.addr.port() == 0 {
            let listener = crate::net::AsyncTcpListener::bind_reuse_port(self.addr)?;
            let resolved = listener.local_addr()?;
            (resolved, Some(listener))
        } else {
            (self.addr, None)
        };

        let (stop_tx, _) = tokio::sync::broadcast::channel(1);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::watch::channel(());
        let factory = Arc::new(factory);
        let drain_timeout = self.drain_timeout;
        let h2c = self.h2c;
        #[cfg(feature = "tls")]
        let tls_config = self.tls.clone();

        for core_id in 0..cores {
            let worker_runtime = self.runtime.clone();
            let ready_tx_core = ready_tx.clone();
            let done = DoneGuard(done_tx.clone());
            let mut stop_rx = stop_tx.subscribe();
            let core_factory = factory.clone();
            let stop_tx_core = stop_tx.clone();
            let listener = if core_id == 0 { prebound.take() } else { None };
            #[cfg(feature = "tls")]
            let tls_config_core = tls_config.clone();

            let spawn_res = self.runtime.start_on(core_id, move || async move {
                let _done = done;
                let mut listener = match listener {
                    Some(listener) => listener,
                    None => match crate::net::AsyncTcpListener::bind_reuse_port(bind_addr) {
                        Ok(listener) => listener,
                        Err(err) => {
                            let _ = ready_tx_core.send(Err(err));
                            return;
                        }
                    },
                };

                let service = core_factory();
                let _ = ready_tx_core.send(Ok(core_id));

                loop {
                    // Subscribe before accept: a broadcast receiver only sees
                    // sends made after creation, so a stop sent during this
                    // iteration is still observed by this iteration's
                    // connection (same rule as the gRPC accept loop).
                    let stop_rx_conn = stop_tx_core.subscribe();
                    let backoff = {
                        let accept_res = tokio::select! {
                            _ = stop_rx.recv() => break,
                            res = listener.accept() => res,
                        };

                        match accept_res {
                            Ok((stream, _)) => {
                                let conn_done = DoneGuard(_done.0.clone());
                                let service = service.clone();
                                let runtime_for_conn = worker_runtime.clone();
                                let done_for_h2 = h2c.then(|| _done.0.clone());
                                #[cfg(feature = "tls")]
                                let tls_for_conn = tls_config_core.clone();
                                let spawn_res = worker_runtime.spawn_local(async move {
                                    let _done = conn_done;
                                    // Per-shard counter: accepted + active now,
                                    // active decremented when this task drops.
                                    let _conn_stats = stats::ConnectionGuard::new();
                                    // Server-side TLS handshake (feature `tls`),
                                    // bounded so a stalled peer cannot hold the
                                    // connection descriptor past the window.
                                    #[cfg(feature = "tls")]
                                    let io = match tls_for_conn {
                                        Some(config) => {
                                            match crate::timer::timeout(
                                                TLS_HANDSHAKE_TIMEOUT,
                                                crate::tls::TlsServerStream::accept_with_config(
                                                    stream, config,
                                                ),
                                            )
                                            .await
                                            {
                                                Ok(Ok(tls)) => HttpIo::Tls(Box::new(tls)),
                                                Ok(Err(error)) => {
                                                    tracing::debug!(
                                                        core_id,
                                                        error = %error,
                                                        "TLS handshake failed; closing connection"
                                                    );
                                                    return;
                                                }
                                                Err(_) => {
                                                    tracing::warn!(
                                                        core_id,
                                                        "TLS handshake exceeded its bound; closing connection"
                                                    );
                                                    return;
                                                }
                                            }
                                        }
                                        None => HttpIo::Plain(Box::new(stream)),
                                    };
                                    #[cfg(not(feature = "tls"))]
                                    let io = HttpIo::Plain(Box::new(stream));
                                    if let Some(done) = done_for_h2 {
                                        serve_h2c_connection(
                                            io,
                                            service,
                                            runtime_for_conn,
                                            done,
                                            stop_rx_conn,
                                            drain_timeout,
                                        )
                                        .await;
                                    } else {
                                        let _ = &runtime_for_conn;
                                        serve_http1_connection(
                                            io,
                                            service,
                                            stop_rx_conn,
                                            drain_timeout,
                                        )
                                        .await;
                                    }
                                });

                                if let Err(e) = spawn_res {
                                    tracing::warn!(
                                        core_id,
                                        error = %e,
                                        "failed to spawn HTTP connection task on worker shard; shedding connection"
                                    );
                                }
                                false
                            }
                            Err(err) => {
                                let is_resource = err.raw_os_error().is_some_and(|code| {
                                    code == libc::EMFILE
                                        || code == libc::ENFILE
                                        || code == libc::ENOBUFS
                                        || code == libc::ENOMEM
                                });
                                let is_transient = is_resource
                                    || matches!(
                                        err.kind(),
                                        io::ErrorKind::ConnectionRefused
                                            | io::ErrorKind::ConnectionReset
                                            | io::ErrorKind::ConnectionAborted
                                            | io::ErrorKind::Interrupted
                                    );
                                if is_transient {
                                    tracing::warn!(
                                        core_id,
                                        error = %err,
                                        "transient error in HTTP listener accept loop"
                                    );
                                    is_resource
                                } else {
                                    tracing::error!(
                                        core_id,
                                        error = %err,
                                        "fatal error in HTTP listener accept loop; terminating worker accept loop"
                                    );
                                    break;
                                }
                            }
                        }
                    };
                    if backoff {
                        crate::timer::sleep(Duration::from_millis(10)).await;
                    }
                }

                let _ = stop_tx_core.send(());
            });

            match spawn_res {
                Ok(_) => {}
                Err(err) => {
                    let _ = stop_tx.send(());
                    drop(ready_tx);
                    drop(done_tx);
                    drain_started_cores(&done_rx, drain_timeout);
                    return Err(io::Error::other(format!(
                        "failed to spawn worker {core_id}: {err}"
                    )));
                }
            }
        }
        drop(ready_tx);

        // Bound the whole startup handshake so one wedged core cannot hang
        // `serve`.
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut ready_error = None;
        for _ in 0..cores {
            let remaining = ready_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                ready_error = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for worker startup",
                ));
                break;
            }
            match ready_rx.recv_timeout(remaining) {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    ready_error = Some(err);
                    break;
                }
                Err(err) => {
                    ready_error = Some(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("worker startup timed out: {err}"),
                    ));
                    break;
                }
            }
        }

        if let Some(err) = ready_error {
            let _ = stop_tx.send(());
            drop(done_tx);
            drain_started_cores(&done_rx, drain_timeout);
            return Err(err);
        }

        Ok(HttpServerHandle {
            addr: bind_addr,
            stop_tx,
            done_rx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn request_parser_normalizes_method_and_header_names() {
        let request = Request::parse(
            b"GET /health HTTP/1.1\r\nhOsT: localhost\r\nX-Trace: 42\r\nContent-Length: 4\r\n\r\nbody",
        )
        .unwrap();

        assert_eq!(request.method, Method::GET);
        assert_eq!(request.path, "/health");
        assert_eq!(request.version, "HTTP/1.1");
        assert_eq!(request.headers.get("host"), Some(&"localhost".to_string()));
        assert_eq!(request.headers.get("x-trace"), Some(&"42".to_string()));
        assert_eq!(request.body, b"body");
    }

    #[test]
    fn request_parser_rejects_missing_header_delimiter() {
        let error = Request::parse(b"GET / HTTP/1.1").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_parser_rejects_bare_lf_header_lines() {
        let error = Request::parse(b"GET / HTTP/1.1\nHost: localhost\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn crlf_prefix_validator_allows_a_split_terminator_but_rejects_bare_cr() {
        assert!(validate_crlf_prefix(b"GET / HTTP/1.1\r").is_ok());
        let error = validate_crlf_prefix(b"GET /\rX").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_parser_rejects_invalid_utf8_in_headers() {
        let error = Request::parse(b"GET / HTTP/1.1\r\n\xff\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_parser_accepts_non_utf8_body_bytes() {
        let request =
            Request::parse(b"POST /upload HTTP/1.1\r\nContent-Length: 2\r\n\r\n\xff\xfe").unwrap();
        assert_eq!(request.body, b"\xff\xfe");
    }

    #[test]
    fn request_parser_preserves_case_sensitive_methods() {
        let request = Request::parse(b"get / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(request.method, Method::Other("get".to_owned()));
    }

    #[test]
    fn request_parser_rejects_content_length_mismatches_and_unframed_bodies() {
        for request in [
            b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\nx".as_slice(),
            b"POST / HTTP/1.1\r\nContent-Length: 1\r\n\r\nxy",
            b"POST / HTTP/1.1\r\n\r\nx",
        ] {
            let error = Request::parse(request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn request_parser_accepts_zero_length_and_unframed_empty_bodies() {
        for request in [
            b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n".as_slice(),
            b"POST / HTTP/1.1\r\n\r\n",
        ] {
            assert!(Request::parse(request).unwrap().body.is_empty());
        }
    }

    #[test]
    fn request_parser_rejects_control_bytes_in_header_values() {
        for value in [b"bad\0value".as_slice(), b"bad\x7fvalue"] {
            let request = [b"GET / HTTP/1.1\r\nX-Test: ".as_slice(), value, b"\r\n\r\n"].concat();
            let error = Request::parse(&request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }

        let request = Request::parse(b"GET / HTTP/1.1\r\nX-Test: left\tright\r\n\r\n").unwrap();
        assert_eq!(
            request.headers.get("x-test"),
            Some(&"left\tright".to_owned())
        );
    }

    #[test]
    fn request_parser_rejects_non_token_method_bytes() {
        for method in [b"G\0ET".as_slice(), b"G\x7fET"] {
            let request = [method, b" / HTTP/1.1\r\n\r\n"].concat();
            let error = Request::parse(&request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn request_parser_rejects_missing_request_line_parts() {
        for request in [b"GET\r\n\r\n".as_slice(), b"GET /\r\n\r\n"] {
            let error = Request::parse(request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn request_parser_rejects_extra_request_line_parts() {
        let error = Request::parse(b"GET / HTTP/1.1 extra\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_parser_rejects_unsupported_http_versions() {
        for version in [b"HTTP/1.0".as_slice(), b"HTTP/2".as_slice()] {
            let request = [b"GET / ", version, b"\r\n\r\n"].concat();
            let error = Request::parse(&request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn request_parser_rejects_malformed_headers() {
        let error = Request::parse(b"GET / HTTP/1.1\r\nbroken-header\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_parser_rejects_invalid_header_names() {
        for header in [
            b"bad name: value".as_slice(),
            b"bad\tname: value".as_slice(),
            b"bad(name): value".as_slice(),
            b" bad: value".as_slice(),
        ] {
            let request = [
                b"GET / HTTP/1.1\r\n".as_slice(),
                header,
                b"\r\n\r\n".as_slice(),
            ]
            .concat();
            let error = Request::parse(&request).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn content_length_parser_rejects_oversized_bodies() {
        let headers = b"POST / HTTP/1.1\r\nContent-Length: 8388609\r\n";
        let error = content_length(headers).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn content_length_parser_accepts_whitespace_and_rejects_invalid_values() {
        assert_eq!(
            content_length(b"POST / HTTP/1.1\r\nContent-Length: 7 \r\n").unwrap(),
            7
        );
        let error = content_length(b"POST / HTTP/1.1\r\nContent-Length: nope\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn content_length_parser_rejects_conflicting_duplicates() {
        let headers = b"POST / HTTP/1.1\r\nContent-Length: 7\r\ncontent-length: 8\r\n";
        let error = content_length(headers).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn content_length_parser_rejects_unsupported_transfer_encoding() {
        let error =
            content_length(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn content_length_parser_rejects_invalid_header_names_before_framing() {
        let error = content_length(b"POST / HTTP/1.1\r\nbad name: 1\r\n\r\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn header_end_search_resumes_without_missing_split_terminators() {
        let head = b"GET / HTTP/1.1\r\nHost: localhost\r";
        let tail = b"\nX: y\r\n\r\n";
        let mut buffer = head.to_vec();
        assert_eq!(find_header_end_from(&buffer, 0), None);

        buffer.extend_from_slice(tail);
        // The terminator begins inside the three-byte overlap region before
        // the previous scan's end, so resuming there must still find it.
        let resume = buffer.len() - tail.len() - 3;
        let found = find_header_end_from(&buffer, resume).expect("split terminator found");
        assert_eq!(Some(found), find_header_end(&buffer));
    }

    #[test]
    fn header_end_search_ignores_terminators_before_resume() {
        let buffer = b"GET / HTTP/1.1\r\n\r\nlater stuff";
        assert_eq!(find_header_end(buffer), Some(14));
        assert_eq!(find_header_end_from(buffer, 14), Some(14));
        assert_eq!(find_header_end_from(buffer, 18), None);
    }

    #[test]
    fn header_end_search_start_at_or_beyond_length_yields_none() {
        let buffer = b"GET / HTTP/1.1\r\n\r\n";
        assert_eq!(find_header_end_from(buffer, buffer.len()), None);
        assert_eq!(find_header_end_from(buffer, usize::MAX), None);
    }

    #[test]
    fn watermark_scan_matches_full_scan_when_chunks_arrive_between_scans() {
        // Mirrors read_request's order: scan, advance the watermark, then
        // receive more bytes, with one final rescan after the last read. A
        // terminator split across receives must still be found exactly once
        // at its absolute offset.
        let request = b"POST /upload HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        let mut buffer: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        let mut found = None;
        for chunk in request.chunks(7) {
            found = find_header_end_from(&buffer, scanned);
            scanned = scanned.max(buffer.len().saturating_sub(3));
            assert_eq!(found, find_header_end(&buffer));
            if found.is_some() {
                break;
            }
            buffer.extend_from_slice(chunk);
        }
        if found.is_none() {
            found = find_header_end_from(&buffer, scanned);
            assert_eq!(found, find_header_end(&buffer));
        }
        assert_eq!(found, Some(40));
    }

    #[test]
    fn response_version_cannot_inject_status_or_header_lines() {
        let mut response = Response::new(StatusCode::OK);
        response.version = "HTTP/1.1\r\nX-Injected: yes".to_owned();

        let bytes = response.to_bytes();
        assert!(bytes.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(!bytes
            .windows(b"X-Injected".len())
            .any(|part| part == b"X-Injected"));
    }

    #[test]
    fn response_serialization_has_matching_body_length() {
        let response = Response::new(StatusCode::OK)
            .with_header("X-Request-ID", "abc")
            .with_body("hello");
        let bytes = response.to_bytes();
        let content_length = b"content-length: 5\r\n";

        assert!(bytes.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(bytes
            .windows(content_length.len())
            .any(|line| line == content_length));
        assert!(bytes.ends_with(b"\r\n\r\nhello"));
    }

    #[test]
    fn response_content_length_header_is_serialized_only_once() {
        let response = Response::new(StatusCode::OK)
            .with_header("Content-Length", "3")
            .with_body("abc");
        let bytes = response.to_bytes();
        let content_length = b"content-length:";

        assert_eq!(
            bytes
                .windows(content_length.len())
                .filter(|part| *part == content_length)
                .count(),
            1
        );
        assert!(bytes.ends_with(b"\r\n\r\nabc"));
    }

    #[test]
    fn response_serializer_rejects_transfer_encoding_without_chunking() {
        let mut direct_header = Response::new(StatusCode::OK).with_body("abc");
        direct_header
            .headers
            .insert("transfer-encoding".to_owned(), "chunked".to_owned());
        let responses = [
            Response::new(StatusCode::OK)
                .with_header("Transfer-Encoding", "chunked")
                .with_body("abc"),
            direct_header,
        ];

        for response in responses {
            let bytes = response.to_bytes();
            assert!(!bytes
                .windows(b"transfer-encoding".len())
                .any(|part| part.eq_ignore_ascii_case(b"transfer-encoding")));
            assert!(bytes
                .windows(b"content-length: 3\r\n".len())
                .any(|line| line == b"content-length: 3\r\n"));
            assert!(bytes.ends_with(b"\r\n\r\nabc"));
        }
    }

    #[test]
    fn response_content_length_cannot_be_overridden_after_body() {
        let bytes = Response::new(StatusCode::OK)
            .with_body("abc")
            .with_header("Content-Length", "99")
            .to_bytes();
        assert!(bytes
            .windows(b"content-length: 3\r\n".len())
            .any(|line| line == b"content-length: 3\r\n"));
        assert!(!bytes
            .windows(b"content-length: 99\r\n".len())
            .any(|line| line == b"content-length: 99\r\n"));
    }

    #[test]
    fn response_headers_reject_crlf_in_names_and_values() {
        let mut response = Response::new(StatusCode::OK)
            .with_header("x-safe", "ok\r\nx-injected: yes")
            .with_header("x-name\r\nx-injected: yes", "ok");
        response
            .headers
            .insert("x-direct".to_owned(), "ok\r\nx-injected: yes".to_owned());
        response
            .headers
            .insert("content-length".to_owned(), "99".to_owned());
        let bytes = response.to_bytes();
        assert!(!bytes
            .windows(b"x-injected".len())
            .any(|part| part == b"x-injected"));
        assert_eq!(
            bytes
                .windows(b"content-length:".len())
                .filter(|part| *part == b"content-length:")
                .count(),
            1
        );
        assert!(bytes
            .windows(b"content-length: 0\r\n".len())
            .any(|line| line == b"content-length: 0\r\n"));
    }

    #[test]
    fn request_parser_preserves_unknown_methods() {
        let request = Request::parse(b"PURGE /cache HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(request.method, Method::Other("PURGE".to_owned()));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn request_parser_never_panics_on_arbitrary_bytes(
            data in prop::collection::vec(any::<u8>(), 0..4096)
        ) {
            let _ = Request::parse(&data);
        }

        #[test]
        fn response_serialization_preserves_arbitrary_body(
            body in prop::collection::vec(any::<u8>(), 0..1024)
        ) {
            let bytes = Response::new(StatusCode::OK)
                .with_body(body.clone())
                .to_bytes();
            prop_assert!(bytes.ends_with(&body));
        }
    }

    #[test]
    fn generic_http_connection_runs_over_in_memory_stream() {
        let raw = b"GET /generic HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhello";
        let cursor = futures::io::Cursor::new(raw.to_vec());
        let mut conn = HttpConnection::new(cursor);
        let req = futures::executor::block_on(conn.read_request()).unwrap();
        assert_eq!(req.method, Method::GET);
        assert_eq!(req.path, "/generic");
        assert_eq!(req.body, b"hello");

        let resp = Response::new(StatusCode::OK).with_body(b"world".to_vec());
        futures::executor::block_on(conn.send_response(resp)).unwrap();
        let (stream, _) = conn.into_inner();
        let output = stream.into_inner();
        assert!(output.starts_with(b"GET /generic"));
        assert!(output.windows(15).any(|w| w == b"HTTP/1.1 200 OK"));
    }
}
