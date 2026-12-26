//! Node integration tests: vault-backed sessions over TCP, branches, merges, cross-document
//! references and two-node collaboration through an in-process hub.
#![allow(clippy::too_many_lines)]

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use inventia_protocol::cloud::{
    ANONYMOUS_PERMISSION_CAP, CloudRequest, CloudResponse, DocFilter, DocScope, DocSyncState, DocumentLink,
    ExternalDocRef, LOCAL_REMOTE_ID, MergeItemKey, MergeSide, OpenTarget, Principal, RemoteConnState, ShareRole,
};
use inventia_protocol::{
    ClientRequest, DerivedData, DocumentSnapshot, FeatureNode, ServerResponse, read_frame, write_frame,
};

use crate::hub::{HubConfig, start_hub};
use crate::{NodeHandle, ServerConfig, start_node};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "inv_nt_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
    ))
}

fn node_config(dir: &std::path::Path) -> ServerConfig {
    ServerConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    }
}

/// `--exit-when-unused`: the node stays while any client (or a hub it hosts) uses it and is
/// released once the last one is gone; with no client at all it waits for the first one.
#[test]
fn a_node_is_unused_once_its_last_client_is_gone() {
    let dir = temp_dir("unused");
    let node = start_node(node_config(&dir)).unwrap();
    let addr = node.local_addr;
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        node.wait_until_unused(Duration::from_secs(60), Duration::from_millis(500));
        tx.send(()).unwrap();
        node
    });
    let still_used = |what: &str| assert!(rx.recv_timeout(Duration::from_millis(1200)).is_err(), "{what}");
    still_used("no client yet");
    let mut a = Client::connect(addr);
    let b = Client::connect(addr); // sends nothing
    a.call(ClientRequest::RequestPeersList);
    still_used("two clients");
    drop(a);
    still_used("one client left");
    drop(b);
    rx.recv_timeout(Duration::from_secs(10)).expect("released after the last client");
    waiter.join().unwrap().shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

struct Client {
    s: TcpStream,
}

impl Client {
    fn connect(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        Self { s }
    }

    /// Send `req`, then a Ping barrier; returns every frame received up to the Pong.
    fn call(&mut self, req: ClientRequest) -> Vec<ServerResponse> {
        write_frame(&mut self.s, &req).unwrap();
        write_frame(&mut self.s, &ClientRequest::Ping).unwrap();
        let mut out = Vec::new();
        loop {
            let r: ServerResponse = read_frame(&mut self.s).unwrap();
            if matches!(r, ServerResponse::Pong { .. }) {
                return out;
            }
            out.push(r);
        }
    }

    fn cloud(&mut self, req: CloudRequest) -> Vec<CloudResponse> {
        self.call(ClientRequest::Cloud(req))
            .into_iter()
            .filter_map(|r| match r {
                ServerResponse::Cloud(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    fn cloud_ok(&mut self, req: CloudRequest) -> Vec<CloudResponse> {
        let out = self.cloud(req);
        if let Some(CloudResponse::Error { message }) = out.iter().find(|c| matches!(c, CloudResponse::Error { .. })) {
            panic!("cloud request failed: {message}");
        }
        out
    }

    fn last_snapshot(frames: &[ServerResponse]) -> Option<DocumentSnapshot> {
        frames.iter().rev().find_map(|r| match r {
            ServerResponse::Snapshot(s) => Some((**s).clone()),
            _ => None,
        })
    }

    fn snapshot(&mut self) -> DocumentSnapshot {
        let frames = self.call(ClientRequest::GetSnapshot);
        Self::last_snapshot(&frames).expect("snapshot")
    }

    /// Build the demo L-bracket in the active Part Studio (one `UpsertFeature` per feature).
    fn load_bracket(&mut self) -> DocumentSnapshot {
        let mut ids = inventia_vault::IdAllocator::new_random();
        let mut last = None;
        for f in crate::demo_bracket_features(&mut ids) {
            last = Some(self.request_snapshot(ClientRequest::UpsertFeature { feature: f }));
        }
        last.expect("bracket features")
    }

    fn request_snapshot(&mut self, req: ClientRequest) -> DocumentSnapshot {
        let frames = self.call(req);
        if let Some(ServerResponse::Error { message }) = frames.iter().find(|f| matches!(f, ServerResponse::Error { .. })) {
            panic!("request failed: {message}");
        }
        Self::last_snapshot(&frames).expect("snapshot response")
    }
}

fn extrude_depth(s: &DocumentSnapshot, name: &str) -> Option<f64> {
    s.features.iter().find_map(|f| match f {
        FeatureNode::Extrude(e) if e.name == name => Some(e.depth_mm),
        _ => None,
    })
}

fn set_extrude_depth(c: &mut Client, name: &str, depth: f64) -> DocumentSnapshot {
    let snap = c.snapshot();
    let mut feat = snap
        .features
        .iter()
        .find(|f| matches!(f, FeatureNode::Extrude(e) if e.name == name))
        .cloned()
        .expect("extrude present");
    if let FeatureNode::Extrude(e) = &mut feat {
        e.depth_mm = depth;
    }
    c.request_snapshot(ClientRequest::UpsertFeature { feature: feat })
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

fn start(dir: &std::path::Path) -> NodeHandle {
    start_node(node_config(dir)).expect("node starts")
}

/// Engine requests before any `OpenDocument` are refused and create no phantom
/// "Untitled document"; an opened document's commits survive a restart.
#[test]
fn requests_before_open_are_refused_and_commits_survive_restart() {
    let dir = temp_dir("restart");
    std::fs::create_dir_all(&dir).unwrap();
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    for req in [ClientRequest::GetSnapshot, ClientRequest::CreateVersion { name: "V".into() }] {
        let frames = c.call(req);
        assert!(
            frames.iter().any(|f| matches!(f, ServerResponse::Error { message } if message.contains("No document is open"))),
            "{frames:?}"
        );
    }
    assert!(node.node.vault.list_documents().unwrap().is_empty(), "no phantom document");
    let doc = new_local_doc(&mut c, "Restart");
    let snap = c.load_bracket();
    assert_eq!(snap.features.len(), 4);
    assert!(snap.document.is_some());
    let snap = set_extrude_depth(&mut c, "Extrude 1", 21.0);
    assert_eq!(extrude_depth(&snap, "Extrude 1"), Some(21.0));
    assert!(snap.history_log.len() >= 2);
    drop(c);
    node.shutdown();

    // Restart: same vault, history survives.
    let node2 = start(&dir);
    assert_eq!(node2.node.vault.list_documents().unwrap().len(), 1);
    let mut c2 = Client::connect(node2.local_addr);
    c2.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let snap2 = c2.snapshot();
    assert_eq!(extrude_depth(&snap2, "Extrude 1"), Some(21.0));
    assert!(snap2.history_log.iter().any(|h| h.label.contains("Extrude 1")));
    node2.shutdown();
}

#[test]
fn branches_are_isolated_per_connection() {
    let dir = temp_dir("branches");
    let node = start(&dir);
    let mut a = Client::connect(node.local_addr);
    let mut b = Client::connect(node.local_addr);
    let doc = new_local_doc(&mut a, "Branches");
    b.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let sa = a.snapshot();
    let sb = b.snapshot();
    assert_eq!(sa.document.as_ref().unwrap().doc_id, sb.document.as_ref().unwrap().doc_id);

    let frames = a.call(ClientRequest::CreateBranch { branch_name: "feature".into(), from_entry_id: None });
    assert!(frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::DocumentOpened { .. }))));
    let snap = Client::last_snapshot(&frames).unwrap();
    assert_eq!(snap.active_branch, "feature");
    assert!(snap.branches.iter().any(|br| br.name == "main"));

    let snap = a.load_bracket();
    assert_eq!(snap.features.len(), 4);
    assert_eq!(snap.active_branch, "feature");

    // B stays on main and does not see A's work.
    let sb = b.snapshot();
    assert_eq!(sb.active_branch, "main");
    assert!(sb.features.is_empty());

    // Switching only rebinds the requesting connection.
    let frames = b.call(ClientRequest::SwitchBranch { branch_name: "feature".into() });
    let sb = Client::last_snapshot(&frames).unwrap();
    assert_eq!(sb.active_branch, "feature");
    assert_eq!(sb.features.len(), 4);
    let sa = a.snapshot();
    assert_eq!(sa.active_branch, "feature");

    // History checkout is read-only for that connection only.
    let entry = sa.history_log.first().unwrap().id;
    let frames = b.call(ClientRequest::CheckoutHistoryEntry { entry_id: entry });
    let sb = Client::last_snapshot(&frames).unwrap();
    assert!(sb.read_only);
    assert!(sb.features.is_empty());
    let mut ids = inventia_vault::IdAllocator::new_random();
    let first = crate::demo_bracket_features(&mut ids).remove(0);
    let frames = b.call(ClientRequest::UpsertFeature { feature: first });
    assert!(frames.iter().any(|f| matches!(f, ServerResponse::Error { message } if message.starts_with("Read-only"))));
    assert!(!a.snapshot().read_only);
    node.shutdown();
}

#[test]
fn merge_preview_conflict_and_resolution() {
    let dir = temp_dir("merge");
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    new_local_doc(&mut c, "Merge");
    c.load_bracket();
    c.call(ClientRequest::CreateBranch { branch_name: "b2".into(), from_entry_id: None });
    set_extrude_depth(&mut c, "Extrude 1", 20.0);
    c.call(ClientRequest::SwitchBranch { branch_name: "main".into() });
    let snap = set_extrude_depth(&mut c, "Extrude 1", 30.0);
    assert_eq!(snap.active_branch, "main");
    let e1_id = snap
        .features
        .iter()
        .find(|f| matches!(f, FeatureNode::Extrude(e) if e.name == "Extrude 1"))
        .unwrap()
        .id();

    let preview = c
        .cloud_ok(CloudRequest::PreviewMerge { source_branch: "b2".into(), target_branch: "main".into() })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::MergePreview(p) => Some(p),
            _ => None,
        })
        .expect("preview");
    assert!(!preview.up_to_date && !preview.fast_forward);
    let conflict = preview
        .conflicts
        .iter()
        .find(|k| matches!(k.key, MergeItemKey::Feature { feature_id, .. } if feature_id == e1_id))
        .expect("Extrude 1 conflicts");

    // Keep the target side for the conflict.
    let out = c.cloud_ok(CloudRequest::Merge {
        source_branch: "b2".into(),
        target_branch: "main".into(),
        resolutions: vec![(conflict.key.clone(), MergeSide::Target)],
    });
    assert!(out.iter().any(|r| matches!(r, CloudResponse::Ack { .. })));
    let snap = c.snapshot();
    assert_eq!(extrude_depth(&snap, "Extrude 1"), Some(30.0));
    assert!(snap.history_log.iter().any(|h| h.label.contains("Merge branch")));

