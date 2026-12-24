//! Network transport for every Inventia link (client -> node, node -> hub, later the wss
//! gateway): [`NetStream`] is a blocking byte stream that is either plain TCP (loopback only)
//! or TLS (rustls, `ring` provider). Frames (`write_frame` / `read_frame_limited`) run on top
//! unchanged, so the pre-auth frame cap works the same over TLS.
//!
//! Policy (D12):
//! * **Loopback peers** may speak plaintext. A server peeks at the first bytes of a loopback
//!   connection and runs a TLS handshake when they are a TLS ClientHello record (tests, or a
//!   client that wants TLS anyway).
//! * **Non-loopback peers must use TLS.** A server answers plaintext from a non-loopback peer
//!   with [`AcceptError::PlaintextRefused`] (the caller writes one error frame and closes);
//!   a client always runs TLS when the connected peer address is not loopback.
//! * Server identity: [`TlsServer`] loads a configured PEM cert/key pair (e.g. Let's Encrypt
//!   `fullchain.pem` / `privkey.pem`) or generates a self-signed certificate once and keeps it
//!   in the data directory (stable fingerprint across restarts).
//! * Client trust: [`ClientTls`] either pins the server certificate on first use per
//!   `host:port` ([`TrustMode::Pinned`], client -> node) or accepts a certificate that
//!   verifies against the webpki (Mozilla) roots and pins anything else on first use
//!   ([`TrustMode::WebPkiOrPinned`], node -> hub). A pinned certificate that changes is refused
//!   with [`ConnectError::PinMismatch`]; nothing is ever re-pinned silently.
//!
//! [`NetStream`] can be cloned like `TcpStream::try_clone`: one clone reads while another
//! writes (reader / writer threads). For TLS the clones share one rustls connection; reads and
//! writes take separate locks and never hold the connection lock during socket I/O.
#![forbid(unsafe_code)]

mod identity;
mod trust;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use identity::{SELF_SIGNED_CERT_FILE, SELF_SIGNED_KEY_FILE, TlsFiles, TlsServer, fingerprint_of, generate_self_signed};
pub use trust::{ClientTls, ConnectError, PIN_MISMATCH_PREFIX, PinStore, TrustMode};

/// Time a TLS handshake (either side) may take before the connection is dropped.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ciphertext read buffer per TLS connection (one TLS record is at most ~16.7 KiB).
const TLS_READ_BUFFER: usize = 32 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// `true` for 127.0.0.0/8, `::1` and IPv4-mapped loopback (`::ffff:127.x.y.z`).
pub fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(v6.is_loopback(), |v4| v4.is_loopback()),
    }
}

/// `true` when a connection with `peer` must be TLS (every non-loopback peer).
pub fn requires_tls(peer: &SocketAddr) -> bool {
    !is_loopback(peer.ip())
}

// ---------------------------------------------------------------------------------------------
// NetStream
// ---------------------------------------------------------------------------------------------

/// Plain TCP or TLS byte stream. See the module docs.
pub struct NetStream {
    inner: Inner,
}

enum Inner {
    Plain(TcpStream),
    Tls(Arc<TlsShared>),
}

struct ReadSide {
    sock: TcpStream,
    buf: Box<[u8]>,
    start: usize,
    end: usize,
    eof: bool,
}

struct WriteSide {
    sock: TcpStream,
    out: Vec<u8>,
}

/// One TLS connection shared by every clone. Lock order: `rd` -> `wr` -> `conn`.
struct TlsShared {
    conn: Mutex<rustls::Connection>,
    rd: Mutex<ReadSide>,
    wr: Mutex<WriteSide>,
    /// Socket handle for options, shutdown and addresses (no I/O).
    ctl: TcpStream,
    /// SHA-256 of the peer's end-entity certificate (client side; `None` on servers).
    peer_fingerprint: Option<String>,
}

impl NetStream {
    /// Wrap a plain TCP stream (loopback links).
    pub fn plain(tcp: TcpStream) -> Self {
        Self { inner: Inner::Plain(tcp) }
    }

