//! Blocking link to the local node (plain TCP over loopback, the same frames as the desktop).
//!
//! The node answers one connection's requests in order and has no request ids, so every call is
//! the request followed by a `Ping`: every frame read before the `Pong` belongs to the call
//! (plus any update the node pushed meanwhile, e.g. another client's edit).

use std::collections::HashMap;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use inventia_protocol::{ClientRequest, DocumentSnapshot, MeshHash, ServerResponse, SharedMesh, WorkProgress, WIRE_PROTOCOL_VERSION, read_frame, write_frame};

use super::check_loopback;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for the first answer and for sending a request.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a call has no answer.
pub enum LinkError {
    /// The connection is gone.
    Broken(String),
    /// The node still works on it; the answer comes with a later call.
    Busy(String),
}

impl From<LinkError> for String {
    fn from(e: LinkError) -> Self {
        match e {
            LinkError::Broken(m) | LinkError::Busy(m) => m,
        }
    }
}

pub struct NodeLink {
    stream: TcpStream,
    frames: Receiver<Result<ServerResponse, String>>,
    /// Calls the node has not finished, whose answers are read before anything else.
    owed: usize,
    /// Answers of those.
    late: Vec<ServerResponse>,
    /// What the node computes now, as it last said.
    progress: Option<WorkProgress>,
    /// Calls give up waiting then (the node goes on).
    pub deadline: Instant,
    /// Meshes of the last snapshot: the node sends each mesh once and a stub after that.
    meshes: HashMap<MeshHash, SharedMesh>,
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
        stream.set_write_timeout(Some(HELLO_TIMEOUT)).map_err(|e| e.to_string())?;
        let mut reader = stream.try_clone().map_err(|e| e.to_string())?;
        let (tx, frames) = mpsc::channel();
        std::thread::Builder::new()
            .name("inventia-node-link".into())
            .spawn(move || {
                loop {
                    let r = read_frame::<_, ServerResponse>(&mut reader).map_err(|e| e.to_string());
                    let over = r.is_err();
                    if tx.send(r).is_err() || over {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let mut link = Self { stream, frames, owed: 0, late: Vec::new(), progress: None, deadline: Instant::now() + HELLO_TIMEOUT, meshes: HashMap::new() };
        write_frame(&mut link.stream, &ClientRequest::Ping).map_err(|e| e.to_string())?;
        let first = link.frames.recv_timeout(HELLO_TIMEOUT).map_err(|_| format!("the node at {addr} does not answer"))?;
        match first? {
            ServerResponse::Pong { protocol_version, .. } if protocol_version == WIRE_PROTOCOL_VERSION => {
                link.tell(&ClientRequest::Introduce { agent: true }).map_err(String::from)?;
                Ok(link)
            }
            ServerResponse::Pong { protocol_version, .. } => Err(format!(
                "the node at {addr} speaks wire protocol {protocol_version}, this program speaks {WIRE_PROTOCOL_VERSION}; use matching builds"
            )),
            other => Err(format!("unexpected first reply from the node: {}", short_kind(&other))),
        }
    }

    /// [`Self::exchange`], with the meshes of the newest snapshot filled in.
    pub fn call(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, LinkError> {
        let mut frames = self.exchange(req)?;
        for f in &mut frames {
            if let ServerResponse::Snapshot(snap) = f {
                self.fill_meshes(snap)?;
            }
        }
        Ok(frames)
    }

    fn fill_meshes(&mut self, snap: &mut DocumentSnapshot) -> Result<(), LinkError> {
        let known = |s: &mut DocumentSnapshot, meshes: &mut HashMap<MeshHash, SharedMesh>| {
            let all = s.parts.iter_mut().map(|p| &mut p.mesh).chain(s.part_catalog.iter_mut().map(|c| &mut c.part.mesh));
            let (mut now, mut stubs) = (HashMap::new(), Vec::new());
            for m in all {
                let h = m.content_hash();
                if !m.is_stub() {
                    now.insert(h, m.clone());
                } else if let Some(full) = meshes.get(&h).or(now.get(&h)) {
                    *m = full.clone();
                    now.insert(h, m.clone());
                } else {
                    stubs.push(h);
                }
            }
            meshes.extend(now.clone());
            (now, stubs)
        };
        let (mut now, stubs) = known(snap, &mut self.meshes);
        if !stubs.is_empty() {
            for f in self.exchange(&ClientRequest::RequestMeshes { hashes: stubs })? {
                if let ServerResponse::Meshes { meshes } = f {
                    self.meshes.extend(meshes.into_iter().map(|m| (m.content_hash(), m)));
                }
            }
            now = known(snap, &mut self.meshes).0;
        }
        self.meshes = now;
        Ok(())
    }

    /// Sends something that has no answer.
    pub fn tell(&mut self, req: &ClientRequest) -> Result<(), LinkError> {
        write_frame(&mut self.stream, req).map_err(|e| LinkError::Broken(format!("lost the node connection: {e}")))
    }

    /// Send `req` and return every frame the node sent until it answered the barrier `Ping`.
    fn exchange(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, LinkError> {
        self.settle()?;
        let lost = |e: inventia_protocol::ProtocolError| LinkError::Broken(format!("lost the node connection: {e}"));
        write_frame(&mut self.stream, req).map_err(lost)?;
        write_frame(&mut self.stream, &ClientRequest::Ping).map_err(lost)?;
        self.owed += 1;
        let before = std::mem::take(&mut self.late);
        let r = self.settle();
        let mine = std::mem::replace(&mut self.late, before);
        match r {
            Ok(()) => Ok(mine),
            Err(e) => {
                self.late.extend(mine);
                Err(e)
            }
        }
    }

    /// Reads the answers still owed, until the deadline.
    fn settle(&mut self) -> Result<(), LinkError> {
        while self.owed > 0 {
            match self.frames.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(ServerResponse::Pong { .. })) => self.owed -= 1,
                Ok(Ok(ServerResponse::Progress(p))) => self.progress = p,
                Ok(Ok(f)) => self.late.push(f),
                Ok(Err(e)) => return Err(LinkError::Broken(format!("lost the node connection: {e}"))),
                Err(RecvTimeoutError::Timeout) => return Err(LinkError::Busy(self.busy_message())),
                Err(RecvTimeoutError::Disconnected) => return Err(LinkError::Broken("lost the node connection".into())),
            }
        }
        Ok(())
    }

    pub fn is_owed(&self) -> bool {
        self.owed > 0
    }

    /// The answers of a call that was given up on, once the node has finished it.
    pub fn late_answers(&mut self) -> Result<Vec<ServerResponse>, LinkError> {
        self.settle()?;
        let mut frames = std::mem::take(&mut self.late);
        for f in &mut frames {
            if let ServerResponse::Snapshot(snap) = f {
                self.fill_meshes(snap)?;
            }
        }
        Ok(frames)
    }

    /// Asks the node to stop what it computes; the answer to the stopped request still comes.
    pub fn cancel(&mut self) -> Result<(), LinkError> {
        write_frame(&mut self.stream, &ClientRequest::CancelWork).map_err(|e| LinkError::Broken(format!("lost the node connection: {e}")))
    }

    pub fn busy_message(&self) -> String {
        let what = match &self.progress {
            Some(p) => {
                let step = if p.step.is_empty() { String::new() } else { format!(", now at {:?} (step {} of {})", p.step, p.done, p.total) };
                format!("{} for {:.0} s{step}", p.what, p.seconds)
            }
            None => "the last request".into(),
        };
        format!("Still computing: {what}. It goes on and nothing is lost. Call wait to wait for the result, or wait with cancel: true to stop it (then nothing is changed)")
    }
}

impl Drop for NodeLink {
    fn drop(&mut self) {
        // Ends the reading thread.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn short_kind(r: &ServerResponse) -> String {
    let s = format!("{r:?}");
    s.chars().take(80).collect()
}