    // Change b2 again and merge choosing the source.
    c.call(ClientRequest::SwitchBranch { branch_name: "b2".into() });
    set_extrude_depth(&mut c, "Extrude 1", 44.0);
    c.call(ClientRequest::SwitchBranch { branch_name: "main".into() });
    c.cloud_ok(CloudRequest::Merge {
        source_branch: "b2".into(),
        target_branch: "main".into(),
        resolutions: vec![(conflict.key.clone(), MergeSide::Source)],
    });
    let snap = c.snapshot();
    assert_eq!(extrude_depth(&snap, "Extrude 1"), Some(44.0));
    node.shutdown();
}

fn created_doc(out: &[CloudResponse]) -> inventia_protocol::cloud::DocumentInfo {
    out.iter()
        .find_map(|r| match r {
            CloudResponse::DocumentCreated(i) => Some(i.clone()),
            _ => None,
        })
        .expect("document created")
}

#[test]
fn cross_document_derived_import_and_reference_updates() {
    let dir = temp_dir("xref");
    let node = start(&dir);
    let mut src = Client::connect(node.local_addr);
    let src_doc = created_doc(&src.cloud_ok(CloudRequest::CreateDocument {
        name: "Bracket library".into(),
        description: String::new(),
        remote_id: LOCAL_REMOTE_ID.into(),
        owner: None,
    }));
    src.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: src_doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let s = src.load_bracket();
    let src_parts = s.parts.len();
    assert!(src_parts > 0);
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V1".into(), description: String::new(), entry_id: None });
    let versions = src
        .cloud_ok(CloudRequest::ListVersions)
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Versions(v) => Some(v),
            _ => None,
        })
        .unwrap();
    let v1 = versions.iter().find(|v| v.name == "V1").unwrap().clone();

    // Outline for the insert dialog.
    let outline = src
        .cloud_ok(CloudRequest::GetDocumentOutline { doc_id: src_doc.doc_id.clone(), target: OpenTarget::Version("V1".into()) })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Outline(o) => Some(o),
            _ => None,
        })
        .unwrap();
    assert_eq!(outline.commit, v1.commit);
    let ps_tab = outline.tabs.iter().find(|t| t.kind.is_part_studio()).unwrap();
    assert_eq!(ps_tab.parts.len(), src_parts);
    assert!(ps_tab.parts[0].volume_mm3 > 0.0);

    // Second document derives from the pinned version.
    let mut dst = Client::connect(node.local_addr);
    let dst_doc = created_doc(&dst.cloud_ok(CloudRequest::CreateDocument {
        name: "Assembly doc".into(),
        description: String::new(),
        remote_id: LOCAL_REMOTE_ID.into(),
        owner: None,
    }));
    dst.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: dst_doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let r = ExternalDocRef { doc_id: src_doc.doc_id.clone(), commit: v1.commit.clone(), follow_branch: None };
    let derived = FeatureNode::Derived(DerivedData {
        id: 0,
        name: "Linked bracket".into(),
        external_doc_path: Some(r.to_uri()),
        source_tab_id: ps_tab.tab_id,
        selected_part_ids: Vec::new(),
        config_overrides: Vec::new(),
        source_version_tag: Some("V1".into()),
    });
    let snap = dst.request_snapshot(ClientRequest::UpsertFeature { feature: derived });
    assert_eq!(snap.parts.len(), src_parts, "derived parts imported: {:?}", snap.last_error);
    assert!(snap.parts.iter().all(|p| p.part_id >= 0x8000_0000));
    let derived_id = snap.features.iter().find(|f| matches!(f, FeatureNode::Derived(_))).unwrap().id();

    // A newer version of the source is reported to the referencing document.
    set_extrude_depth(&mut src, "Extrude 2", 40.0);
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V2".into(), description: String::new(), entry_id: None });
    let mut latest = None;
    assert!(wait_until(Duration::from_secs(20), || {
        for f in dst.call(ClientRequest::GetSnapshot) {
            if let ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)) = f
                && let Some(u) = ups.into_iter().find(|u| u.item_id == derived_id)
            {
                latest = Some(u);
            }
        }
        latest.is_some()
    }));
    let up = latest.unwrap();
    assert_eq!(up.latest_label, "V2");
    dst.cloud_ok(CloudRequest::UpdateExternalReference { item_id: derived_id, is_instance: false, new_ref: up.latest.clone() });
    let snap = dst.snapshot();
    let d = snap
        .features
        .iter()
        .find_map(|f| match f {
            FeatureNode::Derived(d) => Some(d.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(d.external_doc_path.as_deref(), Some(up.latest.to_uri().as_str()));
    assert_eq!(snap.parts.len(), src_parts);
    node.shutdown();
}

fn remotes(out: &[CloudResponse]) -> Vec<inventia_protocol::cloud::RemoteInfo> {
    out.iter()
        .rev()
        .find_map(|r| match r {
            CloudResponse::Remotes(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// TCP forwarder to a hub whose connections can be cut (`unplug`) and restored (`plug_in`).
struct Proxy {
    addr: SocketAddr,
    up: std::sync::Arc<std::sync::atomic::AtomicBool>,
    conns: std::sync::Arc<std::sync::Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn start(target: SocketAddr) -> Self {
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let conns = std::sync::Arc::new(std::sync::Mutex::new(Vec::<TcpStream>::new()));
        let (up2, conns2) = (up.clone(), conns.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                if !up2.load(Ordering::SeqCst) {
                    continue; // dropped: the node sees the connection close
                }
                let Ok(server) = TcpStream::connect(target) else { continue };
                let pipes = [(client.try_clone().unwrap(), server.try_clone().unwrap()), (server.try_clone().unwrap(), client.try_clone().unwrap())];
                conns2.lock().unwrap().extend([client, server]);
                for (mut from, mut to) in pipes {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        Self { addr, up, conns }
    }

    fn unplug(&self, c: &mut Client, rid: &str) {
        self.up.store(false, std::sync::atomic::Ordering::SeqCst);
        for s in self.conns.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        assert!(wait_until(Duration::from_secs(10), || {
            remotes(&c.cloud(CloudRequest::ListRemotes)).iter().any(|r| r.remote_id == rid && r.state != RemoteConnState::SignedIn)
        }));
    }

    fn plug_in(&self, c: &mut Client, rid: &str) {
        self.up.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(wait_until(Duration::from_secs(40), || {
            remotes(&c.cloud(CloudRequest::ListRemotes)).iter().any(|r| r.remote_id == rid && r.state == RemoteConnState::SignedIn)
        }));
    }
}

fn signed_in_remote(c: &mut Client, hub: SocketAddr, email: &str, name: &str) -> String {
    let out = c.cloud_ok(CloudRequest::AddRemote { name: "Test hub".into(), address: hub.to_string() });
    let rid = remotes(&out)[0].remote_id.clone();
    assert!(wait_until(Duration::from_secs(10), || {
        remotes(&c.cloud(CloudRequest::ListRemotes)).iter().any(|r| r.state == RemoteConnState::Connected)
    }));
    c.cloud_ok(CloudRequest::Register { remote_id: rid.clone(), email: email.into(), display_name: name.into(), password: "correct horse battery".into() });
    let st = remotes(&c.cloud(CloudRequest::ListRemotes));
    assert_eq!(st[0].state, RemoteConnState::SignedIn);
    rid
}

#[test]
fn two_nodes_collaborate_through_hub_and_handle_offline_edits() {
    let hub_dir = temp_dir("hub");
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: hub_dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    let hub_addr = hub.local_addr;

    let node_a = start(&temp_dir("nodeA"));
    let node_b = start(&temp_dir("nodeB"));
    let mut a = Client::connect(node_a.local_addr);
    let mut b = Client::connect(node_b.local_addr);
    // Bob reaches the hub through a proxy whose cable can be pulled (offline = still signed in,
    // hub unreachable; a signed-out node cannot edit hub documents).
    let cable = Proxy::start(hub_addr);
    let ra = signed_in_remote(&mut a, hub_addr, "alice@example.com", "Alice");
    let rb = signed_in_remote(&mut b, cable.addr, "bob@example.com", "Bob");

    // Alice creates a hub document and models.
    let doc = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
        name: "Shared bracket".into(),
        description: String::new(),
        remote_id: ra.clone(),
        owner: None,
    }));
    a.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    a.load_bracket();

    // Share with Bob as editor (retry until the upload reached the hub).
    let bob = a
        .cloud_ok(CloudRequest::SearchUsers { remote_id: ra.clone(), query: "bob@example.com".into() })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Users { users, .. } => users.into_iter().next(),
            _ => None,
        })
        .expect("bob found");
    assert!(wait_until(Duration::from_secs(20), || {
        let out = a.cloud(CloudRequest::SetShare {
            doc_id: doc.doc_id.clone(),
            principal: Principal::User { user_id: bob.user_id.clone(), email: bob.email.clone() },
            permissions: ShareRole::Editor.base_permissions(),
        });
        out.iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));

    // Bob lists and opens it; Alice's work arrives.
    let listed = b.cloud_ok(CloudRequest::ListDocuments { filter: DocFilter { scope: DocScope::SharedWithMe, search: String::new(), remote_id: None } });
    assert!(listed.iter().any(|r| matches!(r, CloudResponse::Documents { docs, .. } if docs.iter().any(|d| d.doc_id == doc.doc_id))));
    let frames = b.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    assert!(frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::DocumentOpened { .. }))), "{frames:?}");
    assert!(wait_until(Duration::from_secs(20), || b.snapshot().features.len() == 4));

    // Live edits propagate both ways.
    set_extrude_depth(&mut b, "Extrude 1", 15.0);
    assert!(wait_until(Duration::from_secs(20), || extrude_depth(&a.snapshot(), "Extrude 1") == Some(15.0)));
    set_extrude_depth(&mut a, "Extrude 2", 33.0);
    assert!(wait_until(Duration::from_secs(20), || extrude_depth(&b.snapshot(), "Extrude 2") == Some(33.0)));

    // Bob goes offline, edits a different feature; Alice edits meanwhile.
    cable.unplug(&mut b, &rb);
    set_extrude_depth(&mut b, "Extrude 2", 36.0);
    set_extrude_depth(&mut a, "Extrude 1", 17.0);
    std::thread::sleep(Duration::from_millis(400));
    cable.plug_in(&mut b, &rb);
    // Clean offline merge: both converge.
    assert!(wait_until(Duration::from_secs(30), || {
        let sb = b.snapshot();
        extrude_depth(&sb, "Extrude 1") == Some(17.0) && extrude_depth(&sb, "Extrude 2") == Some(36.0)
    }));
    assert!(wait_until(Duration::from_secs(30), || {
        let sa = a.snapshot();
        extrude_depth(&sa, "Extrude 1") == Some(17.0) && extrude_depth(&sa, "Extrude 2") == Some(36.0)
    }));

    // Conflicting offline edit lands on an `-offline-` branch.
    cable.unplug(&mut b, &rb);
    set_extrude_depth(&mut b, "Extrude 1", 77.0);
    set_extrude_depth(&mut a, "Extrude 1", 55.0);
    std::thread::sleep(Duration::from_millis(400));
    cable.plug_in(&mut b, &rb);
    let mut offline_branch = String::new();
    assert!(wait_until(Duration::from_secs(30), || {
        let sb = b.snapshot();
        if let Some(br) = sb.branches.iter().find(|br| br.name.starts_with("main-offline-bob")) {
            offline_branch = br.name.clone();
        }
        !offline_branch.is_empty() && extrude_depth(&sb, "Extrude 1") == Some(55.0)
    }));
    let listed = b.cloud_ok(CloudRequest::ListDocuments { filter: DocFilter { scope: DocScope::All, search: "Shared".into(), remote_id: None } });
    let state = listed.iter().find_map(|r| match r {
        CloudResponse::Documents { docs, .. } => docs.iter().find(|d| d.doc_id == doc.doc_id).map(|d| d.sync.clone()),
        _ => None,
    });
    assert_eq!(state, Some(DocSyncState::Conflict { branch: offline_branch.clone() }));
    // The offline branch reaches the other node too.
    assert!(wait_until(Duration::from_secs(30), || a.snapshot().branches.iter().any(|br| br.name == offline_branch)));

    node_a.shutdown();
    node_b.shutdown();
}

// ---- versioned imports & configurations ---------------------------------------------------

fn max_z(parts: &[inventia_protocol::PartBody]) -> f32 {
    parts
        .iter()
        .filter_map(|p| p.mesh.bounds.map(|b| b.max.z))
        .fold(f32::MIN, f32::max)
}

fn new_local_doc(c: &mut Client, name: &str) -> inventia_protocol::cloud::DocumentInfo {
    let doc = created_doc(&c.cloud_ok(CloudRequest::CreateDocument {
        name: name.into(),
        description: String::new(),
        remote_id: LOCAL_REMOTE_ID.into(),
        owner: None,
    }));
    c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    doc
}

fn versions_of(c: &mut Client) -> Vec<inventia_protocol::cloud::VersionInfo> {
    c.cloud_ok(CloudRequest::ListVersions)
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Versions(v) => Some(v),
            _ => None,
        })
        .unwrap()
}