    /// Wrap a TLS connection whose handshake already completed on `tcp`.
    fn tls(tcp: TcpStream, conn: rustls::Connection, peer_fingerprint: Option<String>) -> io::Result<Self> {
        let shared = TlsShared {
            conn: Mutex::new(conn),
            rd: Mutex::new(ReadSide {
                sock: tcp.try_clone()?,
                buf: vec![0u8; TLS_READ_BUFFER].into_boxed_slice(),
                start: 0,
                end: 0,
                eof: false,
            }),
            wr: Mutex::new(WriteSide { sock: tcp.try_clone()?, out: Vec::new() }),
            ctl: tcp,
            peer_fingerprint,
        };
        Ok(Self { inner: Inner::Tls(Arc::new(shared)) })
    }

    pub fn is_tls(&self) -> bool {
        matches!(self.inner, Inner::Tls(_))
    }

    /// SHA-256 (lowercase hex) of the server certificate this client connection verified.
    pub fn peer_fingerprint(&self) -> Option<&str> {
        match &self.inner {
            Inner::Tls(t) => t.peer_fingerprint.as_deref(),
            Inner::Plain(_) => None,
        }
    }

    fn tcp(&self) -> &TcpStream {
        match &self.inner {
            Inner::Plain(s) => s,
            Inner::Tls(t) => &t.ctl,
        }
    }

    /// Another handle to the same connection (reader / writer split).
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            inner: match &self.inner {
                Inner::Plain(s) => Inner::Plain(s.try_clone()?),
                Inner::Tls(t) => Inner::Tls(Arc::clone(t)),
            },
        })
    }

    /// Close the connection. TLS sends `close_notify` first when no write is in progress.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if let Inner::Tls(t) = &self.inner
            && matches!(how, Shutdown::Write | Shutdown::Both)
            && let Ok(mut wr) = t.wr.try_lock()
        {
            let out = {
                let mut c = lock(&t.conn);
                c.send_close_notify();
                drain_tls(&mut c, &mut wr.out)
            };
            if out.is_ok() {
                let WriteSide { sock, out } = &mut *wr;
                let _ = sock.write_all(out);
                out.clear();
            }
        }
        self.tcp().shutdown(how)
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.tcp().peer_addr()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp().local_addr()
    }

    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.tcp().set_read_timeout(d)
    }

    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.tcp().set_write_timeout(d)
    }

    pub fn set_nodelay(&self, on: bool) -> io::Result<()> {
        self.tcp().set_nodelay(on)
    }
}

impl std::fmt::Debug for NetStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetStream").field("tls", &self.is_tls()).field("peer", &self.peer_addr().ok()).finish()
    }
}

/// Move every pending TLS record of `conn` into `out`.
fn drain_tls(conn: &mut rustls::Connection, out: &mut Vec<u8>) -> io::Result<()> {
    while conn.wants_write() {
        conn.write_tls(out)?;
    }
    Ok(())
}

