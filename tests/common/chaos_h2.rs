//! Minimal HTTP/2 wire client for `tests/chaos_harness_{http,grpc}.rs`.
//!
//! Why hand-rolled instead of the `h2`/`hyper` client: a chaos attacker must be
//! able to send *exactly* the bytes a hostile peer would — a truncated preface,
//! a HEADERS frame followed by RST_STREAM, a DATA frame with a lying length
//! prefix, an END_STREAM in the middle of a gRPC message — and to abort the
//! TCP connection with RST at a chosen instant. A protocol-correct client
//! cannot express those, and a client runtime would add a second async engine
//! to a test whose subject is miniss.
//!
//! Scope: HTTP/2 prior-knowledge (h2c), one stream at a time, no Huffman, no
//! dynamic table. That is enough for every scenario in this suite:
//!
//! - literal-name/literal-value HPACK (never-indexed) request blocks,
//! - SETTINGS / SETTINGS ACK / HEADERS / DATA / RST_STREAM / PING / GOAWAY,
//! - a frame reader that tolerates arbitrary server output (HEADERS payloads
//!   are never decoded, only skipped),
//! - `SO_LINGER(0)` so dropping the socket emits RST, not FIN.
//!
//! Every read is bounded by the socket read timeout, so no helper can hang a
//! test thread. Helpers here are test-harness code, not runtime code: no
//! shared mutable state, no locks, no async engine.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Frame type: DATA (RFC 9113 §6.1).
pub const FRAME_DATA: u8 = 0x0;
/// Frame type: HEADERS (§6.2).
pub const FRAME_HEADERS: u8 = 0x1;
/// Frame type: RST_STREAM (§6.4).
pub const FRAME_RST_STREAM: u8 = 0x3;
/// Frame type: SETTINGS (§6.5).
pub const FRAME_SETTINGS: u8 = 0x4;
/// Frame type: PING (§6.7).
pub const FRAME_PING: u8 = 0x6;
/// Frame type: GOAWAY (§6.8).
pub const FRAME_GOAWAY: u8 = 0x7;
/// Frame type: WINDOW_UPDATE (§6.9).
pub const FRAME_WINDOW_UPDATE: u8 = 0x8;

/// Flags: END_STREAM.
pub const FLAG_END_STREAM: u8 = 0x1;
/// Flags: END_HEADERS.
pub const FLAG_END_HEADERS: u8 = 0x4;
/// Flags: ACK (SETTINGS/PING).
pub const FLAG_ACK: u8 = 0x1;

/// RST_STREAM error code CANCEL (§7).
pub const CANCEL: u32 = 0x8;
/// RST_STREAM error code PROTOCOL_ERROR (§7).
pub const PROTOCOL_ERROR: u32 = 0x1;
/// RST_STREAM error code REFUSED_STREAM (§7).
pub const REFUSED_STREAM: u32 = 0x7;

/// The HTTP/2 client connection preface (§3.4).
pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// One decoded frame header plus its payload.
#[derive(Debug, Clone)]
pub struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn end_stream(&self) -> bool {
        self.flags & FLAG_END_STREAM != 0
    }
}

fn be24(value: usize) -> [u8; 3] {
    let v = value as u32;
    [
        ((v >> 16) & 0xff) as u8,
        ((v >> 8) & 0xff) as u8,
        (v & 0xff) as u8,
    ]
}

/// Build one frame: 24-bit length, type, flags, 31-bit stream id, payload.
pub fn frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&be24(payload.len()));
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// HPACK string literal, no Huffman (high bit of the length prefix stays 0),
/// prefixed by the 7-bit varint length encoding of RFC 7541 §5.2.
fn hpack_string(value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + value.len());
    hpack_prefix(&mut out, value.len(), 7, 0);
    out.extend_from_slice(value.as_bytes());
    out
}