fn outline_of(out: Vec<CloudResponse>) -> inventia_protocol::cloud::DocumentOutline {
    out.into_iter()
        .find_map(|r| match r {
            CloudResponse::Outline(o) => Some(o),
            _ => None,
        })
        .expect("outline")
}

/// Non-empty `ReferenceUpdates` received in the frames of one round trip.
fn ref_updates(frames: Vec<ServerResponse>) -> Vec<inventia_protocol::cloud::ReferenceUpdate> {
    let mut out = Vec::new();
    for f in frames {
        if let ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)) = f {
            out = ups;
        }
    }
    out
}

fn derived_of(s: &DocumentSnapshot) -> DerivedData {
    s.features
        .iter()
        .find_map(|f| match f {
            FeatureNode::Derived(d) => Some(d.clone()),
            _ => None,
        })
        .expect("derived feature")
}

#[test]
fn pinned_version_import_ignores_workspace_edits_until_new_version() {
    let dir = temp_dir("pin");
    let node = start(&dir);
    let mut src = Client::connect(node.local_addr);
    let src_doc = new_local_doc(&mut src, "Pinned source");
    let s = src.load_bracket();
    let src_tab = s.active_tab_id;
    let z_v1 = max_z(&s.parts);
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V1".into(), description: String::new(), entry_id: None });
    let v1 = versions_of(&mut src).into_iter().find(|v| v.name == "V1").unwrap();

    let mut dst = Client::connect(node.local_addr);
    new_local_doc(&mut dst, "Pinned importer");
    let pinned = ExternalDocRef { doc_id: src_doc.doc_id.clone(), commit: v1.commit.clone(), follow_branch: None };
    let live = ExternalDocRef { doc_id: src_doc.doc_id.clone(), commit: v1.commit.clone(), follow_branch: Some("main".into()) };
    let snap = dst.request_snapshot(ClientRequest::UpsertFeature {
        feature: FeatureNode::Derived(DerivedData {
            id: 0,
            name: "Pinned bracket".into(),
            external_doc_path: Some(pinned.to_uri()),
            source_tab_id: src_tab,
            selected_part_ids: Vec::new(),
            config_overrides: Vec::new(),
            source_version_tag: Some("V1".into()),
        }),
    });
    assert!((max_z(&snap.parts) - z_v1).abs() < 1e-3, "imported at V1: {:?}", snap.last_error);
    let derived_id = derived_of(&snap).id;

    // A live link (explicit opt-in) in a third document follows the workspace.
    let mut live_c = Client::connect(node.local_addr);
    new_local_doc(&mut live_c, "Live importer");
    live_c.request_snapshot(ClientRequest::UpsertFeature {
        feature: FeatureNode::Derived(DerivedData {
            id: 0,
            name: "Live bracket".into(),
            external_doc_path: Some(live.to_uri()),
            source_tab_id: src_tab,
            selected_part_ids: Vec::new(),
            config_overrides: Vec::new(),
            source_version_tag: None,
        }),
    });

    // Edit the source WORKSPACE: pinned geometry must not move and nothing asks to update.
    let edited = set_extrude_depth(&mut src, "Extrude 2", 60.0);
    let z_edit = max_z(&edited.parts);
    assert!(z_edit > z_v1 + 10.0);
    std::thread::sleep(Duration::from_millis(500));
    let frames = dst.call(ClientRequest::GetSnapshot);
    let snap = Client::last_snapshot(&frames).unwrap();
    assert!((max_z(&snap.parts) - z_v1).abs() < 1e-3, "pinned import changed with the workspace");
    assert!(ref_updates(frames).is_empty(), "workspace commits must not raise ReferenceUpdates");

    // Live link: updated automatically, never prompts.
    assert!(wait_until(Duration::from_secs(20), || {
        let f = live_c.call(ClientRequest::GetSnapshot);
        assert!(ref_updates(f.clone()).is_empty(), "live links never prompt");
        (max_z(&Client::last_snapshot(&f).unwrap().parts) - z_edit).abs() < 1e-3
    }));

    // A new VERSION is reported.
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V2".into(), description: String::new(), entry_id: None });
    let mut latest = None;
    assert!(wait_until(Duration::from_secs(20), || {
        latest = ref_updates(dst.call(ClientRequest::GetSnapshot)).into_iter().find(|u| u.item_id == derived_id);
        latest.is_some()
    }));
    let up = latest.unwrap();
    assert_eq!(up.latest_label, "V2");
    assert!(up.latest.follow_branch.is_none());
    // Still V1 geometry until the user accepts.
    assert!((max_z(&dst.snapshot().parts) - z_v1).abs() < 1e-3);

    dst.cloud_ok(CloudRequest::UpdateExternalReference { item_id: derived_id, is_instance: false, new_ref: up.latest.clone() });
    let frames = dst.call(ClientRequest::GetSnapshot);
    let snap = Client::last_snapshot(&frames).unwrap();
    assert!((max_z(&snap.parts) - z_edit).abs() < 1e-3, "update re-pins to V2");
    assert_eq!(derived_of(&snap).source_version_tag.as_deref(), Some("V2"));
    assert!(ref_updates(dst.call(ClientRequest::GetSnapshot)).is_empty());

    // "Create version and insert" for a document the caller has not open: next free name, head.
    let o = outline_of(dst.cloud_ok(CloudRequest::CreateDocumentVersion {
        doc_id: src_doc.doc_id.clone(),
        name: String::new(),
        description: String::new(),
    }));
    assert!(o.versions.iter().any(|v| v.name == "V3" && v.commit == o.commit));
    assert_eq!(Some(&o.commit), o.branches.iter().find(|(b, _)| b == "main").map(|(_, h)| h));
    node.shutdown();
}