impl TlsShared {
    /// Write pending TLS records (alerts, key updates) produced while reading.
    fn flush_pending(&self) -> io::Result<()> {
        let mut wr = lock(&self.wr);
        let WriteSide { sock, out } = &mut *wr;
        drain_tls(&mut lock(&self.conn), out)?;
        let r = sock.write_all(out);
        out.clear();
        r
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut rd = lock(&self.rd);
        loop {
            let mut flush = false;
            let mut fed = false;
            {
                let mut c = lock(&self.conn);
                match c.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if rd.start < rd.end {
                    let ReadSide { buf: cipher, start, end, .. } = &mut *rd;
                    let mut slice = &cipher[*start..*end];
                    let n = c.read_tls(&mut slice)?;
                    if n == 0 {
                        return Err(io::Error::other("TLS record buffer refused more data"));
                    }
                    *start += n;
                    fed = true;
                    let processed = c.process_new_packets();
                    flush = c.wants_write();
                    if let Err(e) = processed {
                        drop(c);
                        if flush {
                            let _ = self.flush_pending();
                        }
                        return Err(io::Error::new(ErrorKind::InvalidData, e));
                    }
                } else if rd.eof {
                    return Err(io::Error::new(ErrorKind::UnexpectedEof, "TLS peer closed the connection"));
                }
            }
            if flush {
                self.flush_pending()?;
            }
            if fed {
                // New records were processed: look for plaintext before reading the socket.
                continue;
            }
            // Need more ciphertext: read the socket without holding the connection lock, so
            // writers keep going while this reader blocks.
            let ReadSide { sock, buf: cipher, start, end, eof } = &mut *rd;
            let n = sock.read(cipher)?;
            *start = 0;
            *end = n;
            if n == 0 {
                *eof = true;
                let mut c = lock(&self.conn);
                c.read_tls(&mut &[][..])?;
                c.process_new_packets().map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
            }
        }
    }

    fn write(&self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut wr = lock(&self.wr);
        let WriteSide { sock, out } = &mut *wr;
        let n = {
            let mut c = lock(&self.conn);
            let n = c.writer().write(data)?;
            drain_tls(&mut c, out)?;
            n
        };
        let r = sock.write_all(out);
        out.clear();
        r?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::WriteZero, "TLS connection accepts no more data"));
        }
        Ok(n)
    }
}

impl Read for NetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Plain(s) => s.read(buf),
            Inner::Tls(t) => t.read(buf),
        }
    }
}

impl Write for NetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Plain(s) => s.write(buf),
            Inner::Tls(t) => t.write(buf),
        }
    }

    /// Every TLS `write` already sends its records; nothing is buffered here.
    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Inner::Plain(s) => s.flush(),
            Inner::Tls(_) => Ok(()),
        }
    }
}

/// Drive a fresh rustls connection through its handshake on `tcp` (bounded by
/// [`HANDSHAKE_TIMEOUT`]; the previous socket timeouts are restored afterwards).
fn handshake(tcp: &mut TcpStream, conn: &mut rustls::Connection) -> io::Result<()> {
    let prev_read = tcp.read_timeout().ok().flatten();
    let prev_write = tcp.write_timeout().ok().flatten();
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut result = Ok(());
    while conn.is_handshaking() {
        if Instant::now() > deadline {
            result = Err(io::Error::new(ErrorKind::TimedOut, "TLS handshake timed out"));
            break;
        }
        if let Err(e) = conn.complete_io(tcp) {
            // Deliver our alert (e.g. "bad certificate") before giving up.
            while conn.wants_write() {
                if conn.write_tls(tcp).is_err() {
                    break;
                }
            }
            result = Err(e);
            break;
        }
    }
    if result.is_ok() {
        while conn.wants_write() {
            if let Err(e) = conn.write_tls(tcp) {
                result = Err(e);
                break;
            }
        }
    }
    let _ = tcp.set_read_timeout(prev_read);
    let _ = tcp.set_write_timeout(prev_write);
    result
}

// ---------------------------------------------------------------------------------------------
// Server side
// ---------------------------------------------------------------------------------------------

/// Why [`accept`] did not produce a stream.
#[derive(Debug)]
pub enum AcceptError {
    /// A non-loopback peer spoke plaintext. The TCP stream is handed back so the caller can
    /// write one plaintext error frame before closing.
    PlaintextRefused(TcpStream),
    /// Socket error or failed TLS handshake.
    Io(io::Error),
}

impl std::fmt::Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcceptError::PlaintextRefused(s) => {
                write!(f, "plaintext connection from non-loopback peer {:?} refused (TLS required)", s.peer_addr().ok())
            }
            AcceptError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AcceptError {}

/// Message servers send (as a plaintext error frame) to a non-loopback plaintext peer.
pub const PLAINTEXT_REFUSED_MESSAGE: &str =
    "TLS required: plaintext connections are refused for non-loopback peers (update your Inventia client)";