/// RFC 7541 §5.1 integer encoding with an N-bit prefix.
fn hpack_prefix(out: &mut Vec<u8>, value: usize, prefix_bits: u8, pattern: u8) {
    let max = (1usize << prefix_bits) - 1;
    if value < max {
        out.push(pattern | value as u8);
        return;
    }
    out.push(pattern | max as u8);
    let mut rest = value - max;
    while rest >= 0x80 {
        out.push((rest as u8 & 0x7f) | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

/// Encode a header list as HPACK "literal header field never indexed, new
/// name" (RFC 7541 §6.2.2). Never-indexed keeps the attacker stateless: no
/// dynamic table, so every request block is identical and replayable.
pub fn hpack_literal(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in headers {
        out.push(0x10);
        out.extend_from_slice(&hpack_string(name));
        out.extend_from_slice(&hpack_string(value));
    }
    out
}

/// SETTINGS frame with no parameters (all defaults).
pub fn settings() -> Vec<u8> {
    frame(FRAME_SETTINGS, 0, 0, &[])
}

/// SETTINGS ACK.
pub fn settings_ack() -> Vec<u8> {
    frame(FRAME_SETTINGS, FLAG_ACK, 0, &[])
}

/// HEADERS frame carrying an HPACK block, END_HEADERS always set.
pub fn headers(stream_id: u32, block: &[u8], end_stream: bool) -> Vec<u8> {
    let flags = FLAG_END_HEADERS | if end_stream { FLAG_END_STREAM } else { 0 };
    frame(FRAME_HEADERS, flags, stream_id, block)
}

/// DATA frame.
pub fn data(stream_id: u32, payload: &[u8], end_stream: bool) -> Vec<u8> {
    let flags = if end_stream { FLAG_END_STREAM } else { 0 };
    frame(FRAME_DATA, flags, stream_id, payload)
}

/// RST_STREAM frame.
pub fn rst_stream(stream_id: u32, code: u32) -> Vec<u8> {
    frame(FRAME_RST_STREAM, 0, stream_id, &code.to_be_bytes())
}

/// GOAWAY frame (last stream id, error code, no debug data).
pub fn goaway(last_stream_id: u32, code: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    payload.extend_from_slice(&code.to_be_bytes());
    frame(FRAME_GOAWAY, 0, 0, &payload)
}

/// WINDOW_UPDATE frame.
pub fn window_update(stream_id: u32, increment: u32) -> Vec<u8> {
    frame(
        FRAME_WINDOW_UPDATE,
        0,
        stream_id,
        &(increment & 0x7fff_ffff).to_be_bytes(),
    )
}

/// One gRPC length-prefixed message (compressed flag, 4-byte big-endian
/// length, protobuf bytes).
pub fn grpc_message(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + message.len());
    out.push(0);
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// `echo.EchoRequest { message }` / `echo.EchoResponse { message }`: protobuf
/// field 1, wire type 2 (length-delimited string). No protoc needed.
pub fn echo_proto(message: &str) -> Vec<u8> {
    let mut out = vec![0x0a];
    let mut len = message.len();
    let mut varint = Vec::new();
    while len >= 0x80 {
        varint.push((len as u8 & 0x7f) | 0x80);
        len >>= 7;
    }
    varint.push(len as u8);
    out.extend_from_slice(&varint);
    out.extend_from_slice(message.as_bytes());
    out
}

/// Request header block for an h2c gRPC call.
pub fn grpc_headers(path: &str, authority: &str) -> Vec<u8> {
    hpack_literal(&[
        (":method", "POST"),
        (":scheme", "http"),
        (":path", path),
        (":authority", authority),
        ("content-type", "application/grpc"),
        ("te", "trailers"),
        ("user-agent", "miniss-chaos/1"),
    ])
}

/// Request header block for a plain h2c GET.
pub fn get_headers(path: &str, authority: &str) -> Vec<u8> {
    hpack_literal(&[
        (":method", "GET"),
        (":scheme", "http"),
        (":path", path),
        (":authority", authority),
        ("user-agent", "miniss-chaos/1"),
    ])
}

/// Incremental frame decoder fed from a socket.
#[derive(Debug, Default)]
pub struct FrameReader {
    pending: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// Pop one complete frame, or `None` if fewer than a full frame is buffered.
    pub fn next_frame(&mut self) -> Option<Frame> {
        if self.pending.len() < 9 {
            return None;
        }
        let len = ((self.pending[0] as usize) << 16)
            | ((self.pending[1] as usize) << 8)
            | (self.pending[2] as usize);
        if self.pending.len() < 9 + len {
            return None;
        }
        let kind = self.pending[3];
        let flags = self.pending[4];
        let stream_id = u32::from_be_bytes([
            self.pending[5],
            self.pending[6],
            self.pending[7],
            self.pending[8],
        ]) & 0x7fff_ffff;
        let payload = self.pending[9..9 + len].to_vec();
        self.pending.drain(..9 + len);
        Some(Frame {
            kind,
            flags,
            stream_id,
            payload,
        })
    }

    /// Next frame, ignoring the frames a server sends on stream 0 that no
    /// chaos scenario needs to interpret (server SETTINGS, its ACK, PING,
    /// WINDOW_UPDATE). SETTINGS ACKs are *not* sent back: this attacker
    /// deliberately stays protocol-lax, exactly like a hostile peer.
    pub fn next_meaningful(&mut self) -> Option<Frame> {
        while let Some(frame) = self.next_frame() {
            match frame.kind {
                FRAME_SETTINGS if frame.flags & FLAG_ACK == 0 => continue,
                FRAME_SETTINGS => continue,
                FRAME_PING => continue,
                FRAME_WINDOW_UPDATE => continue,
                _ => return Some(frame),
            }
        }
        None
    }
}

/// A hostile HTTP/2 peer: one TCP connection, due-partial writes allowed,
/// `SO_LINGER(0)` available so `abort()` reaches the server as RST.
pub struct H2Wire {
    stream: TcpStream,
    reader: FrameReader,
}

impl H2Wire {
    /// Connect for a protocol-correct exchange (FIN on close).
    pub fn connect(addr: SocketAddr, read_timeout: Duration) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        Self::from_stream(stream, read_timeout)
    }

    /// Connect for an abrupt exchange: closing the socket (or `abort()`)
    /// emits RST because `SO_LINGER(0)` is already set.
    pub fn connect_rst(addr: SocketAddr, read_timeout: Duration) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        set_linger_zero(&stream)?;
        Self::from_stream(stream, read_timeout)
    }

    pub fn from_stream(stream: TcpStream, read_timeout: Duration) -> io::Result<Self> {
        stream.set_read_timeout(Some(read_timeout))?;
        stream.set_write_timeout(Some(read_timeout))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            reader: FrameReader::new(),
        })
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.peer_addr()
    }

    pub fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(timeout))
    }

    pub fn set_linger_zero(&self) -> io::Result<()> {
        set_linger_zero(&self.stream)
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)?;
        self.stream.flush()
    }

    /// Send preface + empty SETTINGS. A hostile peer may skip it (`raw`).
    pub fn handshake(&mut self) -> io::Result<()> {
        self.write_all(PREFACE)?;
        self.write_all(&settings())
    }

    /// Send only the first `bytes` bytes of the 24-byte preface (slow-loris).
    pub fn partial_preface(&mut self, bytes: usize) -> io::Result<()> {
        self.write_all(&PREFACE[..bytes.min(PREFACE.len())])
    }

    /// Read one chunk from the socket (bounded by the read timeout).
    pub fn read_chunk(&mut self) -> io::Result<usize> {
        let mut buf = [0u8; 16 * 1024];
        let n = self.stream.read(&mut buf)?;
        if n > 0 {
            self.reader.push(&buf[..n]);
        }
        Ok(n)
    }

    /// Next frame the scenarios care about, pulling from the socket as needed.
    /// Returns `Ok(None)` when the peer kept the connection open but sent
    /// nothing within `bound`.
    pub fn next_frame(&mut self, bound: Duration) -> io::Result<Option<Frame>> {
        let deadline = Instant::now() + bound;
        loop {
            if let Some(frame) = self.reader.next_meaningful() {
                return Ok(Some(frame));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            self.set_read_timeout(remaining)?;
            match self.read_chunk() {
                Ok(0) => return Ok(None),
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Whether the peer closed this connection (FIN or RST) within `bound`.
    ///
    /// [`next_frame`](Self::next_frame) deliberately reports "peer closed" and
    /// "nothing arrived yet" identically (`Ok(None)`), which is right for
    /// protocol scenarios but not for a *lifecycle* pin: "the server evicted me"
    /// and "the server is still holding me" are exactly the two answers a
    /// bounded-wait oracle must tell apart (findings #70, server-side handshake
    /// deadline).
    ///
    /// `Ok(true)` = the peer closed (FIN, RST, or EPIPE); `Ok(false)` = the bound
    /// elapsed with the connection still open.
    pub fn peer_closed(&mut self, bound: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + bound;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            self.set_read_timeout(remaining)?;
            match self.read_chunk() {
                Ok(0) => return Ok(true),
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(false)
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Ok(true)
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Read DATA payloads for `stream_id` until END_STREAM / RST / GOAWAY / a
    /// clean EOF, or `bound` elapses. Returns `(payloads, finished)` where
    /// `finished` is true only on an explicit END_STREAM.
    pub fn read_stream_data(
        &mut self,
        stream_id: u32,
        bound: Duration,
    ) -> io::Result<(Vec<u8>, bool)> {
        let deadline = Instant::now() + bound;
        let mut payload = Vec::new();
        let mut finished = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(frame) = self.next_frame(remaining)? else {
                break;
            };
            if frame.stream_id == stream_id {
                match frame.kind {
                    FRAME_DATA => {
                        payload.extend_from_slice(&frame.payload);
                        if frame.end_stream() {
                            finished = true;
                            break;
                        }
                    }
                    FRAME_HEADERS if frame.end_stream() => {
                        finished = true;
                        break;
                    }
                    FRAME_RST_STREAM => break,
                    _ => {}
                }
            } else if frame.kind == FRAME_GOAWAY {
                break;
            }
        }
        Ok((payload, finished))
    }

    /// Drop the socket so the peer sees RST (`SO_LINGER(0)`) or FIN.
    pub fn abort(self) {
        // Explicit shutdown first makes the RST immediate even if the kernel
        // still holds queued unread data in the receive path.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        drop(self.stream);
    }
}

fn set_linger_zero(stream: &TcpStream) -> io::Result<()> {
    // socket2 keeps this free of `unsafe`; the fd is borrowed, not owned.
    let sock = socket2::SockRef::from(stream);
    sock.set_linger(Some(Duration::ZERO))
}

/// Perform a full ack-able unary/streaming gRPC call over a fresh h2c
/// connection and return the concatenated response DATA bytes.
///
/// `extra_headers` lets a scenario corrupt the header block (e.g. a missing
/// `content-type`), and `message` is sent as one gRPC frame with END_STREAM.
pub fn grpc_call(
    addr: SocketAddr,
    path: &str,
    message: &str,
    bound: Duration,
) -> io::Result<(Vec<u8>, bool)> {
    let mut wire = H2Wire::connect(addr, bound)?;
    wire.handshake()?;
    wire.write_all(&headers(1, &grpc_headers(path, &addr.to_string()), false))?;
    wire.write_all(&data(1, &grpc_message(&echo_proto(message)), true))?;
    wire.read_stream_data(1, bound)
}

/// Perform one h2c GET on a fresh connection and return the response DATA
/// bytes (plus whether END_STREAM arrived).
pub fn http_get(addr: SocketAddr, path: &str, bound: Duration) -> io::Result<(Vec<u8>, bool)> {
    let mut wire = H2Wire::connect(addr, bound)?;
    wire.handshake()?;
    let authority = addr.to_string();
    wire.write_all(&headers(1, &get_headers(path, &authority), true))?;
    wire.read_stream_data(1, bound)
}

/// True when `haystack` contains `needle` (protobuf/strings inside DATA frames
/// are asserted by containment: the suite does not need a protobuf decoder to
/// prove the server echoed the message).
pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}