#[test]
fn configurable_expression_overrides_apply_through_imports_and_survive_restart() {
    let dir = temp_dir("config");
    let node = start(&dir);
    let mut src = Client::connect(node.local_addr);
    let src_doc = new_local_doc(&mut src, "Configurable source");
    let s = src.load_bracket();
    let src_tab = s.active_tab_id;
    let base_z = max_z(&s.parts) - 28.0; // top of "Extrude 1" (Extrude 2 is 28 mm tall)

    // `boss_eff` depends on the configurable `boss_h` and is listed FIRST (dependency order).
    let var = |name: &str, expr: &str, configurable: bool| inventia_math::StudioVariable {
        name: name.into(),
        expression: expr.into(),
        value_mm: 0.0,
        is_angle: false,
        configurable,
    };
    let s = src.request_snapshot(ClientRequest::UpsertVariables {
        variables: vec![var("boss_eff", "#boss_h + 2", false), var("boss_h", "30", true)],
    });
    assert_eq!(s.variables.iter().find(|v| v.name == "boss_eff").map(|v| v.value_mm), Some(32.0));
    let FeatureNode::Extrude(e2) = s.features.iter().find(|f| matches!(f, FeatureNode::Extrude(e) if e.name == "Extrude 2")).cloned().unwrap() else {
        unreachable!()
    };
    let s = src.request_snapshot(ClientRequest::UpdateExtrude {
        feature_id: e2.id,
        selected_regions: e2.selected_regions.clone(),
        selected_faces: e2.selected_faces.clone(),
        depth_mm: 32.0,
        symmetric: e2.symmetric,
        mode: e2.mode,
        target_parts: e2.target_parts.clone(),
        merge_all: e2.merge_all,
        offset_mm: e2.offset_mm,
        depth_expr: Some("#boss_eff".into()),
        offset_expr: None,
    });
    assert!((max_z(&s.parts) - (base_z + 32.0)).abs() < 1e-3);
    // Changing the variable re-evaluates the bound depth (expression not frozen).
    let s = src.request_snapshot(ClientRequest::UpsertVariables {
        variables: vec![var("boss_eff", "#boss_h + 2", false), var("boss_h", "20", true)],
    });
    assert!((max_z(&s.parts) - (base_z + 22.0)).abs() < 1e-3);
    assert_eq!(extrude_depth(&s, "Extrude 2"), Some(22.0));
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V1".into(), description: String::new(), entry_id: None });

    // Outline exposes the configurable variable with its default at the version.
    let o = outline_of(src.cloud_ok(CloudRequest::GetDocumentOutline {
        doc_id: src_doc.doc_id.clone(),
        target: OpenTarget::Version("V1".into()),
    }));
    let tab = o.tabs.iter().find(|t| t.tab_id == src_tab).unwrap();
    assert_eq!(tab.configurable_variables.len(), 1);
    assert_eq!(tab.configurable_variables[0].name, "boss_h");
    assert_eq!(tab.configurable_variables[0].value_mm, 20.0);
    let pinned = ExternalDocRef { doc_id: src_doc.doc_id.clone(), commit: o.commit.clone(), follow_branch: None };

    // Leave the source, import it elsewhere with an override.
    drop(src);
    let mut dst = Client::connect(node.local_addr);
    new_local_doc(&mut dst, "Configured importer");
    let snap = dst.request_snapshot(ClientRequest::UpsertFeature {
        feature: FeatureNode::Derived(DerivedData {
            id: 0,
            name: "Configured bracket".into(),
            external_doc_path: Some(pinned.to_uri()),
            source_tab_id: src_tab,
            selected_part_ids: Vec::new(),
            config_overrides: vec![("boss_h".into(), 50.0)],
            source_version_tag: Some("V1".into()),
        }),
    });
    assert!((max_z(&snap.parts) - (base_z + 52.0)).abs() < 1e-3, "override applied: {:?}", snap.last_error);

    // Change the configuration of the existing Derived feature.
    let mut d = derived_of(&snap);
    d.config_overrides = vec![("#boss_h".into(), 10.0)];
    let snap = dst.request_snapshot(ClientRequest::UpsertFeature { feature: FeatureNode::Derived(d) });
    assert!((max_z(&snap.parts) - (base_z + 12.0)).abs() < 1e-3, "override changed");

    // Assembly instance of the same version; change its configuration afterwards.
    let asm_tab = snap.tabs.iter().find(|t| t.kind.is_assembly()).map(|t| t.id).expect("assembly tab");
    dst.request_snapshot(ClientRequest::SelectTab { tab_id: asm_tab });
    let part_id = o.tabs.iter().find(|t| t.tab_id == src_tab).unwrap().parts[0].part_id;
    let mut inst = inventia_protocol::AssemblyInstance {
        instance_id: 0,
        name: "Bracket".into(),
        source_tab_id: src_tab,
        source_part_id: part_id,
        translation_mm: [0.0; 3],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: Some(pinned.to_uri()),
        config_overrides: vec![("boss_h".into(), 40.0)],
        grounded: true,
        source_version_tag: Some("V1".into()),
        sub: None,
    };
    let snap = dst.request_snapshot(ClientRequest::UpsertAssemblyInstance { instance: inst.clone() });
    inst.instance_id = snap.assembly_instances[0].instance_id;
    let inst_z = |s: &DocumentSnapshot| {
        let e = s.part_catalog.iter().find(|c| c.instance_id == Some(inst.instance_id)).expect("per-instance catalog entry");
        e.part.mesh.bounds.unwrap().max.z
    };
    assert!((inst_z(&snap) - (base_z + 42.0)).abs() < 1e-3);
    inst.config_overrides = vec![("boss_h".into(), 15.0)];
    let snap = dst.request_snapshot(ClientRequest::UpsertAssemblyInstance { instance: inst.clone() });
    assert!((inst_z(&snap) - (base_z + 17.0)).abs() < 1e-3, "instance configuration change re-evaluates");
    drop(dst);
    node.shutdown();

    // The expression survives a node restart.
    let node = start(&dir);
    let mut src = Client::connect(node.local_addr);
    src.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: src_doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let s = src.snapshot();
    let e2 = s
        .features
        .iter()
        .find_map(|f| match f {
            FeatureNode::Extrude(e) if e.name == "Extrude 2" => Some(e.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(e2.depth_expr.as_deref(), Some("#boss_eff"));
    assert_eq!(s.variables.iter().find(|v| v.name == "boss_eff").map(|v| v.expression.as_str()), Some("#boss_h + 2"));
    node.shutdown();
}

#[test]
fn public_document_link_opens_read_only_without_an_account() {
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: temp_dir("linkhub").to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    let node_a = start(&temp_dir("linkA"));
    let node_b = start(&temp_dir("linkB"));
    let mut a = Client::connect(node_a.local_addr);
    let mut b = Client::connect(node_b.local_addr);
    let ra = signed_in_remote(&mut a, hub.local_addr, "alice@example.com", "Alice");

    let make_doc = |a: &mut Client, name: &str| {
        let doc = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
            name: name.into(),
            description: String::new(),
            remote_id: ra.clone(),
            owner: None,
        }));
        a.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        a.load_bracket();
        doc
    };
    let public = make_doc(&mut a, "Public bracket");
    let private = make_doc(&mut a, "Private bracket");
    // Make it public once the upload reached the hub.
    assert!(wait_until(Duration::from_secs(20), || {
        let out = a.cloud(CloudRequest::SetShare {
            doc_id: public.doc_id.clone(),
            principal: Principal::Public,
            permissions: ShareRole::Editor.base_permissions(),
        });
        out.iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));
    let link = |doc_id: &str| DocumentLink { address: hub.local_addr.to_string(), doc_id: doc_id.to_string() }.to_url();
    // Wait for the private document's upload too, so its refusal is about access, not timing.
    assert!(wait_until(Duration::from_secs(20), || {
        a.cloud(CloudRequest::GetShares { doc_id: private.doc_id.clone() }).iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));

    // Node B has no server and no account: the link adds the hub and opens read-only.
    let frames = b.call(ClientRequest::Cloud(CloudRequest::OpenDocumentLink { link: link(&public.doc_id) }));
    let opened = frames.iter().find_map(|f| match f {
        ServerResponse::Cloud(CloudResponse::DocumentOpened { info, read_only, .. }) => Some((info.clone(), *read_only)),
        _ => None,
    });
    let (info, read_only) = opened.unwrap_or_else(|| panic!("not opened: {frames:?}"));
    assert_eq!(info.doc_id, public.doc_id);
    assert!(read_only);
    assert_eq!(info.my_permissions, ANONYMOUS_PERMISSION_CAP, "editor public entry capped to view + import");
    assert!(wait_until(Duration::from_secs(20), || b.snapshot().features.len() == 4));
    let rs = remotes(&b.cloud(CloudRequest::ListRemotes));
    assert_eq!(rs.len(), 1);
    assert!(rs[0].user.is_none() && rs[0].state != RemoteConnState::SignedIn, "still not signed in: {rs:?}");

    // Edits are refused and never reach the hub.
    let before = extrude_depth(&b.snapshot(), "Extrude 1");
    let mut feat = b.snapshot().features.into_iter().find(|f| matches!(f, FeatureNode::Extrude(_))).expect("extrude");
    if let FeatureNode::Extrude(e) = &mut feat {
        e.depth_mm += 40.0;
    }
    b.call(ClientRequest::UpsertFeature { feature: feat });
    assert_eq!(extrude_depth(&b.snapshot(), "Extrude 1"), before);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(extrude_depth(&a.snapshot(), "Extrude 1"), before, "nothing pushed");

    // Non-public documents and garbage links are refused.
    let out = b.cloud(CloudRequest::OpenDocumentLink { link: link(&private.doc_id) });
    assert!(
        out.iter().any(|r| matches!(r, CloudResponse::Error { message } if message.contains("not public"))),
        "{out:?}"
    );
    let out = b.cloud(CloudRequest::OpenDocumentLink { link: "https://example.com/doc".into() });
    assert!(out.iter().any(|r| matches!(r, CloudResponse::Error { .. })), "{out:?}");
    // Nothing of alice's private documents is listed on node B.
    let listed = b.cloud(CloudRequest::ListDocuments { filter: DocFilter { scope: DocScope::All, search: String::new(), remote_id: None } });
    assert!(!listed.iter().any(|r| matches!(r, CloudResponse::Documents { docs, .. } if docs.iter().any(|d| d.doc_id == private.doc_id))));

    node_a.shutdown();
    node_b.shutdown();
}

/// A public document opened through its link without an account follows the owner's
/// edits live (anonymous hub subscription), and stops once the document is no longer public.
#[test]
fn public_document_link_viewer_sees_live_edits() {
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: temp_dir("livelinkhub").to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    let node_a = start(&temp_dir("livelinkA"));
    let node_b = start(&temp_dir("livelinkB"));
    let mut a = Client::connect(node_a.local_addr);
    let mut b = Client::connect(node_b.local_addr);
    let ra = signed_in_remote(&mut a, hub.local_addr, "alice@example.com", "Alice");
    let doc = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
        name: "Live bracket".into(),
        description: String::new(),
        remote_id: ra.clone(),
        owner: None,
    }));
    a.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    a.load_bracket();
    assert!(wait_until(Duration::from_secs(20), || {
        let out = a.cloud(CloudRequest::SetShare {
            doc_id: doc.doc_id.clone(),
            principal: Principal::Public,
            permissions: ShareRole::Viewer.base_permissions(),
        });
        out.iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));

    let link = DocumentLink { address: hub.local_addr.to_string(), doc_id: doc.doc_id.clone() }.to_url();
    let frames = b.call(ClientRequest::Cloud(CloudRequest::OpenDocumentLink { link }));
    assert!(
        frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::DocumentOpened { read_only: true, .. }))),
        "{frames:?}"
    );
    assert!(wait_until(Duration::from_secs(20), || b.snapshot().features.len() == 4));

    // Alice edits: the anonymous viewer gets it without reopening the link.
    set_extrude_depth(&mut a, "Extrude 1", 23.0);
    assert!(
        wait_until(Duration::from_secs(20), || extrude_depth(&b.snapshot(), "Extrude 1") == Some(23.0)),
        "the link viewer follows live edits"
    );
    let rs = remotes(&b.cloud(CloudRequest::ListRemotes));
    assert!(rs[0].user.is_none(), "still anonymous: {rs:?}");

    // No longer public: no more updates reach the viewer.
    a.cloud_ok(CloudRequest::SetShare { doc_id: doc.doc_id.clone(), principal: Principal::Public, permissions: inventia_protocol::cloud::Permissions::NONE });
    set_extrude_depth(&mut a, "Extrude 1", 29.0);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(extrude_depth(&b.snapshot(), "Extrude 1"), Some(23.0));

    node_a.shutdown();
    node_b.shutdown();
}