/// `true` when the first bytes waiting on `tcp` are a TLS handshake record
/// (`0x16 0x03 0x01..=0x04`). Waits for up to three bytes (or EOF); a bincode frame header
/// never starts like that for frames below 64 KiB. A peer that sends nothing for
/// [`HANDSHAKE_TIMEOUT`] (or the socket's own shorter read timeout) is an error (a
/// silent peer must not hold the accepting thread forever); the socket's read timeout is
/// restored afterwards.
fn starts_with_tls_record(tcp: &TcpStream) -> io::Result<bool> {
    let prev = tcp.read_timeout().ok().flatten();
    let r = peek_tls_record(tcp, prev);
    let _ = tcp.set_read_timeout(prev);
    r
}

fn peek_tls_record(tcp: &TcpStream, prev: Option<Duration>) -> io::Result<bool> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut head = [0u8; 3];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "the peer sent nothing before the handshake timeout"));
        }
        tcp.set_read_timeout(Some(prev.map_or(left, |p| p.min(left))))?;
        let n = tcp.peek(&mut head)?;
        if n == 0 || head[0] != 0x16 {
            return Ok(false);
        }
        if n >= 3 {
            return Ok(head[1] == 0x03 && (0x01..=0x04).contains(&head[2]));
        }
        if Instant::now() > deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Server-side accept with the D12 policy: a non-loopback peer must open with TLS (else
/// [`AcceptError::PlaintextRefused`]); a loopback peer gets TLS when it opens with a TLS
/// record and plain TCP otherwise. Runs on the connection's own thread (it may block for the
/// first bytes and the handshake).
pub fn accept(tcp: TcpStream, server: &TlsServer) -> Result<NetStream, AcceptError> {
    let peer = tcp.peer_addr().map_err(AcceptError::Io)?;
    accept_with(tcp, server, requires_tls(&peer))
}

/// [`accept`] with the "TLS required" decision made by the caller.
pub fn accept_with(tcp: TcpStream, server: &TlsServer, require_tls: bool) -> Result<NetStream, AcceptError> {
    let is_tls = match starts_with_tls_record(&tcp) {
        Ok(t) => t,
        Err(e) => return Err(AcceptError::Io(e)),
    };
    if is_tls {
        server.handshake(tcp).map_err(AcceptError::Io)
    } else if require_tls {
        Err(AcceptError::PlaintextRefused(tcp))
    } else {
        Ok(NetStream::plain(tcp))
    }
}

// ---------------------------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------------------------

/// Connect to `address` (`host:port`) with the D12 policy: plaintext when the connected peer
/// is loopback, TLS verified by `tls` otherwise.
pub fn connect(address: &str, timeout: Duration, tls: &ClientTls) -> Result<NetStream, ConnectError> {
    let tcp = connect_tcp(address, timeout)?;
    let peer = tcp.peer_addr()?;
    if requires_tls(&peer) { tls.handshake(tcp, address) } else { Ok(NetStream::plain(tcp)) }
}

/// Connect to `address` and always run TLS (also over loopback).
pub fn connect_tls(address: &str, timeout: Duration, tls: &ClientTls) -> Result<NetStream, ConnectError> {
    let tcp = connect_tcp(address, timeout)?;
    tls.handshake(tcp, address)
}

/// First reachable socket address of `address`.
pub fn connect_tcp(address: &str, timeout: Duration) -> Result<TcpStream, ConnectError> {
    let addrs: Vec<SocketAddr> = address.to_socket_addrs()?.collect();
    let mut last = io::Error::new(ErrorKind::AddrNotAvailable, format!("{address}: no address"));
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(ConnectError::Io(last))
}

/// `host` part of `host:port` / `[v6]:port` (brackets removed).
pub fn host_of(address: &str) -> &str {
    let a = address.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(h, _)| h);
    }
    match a.rsplit_once(':') {
        Some((h, _)) if !h.contains(':') => h,
        _ => a,
    }
}
