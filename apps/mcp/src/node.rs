//! Blocking link to the local node (plain TCP over loopback, the same frames as the desktop).
//!
//! The node answers one connection's requests in order and has no request ids, so every call is
//! the request followed by a `Ping`: every frame read before the `Pong` belongs to the call
//! (plus any update the node pushed meanwhile, e.g. another client's edit).

use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use inventia_protocol::{ClientRequest, ServerResponse, WIRE_PROTOCOL_VERSION, read_frame, write_frame};

use crate::config::check_loopback;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for one frame (a heavy rebuild answers late).
const READ_TIMEOUT: Duration = Duration::from_secs(300);

pub struct NodeLink {
    stream: TcpStream,
}

impl NodeLink {
    /// Connect to a node on this computer and check its wire version. Never starts a node.
    pub fn connect(addr: &str) -> Result<Self, String> {
        check_loopback(addr)?;
        let mut last = None;
        let resolved = addr.to_socket_addrs().map_err(|e| format!("bad node address {addr:?}: {e}"))?;
        let mut stream = None;
        for a in resolved {
            match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let stream = stream.ok_or_else(|| {
            format!(
                "no Inventia node is running at {addr} ({}); start the desktop app or `inventia-server` first",
                last.map(|e| e.to_string()).unwrap_or_default()
            )
        })?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(READ_TIMEOUT)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(READ_TIMEOUT)).map_err(|e| e.to_string())?;
        let mut link = Self { stream };
        write_frame(&mut link.stream, &ClientRequest::Ping).map_err(|e| e.to_string())?;
        match read_frame::<_, ServerResponse>(&mut link.stream).map_err(|e| e.to_string())? {
            ServerResponse::Pong { protocol_version, .. } if protocol_version == WIRE_PROTOCOL_VERSION => Ok(link),
            ServerResponse::Pong { protocol_version, .. } => Err(format!(
                "the node at {addr} speaks wire protocol {protocol_version}, this inventia-mcp speaks {WIRE_PROTOCOL_VERSION}; use matching builds"
            )),
            other => Err(format!("unexpected first reply from the node: {}", short_kind(&other))),
        }
    }

    /// Send `req` and return every frame the node sent until it answered the barrier `Ping`.
    /// An `Err` means the link is broken (the caller drops it).
    pub fn call(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, String> {
        write_frame(&mut self.stream, req).map_err(|e| format!("lost the node connection: {e}"))?;
        write_frame(&mut self.stream, &ClientRequest::Ping).map_err(|e| format!("lost the node connection: {e}"))?;
        let mut frames = Vec::new();
        loop {
            match read_frame::<_, ServerResponse>(&mut self.stream).map_err(|e| format!("lost the node connection: {e}"))? {
                ServerResponse::Pong { .. } => return Ok(frames),
                f => frames.push(f),
            }
        }
    }
}

fn short_kind(r: &ServerResponse) -> String {
    let s = format!("{r:?}");
    s.chars().take(80).collect()
}