/// A study run through the node is solved on a worker thread; the requester gets
/// `Running` at once and the `Done` snapshot is pushed when the worker finishes.
#[test]
fn simulation_run_is_pushed_when_the_worker_finishes() {
    use inventia_math::{DVec2, DatumPlane, SketchCurve};
    use inventia_protocol::{
        ExtrudeData, ExtrudeMode, FaceSurfaceKind, SimBody, SimBodyRef, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection,
        SimLoad, SimLoadKind, SimMaterial, SimMeshSettings, SimulationSource, SimulationStatus, SketchData, SketchPlaneRef,
        SketchSegment, StudioTabKind,
    };

    let dir = temp_dir("simulation");
    std::fs::create_dir_all(&dir).unwrap();
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    new_local_doc(&mut c, "Simulation");
    let part_tab = c.snapshot().active_tab_id;
    let mut ids = inventia_vault::IdAllocator::new_random();
    let (sk_id, ex_id) = (ids.next_id(), ids.next_id());
    let mut sk = SketchData::new(sk_id, "Block".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(0.0, -5.0), DVec2::new(60.0, -5.0), DVec2::new(60.0, 5.0), DVec2::new(0.0, 5.0)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk.curves = (0..4).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % 4 }).collect();
    inventia_kernel::refresh_sketch_loops(&mut sk);
    c.request_snapshot(ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(sk) });
    let extrude = ExtrudeData {
        id: ex_id,
        name: "Block".into(),
        sketch_id: sk_id,
        selected_regions: vec![],
        selected_faces: vec![],
        depth_mm: 10.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: vec![],
        merge_all: false,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    };
    let s = c.request_snapshot(ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(extrude) });
    let part = s.parts[0].clone();
    let x_face = |nx: f64| {
        part.mesh
            .faces
            .iter()
            .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { normal, .. } if (normal.x - nx).abs() < 1e-6))
            .map(|f| f.face_id)
            .unwrap()
    };
    let body = SimBodyRef::Part { part_id: part.part_id };
    c.request_snapshot(ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    c.request_snapshot(ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: part_tab } });
    c.request_snapshot(ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } });
    c.request_snapshot(ClientRequest::SetSimulationMesh { mesh: SimMeshSettings { element_size_mm: Some(3.0), quadratic: true, refinements: vec![] } });
    let fixture = SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body, face_id: x_face(-1.0) }] };
    c.request_snapshot(ClientRequest::UpsertSimulationFixture { fixture });
    let load = SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force {
            faces: vec![SimFaceRef { body, face_id: x_face(1.0) }],
            direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] },
            magnitude_n: 50.0,
        },
    };
    c.request_snapshot(ClientRequest::UpsertSimulationLoad { load });

    // Mesh first: the mesh preview is pushed when the worker finishes.
    let sim_tab = c.snapshot().active_tab_id;
    write_frame(&mut c.s, &ClientRequest::MeshSimulation { tab_id: sim_tab }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < deadline, "no Meshed snapshot pushed");
        let r: ServerResponse = read_frame(&mut c.s).unwrap();
        let ServerResponse::Snapshot(s) = r else { continue };
        match s.simulation_run.as_ref().map(|r| r.status.clone()) {
            Some(SimulationStatus::Meshed) => {
                assert!(s.simulation_run.as_ref().unwrap().mesh.as_ref().is_some_and(|m| m.element_count() > 0));
                break;
            }
            Some(SimulationStatus::Error { message }) => panic!("meshing failed: {message}"),
            _ => {}
        }
    }
    write_frame(&mut c.s, &ClientRequest::RunSimulation).unwrap();
    let mut saw_running = false;
    let deadline = Instant::now() + Duration::from_secs(120);
    let done = loop {
        assert!(Instant::now() < deadline, "no Done snapshot pushed");
        let r: ServerResponse = read_frame(&mut c.s).unwrap();
        let ServerResponse::Snapshot(s) = r else { continue };
        match s.simulation_run.as_ref().map(|r| r.status.clone()) {
            Some(SimulationStatus::Running { .. }) => saw_running = true,
            Some(SimulationStatus::Done) => break s,
            Some(SimulationStatus::Error { message }) => panic!("run failed: {message}"),
            _ => {}
        }
    };
    assert!(saw_running, "the request answered before the solve");
    let results = done.simulation_run.as_ref().unwrap().results.as_ref().expect("results");
    assert!(results.max_displacement_mm > 0.0 && results.node_count > 0);
    drop(c);
    node.shutdown();
}

/// A part's material travels with it into another document (derived import).
#[test]
fn derived_parts_keep_their_part_material() {
    let dir = temp_dir("xrefmat");
    let node = start(&dir);
    let mut src = Client::connect(node.local_addr);
    let src_doc = new_local_doc(&mut src, "Material source");
    let s = src.load_bracket();
    let src_tab = s.active_tab_id;
    let steel = inventia_protocol::PartMaterial::steel();
    let s = src.request_snapshot(ClientRequest::SetPartMaterial { part_ids: vec![s.parts[0].part_id], material: Some(steel.clone()) });
    assert_eq!(s.parts[0].material.as_ref(), Some(&steel));
    let src_parts = s.parts.len();
    src.cloud_ok(CloudRequest::CreateVersionAt { name: "V1".into(), description: String::new(), entry_id: None });
    let v1 = versions_of(&mut src).into_iter().find(|v| v.name == "V1").unwrap();

    let mut dst = Client::connect(node.local_addr);
    new_local_doc(&mut dst, "Material importer");
    let r = ExternalDocRef { doc_id: src_doc.doc_id.clone(), commit: v1.commit.clone(), follow_branch: None };
    let snap = dst.request_snapshot(ClientRequest::UpsertFeature {
        feature: FeatureNode::Derived(DerivedData {
            id: 0,
            name: "Linked".into(),
            external_doc_path: Some(r.to_uri()),
            source_tab_id: src_tab,
            selected_part_ids: Vec::new(),
            config_overrides: Vec::new(),
            source_version_tag: Some("V1".into()),
        }),
    });
    assert_eq!(snap.parts.len(), src_parts, "{:?}", snap.last_error);
    assert_eq!(snap.parts.iter().filter(|p| p.material.as_ref() == Some(&steel)).count(), 1, "the steel part kept its material");
    node.shutdown();
}

/// Documents listed for `scope` (all servers).
fn listed(c: &mut Client, scope: DocScope) -> Vec<inventia_protocol::cloud::DocumentInfo> {
    c.cloud(CloudRequest::ListDocuments { filter: DocFilter { scope, search: String::new(), remote_id: None } })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Documents { docs, .. } => Some(docs),
            _ => None,
        })
        .expect("document list")
}

fn trash(c: &mut Client, doc_id: &str) -> inventia_protocol::cloud::DocumentInfo {
    let patch = inventia_protocol::cloud::DocumentPatch { trashed: Some(true), ..Default::default() };
    c.cloud_ok(CloudRequest::UpdateDocument { doc_id: doc_id.into(), patch })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::DocumentChanged(info) => Some(info),
            _ => None,
        })
        .expect("document changed")
}

/// Trashing listed documents succeeds, including hub documents the hub does not know
/// (never uploaded: trashed locally; deleted on the hub: dropped from the listings).
#[test]
fn listed_documents_can_be_trashed_even_when_the_hub_does_not_know_them() {
    let hub_dir = temp_dir("trashhub");
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: hub_dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    let node = start(&temp_dir("trashnode"));
    let mut a = Client::connect(node.local_addr);
    let ra = signed_in_remote(&mut a, hub.local_addr, "alice@example.com", "Alice");
    let ids = |docs: &[inventia_protocol::cloud::DocumentInfo]| docs.iter().map(|d| d.doc_id.clone()).collect::<Vec<_>>();

    // A local document.
    let local = new_local_doc(&mut a, "Local doc");
    assert!(ids(&listed(&mut a, DocScope::Recent)).contains(&local.doc_id));
    assert!(trash(&mut a, &local.doc_id).trashed);
    assert!(!ids(&listed(&mut a, DocScope::Recent)).contains(&local.doc_id));
    assert!(ids(&listed(&mut a, DocScope::Trash)).contains(&local.doc_id));

    // A hub document created while signed out: never uploaded, so it is trashed locally and
    // stays off the hub.
    a.cloud_ok(CloudRequest::Logout { remote_id: ra.clone() });
    let pending = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
        name: "Never uploaded".into(),
        description: String::new(),
        remote_id: ra.clone(),
        owner: None,
    }));
    assert!(ids(&listed(&mut a, DocScope::Recent)).contains(&pending.doc_id));
    assert!(trash(&mut a, &pending.doc_id).trashed);
    a.cloud_ok(CloudRequest::Login { remote_id: ra.clone(), email: "alice@example.com".into(), password: "correct horse battery".into() });

    // A hub document deleted on the hub behind the node's back.
    let gone = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
        name: "Deleted on the hub".into(),
        description: String::new(),
        remote_id: ra.clone(),
        owner: None,
    }));
    assert!(wait_until(Duration::from_secs(20), || {
        a.cloud(CloudRequest::GetShares { doc_id: gone.doc_id.clone() }).iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));
    let hub_vault = inventia_vault::Vault::open(&hub_dir.join("hub.sqlite3")).unwrap();
    hub_vault.delete_document(&gone.doc_id).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(hub_vault.get_document(&pending.doc_id).unwrap().is_none(), "the trashed document was never uploaded");
    let recent = ids(&listed(&mut a, DocScope::Recent));
    assert!(!recent.contains(&gone.doc_id), "a document the hub no longer knows is not listed");
    assert!(!recent.contains(&pending.doc_id));
    assert!(ids(&listed(&mut a, DocScope::Trash)).contains(&pending.doc_id), "trashed locally");

    // Trashing it anyway (e.g. from a stale list) succeeds and it stays out of every list.
    assert!(trash(&mut a, &gone.doc_id).trashed);
    for scope in [DocScope::Recent, DocScope::All, DocScope::Trash] {
        assert!(!ids(&listed(&mut a, scope)).contains(&gone.doc_id));
    }
    node.shutdown();
}

/// The Home "open a STEP file" flow (CreateDocument -> OpenDocument -> ImportStep) opens
/// without "Cannot load document state", also after a vault GC pass and after reopening.
#[test]
fn home_step_import_flow_survives_gc_and_reopen() {
    let dir = temp_dir("stepflow");
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    // A STEP file to import: the demo bracket exported from a first document.
    new_local_doc(&mut c, "Source");
    c.load_bracket();
    let step = dir.join("bracket.step");
    c.call(ClientRequest::ExportStep { path: step.to_string_lossy().into_owned() });
    assert!(step.exists());

    for round in 0..3 {
        let doc = created_doc(&c.cloud_ok(CloudRequest::CreateDocument {
            name: "bracket".into(),
            description: String::new(),
            remote_id: LOCAL_REMOTE_ID.into(),
            owner: None,
        }));
        let frames = c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        assert!(
            frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::DocumentOpened { .. }))),
            "round {round}: {frames:?}"
        );
        let s = c.request_snapshot(ClientRequest::ImportStep { path: step.to_string_lossy().into_owned() });
        assert!(!s.parts.is_empty(), "round {round}: {:?}", s.last_error);
        node.node.vault.gc().unwrap();
        // Reopen through another document and back.
        c.call(ClientRequest::Cloud(CloudRequest::CloseDocument));
        let frames = c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        assert!(
            !frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::Error { .. }) | ServerResponse::Error { .. })),
            "round {round}: {frames:?}"
        );
        assert!(!c.snapshot().parts.is_empty());
    }
    drop(c);
    node.shutdown();
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    for rec in node.node.vault.list_documents().unwrap() {
        let frames = c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: rec.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        assert!(
            !frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::Error { .. }) | ServerResponse::Error { .. })),
            "{}: {frames:?}",
            rec.name
        );
    }
    node.shutdown();
}

/// Through the node: an account an admin made with a temporary password signs in
/// to `PasswordChangeRequired` (nothing syncs), `CloudRequest::ChangePassword` moves it to
/// `SignedIn`; afterwards only the new password signs in.
#[test]
fn node_temporary_password_must_be_changed_before_syncing() {
    let hub_dir = temp_dir("hub_pw");
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: hub_dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: false,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    // The admin-shell path: a second handle on the hub's vault file.
    let hub_vault = inventia_vault::Vault::open(&hub_dir.join("hub.sqlite3")).unwrap();
    hub_vault.create_user("admin@example.com", "Admin", "admin-password").unwrap();
    hub_vault.create_user_with_temporary_password("eve@example.com", "Eve", "temporary-1").unwrap();

    let node = start(&temp_dir("node_pw"));
    let mut c = Client::connect(node.local_addr);
    let out = c.cloud_ok(CloudRequest::AddRemote { name: "Test hub".into(), address: hub.local_addr.to_string() });
    let rid = remotes(&out)[0].remote_id.clone();
    assert!(wait_until(Duration::from_secs(10), || {
        remotes(&c.cloud(CloudRequest::ListRemotes)).iter().any(|r| r.state == RemoteConnState::Connected)
    }));
    let out = c.cloud_ok(CloudRequest::Login { remote_id: rid.clone(), email: "eve@example.com".into(), password: "temporary-1".into() });
    let r = &remotes(&out)[0];
    assert_eq!(r.state, RemoteConnState::PasswordChangeRequired);
    assert!(r.user.as_ref().is_some_and(|u| u.must_change_password));
    // Hub requests are refused until the change.
    let out = c.cloud(CloudRequest::ListTeams { remote_id: rid.clone() });
    assert!(out.iter().any(|r| matches!(r, CloudResponse::Error { .. })), "{out:?}");

    let out = c.cloud(CloudRequest::ChangePassword {
        remote_id: rid.clone(),
        current_password: "temporary-1".into(),
        new_password: "short".into(),
    });
    assert!(
        out.iter().any(|r| matches!(r, CloudResponse::Error { message } if message.contains("at least 8 characters"))),
        "{out:?}"
    );
    let out = c.cloud_ok(CloudRequest::ChangePassword {
        remote_id: rid.clone(),
        current_password: "temporary-1".into(),
        new_password: "eves-own-password".into(),
    });
    let r = &remotes(&out)[0];
    assert_eq!(r.state, RemoteConnState::SignedIn);
    assert!(r.user.as_ref().is_some_and(|u| !u.must_change_password));
    c.cloud_ok(CloudRequest::ListTeams { remote_id: rid.clone() });

    c.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    let out = c.cloud(CloudRequest::Login { remote_id: rid.clone(), email: "eve@example.com".into(), password: "temporary-1".into() });
    assert!(out.iter().any(|r| matches!(r, CloudResponse::Error { .. })), "{out:?}");
    c.cloud_ok(CloudRequest::Login { remote_id: rid.clone(), email: "eve@example.com".into(), password: "eves-own-password".into() });
    node.shutdown();
}

// ---- accounts sharing one node ------------------------------------------------------

/// Hub on a free port with open registration; returns the handle and its data directory.
fn start_test_hub(tag: &str) -> (crate::hub::HubHandle, std::path::PathBuf) {
    let dir = temp_dir(tag);
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    (hub, dir)
}

fn login(c: &mut Client, rid: &str, email: &str) {
    let out = c.cloud_ok(CloudRequest::Login { remote_id: rid.into(), email: email.into(), password: "correct horse battery".into() });
    assert_eq!(remotes(&out)[0].state, RemoteConnState::SignedIn);
}

fn register(c: &mut Client, rid: &str, email: &str, name: &str) {
    c.cloud_ok(CloudRequest::Register {
        remote_id: rid.into(),
        email: email.into(),
        display_name: name.into(),
        password: "correct horse battery".into(),
    });
}

/// One node, two accounts: Alice and Bob. Alice creates a hub document with the
/// demo bracket, shares it with Bob as `role`, waits until it is fully uploaded and stays signed
/// in. Returns (remote id, doc id, Alice's client with the document open on main).
fn alice_shares_with_bob(node: &NodeHandle, hub: SocketAddr, role: ShareRole) -> (String, String, Client) {
    let mut a = Client::connect(node.local_addr);
    // Alice first (self-registered: not a server admin).
    let rid = signed_in_remote(&mut a, hub, "alice@example.com", "Alice");
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    register(&mut a, &rid, "bob@example.com", "Bob");
    let bob_id = remotes(&a.cloud(CloudRequest::ListRemotes))[0].user.clone().expect("bob").user_id;
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    login(&mut a, &rid, "alice@example.com");
    let doc = created_doc(&a.cloud_ok(CloudRequest::CreateDocument {
        name: "Team bracket".into(),
        description: String::new(),
        remote_id: rid.clone(),
        owner: None,
    }));
    a.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    a.load_bracket();
    assert!(wait_until(Duration::from_secs(20), || {
        let out = a.cloud(CloudRequest::SetShare {
            doc_id: doc.doc_id.clone(),
            principal: Principal::User { user_id: bob_id.clone(), email: "bob@example.com".into() },
            permissions: role.base_permissions(),
        });
        out.iter().any(|r| matches!(r, CloudResponse::Shares { .. }))
    }));
    let n = &node.node;
    assert!(wait_until(Duration::from_secs(20), || {
        let rec = n.vault.get_document(&doc.doc_id).unwrap().unwrap();
        n.sync.doc_state(&rec) == DocSyncState::Synced
    }));
    (rid, doc.doc_id, a)
}

fn is_read_only_error(frames: &[ServerResponse]) -> bool {
    frames.iter().any(|f| matches!(f, ServerResponse::Error { message } if message.starts_with("Read-only")))
}

/// A view-only account signing in on a node where an editor had the document open gets
/// a read-only session, and the node refuses every mutating request; permissions are cached per
/// account and refreshed from the hub when the document is opened.
#[test]
fn view_only_account_cannot_edit_after_an_editor_signed_out_on_the_same_node() {
    let (hub, _hub_dir) = start_test_hub("hub_acct");
    let node = start(&temp_dir("node_acct"));
    let (rid, doc, mut a) = alice_shares_with_bob(&node, hub.local_addr, ShareRole::Viewer);
    let snap = a.snapshot();
    assert!(!snap.read_only);
    let head = node.node.vault.branch_head(&doc, "main").unwrap().unwrap();

    // Alice signs out with the document still open: nobody's edit rights apply any more.
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    assert!(wait_until(Duration::from_secs(10), || a.snapshot().read_only));

    // Bob signs in and opens the same document (same session as Alice's connection).
    login(&mut a, &rid, "bob@example.com");
    let mut b = Client::connect(node.local_addr);
    let frames = b.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.clone(), target: OpenTarget::Branch("main".into()) }));
    assert!(
        frames.iter().any(|f| matches!(f, ServerResponse::Cloud(CloudResponse::DocumentOpened { read_only: true, .. }))),
        "{frames:?}"
    );
    let sb = b.snapshot();
    assert!(sb.read_only);
    assert!(!sb.document.as_ref().unwrap().my_permissions.can_edit());
    assert!(a.snapshot().read_only, "the shared session follows the signed-in account");

    // Every mutating request is refused by the node, from either connection.
    let mut extrude = sb.features.iter().find(|f| matches!(f, FeatureNode::Extrude(_))).cloned().unwrap();
    if let FeatureNode::Extrude(e) = &mut extrude {
        e.depth_mm = 99.0;
    }
    let fid = extrude.id();
    let part = sb.parts.first().map(|p| p.part_id).unwrap();
    let entry = sb.history_log.first().unwrap().id;
    for c in [&mut b, &mut a] {
        for req in [
            ClientRequest::UpsertFeature { feature: extrude.clone() },
            ClientRequest::DeleteFeature { feature_id: fid },
            ClientRequest::RenameFeature { feature_id: fid, name: "Mine".into() },
            ClientRequest::SetPartVisibility { part_ids: vec![part], visible: false },
            ClientRequest::Undo,
            ClientRequest::CreateBranch { branch_name: "bobs".into(), from_entry_id: None },
            ClientRequest::CreateVersion { name: "V-bob".into() },
            ClientRequest::RestoreHistoryEntry { entry_id: entry },
        ] {
            let what = format!("{req:?}");
            assert!(is_read_only_error(&c.call(req)), "{}", &what[..what.len().min(60)]);
        }
        for req in [
            CloudRequest::CreateVersionAt { name: "V-bob".into(), description: String::new(), entry_id: None },
            CloudRequest::Merge { source_branch: "main".into(), target_branch: "main".into(), resolutions: vec![] },
            CloudRequest::CreateDocumentVersion { doc_id: doc.clone(), name: "V-bob".into(), description: String::new() },
        ] {
            let out = c.cloud(req);
            assert!(out.iter().any(|r| matches!(r, CloudResponse::Error { message } if message.starts_with("Read-only"))), "{out:?}");
        }
    }
    assert_eq!(node.node.vault.branch_head(&doc, "main").unwrap().unwrap(), head, "nothing committed");
    assert!(node.node.vault.refs(&doc).unwrap().versions.is_empty());
    assert_eq!(extrude_depth(&b.snapshot(), "Extrude 1"), extrude_depth(&snap, "Extrude 1"));

    // Alice again: her own cached rights apply.
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    login(&mut a, &rid, "alice@example.com");
    assert!(wait_until(Duration::from_secs(10), || !b.snapshot().read_only));
    node.shutdown();
}

/// A commit made straight in the node vault, past every request gate (what a modified client or
/// a bug could leave behind): "Extrude 1" of `head`'s state gets `depth`, authored by `author_id`.
fn forced_commit(node: &NodeHandle, doc: &str, head: &str, author_id: &str, depth: f64) -> String {
    let v = &node.node.vault;
    let mut state = v.state_at(head).unwrap();
    for t in &mut state.tabs {
        for f in &mut t.features {
            if let FeatureNode::Extrude(e) = f
                && e.name == "Extrude 1"
            {
                e.depth_mm = depth;
            }
        }
    }
    let meta = inventia_vault::CommitMeta {
        author_id: author_id.into(),
        author_email: "bob@example.com".into(),
        message: "Forced edit".into(),
        kind: inventia_protocol::cloud::CommitKind::Edit,
        active_tab_id: state.active_tab_id,
        extra_parents: Vec::new(),
    };
    v.commit_state(doc, "main", Some(head), &state, meta, false).unwrap().hash
}

/// Commits of a view-only account never reach the hub or another account on the same
/// node. A refused push moves them to a local-only branch of their author; commits of another
/// account found on a branch (never pushed) move there before the next account opens or syncs.
#[test]
fn refused_and_foreign_commits_never_reach_the_hub_or_the_next_account() {
    let (hub, hub_dir) = start_test_hub("hub_park");
    let node = start(&temp_dir("node_park"));
    let (rid, doc, mut a) = alice_shares_with_bob(&node, hub.local_addr, ShareRole::Viewer);
    let v = &node.node.vault;
    let hub_vault = inventia_vault::Vault::open(&hub_dir.join("hub.sqlite3")).unwrap();
    let hub_head = v.branch_head(&doc, "main").unwrap().unwrap();
    assert_eq!(hub_vault.branch_head(&doc, "main").unwrap().as_deref(), Some(hub_head.as_str()));
    let depth = extrude_depth(&a.snapshot(), "Extrude 1");
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    login(&mut a, &rid, "bob@example.com");
    let bob_id = remotes(&a.cloud(CloudRequest::ListRemotes))[0].user.clone().unwrap().user_id;
    let bobs_prefix = format!("{}{bob_id}/main-", inventia_protocol::cloud::LOCAL_BRANCH_PREFIX);

    // Bob (viewer) commits past the gate and syncs: the hub refuses, the commit moves to Bob's
    // local-only branch and main goes back to the hub head.
    let bob1 = forced_commit(&node, &doc, &hub_head, &bob_id, 61.0);
    node.node.sync.sync_now(&doc);
    assert!(wait_until(Duration::from_secs(20), || {
        let refs = v.refs(&doc).unwrap();
        refs.branches.iter().any(|(n, h)| n.starts_with(&bobs_prefix) && *h == bob1)
            && v.branch_head(&doc, "main").unwrap().as_deref() == Some(hub_head.as_str())
    }));
    assert_eq!(hub_vault.branch_head(&doc, "main").unwrap().as_deref(), Some(hub_head.as_str()));

    // A second forced commit is never pushed: Bob signs out, Alice signs in.
    let bob2 = forced_commit(&node, &doc, &hub_head, &bob_id, 62.0);
    a.cloud_ok(CloudRequest::Logout { remote_id: rid.clone() });
    login(&mut a, &rid, "alice@example.com");
    let mut c = Client::connect(node.local_addr);
    c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.clone(), target: OpenTarget::Branch("main".into()) }));
    let snap = c.snapshot();
    assert_eq!(extrude_depth(&snap, "Extrude 1"), depth, "Alice sees the hub head, not Bob's edits");
    assert!(!snap.read_only);
    assert!(snap.branches.iter().all(|b| !b.name.starts_with(inventia_protocol::cloud::LOCAL_BRANCH_PREFIX)), "{:?}", snap.branches);
    assert_eq!(extrude_depth(&a.snapshot(), "Extrude 1"), depth, "the already open session reloaded too");
    let refs = v.refs(&doc).unwrap();
    assert!(refs.branches.iter().any(|(n, h)| n.starts_with(&bobs_prefix) && *h == bob2), "{:?}", refs.branches);
    let bobs_branch = refs.branches.iter().find(|(n, _)| n.starts_with(&bobs_prefix)).unwrap().0.clone();
    let frames = c.call(ClientRequest::SwitchBranch { branch_name: bobs_branch });
    assert!(frames.iter().any(|f| matches!(f, ServerResponse::Error { .. })), "another account's local branch stays closed");
    let frames = c.call(ClientRequest::CreateBranch { branch_name: format!("{}x", inventia_protocol::cloud::LOCAL_BRANCH_PREFIX), from_entry_id: None });
    assert!(frames.iter().any(|f| matches!(f, ServerResponse::Error { .. })), "reserved branch names are refused");

    // Alice's own edit syncs; nothing of Bob's ever reaches the hub.
    set_extrude_depth(&mut c, "Extrude 2", 41.0);
    assert!(wait_until(Duration::from_secs(20), || {
        hub_vault.branch_head(&doc, "main").unwrap().is_some_and(|h| h != hub_head)
    }));
    let new_head = hub_vault.branch_head(&doc, "main").unwrap().unwrap();
    for bob in [&bob1, &bob2] {
        assert!(!hub_vault.has_object(bob).unwrap(), "Bob's commit was uploaded");
        assert!(!v.is_ancestor(bob, &new_head).unwrap());
    }
    assert!(hub_vault.refs(&doc).unwrap().branches.iter().all(|(n, _)| !n.starts_with(inventia_protocol::cloud::LOCAL_BRANCH_PREFIX)));
    node.shutdown();
}

/// A server admin's account creation is its own request (`CreateAccount`) and reply
/// (`AccountCreated`), handled by `SyncManager::create_account`; the admin stays signed in.
#[test]
fn node_admin_creates_an_account_through_the_sync_manager() {
    let (hub, hub_dir) = start_test_hub("create_account");
    let hub_vault = inventia_vault::Vault::open(&hub_dir.join("hub.sqlite3")).unwrap();
    let (admin, temporary) = crate::hub::create_first_admin(&hub_vault, "admin@example.com", "Admin").unwrap();
    hub_vault.change_password(&admin.user_id, &temporary, "correct horse battery", None).unwrap().expect("password changed");

    let node = start(&temp_dir("node_create_account"));
    let mut c = Client::connect(node.local_addr);
    let out = c.cloud_ok(CloudRequest::AddRemote { name: "Test hub".into(), address: hub.local_addr.to_string() });
    let rid = remotes(&out)[0].remote_id.clone();
    assert!(wait_until(Duration::from_secs(10), || {
        remotes(&c.cloud(CloudRequest::ListRemotes)).iter().any(|r| r.state == RemoteConnState::Connected)
    }));
    login(&mut c, &rid, "admin@example.com");

    let eve = node.node.sync.create_account(&rid, "eve@example.com", "Eve", "temporary-1").expect("account created");
    assert_eq!(eve.email, "eve@example.com");
    assert!(eve.must_change_password && !eve.is_server_admin);
    let again = node.node.sync.create_account(&rid, "eve@example.com", "Eve", "temporary-1").unwrap_err();
    assert!(again.contains("exists"), "{again}");
    assert_eq!(remotes(&c.cloud(CloudRequest::ListRemotes))[0].state, RemoteConnState::SignedIn, "the admin stays signed in");
    assert_eq!(node.node.sync.user_of(&rid).map(|u| u.email).as_deref(), Some("admin@example.com"));
}

/// The hub's `TeamsChanged` is no longer dropped by the node: it re-lists the account's
/// teams and pushes `CloudResponse::Teams` to its clients without being asked.
#[test]
fn node_pushes_teams_when_the_hub_says_they_changed() {
    let (hub, _hub_dir) = start_test_hub("teams-changed-hub");
    let node_a = start(&temp_dir("teams-changed-a"));
    let node_b = start(&temp_dir("teams-changed-b"));
    let mut a = Client::connect(node_a.local_addr);
    let mut b = Client::connect(node_b.local_addr);
    let ra = signed_in_remote(&mut a, hub.local_addr, "alice@example.com", "Alice");
    let rb = signed_in_remote(&mut b, hub.local_addr, "bob@example.com", "Bob");
    b.cloud_ok(CloudRequest::CreateTeam { remote_id: rb.clone(), name: "Design".into(), description: String::new() });
    let team_id = b
        .cloud_ok(CloudRequest::ListTeams { remote_id: rb.clone() })
        .into_iter()
        .find_map(|r| match r {
            CloudResponse::Teams { teams, .. } => teams.into_iter().next().map(|t| t.team_id),
            _ => None,
        })
        .expect("team");
    b.cloud_ok(CloudRequest::AddTeamMember {
        remote_id: rb,
        team_id: team_id.clone(),
        email: "alice@example.com".into(),
        role: inventia_protocol::cloud::TeamRole::Member,
    });
    // Alice never asks: the pushed list arrives with whatever she does next.
    assert!(wait_until(Duration::from_secs(20), || {
        a.cloud(CloudRequest::ListRemotes).iter().any(|r| {
            matches!(r, CloudResponse::Teams { remote_id, teams } if *remote_id == ra && teams.iter().any(|t| t.team_id == team_id))
        })
    }));
}

/// The trust list is the node's: it is filled by the user's own "Save and Register" and "Trust
/// this script", survives a restart, and is not part of any document.
#[test]
fn trusted_scripts_are_remembered_by_the_node() {
    use inventia_script::runner;
    let dir = temp_dir("trust");
    let src = |what: &str| format!("import inventia_py as cad  # {what} {}\n", dir.display());
    let (mine, shared, unknown) = (src("mine"), src("shared"), src("unknown"));
    let node = start_node(node_config(&dir)).unwrap();
    let mut c = Client::connect(node.local_addr);
    let manifest = inventia_protocol::CustomScriptManifest {
        uuid: "custom-mine".into(),
        name: "Mine".into(),
        description: String::new(),
        author_email: String::new(),
        params: vec![],
        script_py: mine.clone(),
    };
    let doc = created_doc(&c.cloud_ok(CloudRequest::CreateDocument {
        name: "Scripts".into(),
        description: String::new(),
        remote_id: LOCAL_REMOTE_ID.into(),
        owner: None,
    }));
    c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id, target: OpenTarget::Branch("main".into()) }));
    c.request_snapshot(ClientRequest::RegisterCustomScript { manifest });
    let commits = c.snapshot().history_log.len();
    c.request_snapshot(ClientRequest::TrustScript { script_py: shared.clone() });
    assert_eq!(c.snapshot().history_log.len(), commits, "trusting is not a document edit");
    drop(c);
    node.shutdown();
    node.join();

    let vault = inventia_vault::Vault::open(&dir.join("node").join("node.sqlite3")).unwrap();
    let stored = vault.kv_get("trusted_scripts").unwrap().unwrap_or_default();
    let has = |s: &str| stored.lines().any(|h| h == runner::script_hash(s));
    assert!(has(&mine) && has(&shared) && !has(&unknown), "{stored}");
    // A hash only the database knows is trusted once a node opens it.
    let mut list = stored.clone();
    list.push_str(&runner::script_hash(&unknown));
    list.push('\n');
    vault.kv_set("trusted_scripts", Some(&list)).unwrap();
    drop(vault);
    assert!(!runner::is_trusted(&unknown));
    let node = start_node(node_config(&dir)).unwrap();
    assert!(runner::is_trusted(&unknown));
    node.shutdown();
    node.join();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A plate with a row of pins, each its own feature: changing the plate computes them all again.
fn pins_on_a_plate(c: &mut Client, pins: u64) -> (DocumentSnapshot, u64) {
    use inventia_math::{DVec2, DatumPlane, PlaneFrame3, SketchCurve};
    use inventia_protocol::{ExtrudeData, ExtrudeMode, SketchData, SketchPlaneRef};
    let extrude = |id, sketch_id, depth_mm, mode| {
        FeatureNode::Extrude(ExtrudeData {
            id, name: format!("Extrude {id}"), sketch_id, selected_regions: vec![], selected_faces: vec![], depth_mm, symmetric: false, mode,
            target_parts: vec![], merge_all: true, offset_mm: 0.0, depth_expr: None, offset_expr: None,
        })
    };
    let mut plate = SketchData::new(0, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    plate.points = [[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]].map(DVec2::from_array).to_vec();
    plate.curves = (0..4).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % 4 }).collect();
    plate.recompute_loops();
    let feature = |c: &mut Client, f| {
        let s = c.request_snapshot(ClientRequest::UpsertFeature { feature: f });
        (s.features.last().unwrap().id(), s)
    };
    let (sketch, _) = feature(c, FeatureNode::Sketch(plate));
    let (body, mut last) = feature(c, extrude(0, sketch, 5.0, ExtrudeMode::New));
    let frame = PlaneFrame3 { origin: glam::DVec3::new(0.0, 0.0, 2.0), ..PlaneFrame3::from_datum(DatumPlane::Top) };
    for i in 0..pins {
        let mut s = SketchData::new(0, format!("Pin {i}"), SketchPlaneRef::CustomPlane { plane_id: 0, frame });
        s.points = vec![DVec2::new(4.0 + (i % 12) as f64 * 8.0, 4.0 + (i / 12) as f64 * 8.0)];
        s.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 2.0 }];
        s.recompute_loops();
        let (sketch, _) = feature(c, FeatureNode::Sketch(s));
        last = feature(c, extrude(0, sketch, 20.0, ExtrudeMode::Add)).1;
    }
    assert_eq!(last.last_error, None);
    (last, body)
}

/// While one client's edit is computed, others open the document, change tabs, list documents
/// and leave, and anybody may stop it: then nothing is changed.
#[test]
fn a_long_computation_blocks_nobody_and_can_be_stopped() {
    let dir = temp_dir("busy");
    let node = start(&dir);
    let mut a = Client::connect(node.local_addr);
    let doc = new_local_doc(&mut a, "Pins");
    let (before, body) = pins_on_a_plate(&mut a, 84);
    let FeatureNode::Extrude(mut plate) = before.features.iter().find(|f| f.id() == body).unwrap().clone() else { panic!() };
    let old_depth = plate.depth_mm;
    plate.depth_mm = 6.5;

    // Not waited for.
    write_frame(&mut a.s, &ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(plate) }).unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let quick = |what: &str, f: &mut dyn FnMut()| {
        let t0 = Instant::now();
        f();
        assert!(t0.elapsed() < Duration::from_millis(1500), "{what} took {:?}", t0.elapsed());
    };
    let mut b = Client::connect(node.local_addr);
    let assembly = before.tabs[1].id;
    let mut shown = DocumentSnapshot::default();
    quick("opening", &mut || {
        let out = b.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        shown = Client::last_snapshot(&out).expect("the state before the edit");
    });
    assert!(shown.computing, "marked as older");
    assert_eq!(shown.parts.len(), 1);
    quick("changing tabs", &mut || assert_eq!(b.request_snapshot(ClientRequest::SelectTab { tab_id: assembly }).active_tab_id, assembly));

    // The client that computes gets at its documents too.
    write_frame(&mut a.s, &ClientRequest::Cloud(CloudRequest::ListDocuments { filter: DocFilter { scope: DocScope::All, search: String::new(), remote_id: None } })).unwrap();
    quick("listing", &mut || while !matches!(read_frame(&mut a.s).unwrap(), ServerResponse::Cloud(CloudResponse::Documents { .. })) {});

    write_frame(&mut b.s, &ClientRequest::CancelWork).unwrap();
    quick("stopping", &mut || loop {
        if let ServerResponse::Error { message } = read_frame(&mut a.s).unwrap() {
            assert!(message.contains("nothing was changed"), "{message}");
            break;
        }
    });
    let after = a.snapshot();
    let after = if after.computing { std::thread::sleep(Duration::from_secs(2)); a.snapshot() } else { after };
    assert_eq!(after.last_error, None);
    assert!(after.features.iter().any(|f| matches!(f, FeatureNode::Extrude(e) if e.id == body && e.depth_mm == old_depth)), "the edit is gone");
    assert_eq!(after.parts[0].mass_props.volume_mm3, before.parts[0].mass_props.volume_mm3);
    assert_eq!(after.undo_depth, before.undo_depth);

    drop((a, b));
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bodies are compared beside everything else: others go on editing, and it can be stopped.
#[test]
fn comparing_bodies_does_not_hold_up_edits() {
    use std::sync::atomic::Ordering;
    let dir = temp_dir("beside");
    let node = start(&dir);
    let mut a = Client::connect(node.local_addr);
    let doc = new_local_doc(&mut a, "Pins");
    let (before, _) = pins_on_a_plate(&mut a, 84);
    let (studio, assembly) = (before.active_tab_id, before.tabs[1].id);
    let shown = a.request_snapshot(ClientRequest::SelectTab { tab_id: assembly });
    assert!(shown.is_assembly);
    // Many pairs: comparing them all takes far longer than the edit below.
    for i in 0..16 {
        let instance = inventia_protocol::AssemblyInstance {
            instance_id: 0,
            name: format!("Pins <{i}>"),
            source_tab_id: studio,
            source_part_id: before.parts[0].part_id,
            translation_mm: [f64::from(i) * 1.3, f64::from(i) * 0.7, f64::from(i) * 0.9],
            rotation_deg: [0.0, 0.0, f64::from(i)],
            visible: true,
            config_overrides: vec![],
            external_doc_path: None,
            grounded: true,
            source_version_tag: None,
            sub: None,
        };
        a.request_snapshot(ClientRequest::UpsertAssemblyInstance { instance });
    }
    let mut b = Client::connect(node.local_addr);
    b.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id, target: OpenTarget::Branch("main".into()) }));
    let last = b.request_snapshot(ClientRequest::SelectTab { tab_id: assembly }).assembly_instances[15].instance_id;

    write_frame(&mut a.s, &ClientRequest::InspectBodies { ids: vec![], clearance_mm: 0.0 }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t0 = Instant::now();
    let edited = b.request_snapshot(ClientRequest::DeleteAssemblyInstance { instance_id: last });
    assert_eq!(edited.assembly_instances.len(), 15);
    assert!(!edited.computing && t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());

    // Asked again until it is answered: on a busy computer the first Cancel may arrive before the
    // comparison began, when there is nothing to stop.
    let stop = |a: &mut Client, b: &mut Client| {
        let over = std::sync::atomic::AtomicBool::new(false);
        let answer = std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..400 {
                    if over.load(Ordering::SeqCst) || write_frame(&mut b.s, &ClientRequest::CancelWork).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
            let answer = loop {
                match read_frame(&mut a.s).unwrap() {
                    r @ (ServerResponse::Error { .. } | ServerResponse::BodiesInspected { .. }) => break r,
                    _ => {}
                }
            };
            over.store(true, Ordering::SeqCst);
            answer
        });
        match answer {
            ServerResponse::Error { message } => assert!(message.contains("Stopped"), "{message}"),
            _ => panic!("it was over before it was stopped"),
        }
    };
    stop(&mut a, &mut b);
    // At any moment, also right after it began.
    for wait in [0, 5, 20, 60, 150] {
        write_frame(&mut a.s, &ClientRequest::InspectBodies { ids: vec![], clearance_mm: 0.0 }).unwrap();
        std::thread::sleep(Duration::from_millis(20 + wait));
        stop(&mut a, &mut b);
    }
    assert_eq!(a.snapshot().assembly_instances.len(), 15);
    drop((a, b));
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A document that opens slowly shows its features first and its parts when they are done; two
/// clients that open it at once wait for the same computation.
#[test]
fn opening_shows_the_outline_first() {
    let dir = temp_dir("outline");
    let doc_id = {
        let node = start(&dir);
        let mut a = Client::connect(node.local_addr);
        let doc = new_local_doc(&mut a, "Pins");
        pins_on_a_plate(&mut a, 60);
        drop(a);
        node.shutdown();
        doc.doc_id
    };
    let node = start(&dir);
    let open = |addr| {
        let mut c = Client::connect(addr);
        let out = c.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
        let first = Client::last_snapshot(&out).expect("a snapshot");
        assert_eq!(first.features.len(), 122);
        let mut s = first;
        let t0 = Instant::now();
        while s.computing {
            assert!(t0.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(50));
            s = c.snapshot();
        }
        assert_eq!(s.parts.len(), 1, "{:?}", s.last_error);
    };
    std::thread::scope(|s| {
        s.spawn(|| open(node.local_addr));
        s.spawn(|| open(node.local_addr));
    });
    assert!(node.node.session_count() <= 1);
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Who starts to follow somebody sees at once where they are, also when they do not move; an
/// AI agent is told apart from the person it works for.
#[test]
fn following_somebody_starts_with_what_they_look_at() {
    let dir = temp_dir("follow");
    std::fs::create_dir_all(&dir).unwrap();
    let node = start(&dir);
    let mut agent = Client::connect(node.local_addr);
    agent.call(ClientRequest::Introduce { agent: true });
    let doc = new_local_doc(&mut agent, "Follow");
    let tab_id = agent.snapshot().active_tab_id;
    let look = |x: f64| ClientRequest::SendViewportState {
        tab_id,
        eye_mm: [x, -100.0, 50.0],
        target_mm: [0.0; 3],
        up: [0.0, 0.0, 1.0],
        ortho_scale: 100.0,
        is_ortho: false,
        cursor_world_mm: None,
    };
    agent.call(look(10.0));

    let mut person = Client::connect(node.local_addr);
    person.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    let frames = person.call(ClientRequest::RequestPeersList);
    let (peers, me) = frames
        .iter()
        .rev()
        .find_map(|f| match f {
            ServerResponse::PeersListUpdated { peers, your_client_id, .. } => Some((peers.clone(), *your_client_id)),
            _ => None,
        })
        .expect("peers");
    assert_eq!(peers.len(), 2);
    let other = peers.iter().find(|p| p.client_id != me).expect("the agent");
    assert!(other.agent && !peers.iter().find(|p| p.client_id == me).expect("me").agent);

    let eye = |frames: &[ServerResponse]| {
        frames.iter().rev().find_map(|f| match f {
            ServerResponse::SpectateFrame { source_client_id, eye_mm, .. } => Some((*source_client_id, eye_mm[0])),
            _ => None,
        })
    };
    let frames = person.call(ClientRequest::SpectatePeer { target_client_id: Some(other.client_id) });
    assert_eq!(eye(&frames), Some((other.client_id, 10.0)));
    agent.call(look(25.0));
    assert_eq!(eye(&person.call(ClientRequest::Ping)), Some((other.client_id, 25.0)));
    node.shutdown();
}

/// The user's own materials are there in every document and for every client, also after a
/// restart; a name of the library cannot be taken.
#[test]
fn own_materials_are_kept_for_all_documents() {
    use inventia_protocol::{MaterialRequest, PartMaterial};
    let dir = temp_dir("materials");
    std::fs::create_dir_all(&dir).unwrap();
    let list = |frames: &[ServerResponse]| frames.iter().rev().find_map(|f| if let ServerResponse::Materials(m) = f { Some(m.clone()) } else { None });
    let depron = PartMaterial::with_density("Depron", 0.033);
    {
        let node = start(&dir);
        let (mut a, mut b) = (Client::connect(node.local_addr), Client::connect(node.local_addr));
        b.call(ClientRequest::Materials(MaterialRequest::List));
        a.call(ClientRequest::Materials(MaterialRequest::Save(PartMaterial::with_density("Depron", 0.05))));
        a.call(ClientRequest::Materials(MaterialRequest::Save(depron.clone())));
        assert_eq!(list(&b.call(ClientRequest::Ping)), Some(vec![depron.clone()]), "the other client hears of it");
        for bad in [PartMaterial::with_density("Balsa", 0.2), PartMaterial::with_density("Nothing", 0.0)] {
            let r = a.call(ClientRequest::Materials(MaterialRequest::Save(bad)));
            assert!(r.iter().any(|f| matches!(f, ServerResponse::Error { .. })), "{r:?}");
        }
        drop((a, b));
        node.shutdown();
    }
    let node = start(&dir);
    let mut c = Client::connect(node.local_addr);
    assert_eq!(list(&c.call(ClientRequest::Materials(MaterialRequest::List))), Some(vec![depron]));
    assert_eq!(list(&c.call(ClientRequest::Materials(MaterialRequest::Delete { name: "Depron".into() }))), Some(vec![]));
    node.shutdown();
}
