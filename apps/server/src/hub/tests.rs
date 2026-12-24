//! End-to-end tests of the hub over real TCP sockets.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use inventia_protocol::cloud::*;
use inventia_protocol::{ClientRequest, ProtocolError, ServerResponse, read_frame, write_frame};
use inventia_vault::{CommitMeta, DocRecord, Vault};

use super::{HubConfig, start_hub};

fn start(registration_open: bool) -> SocketAddr {
    let dir = std::env::temp_dir().join(format!("inventia-hub-test-{}", new_random_id()));
    let cfg = HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open,
        session_ttl_days: 30,
        ..HubConfig::default()
    };
    start_hub(cfg).expect("hub starts").local_addr
}

struct Client {
    s: TcpStream,
    next: u64,
    events: VecDeque<SyncEvent>,
    user: Option<UserInfo>,
    token: String,
}

impl Client {
    fn raw(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).expect("connect");
        s.set_nodelay(true).ok();
        Self { s, next: 1, events: VecDeque::new(), user: None, token: String::new() }
    }

    fn connect(addr: SocketAddr) -> Self {
        let mut c = Self::raw(addr);
        match c.req(SyncRequestBody::Hello {
            protocol_version: CLOUD_PROTOCOL_VERSION,
            node_id: "node".into(),
            node_name: "test node".into(),
        }) {
            SyncReplyBody::Welcome { protocol_version, hub_name, .. } => {
                assert_eq!(protocol_version, CLOUD_PROTOCOL_VERSION);
                assert_eq!(hub_name, "Test Hub");
            }
            other => panic!("expected Welcome, got {other:?}"),
        }
        c
    }

    fn register(addr: SocketAddr, email: &str) -> Self {
        let mut c = Self::connect(addr);
        match c.req(SyncRequestBody::Register {
            email: email.into(),
            display_name: email.split('@').next().unwrap().into(),
            password: "correct horse".into(),
        }) {
            SyncReplyBody::AuthOk { token, user } => {
                c.token = token;
                c.user = Some(user);
            }
            other => panic!("register {email}: {other:?}"),
        }
        c
    }

    fn login(addr: SocketAddr, email: &str) -> Self {
        let mut c = Self::connect(addr);
        match c.req(SyncRequestBody::Login { email: email.into(), password: "correct horse".into() }) {
            SyncReplyBody::AuthOk { token, user } => {
                c.token = token;
                c.user = Some(user);
            }
            other => panic!("login {email}: {other:?}"),
        }
        c
    }

    fn uid(&self) -> String {
        self.user.as_ref().unwrap().user_id.clone()
    }
    fn email(&self) -> String {
        self.user.as_ref().unwrap().email.clone()
    }

    fn send(&mut self, req_id: u64, body: SyncRequestBody) {
        write_frame(&mut self.s, &ClientRequest::Sync(SyncRequest { req_id, body })).expect("send");
    }

    fn read(&mut self, timeout: Duration) -> Option<ServerResponse> {
        self.s.set_read_timeout(Some(timeout)).ok();
        match read_frame::<_, ServerResponse>(&mut self.s) {
            Ok(r) => Some(r),
            Err(ProtocolError::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
            Err(e) => panic!("read failed: {e}"),
        }
    }

    /// Send a request and wait for its reply, collecting events meanwhile.
    fn req(&mut self, body: SyncRequestBody) -> SyncReplyBody {
        let id = self.next;
        self.next += 1;
        self.send(id, body);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for reply {id}");
            match self.read(left) {
                Some(ServerResponse::Sync(SyncResponse::Reply { req_id, body })) if req_id == id => return body,
                Some(ServerResponse::Sync(SyncResponse::Reply { req_id, .. })) => panic!("unexpected reply {req_id}"),
                Some(ServerResponse::Sync(SyncResponse::Event(e))) => self.events.push_back(e),
                Some(other) => panic!("unexpected frame {other:?}"),
                None => {}
            }
        }
    }

    fn ok(&mut self, body: SyncRequestBody) {
        match self.req(body) {
            SyncReplyBody::Ok => {}
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    fn err(&mut self, body: SyncRequestBody) -> SyncErrorCode {
        match self.req(body) {
            SyncReplyBody::Error { code, .. } => code,
            other => panic!("expected Error, got {other:?}"),
        }
    }

    /// Wait for an event matching `pred` (already-received events are checked first).
    fn wait_event(&mut self, timeout: Duration, pred: impl Fn(&SyncEvent) -> bool) -> Option<SyncEvent> {
        if let Some(pos) = self.events.iter().position(&pred) {
            return self.events.remove(pos);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.read(left) {
                Some(ServerResponse::Sync(SyncResponse::Event(e))) => {
                    if pred(&e) {
                        return Some(e);
                    }
                    self.events.push_back(e);
                }
                Some(other) => panic!("unexpected frame {other:?}"),
                None => return None,
            }
        }
    }

    fn create_doc(&mut self, name: &str) -> DocId {
        let doc_id = new_random_id();
        let owner = DocOwner::User { user_id: self.uid(), email: self.email() };
        match self.req(SyncRequestBody::CreateDocument {
            doc_id: doc_id.clone(),
            name: name.into(),
            description: String::new(),
            owner,
        }) {
            SyncReplyBody::Document(info) => {
                assert_eq!(info.doc_id, doc_id);
                assert_eq!(info.default_branch, "main");
                assert!(info.my_permissions.contains(Permissions::ALL));
            }
            other => panic!("create doc: {other:?}"),
        }
        doc_id
    }

    fn docs(&mut self, scope: DocScope) -> Vec<DocumentInfo> {
        match self.req(SyncRequestBody::ListDocuments {
            filter: DocFilter { scope, search: String::new(), remote_id: None },
        }) {
            SyncReplyBody::Documents(d) => d,
            other => panic!("list docs: {other:?}"),
        }
    }

    fn share(&mut self, doc_id: &str, with: &Client, perms: Permissions) {
        self.ok(SyncRequestBody::SetShare {
            doc_id: doc_id.into(),
            principal: Principal::User { user_id: with.uid(), email: with.email() },
            permissions: perms,
        });
    }

    fn refs(&mut self, doc_id: &str) -> RefsSnapshot {
        match self.req(SyncRequestBody::GetRefs { doc_id: doc_id.into() }) {
            SyncReplyBody::Refs(r) => r,
            other => panic!("refs: {other:?}"),
        }
    }

    fn assert_closed(&mut self) {
        self.s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let r = read_frame::<_, ServerResponse>(&mut self.s);
        assert!(r.is_err(), "expected closed connection, got {r:?}");
    }
}

fn no_extra_events() -> Duration {
    Duration::from_millis(300)
}

/// Builds two commits (c1 <- c2) of `doc_id` in a scratch vault; returns their wire closures.
struct History {
    c1: ObjectHash,
    c2: ObjectHash,
    objs1: Vec<WireObject>,
    objs2: Vec<WireObject>,
}

fn make_history(doc_id: &str, author: &Client) -> History {
    let v = Vault::open_in_memory().expect("scratch vault");
    let now = inventia_vault::now_ms();
    v.create_document(&DocRecord {
        doc_id: doc_id.into(),
        name: "scratch".into(),
        description: String::new(),
        owner: DocOwner::User { user_id: author.uid(), email: author.email() },
        remote_id: LOCAL_REMOTE_ID.into(),
        created_at_ms: now,
        modified_at_ms: now,
        modified_by: author.email(),
        is_public: false,
        is_library: false,
        trashed: false,
        default_branch: "main".into(),
        available_offline: false,
    })
    .expect("scratch doc");
    let meta = |msg: &str| CommitMeta {
        author_id: author.uid(),
        author_email: author.email(),
        message: msg.into(),
        kind: CommitKind::Edit,
        active_tab_id: 1,
        extra_parents: vec![],
    };
    let s1 = DocumentState { active_tab_id: 1, ..Default::default() };
    let c1 = v.commit_state(doc_id, "main", None, &s1, meta("first"), false).expect("c1").hash;
    let mut s2 = s1.clone();
    s2.custom_scripts.push(CustomScriptManifest {
        uuid: "fs-1".into(),
        name: "Bolt pattern".into(),
        description: String::new(),
        author_email: author.email(),
        script_py: "pass".into(),
        params: vec![],
    });
    let c2 = v.commit_state(doc_id, "main", Some(&c1), &s2, meta("second"), false).expect("c2").hash;
    let closure = |c: &str| {
        let mut hashes = vec![c.to_string()];
        hashes.extend(v.commit_content_hashes(c).expect("content"));
        v.export_objects(&hashes).expect("export")
    };
    History { objs1: closure(&c1), objs2: closure(&c2), c1, c2 }
}

use inventia_protocol::CustomScriptManifest;

fn presence(email: &str) -> PresenceInfo {
    PresenceInfo {
        user_email: email.into(),
        display_name: "spoof".into(),
        branch: "main".into(),
        tab_id: 1,
        tab_name: "Part Studio 1".into(),
        eye_mm: [100.0, 100.0, 100.0],
        target_mm: [0.0; 3],
        up: [0.0, 0.0, 1.0],
        ortho_scale: 1.0,
        is_ortho: false,
        cursor_world_mm: None,
        session_id: "s1".into(),
        left: false,
    }
}

// ---------------------------------------------------------------------------------------------

#[test]
fn hub_handshake_and_version_mismatch() {
    let addr = start(true);

    // Correct hello + ping; unauthenticated calls are refused.
    let mut c = Client::connect(addr);
    assert_eq!(c.req(SyncRequestBody::Ping), SyncReplyBody::Pong);
    assert_eq!(c.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert_eq!(c.err(SyncRequestBody::GetRefs { doc_id: "x".into() }), SyncErrorCode::NotAuthenticated);

    // Wrong protocol version -> ProtocolMismatch and close.
    let mut c = Client::raw(addr);
    let code = c.err(SyncRequestBody::Hello { protocol_version: 999, node_id: "n".into(), node_name: "n".into() });
    assert_eq!(code, SyncErrorCode::ProtocolMismatch);
    c.assert_closed();

    // First message not Hello -> ProtocolMismatch and close.
    let mut c = Client::raw(addr);
    assert_eq!(c.err(SyncRequestBody::Ping), SyncErrorCode::ProtocolMismatch);
    c.assert_closed();

    // Non-sync frame -> plain Error and close.
    let mut c = Client::raw(addr);
    write_frame(&mut c.s, &ClientRequest::Ping).unwrap();
    match c.read(Duration::from_secs(5)) {
        Some(ServerResponse::Error { message }) => assert!(message.contains("hub")),
        other => panic!("expected Error, got {other:?}"),
    }
    c.assert_closed();

    // Garbage frame does not take the hub down.
    let mut c = Client::raw(addr);
    use std::io::Write;
    c.s.write_all(&[3, 0, 0, 0, 0xFF, 0xFF, 0xFF]).unwrap();
    c.s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let _ = read_frame::<_, ServerResponse>(&mut c.s);
    let mut ok = Client::connect(addr);
    assert_eq!(ok.req(SyncRequestBody::Ping), SyncReplyBody::Pong);
}

#[test]
fn hub_register_login_resume() {
    let addr = start(true);
    let alice = Client::register(addr, "alice@example.com");
    assert!(!alice.user.as_ref().unwrap().is_server_admin, "self-registration never makes a server admin");
    let bob = Client::register(addr, "bob@example.com");
    assert!(!bob.user.as_ref().unwrap().is_server_admin);

    // Duplicate email.
    let mut c = Client::connect(addr);
    let code = c.err(SyncRequestBody::Register {
        email: "Alice@Example.com".into(),
        display_name: "A".into(),
        password: "whatever123".into(),
    });
    assert_eq!(code, SyncErrorCode::AlreadyExists);

    // Bad password.
    let code = c.err(SyncRequestBody::Login { email: "alice@example.com".into(), password: "nope-nope".into() });
    assert_eq!(code, SyncErrorCode::InvalidCredentials);

    // Login + resume on a fresh connection.
    let a2 = Client::login(addr, "alice@example.com");
    assert_eq!(a2.uid(), alice.uid());
    let mut a3 = Client::connect(addr);
    match a3.req(SyncRequestBody::ResumeSession { token: a2.token.clone() }) {
        SyncReplyBody::AuthOk { user, .. } => assert_eq!(user.user_id, alice.uid()),
        other => panic!("resume: {other:?}"),
    }
    assert!(matches!(a3.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));

    // Bogus token.
    let mut c = Client::connect(addr);
    assert_eq!(c.err(SyncRequestBody::ResumeSession { token: "deadbeef".into() }), SyncErrorCode::InvalidCredentials);

    // Logout revokes the session.
    a3.ok(SyncRequestBody::Logout);
    assert_eq!(a3.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let mut c = Client::connect(addr);
    assert_eq!(c.err(SyncRequestBody::ResumeSession { token: a2.token.clone() }), SyncErrorCode::InvalidCredentials);
}

#[test]
fn hub_registration_closed() {
    let (addr, dir) = start_with(|c| c.registration_open = false);
    let mut admin = first_admin(addr, &hub_vault(&dir), "admin@example.com");
    assert!(admin.user.as_ref().unwrap().is_server_admin);
    let mut c = Client::connect(addr);
    let code = c.err(SyncRequestBody::Register {
        email: "eve@example.com".into(),
        display_name: "Eve".into(),
        password: "correct horse".into(),
    });
    assert_eq!(code, SyncErrorCode::RegistrationClosed);

    // ... also for the admin (Register is self-registration only) ...
    assert_eq!(
        admin.err(SyncRequestBody::Register { email: "eve@example.com".into(), display_name: "Eve".into(), password: "correct horse".into() }),
        SyncErrorCode::RegistrationClosed
    );
    // ... who creates accounts with CreateAccount.
    match admin.req(SyncRequestBody::CreateAccount {
        email: "eve@example.com".into(),
        display_name: "Eve".into(),
        temporary_password: "correct horse".into(),
    }) {
        SyncReplyBody::AccountCreated { user } => assert_eq!(user.email, "eve@example.com"),
        other => panic!("admin create: {other:?}"),
    }
    let eve = Client::login(addr, "eve@example.com");
    assert!(!eve.user.as_ref().unwrap().is_server_admin);
}

#[test]
fn hub_teams_lifecycle_and_permissions() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");

    alice.ok(SyncRequestBody::CreateTeam { name: "Design".into(), description: "CAD team".into() });
    let team_id = match alice.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => {
            assert_eq!(t.len(), 1);
            assert_eq!(t[0].my_role, Some(TeamRole::Admin));
            t[0].team_id.clone()
        }
        other => panic!("{other:?}"),
    };

    // Add bob; bob is notified.
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: "bob@example.com".into(), role: TeamRole::Member });
    assert!(bob.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::TeamsChanged)).is_some());
    match bob.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => {
            assert_eq!(t.len(), 1);
            assert_eq!(t[0].my_role, Some(TeamRole::Member));
        }
        other => panic!("{other:?}"),
    }
    // Carol is not affected.
    assert!(carol.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::TeamsChanged)).is_none());

    // Members cannot administer.
    let add_carol = SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: "carol@example.com".into(), role: TeamRole::Guest };
    assert_eq!(bob.err(add_carol.clone()), SyncErrorCode::Forbidden);
    assert_eq!(
        bob.err(SyncRequestBody::UpdateTeam { team_id: team_id.clone(), name: "X".into(), description: String::new() }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(bob.err(SyncRequestBody::DeleteTeam { team_id: team_id.clone() }), SyncErrorCode::Forbidden);
    assert_eq!(
        carol.err(SyncRequestBody::RemoveTeamMember { team_id: team_id.clone(), user_id: bob.uid() }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        alice.err(SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: "nobody@example.com".into(), role: TeamRole::Guest }),
        SyncErrorCode::NotFound
    );

    // Admin operations.
    alice.ok(add_carol);
    alice.ok(SyncRequestBody::SetTeamMemberRole { team_id: team_id.clone(), user_id: carol.uid(), role: TeamRole::Member });
    alice.ok(SyncRequestBody::UpdateTeam { team_id: team_id.clone(), name: "Design 2".into(), description: "d".into() });

    // Last admin cannot leave or be demoted.
    assert_eq!(
        alice.err(SyncRequestBody::SetTeamMemberRole { team_id: team_id.clone(), user_id: alice.uid(), role: TeamRole::Member }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        alice.err(SyncRequestBody::RemoveTeamMember { team_id: team_id.clone(), user_id: alice.uid() }),
        SyncErrorCode::Forbidden
    );

    // Bob leaves on his own.
    bob.ok(SyncRequestBody::RemoveTeamMember { team_id: team_id.clone(), user_id: bob.uid() });
    match bob.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => assert!(t.is_empty()),
        other => panic!("{other:?}"),
    }

    // User search.
    match carol.req(SyncRequestBody::SearchUsers { query: "bob@example.com".into() }) {
        SyncReplyBody::Users(u) => assert!(u.iter().any(|u| u.email == "bob@example.com")),
        other => panic!("{other:?}"),
    }

    alice.ok(SyncRequestBody::DeleteTeam { team_id: team_id.clone() });
    assert!(carol.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::TeamsChanged)).is_some());
    match carol.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => assert!(t.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn hub_documents_scopes_shares_public_library() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");

    let doc = alice.create_doc("Bracket");
    // Idempotent retry.
    match alice.req(SyncRequestBody::CreateDocument {
        doc_id: doc.clone(),
        name: "Bracket".into(),
        description: String::new(),
        owner: DocOwner::User { user_id: alice.uid(), email: alice.email() },
    }) {
        SyncReplyBody::Document(d) => assert_eq!(d.doc_id, doc),
        other => panic!("{other:?}"),
    }
    // Someone else cannot take the id, nor create documents for alice.
    assert_eq!(
        bob.err(SyncRequestBody::CreateDocument {
            doc_id: doc.clone(),
            name: "Mine".into(),
            description: String::new(),
            owner: DocOwner::User { user_id: bob.uid(), email: bob.email() },
        }),
        SyncErrorCode::AlreadyExists
    );
    assert_eq!(
        bob.err(SyncRequestBody::CreateDocument {
            doc_id: new_random_id(),
            name: "Forged".into(),
            description: String::new(),
            owner: DocOwner::User { user_id: alice.uid(), email: alice.email() },
        }),
        SyncErrorCode::Forbidden
    );

    assert!(alice.docs(DocScope::Mine).iter().any(|d| d.doc_id == doc));
    assert!(bob.docs(DocScope::All).iter().all(|d| d.doc_id != doc));
    assert_eq!(bob.err(SyncRequestBody::GetDocument { doc_id: doc.clone() }), SyncErrorCode::Forbidden);

    // Share view-only with bob: bob is told, sees it in SharedWithMe, cannot reshare/rename.
    alice.share(&doc, &bob, ShareRole::Viewer.base_permissions());
    let ev = bob.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::DocumentChanged { .. }));
    match ev {
        Some(SyncEvent::DocumentChanged { doc_id, info: Some(info) }) => {
            assert_eq!(doc_id, doc);
            assert!(info.my_permissions.can_view() && !info.my_permissions.can_edit());
        }
        other => panic!("expected DocumentChanged, got {other:?}"),
    }
    let shared = bob.docs(DocScope::SharedWithMe);
    assert!(shared.iter().any(|d| d.doc_id == doc && d.my_permissions.can_view() && !d.my_permissions.can_edit()));
    assert_eq!(
        bob.err(SyncRequestBody::SetShare {
            doc_id: doc.clone(),
            principal: Principal::User { user_id: carol.uid(), email: carol.email() },
            permissions: Permissions::VIEW,
        }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        bob.err(SyncRequestBody::UpdateDocument {
            doc_id: doc.clone(),
            patch: DocumentPatch { name: Some("Hacked".into()), ..Default::default() },
        }),
        SyncErrorCode::Forbidden
    );
    // A viewer does not read the share list.
    assert_eq!(bob.err(SyncRequestBody::GetShares { doc_id: doc.clone() }), SyncErrorCode::Forbidden);

    // Bob gets SHARE but not MANAGE: may share VIEW with carol, not EDIT, not public.
    alice.share(&doc, &bob, Permissions::VIEW | Permissions::SHARE);
    bob.ok(SyncRequestBody::SetShare {
        doc_id: doc.clone(),
        principal: Principal::User { user_id: carol.uid(), email: carol.email() },
        permissions: Permissions::VIEW,
    });
    assert_eq!(
        bob.err(SyncRequestBody::SetShare {
            doc_id: doc.clone(),
            principal: Principal::User { user_id: carol.uid(), email: carol.email() },
            permissions: Permissions::VIEW | Permissions::EDIT,
        }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        bob.err(SyncRequestBody::SetShare { doc_id: doc.clone(), principal: Principal::Public, permissions: Permissions::VIEW }),
        SyncErrorCode::Forbidden
    );
    // Owner entry is immutable.
    assert_eq!(
        bob.err(SyncRequestBody::SetShare {
            doc_id: doc.clone(),
            principal: Principal::User { user_id: alice.uid(), email: alice.email() },
            permissions: Permissions::NONE,
        }),
        SyncErrorCode::Forbidden
    );
    // Revoke carol: she is told she lost access.
    carol.events.clear();
    alice.share(&doc, &carol, Permissions::NONE);
    let ev = carol.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::DocumentChanged { info: None, .. }));
    assert!(ev.is_some(), "carol notified of lost access");

    // Public + library: everyone signed in sees it.
    match alice.req(SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { is_public: Some(true), is_library: Some(true), ..Default::default() },
    }) {
        SyncReplyBody::Document(d) => assert!(d.is_public && d.is_library),
        other => panic!("{other:?}"),
    }
    let public = carol.docs(DocScope::Public);
    assert!(public.iter().any(|d| d.doc_id == doc && d.my_permissions.can_view() && !d.my_permissions.can_edit()));
    assert!(carol.docs(DocScope::Libraries).iter().any(|d| d.doc_id == doc));
    assert!(matches!(carol.req(SyncRequestBody::GetDocument { doc_id: doc.clone() }), SyncReplyBody::Document(_)));

    // Trash & purge.
    assert_eq!(alice.err(SyncRequestBody::PurgeDocument { doc_id: doc.clone() }), SyncErrorCode::Forbidden);
    alice.req(SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { trashed: Some(true), ..Default::default() },
    });
    assert!(alice.docs(DocScope::Trash).iter().any(|d| d.doc_id == doc));
    assert!(alice.docs(DocScope::Mine).iter().all(|d| d.doc_id != doc));
    assert_eq!(bob.err(SyncRequestBody::PurgeDocument { doc_id: doc.clone() }), SyncErrorCode::Forbidden);
    alice.ok(SyncRequestBody::PurgeDocument { doc_id: doc.clone() });
    assert_eq!(alice.err(SyncRequestBody::GetDocument { doc_id: doc.clone() }), SyncErrorCode::NotFound);
}

#[test]
fn hub_push_pull_cas_and_events() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");
    let doc = alice.create_doc("Gearbox");
    alice.share(&doc, &bob, ShareRole::Viewer.base_permissions());
    let h = make_history(&doc, &alice);

    // Bob (viewer) subscribes; carol tries but is silently skipped.
    bob.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    carol.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    // A second connection of alice subscribes too.
    let mut alice2 = Client::login(addr, "alice@example.com");
    alice2.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });

    // Ref update before the objects exist -> MissingObjects.
    let set1 = RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() };
    assert_eq!(
        alice.err(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![set1.clone()] }),
        SyncErrorCode::MissingObjects
    );
    // Viewers cannot push.
    assert_eq!(
        bob.err(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() }),
        SyncErrorCode::Forbidden
    );
    // Corrupted object is rejected.
    let mut bad = h.objs1.clone();
    bad[0].bytes.push(b' ');
    assert_eq!(alice.err(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: bad }), SyncErrorCode::InvalidObject);

    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() });
    alice.ok(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![set1.clone()] });

    let ev = bob.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::RefsChanged(_)));
    match ev {
        Some(SyncEvent::RefsChanged(r)) => {
            assert_eq!(r.doc_id, doc);
            assert!(r.branches.contains(&("main".to_string(), h.c1.clone())));
        }
        other => panic!("bob expected RefsChanged, got {other:?}"),
    }
    assert!(alice2.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::RefsChanged(_))).is_some());
    assert!(alice.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::RefsChanged(_))).is_none(), "pusher not echoed");
    assert!(carol.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::RefsChanged(_))).is_none(), "carol not subscribed");

    // Fast-forward to c2.
    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs2.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c2.clone() }],
    });
    // Stale expectation -> RefsRejected with the current head.
    match alice2.req(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c1.clone() }],
    }) {
        SyncReplyBody::RefsRejected { current, .. } => {
            assert!(current.branches.contains(&("main".to_string(), h.c2.clone())))
        }
        other => panic!("expected RefsRejected, got {other:?}"),
    }
    // Versions are immutable.
    let version = VersionRef {
        name: "V1".into(),
        description: "first release".into(),
        commit: h.c2.clone(),
        created_by: alice.email(),
        created_at_ms: 1,
        branch: "main".into(),
    };
    alice.ok(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![RefOp::CreateVersion { version: version.clone() }] });
    let conflicting = VersionRef { commit: h.c1.clone(), ..version };
    assert!(matches!(
        alice.req(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![RefOp::CreateVersion { version: conflicting }] }),
        SyncReplyBody::RefsRejected { .. } | SyncReplyBody::Error { .. }
    ));

    // Pull from bob's second connection.
    let mut bob2 = Client::login(addr, "bob@example.com");
    let refs = bob2.refs(&doc);
    assert!(refs.branches.contains(&("main".to_string(), h.c2.clone())));
    assert_eq!(refs.versions.len(), 1);
    let commits = match bob2.req(SyncRequestBody::FetchCommits {
        doc_id: doc.clone(),
        heads: vec![h.c2.clone()],
        have: vec![],
        limit: 100,
    }) {
        SyncReplyBody::Commits { objects, more } => {
            assert!(!more);
            objects
        }
        other => panic!("{other:?}"),
    };
    let hashes: Vec<_> = commits.iter().map(|o| o.hash.clone()).collect();
    assert_eq!(hashes, vec![h.c2.clone(), h.c1.clone()]);
    // Incremental fetch.
    match bob2.req(SyncRequestBody::FetchCommits { doc_id: doc.clone(), heads: vec![h.c2.clone()], have: vec![h.c1.clone()], limit: 100 }) {
        SyncReplyBody::Commits { objects, .. } => assert_eq!(objects.len(), 1),
        other => panic!("{other:?}"),
    }
    let wanted: Vec<_> = h.objs2.iter().map(|o| o.hash.clone()).collect();
    match bob2.req(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: wanted.clone() }) {
        SyncReplyBody::Objects { objects: objs, .. } => {
            assert_eq!(objs.len(), wanted.len());
            for o in objs {
                assert_eq!(inventia_vault::hash_bytes(&o.bytes), o.hash);
            }
        }
        other => panic!("{other:?}"),
    }

    // Non-shared user cannot pull.
    assert_eq!(carol.err(SyncRequestBody::GetRefs { doc_id: doc.clone() }), SyncErrorCode::Forbidden);
    assert_eq!(
        carol.err(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: wanted.clone() }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        carol.err(SyncRequestBody::FetchCommits { doc_id: doc.clone(), heads: vec![h.c2.clone()], have: vec![], limit: 10 }),
        SyncErrorCode::Forbidden
    );
    // Commits of another document cannot be fetched through a document you can view.
    let other_doc = carol.create_doc("Carol's");
    assert_eq!(
        carol.err(SyncRequestBody::FetchCommits { doc_id: other_doc, heads: vec![h.c2.clone()], have: vec![], limit: 10 }),
        SyncErrorCode::NotFound
    );
}

#[test]
fn hub_presence_relay() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");
    let doc = alice.create_doc("Shared");
    alice.share(&doc, &bob, ShareRole::Editor.base_permissions());
    alice.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    bob.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    carol.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });

    // Fire-and-forget presence with a spoofed email.
    alice.send(0, SyncRequestBody::Presence { doc_id: doc.clone(), presence: presence("mallory@example.com") });
    match bob.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::Presence { .. })) {
        Some(SyncEvent::Presence { doc_id, presence }) => {
            assert_eq!(doc_id, doc);
            assert_eq!(presence.user_email, "alice@example.com");
            assert_eq!(presence.tab_name, "Part Studio 1");
        }
        other => panic!("expected presence, got {other:?}"),
    }
    assert!(carol.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::Presence { .. })).is_none());
    // No reply and no echo for the sender.
    match alice.read(no_extra_events()) {
        None => {}
        Some(ServerResponse::Sync(SyncResponse::Event(SyncEvent::DocumentChanged { .. }))) => {}
        Some(other) => panic!("unexpected frame for sender: {other:?}"),
    }

    // After unsubscribing bob no longer receives presence.
    bob.ok(SyncRequestBody::Unsubscribe { doc_ids: vec![doc.clone()] });
    alice.ok(SyncRequestBody::Presence { doc_id: doc.clone(), presence: presence("alice@example.com") });
    assert!(bob.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::Presence { .. })).is_none());
}

/// "Recent" lists what the account had open, newest first, and nothing else.
#[test]
fn hub_recent_lists_opened_documents() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let (first, second, _unopened) = (alice.create_doc("First"), alice.create_doc("Second"), alice.create_doc("Unopened"));
    assert!(alice.docs(DocScope::Recent).is_empty());
    for doc in [&first, &second] {
        alice.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
        alice.ok(SyncRequestBody::Presence { doc_id: doc.clone(), presence: presence("alice@example.com") });
        std::thread::sleep(Duration::from_millis(5));
    }
    let recent: Vec<DocId> = alice.docs(DocScope::Recent).into_iter().map(|d| d.doc_id).collect();
    assert_eq!(recent, [second, first]);
}

#[test]
fn hub_library_import_grant_reads_but_never_edits() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut dave = Client::register(addr, "dave@example.com");
    let doc = alice.create_doc("Fastener library");
    let h = make_history(&doc, &alice);
    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
    });
    alice.req(SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { is_library: Some(true), ..Default::default() },
    });
    let import_only = Permissions::VIEW | Permissions::COPY | Permissions::LINK;
    alice.share(&doc, &dave, import_only);

    // Listed as a library and fully readable (copy / insert need the whole history).
    let libs = dave.docs(DocScope::Libraries);
    let info = libs.iter().find(|d| d.doc_id == doc).expect("library listed");
    assert_eq!(info.my_permissions, import_only);
    let refs = dave.refs(&doc);
    assert!(refs.branches.contains(&("main".to_string(), h.c1.clone())));
    assert!(matches!(
        dave.req(SyncRequestBody::FetchCommits { doc_id: doc.clone(), heads: vec![h.c1.clone()], have: vec![], limit: 10 }),
        SyncReplyBody::Commits { .. }
    ));
    let wanted: Vec<_> = h.objs1.iter().map(|o| o.hash.clone()).collect();
    match dave.req(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: wanted.clone() }) {
        SyncReplyBody::Objects { objects: o, .. } => assert_eq!(o.len(), wanted.len()),
        other => panic!("{other:?}"),
    }

    // Every edit request is refused.
    assert_eq!(dave.err(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs2.clone() }), SyncErrorCode::Forbidden);
    assert_eq!(
        dave.err(SyncRequestBody::UpdateRefs {
            doc_id: doc.clone(),
            ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c2.clone() }],
        }),
        SyncErrorCode::Forbidden
    );
    let version = VersionRef {
        name: "V9".into(),
        description: String::new(),
        commit: h.c1.clone(),
        created_by: dave.email(),
        created_at_ms: 1,
        branch: "main".into(),
    };
    assert_eq!(
        dave.err(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![RefOp::CreateVersion { version }] }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        dave.err(SyncRequestBody::UpdateDocument {
            doc_id: doc.clone(),
            patch: DocumentPatch { name: Some("Mine now".into()), ..Default::default() },
        }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(
        dave.err(SyncRequestBody::SetShare { doc_id: doc.clone(), principal: Principal::Public, permissions: Permissions::VIEW }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(dave.err(SyncRequestBody::PurgeDocument { doc_id: doc.clone() }), SyncErrorCode::Forbidden);
    assert_eq!(alice.refs(&doc).branches, vec![("main".to_string(), h.c1.clone())], "nothing changed");
}

#[test]
fn hub_anonymous_link_access_reads_public_documents_only() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let push = |c: &mut Client, doc: &DocId| -> History {
        let h = make_history(doc, c);
        c.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() });
        c.ok(SyncRequestBody::UpdateRefs {
            doc_id: doc.clone(),
            ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
        });
        h
    };
    let public = alice.create_doc("Public bracket");
    let hp = push(&mut alice, &public);
    // Even a public entry granting everything is capped for anonymous sessions.
    alice.ok(SyncRequestBody::SetShare { doc_id: public.clone(), principal: Principal::Public, permissions: Permissions::ALL });
    let view_only = alice.create_doc("Public, view only");
    push(&mut alice, &view_only);
    alice.ok(SyncRequestBody::SetShare { doc_id: view_only.clone(), principal: Principal::Public, permissions: Permissions::VIEW });
    let private = alice.create_doc("Private");
    let hx = push(&mut alice, &private);

    // Not signed in: no Register / Login / ResumeSession on this connection.
    let mut anon = Client::connect(addr);
    match anon.req(SyncRequestBody::GetDocument { doc_id: public.clone() }) {
        SyncReplyBody::Document(info) => {
            assert_eq!(info.my_permissions, ANONYMOUS_PERMISSION_CAP);
            assert!(!info.my_permissions.can_edit());
            assert!(!info.my_permissions.contains(Permissions::COMMENT));
        }
        other => panic!("{other:?}"),
    }
    match anon.req(SyncRequestBody::GetDocument { doc_id: view_only.clone() }) {
        SyncReplyBody::Document(info) => assert_eq!(info.my_permissions, Permissions::VIEW, "copy/import only if granted"),
        other => panic!("{other:?}"),
    }
    let refs = anon.refs(&public);
    assert!(refs.branches.contains(&("main".to_string(), hp.c1.clone())));
    assert!(matches!(
        anon.req(SyncRequestBody::FetchCommits { doc_id: public.clone(), heads: vec![hp.c1.clone()], have: vec![], limit: 10 }),
        SyncReplyBody::Commits { .. }
    ));
    let wanted: Vec<_> = hp.objs1.iter().map(|o| o.hash.clone()).collect();
    match anon.req(SyncRequestBody::FetchObjects { doc_id: public.clone(), hashes: wanted.clone() }) {
        SyncReplyBody::Objects { objects: o, .. } => assert_eq!(o.len(), wanted.len()),
        other => panic!("{other:?}"),
    }
    // Another document's history cannot be read through the public one.
    assert_eq!(
        anon.err(SyncRequestBody::FetchCommits { doc_id: public.clone(), heads: vec![hx.c1.clone()], have: vec![], limit: 10 }),
        SyncErrorCode::NotFound
    );

    // Non-public and missing documents look the same, whatever the request.
    let na = SyncErrorCode::NotAuthenticated;
    for doc in [private.clone(), new_random_id()] {
        assert_eq!(anon.err(SyncRequestBody::GetDocument { doc_id: doc.clone() }), na);
        assert_eq!(anon.err(SyncRequestBody::GetRefs { doc_id: doc.clone() }), na);
        assert_eq!(
            anon.err(SyncRequestBody::FetchCommits { doc_id: doc.clone(), heads: vec![hx.c1.clone()], have: vec![], limit: 10 }),
            na
        );
        assert_eq!(anon.err(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: vec![hx.c1.clone()] }), na);
    }

    // Never edit, share, manage, list or anything else - not even on the public document.
    let refused = vec![
        SyncRequestBody::PutObjects { doc_id: public.clone(), objects: hp.objs2.clone() },
        SyncRequestBody::UpdateRefs {
            doc_id: public.clone(),
            ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(hp.c1.clone()), new: hp.c2.clone() }],
        },
        SyncRequestBody::UpdateRefs {
            doc_id: public.clone(),
            ops: vec![RefOp::SetBranch { name: "evil".into(), expected: None, new: hp.c1.clone() }],
        },
        SyncRequestBody::UpdateDocument {
            doc_id: public.clone(),
            patch: DocumentPatch { name: Some("Hacked".into()), ..Default::default() },
        },
        SyncRequestBody::UpdateDocument {
            doc_id: public.clone(),
            patch: DocumentPatch { trashed: Some(true), ..Default::default() },
        },
        SyncRequestBody::SetShare { doc_id: public.clone(), principal: Principal::Public, permissions: Permissions::ALL },
        SyncRequestBody::GetShares { doc_id: public.clone() },
        SyncRequestBody::PurgeDocument { doc_id: public.clone() },
        SyncRequestBody::CreateDocument {
            doc_id: new_random_id(),
            name: "Spam".into(),
            description: String::new(),
            owner: DocOwner::User { user_id: alice.uid(), email: alice.email() },
        },
        SyncRequestBody::ListDocuments { filter: DocFilter { scope: DocScope::Public, search: String::new(), remote_id: None } },
        SyncRequestBody::ListDocuments { filter: DocFilter { scope: DocScope::All, search: String::new(), remote_id: None } },
        SyncRequestBody::ListTeams,
        SyncRequestBody::CreateTeam { name: "T".into(), description: String::new() },
        SyncRequestBody::SearchUsers { query: "alice".into() },
        SyncRequestBody::Presence { doc_id: public.clone(), presence: presence("anon@example.com") },
    ];
    for body in refused {
        let what = format!("{body:?}");
        assert_eq!(anon.err(body), na, "{}", &what[..what.len().min(80)]);
    }
    assert_eq!(alice.refs(&public).branches, vec![("main".to_string(), hp.c1.clone())], "nothing changed");
    match alice.req(SyncRequestBody::GetDocument { doc_id: public.clone() }) {
        SyncReplyBody::Document(info) => assert_eq!(info.name, "Public bracket"),
        other => panic!("{other:?}"),
    }

    // Taking the document out of public (or trashing it) closes the link.
    alice.req(SyncRequestBody::UpdateDocument {
        doc_id: view_only.clone(),
        patch: DocumentPatch { trashed: Some(true), ..Default::default() },
    });
    assert_eq!(anon.err(SyncRequestBody::GetDocument { doc_id: view_only.clone() }), na);
    alice.ok(SyncRequestBody::SetShare { doc_id: public.clone(), principal: Principal::Public, permissions: Permissions::NONE });
    assert_eq!(anon.err(SyncRequestBody::GetRefs { doc_id: public.clone() }), na);
}

/// An anonymous connection may follow public documents live (RefsChanged /
/// DocumentChanged, never presence), strictly limited per connection, per IP and per minute;
/// private documents are refused and a document that stops being public ends the subscription.
#[test]
fn hub_anonymous_link_viewers_follow_public_documents_live() {
    use super::{ANON_MAX_DOCS_PER_CONN, ANON_MAX_LIVE_CONNS_PER_IP, ANON_SUBSCRIBES_PER_MINUTE};
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let public = alice.create_doc("Public bracket");
    let h = make_history(&public, &alice);
    alice.ok(SyncRequestBody::PutObjects { doc_id: public.clone(), objects: h.objs1.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: public.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
    });
    alice.ok(SyncRequestBody::SetShare { doc_id: public.clone(), principal: Principal::Public, permissions: Permissions::ALL });
    let private = alice.create_doc("Private");
    let na = SyncErrorCode::NotAuthenticated;

    let mut anon = Client::connect(addr);
    let mut used = 0;
    // Private, missing, or a mix with a private one: refused as a whole.
    for ids in [vec![private.clone()], vec![new_random_id()], vec![public.clone(), private.clone()]] {
        assert_eq!(anon.err(SyncRequestBody::Subscribe { doc_ids: ids }), na);
        used += 1;
    }
    // Too many documents in one connection.
    let many: Vec<DocId> = (0..=ANON_MAX_DOCS_PER_CONN).map(|_| public.clone()).chain([new_random_id()]).collect();
    assert_eq!(anon.err(SyncRequestBody::Subscribe { doc_ids: many }), SyncErrorCode::RateLimited);
    used += 1;
    anon.ok(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] });
    used += 1;

    // Alice pushes: the viewer gets the new refs; her presence is not relayed to it.
    alice.ok(SyncRequestBody::PutObjects { doc_id: public.clone(), objects: h.objs2.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: public.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c2.clone() }],
    });
    match anon.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::RefsChanged(_))) {
        Some(SyncEvent::RefsChanged(r)) => {
            assert_eq!(r.doc_id, public);
            assert!(r.branches.contains(&("main".to_string(), h.c2.clone())));
        }
        other => panic!("expected RefsChanged, got {other:?}"),
    }
    alice.ok(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] });
    alice.ok(SyncRequestBody::Presence { doc_id: public.clone(), presence: presence("alice@example.com") });
    alice.req(SyncRequestBody::UpdateDocument {
        doc_id: public.clone(),
        patch: DocumentPatch { name: Some("Public bracket v2".into()), ..Default::default() },
    });
    match anon.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::DocumentChanged { .. })) {
        Some(SyncEvent::DocumentChanged { doc_id, info: Some(info) }) => {
            assert_eq!(doc_id, public);
            assert_eq!(info.name, "Public bracket v2");
            assert_eq!(info.my_permissions, ANONYMOUS_PERMISSION_CAP, "capped like GetDocument");
        }
        other => panic!("expected DocumentChanged, got {other:?}"),
    }
    assert!(anon.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::Presence { .. })).is_none(), "no presence for viewers");

    // Per IP: at most ANON_MAX_LIVE_CONNS_PER_IP live anonymous connections.
    let mut others: Vec<Client> = Vec::new();
    for _ in 1..ANON_MAX_LIVE_CONNS_PER_IP {
        let mut c = Client::connect(addr);
        c.ok(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] });
        others.push(c);
    }
    let mut extra = Client::connect(addr);
    assert_eq!(extra.err(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] }), SyncErrorCode::RateLimited);
    // Snapshot reads stay open to it.
    assert!(matches!(extra.req(SyncRequestBody::GetRefs { doc_id: public.clone() }), SyncReplyBody::Refs(_)));
    // One viewer leaves its document: the address has room again.
    others[0].ok(SyncRequestBody::Unsubscribe { doc_ids: vec![public.clone()] });
    extra.ok(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] });

    // Per connection and minute: at most ANON_SUBSCRIBES_PER_MINUTE Subscribe requests.
    for _ in used..ANON_SUBSCRIBES_PER_MINUTE {
        anon.ok(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] });
    }
    assert_eq!(anon.err(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] }), SyncErrorCode::RateLimited);

    // No longer public: the viewers are told (info = None) and get nothing more.
    alice.ok(SyncRequestBody::SetShare { doc_id: public.clone(), principal: Principal::Public, permissions: Permissions::NONE });
    match anon.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::DocumentChanged { .. })) {
        Some(SyncEvent::DocumentChanged { doc_id, info: None }) => assert_eq!(doc_id, public),
        other => panic!("expected DocumentChanged(None), got {other:?}"),
    }
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: public.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c2.clone()), new: h.c1.clone() }],
    });
    assert!(anon.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::RefsChanged(_))).is_none());
    assert!(extra.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::RefsChanged(_))).is_none());
    assert_eq!(extra.err(SyncRequestBody::Subscribe { doc_ids: vec![public.clone()] }), na);
}

/// Before sign-in the hub refuses a frame header above `PRE_AUTH_MAX_FRAME_BYTES`
/// at once (no 1 GiB buffer, no waiting for the body); after sign-in large frames work.
#[test]
fn hub_refuses_oversized_pre_auth_frames() {
    use std::io::Write;
    let addr = start(true);

    // 1 GiB header from a peer that never said Hello: refused and closed well before the
    // 30 s handshake timeout.
    let mut c = Client::raw(addr);
    c.s.write_all(&(inventia_protocol::MAX_FRAME_BYTES as u32).to_le_bytes()).unwrap();
    let started = Instant::now();
    match c.read(Duration::from_secs(5)) {
        Some(ServerResponse::Error { message }) => assert!(message.contains("too large"), "{message}"),
        other => panic!("expected a frame-too-large error, got {other:?}"),
    }
    c.assert_closed();
    assert!(started.elapsed() < Duration::from_secs(5));

    // After Hello but before sign-in the cap still applies.
    let big_search = "x".repeat(inventia_protocol::PRE_AUTH_MAX_FRAME_BYTES + 1);
    let mut c = Client::connect(addr);
    c.send(9, SyncRequestBody::ListDocuments {
        filter: DocFilter { scope: DocScope::Mine, search: big_search.clone(), remote_id: None },
    });
    match c.read(Duration::from_secs(5)) {
        Some(ServerResponse::Error { message }) => assert!(message.contains("too large"), "{message}"),
        other => panic!("expected a frame-too-large error, got {other:?}"),
    }
    c.assert_closed();

    // A signed-in connection may send it.
    let mut alice = Client::register(addr, "alice@example.com");
    match alice.req(SyncRequestBody::ListDocuments {
        filter: DocFilter { scope: DocScope::Mine, search: big_search, remote_id: None },
    }) {
        SyncReplyBody::Documents(d) => assert!(d.is_empty()),
        other => panic!("list docs: {other:?}"),
    }
}

/// The hub applies the shared rule (`MIN_PASSWORD_LEN` = 8) and the vault's
/// email check, and answers validation failures with `InvalidCredentials`, never `Forbidden`.
#[test]
fn hub_register_uses_the_shared_password_and_email_rules() {
    let addr = start(true);
    let mut c = Client::connect(addr);
    let register = |c: &mut Client, email: &str, password: &str| {
        c.req(SyncRequestBody::Register { email: email.into(), display_name: "X".into(), password: password.into() })
    };
    for (email, password, needle) in [
        ("a@example.com", "x", "at least 8 characters"),
        ("a@example.com", "123456", "at least 8 characters"),
        ("a@example.com", "1234567", "at least 8 characters"),
        ("not an email", "12345678", "invalid email"),
        ("a@b@c", "12345678", "invalid email"),
        ("@example.com", "12345678", "invalid email"),
    ] {
        match register(&mut c, email, password) {
            SyncReplyBody::Error { code, message } => {
                assert_eq!(code, SyncErrorCode::InvalidCredentials, "{email} / {password}: {message}");
                assert!(message.contains(needle), "{email} / {password}: {message}");
            }
            other => panic!("{email} / {password}: expected an error, got {other:?}"),
        }
    }
    match register(&mut c, "a@example.com", "12345678") {
        SyncReplyBody::AuthOk { user, .. } => assert_eq!(user.email, "a@example.com"),
        other => panic!("8 characters must be accepted: {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Accounts & sessions
// ---------------------------------------------------------------------------------------------

/// Signs in with an explicit password; returns the client and the raw reply.
fn login_with(addr: SocketAddr, email: &str, password: &str) -> (Client, SyncReplyBody) {
    let mut c = Client::connect(addr);
    let reply = c.req(SyncRequestBody::Login { email: email.into(), password: password.into() });
    if let SyncReplyBody::AuthOk { token, user } = &reply {
        c.token = token.clone();
        c.user = Some(user.clone());
    }
    (c, reply)
}

fn change_password(c: &mut Client, current: &str, new: &str) -> SyncReplyBody {
    c.req(SyncRequestBody::ChangePassword { current_password: current.into(), new_password: new.into() })
}

/// An admin creates an account with a temporary password (on an invite-only and on an
/// open hub); that account's first session can only change the password, then it works.
#[test]
fn hub_admin_creates_user_with_temporary_password() {
    for registration_open in [false, true] {
        let (addr, dir) = start_with(|c| c.registration_open = registration_open);
        let mut admin = first_admin(addr, &hub_vault(&dir), "admin@example.com");
        match admin.req(SyncRequestBody::CreateAccount {
            email: "eve@example.com".into(),
            display_name: "Eve".into(),
            temporary_password: "temporary-1".into(),
        }) {
            SyncReplyBody::AccountCreated { user } => {
                assert_eq!(user.email, "eve@example.com");
                assert!(user.must_change_password, "admin-made accounts have a temporary password");
                assert!(!user.is_server_admin);
            }
            other => panic!("admin create: {other:?}"),
        }
        // The admin is still signed in as themselves.
        assert!(matches!(admin.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));

        let (mut eve, reply) = login_with(addr, "eve@example.com", "temporary-1");
        match reply {
            SyncReplyBody::AuthOk { user, .. } => assert!(user.must_change_password),
            other => panic!("eve login: {other:?}"),
        }
        // Everything but ChangePassword is refused.
        assert_eq!(eve.err(SyncRequestBody::ListTeams), SyncErrorCode::PasswordChangeRequired);
        assert_eq!(
            eve.err(SyncRequestBody::GetDocument { doc_id: "nope".into() }),
            SyncErrorCode::PasswordChangeRequired
        );
        assert_eq!(
            eve.err(SyncRequestBody::CreateTeam { name: "T".into(), description: String::new() }),
            SyncErrorCode::PasswordChangeRequired
        );
        assert_eq!(eve.req(SyncRequestBody::Ping), SyncReplyBody::Pong);

        // Wrong current password, same password, password rule.
        assert!(matches!(
            change_password(&mut eve, "wrong-password", "brand-new-pass"),
            SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }
        ));
        assert!(matches!(
            change_password(&mut eve, "temporary-1", "temporary-1"),
            SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }
        ));
        match change_password(&mut eve, "temporary-1", "short") {
            SyncReplyBody::Error { code, message } => {
                assert_eq!(code, SyncErrorCode::InvalidCredentials);
                assert!(message.contains("at least 8 characters"), "{message}");
            }
            other => panic!("short password accepted: {other:?}"),
        }

        // The change: same session, flag cleared, normal access.
        match change_password(&mut eve, "temporary-1", "eves-own-password") {
            SyncReplyBody::AuthOk { token, user } => {
                assert_eq!(token, eve.token, "the changing session is kept");
                assert!(!user.must_change_password);
            }
            other => panic!("change: {other:?}"),
        }
        assert!(matches!(eve.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
        eve.ok(SyncRequestBody::CreateTeam { name: "Eve's".into(), description: String::new() });

        // The temporary password is gone; the new one signs in without the flag.
        let (_, reply) = login_with(addr, "eve@example.com", "temporary-1");
        assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
        let (_, reply) = login_with(addr, "eve@example.com", "eves-own-password");
        match reply {
            SyncReplyBody::AuthOk { user, .. } => assert!(!user.must_change_password),
            other => panic!("login with the new password: {other:?}"),
        }
    }
}

/// `ChangePassword` needs the current password, applies the shared rule, keeps the
/// changing session and revokes the account's other sessions; the old password then fails.
#[test]
fn hub_change_password_revokes_other_sessions() {
    let addr = start(true);
    let mut a1 = Client::register(addr, "alice@example.com");
    let a2 = Client::login(addr, "alice@example.com");
    let bob = Client::register(addr, "bob@example.com");

    match change_password(&mut a1, "not-my-password", "new-password-1") {
        SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::InvalidCredentials),
        other => panic!("wrong current password accepted: {other:?}"),
    }
    match change_password(&mut a1, "correct horse", "1234567") {
        SyncReplyBody::Error { code, message } => {
            assert_eq!(code, SyncErrorCode::InvalidCredentials);
            assert!(message.contains("at least 8 characters"), "{message}");
        }
        other => panic!("short password accepted: {other:?}"),
    }
    // Nothing was changed by the refused attempts.
    let mut probe = Client::connect(addr);
    assert!(matches!(
        probe.req(SyncRequestBody::ResumeSession { token: a2.token.clone() }),
        SyncReplyBody::AuthOk { .. }
    ));

    match change_password(&mut a1, "correct horse", "new-password-1") {
        SyncReplyBody::AuthOk { token, user } => {
            assert_eq!(token, a1.token);
            assert_eq!(user.user_id, a1.uid());
        }
        other => panic!("change: {other:?}"),
    }
    // This session still works; the other one is revoked; bob is untouched.
    assert!(matches!(a1.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
    let mut c = Client::connect(addr);
    assert_eq!(c.err(SyncRequestBody::ResumeSession { token: a2.token.clone() }), SyncErrorCode::InvalidCredentials);
    let mut c = Client::connect(addr);
    assert!(matches!(c.req(SyncRequestBody::ResumeSession { token: a1.token.clone() }), SyncReplyBody::AuthOk { .. }));
    let mut c = Client::connect(addr);
    assert!(matches!(c.req(SyncRequestBody::ResumeSession { token: bob.token.clone() }), SyncReplyBody::AuthOk { .. }));

    let (_, reply) = login_with(addr, "alice@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    let (_, reply) = login_with(addr, "alice@example.com", "new-password-1");
    assert!(matches!(reply, SyncReplyBody::AuthOk { .. }));

    // Not signed in: refused.
    let mut anon = Client::connect(addr);
    assert_eq!(
        anon.err(SyncRequestBody::ChangePassword { current_password: "x".into(), new_password: "yyyyyyyy".into() }),
        SyncErrorCode::NotAuthenticated
    );
}

fn encode_test_image(w: u32, h: u32, format: image::ImageFormat) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).expect("encode test image");
    out.into_inner()
}

fn update_profile(c: &mut Client, display_name: Option<&str>, avatar: AvatarChange) -> SyncReplyBody {
    c.req(SyncRequestBody::UpdateProfile {
        patch: ProfilePatch { display_name: display_name.map(str::to_string), avatar },
    })
}

fn find_user(c: &mut Client, query: &str) -> UserInfo {
    match c.req(SyncRequestBody::SearchUsers { query: query.into() }) {
        SyncReplyBody::Users(u) => u.into_iter().next().expect("user found"),
        other => panic!("search: {other:?}"),
    }
}

/// A user changes display name (validated) and picture (PNG / JPEG up to 1 MiB,
/// re-encoded by the hub to a 128x128 PNG); other users see both in `UserInfo`.
#[test]
fn hub_update_profile_name_and_picture() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    alice.ok(SyncRequestBody::CreateTeam { name: "Design".into(), description: String::new() });
    let team_id = match alice.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => t[0].team_id.clone(),
        other => panic!("teams: {other:?}"),
    };
    alice.ok(SyncRequestBody::AddTeamMember { team_id, email: "bob@example.com".into(), role: TeamRole::Member });
    bob.events.clear();

    // Display name rule.
    for bad in ["", "   ", "tab\tname", &"x".repeat(MAX_DISPLAY_NAME_CHARS + 1)] {
        match update_profile(&mut alice, Some(bad), AvatarChange::Keep) {
            SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::InvalidObject, "{bad:?}"),
            other => panic!("{bad:?} accepted: {other:?}"),
        }
    }
    match update_profile(&mut alice, Some("  Alice Liddell "), AvatarChange::Keep) {
        SyncReplyBody::Users(u) => {
            assert_eq!(u[0].display_name, "Alice Liddell");
            assert!(u[0].avatar_png.is_none());
        }
        other => panic!("rename: {other:?}"),
    }
    assert_eq!(find_user(&mut bob, "alice@example.com").display_name, "Alice Liddell");
    assert!(bob.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::TeamsChanged)).is_some(), "team-mates refresh");

    // Pictures: not an image, wrong format, too large -> refused, nothing stored.
    let mut bmp = b"BM".to_vec();
    bmp.extend([0u8; 64]);
    let too_big = vec![0u8; MAX_AVATAR_UPLOAD_BYTES + 1];
    for (what, bytes) in [("garbage", b"definitely not a picture".to_vec()), ("bmp", bmp), ("too big", too_big)] {
        match update_profile(&mut alice, None, AvatarChange::Set(bytes)) {
            SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::InvalidObject, "{what}"),
            other => panic!("{what} accepted: {other:?}"),
        }
    }
    assert!(find_user(&mut bob, "alice@example.com").avatar_png.is_none());

    // PNG and JPEG are re-encoded to a 128 x 128 PNG.
    for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
        let upload = encode_test_image(300, 200, format);
        let stored = match update_profile(&mut alice, None, AvatarChange::Set(upload.clone())) {
            SyncReplyBody::Users(u) => u[0].avatar_png.clone().expect("picture stored"),
            other => panic!("{format:?} picture: {other:?}"),
        };
        assert_ne!(stored, upload, "never stored verbatim");
        assert_eq!(image::guess_format(&stored).unwrap(), image::ImageFormat::Png);
        let decoded = image::load_from_memory(&stored).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (AVATAR_SIZE_PX, AVATAR_SIZE_PX));
        let seen = find_user(&mut bob, "alice@example.com");
        assert_eq!(seen.avatar_png.as_deref(), Some(stored.as_slice()), "other users see the picture");
        assert_eq!(seen.display_name, "Alice Liddell", "the name is kept");
    }

    // The signed-in account sees its own profile on the next sign-in too; removing works.
    let again = Client::login(addr, "alice@example.com");
    assert!(again.user.as_ref().unwrap().avatar_png.is_some());
    match update_profile(&mut alice, None, AvatarChange::Remove) {
        SyncReplyBody::Users(u) => assert!(u[0].avatar_png.is_none()),
        other => panic!("remove: {other:?}"),
    }
    assert!(find_user(&mut bob, "alice@example.com").avatar_png.is_none());
}

fn signed_out(c: &mut Client) -> Option<String> {
    match c.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::SignedOut { .. })) {
        Some(SyncEvent::SignedOut { reason }) => Some(reason),
        _ => None,
    }
}

/// Revoking a user's sessions (password change, admin reset, revoke, account deletion)
/// sends `SignedOut` to their live connections and refuses their next request.
#[test]
fn hub_revoking_sessions_signs_out_live_connections() {
    let (addr, dir) = start_with(|_| {});
    let mut admin = first_admin(addr, &hub_vault(&dir), "admin@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut bob2 = Client::login(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");
    let bob_id = bob.uid();

    // Password change: the other connection is signed out, the changing one stays.
    assert!(matches!(change_password(&mut bob, "correct horse", "bobs-new-password"), SyncReplyBody::AuthOk { .. }));
    assert!(signed_out(&mut bob2).is_some(), "bob's other connection gets SignedOut");
    assert_eq!(bob2.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
    assert!(signed_out(&mut bob).is_none(), "the changing connection is not signed out");

    // Only server admins reset, revoke others or delete.
    assert_eq!(
        carol.err(SyncRequestBody::ResetPassword { user_id: bob_id.clone(), temporary_password: "temporary-2".into() }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(carol.err(SyncRequestBody::RevokeSessions { user_id: bob_id.clone() }), SyncErrorCode::Forbidden);
    assert_eq!(carol.err(SyncRequestBody::DeleteUser { user_id: bob_id.clone() }), SyncErrorCode::Forbidden);
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));

    // Admin reset: every connection of bob is signed out; the temporary password must be changed.
    assert_eq!(
        admin.err(SyncRequestBody::ResetPassword { user_id: bob_id.clone(), temporary_password: "short".into() }),
        SyncErrorCode::InvalidCredentials
    );
    match admin.req(SyncRequestBody::ResetPassword { user_id: bob_id.clone(), temporary_password: "temporary-2".into() }) {
        SyncReplyBody::Users(u) => assert!(u[0].must_change_password),
        other => panic!("reset: {other:?}"),
    }
    assert!(signed_out(&mut bob).is_some());
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let mut c = Client::connect(addr);
    assert_eq!(c.err(SyncRequestBody::ResumeSession { token: bob.token.clone() }), SyncErrorCode::InvalidCredentials);
    let (_, reply) = login_with(addr, "bob@example.com", "bobs-new-password");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    let (mut bob, reply) = login_with(addr, "bob@example.com", "temporary-2");
    assert!(matches!(reply, SyncReplyBody::AuthOk { ref user, .. } if user.must_change_password));
    assert!(matches!(change_password(&mut bob, "temporary-2", "bobs-third-password"), SyncReplyBody::AuthOk { .. }));

    // Admin revoke: all sessions; a user revoking their own keeps the current one.
    let (mut bob2, _) = login_with(addr, "bob@example.com", "bobs-third-password");
    bob.ok(SyncRequestBody::RevokeSessions { user_id: bob_id.clone() });
    assert!(signed_out(&mut bob2).is_some());
    assert_eq!(bob2.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
    admin.ok(SyncRequestBody::RevokeSessions { user_id: bob_id.clone() });
    assert!(signed_out(&mut bob).is_some());
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert!(matches!(admin.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)), "the admin is untouched");

    // Account deletion: signed out, cannot sign in again, documents move to the admin.
    let doc = carol.create_doc("Carol's part");
    assert_eq!(admin.err(SyncRequestBody::DeleteUser { user_id: admin.uid() }), SyncErrorCode::Forbidden);
    admin.ok(SyncRequestBody::DeleteUser { user_id: carol.uid() });
    let reason = signed_out(&mut carol).expect("carol is signed out");
    assert!(reason.contains("deleted"), "{reason}");
    assert_eq!(carol.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let (_, reply) = login_with(addr, "carol@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    match admin.req(SyncRequestBody::GetDocument { doc_id: doc }) {
        SyncReplyBody::Document(info) => {
            assert!(matches!(info.owner, DocOwner::User { ref user_id, .. } if *user_id == admin.uid()));
        }
        other => panic!("moved document: {other:?}"),
    }
}

/// Starts a hub with a session lifetime and returns its address and a second handle on its vault
/// file (the out-of-process admin path: changes made there reach live connections
/// only through the hub's per-request session check).
fn start_with_vault(session_ttl_days: u32) -> (SocketAddr, Vault) {
    let dir = std::env::temp_dir().join(format!("inventia-hub-test-{}", new_random_id()));
    let cfg = HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        registration_open: true,
        session_ttl_days,
        ..HubConfig::default()
    };
    let addr = start_hub(cfg).expect("hub starts").local_addr;
    let vault = Vault::open(&dir.join("hub.sqlite3")).expect("second vault handle");
    (addr, vault)
}

/// A signed-in connection's session is re-checked on every request and on `Ping`:
/// an expired session, a session deleted outside the hub and a disabled account are refused,
/// with `SignedOut`, instead of staying authorized for the life of the socket.
#[test]
fn hub_rechecks_the_session_on_every_request() {
    // Expired: a zero-day lifetime expires at once; Ping does not keep it alive.
    let (addr, _vault) = start_with_vault(0);
    let mut c = Client::connect(addr);
    match c.req(SyncRequestBody::Register {
        email: "alice@example.com".into(),
        display_name: "Alice".into(),
        password: "correct horse".into(),
    }) {
        SyncReplyBody::AuthOk { .. } => {}
        other => panic!("register: {other:?}"),
    }
    assert_eq!(c.req(SyncRequestBody::Ping), SyncReplyBody::Pong);
    assert!(signed_out(&mut c).is_some(), "Ping notices the expired session");
    assert_eq!(c.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let mut c = Client::connect(addr);
    match c.req(SyncRequestBody::Login { email: "alice@example.com".into(), password: "correct horse".into() }) {
        SyncReplyBody::AuthOk { .. } => {}
        other => panic!("login: {other:?}"),
    }
    assert_eq!(c.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated, "expired session refused");
    assert!(signed_out(&mut c).is_some());

    // Revoked or disabled outside the hub (admin shell on the hub's data folder).
    let (addr, vault) = start_with_vault(30);
    let mut admin = first_admin(addr, &vault, "admin@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
    vault.revoke_sessions(&bob.uid(), None).unwrap();
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert!(signed_out(&mut bob).is_some());

    let mut bob = Client::login(addr, "bob@example.com");
    vault.set_user_disabled(&bob.uid(), true).unwrap();
    assert_eq!(bob.req(SyncRequestBody::Ping), SyncReplyBody::Pong);
    assert!(signed_out(&mut bob).is_some(), "a disabled account is signed out");
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let (_, reply) = login_with(addr, "bob@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    assert!(vault.set_user_disabled(&admin.uid(), true).is_err(), "the last admin stays enabled");
    vault.set_user_disabled(&bob.uid(), false).unwrap();
    let mut bob = Client::login(addr, "bob@example.com");
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));
    assert!(matches!(admin.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)), "others are untouched");
}

/// The server-admin flag is re-read from the vault for every privileged request: after
/// it is revoked (here through a second vault handle, as the admin shell does), the
/// connection's next privileged request is refused without signing in again.
#[test]
fn hub_rereads_the_admin_flag_per_request() {
    let (addr, vault) = start_with_vault(30);
    let mut alice = first_admin(addr, &vault, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let carol = Client::register(addr, "carol@example.com");
    alice.ok(SyncRequestBody::CreateTeam { name: "Alice's team".into(), description: String::new() });
    let team_id = match alice.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => t[0].team_id.clone(),
        other => panic!("teams: {other:?}"),
    };
    let update_team = |c: &mut Client| {
        c.req(SyncRequestBody::UpdateTeam { team_id: team_id.clone(), name: "Renamed".into(), description: String::new() })
    };
    assert_eq!(bob.err(SyncRequestBody::RevokeSessions { user_id: carol.uid() }), SyncErrorCode::Forbidden);

    // Promoted while connected: effective on the next request.
    vault.set_server_admin(&bob.uid(), true).unwrap();
    bob.ok(SyncRequestBody::RevokeSessions { user_id: carol.uid() });
    assert_eq!(update_team(&mut bob), SyncReplyBody::Ok, "server admins manage any team");

    // Revoked while connected: the very next privileged request is refused.
    vault.set_server_admin(&bob.uid(), false).unwrap();
    assert_eq!(bob.err(SyncRequestBody::RevokeSessions { user_id: carol.uid() }), SyncErrorCode::Forbidden);
    match update_team(&mut bob) {
        SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::Forbidden),
        other => panic!("team admin check used a stale flag: {other:?}"),
    }
    assert_eq!(
        bob.err(SyncRequestBody::ResetPassword { user_id: carol.uid(), temporary_password: "temporary-3".into() }),
        SyncErrorCode::Forbidden
    );
    assert!(matches!(bob.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)), "still signed in");
    assert!(vault.set_server_admin(&alice.uid(), false).is_err(), "the last admin cannot be demoted");

    // Register by a former admin is not an admin-created account: it signs that connection in
    // as the new account instead of returning `Users`.
    match bob.req(SyncRequestBody::Register {
        email: "dave@example.com".into(),
        display_name: "Dave".into(),
        password: "correct horse".into(),
    }) {
        SyncReplyBody::AuthOk { user, .. } => assert!(!user.must_change_password),
        other => panic!("register by a former admin: {other:?}"),
    }
}

/// One commit on top of `parent` (`parent_objs`: the objects of it and all its ancestors) authored by `author_id`;
/// returns its hash and its own closure (commit + content).
fn commit_on(doc_id: &str, parent: &str, parent_objs: &[WireObject], author_id: &str, msg: &str) -> (ObjectHash, Vec<WireObject>) {
    let v = Vault::open_in_memory().expect("scratch vault");
    v.create_document(&DocRecord {
        doc_id: doc_id.into(),
        name: "scratch".into(),
        description: String::new(),
        owner: DocOwner::User { user_id: author_id.into(), email: String::new() },
        remote_id: LOCAL_REMOTE_ID.into(),
        created_at_ms: 1,
        modified_at_ms: 1,
        modified_by: String::new(),
        is_public: false,
        is_library: false,
        trashed: false,
        default_branch: "main".into(),
        available_offline: false,
    })
    .expect("scratch doc");
    v.put_wire_objects(parent_objs).expect("parent objects");
    assert_eq!(
        v.apply_ref_ops(doc_id, &[RefOp::SetBranch { name: "main".into(), expected: None, new: parent.into() }]).unwrap(),
        Ok(())
    );
    let mut state = v.state_at(parent).unwrap();
    state.custom_scripts.push(CustomScriptManifest {
        uuid: format!("fs-{msg}"),
        name: msg.into(),
        description: String::new(),
        author_email: String::new(),
        script_py: "pass".into(),
        params: vec![],
    });
    let meta = CommitMeta {
        author_id: author_id.into(),
        author_email: String::new(),
        message: msg.into(),
        kind: CommitKind::Edit,
        active_tab_id: 1,
        extra_parents: vec![],
    };
    let c = v.commit_state(doc_id, "main", Some(parent), &state, meta, false).expect("commit").hash;
    let mut hashes = vec![c.clone()];
    hashes.extend(v.commit_content_hashes(&c).expect("content"));
    (c.clone(), v.export_objects(&hashes).expect("export"))
}

/// An editor cannot push commits (not yet on the hub) that another account authored;
/// pointing a branch at commits already on the hub, and the editor's own commits on top of
/// them, still work.
#[test]
fn hub_refuses_new_commits_authored_by_another_account() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let doc = alice.create_doc("Shared");
    alice.share(&doc, &bob, ShareRole::Editor.base_permissions());
    let h = make_history(&doc, &alice);
    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
    });

    // Bob uploads commits Alice made (c2, never pushed) and tries to publish them.
    bob.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs2.clone() });
    for op in [
        RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c2.clone() },
        RefOp::SetBranch { name: "bob".into(), expected: None, new: h.c2.clone() },
    ] {
        assert_eq!(bob.err(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![op] }), SyncErrorCode::Forbidden);
    }
    let version = VersionRef {
        name: "V1".into(),
        description: String::new(),
        commit: h.c2.clone(),
        created_by: bob.email(),
        created_at_ms: 1,
        branch: "main".into(),
    };
    assert_eq!(
        bob.err(SyncRequestBody::UpdateRefs { doc_id: doc.clone(), ops: vec![RefOp::CreateVersion { version }] }),
        SyncErrorCode::Forbidden
    );
    // A commit of Bob's own on top of Alice's unpushed one is refused too.
    let (forged_on_c2, objs) = commit_on(&doc, &h.c2, &[h.objs1.clone(), h.objs2.clone()].concat(), &bob.uid(), "bob on c2");
    bob.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: objs });
    assert_eq!(
        bob.err(SyncRequestBody::UpdateRefs {
            doc_id: doc.clone(),
            ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: forged_on_c2 }],
        }),
        SyncErrorCode::Forbidden
    );
    assert_eq!(alice.refs(&doc).branches, vec![("main".to_string(), h.c1.clone())], "nothing changed");

    // Commits already on the hub: a branch at Alice's c1 and Bob's own commit on top of it.
    bob.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "bob".into(), expected: None, new: h.c1.clone() }],
    });
    let (own, objs) = commit_on(&doc, &h.c1, &h.objs1, &bob.uid(), "bob on c1");
    bob.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: objs });
    bob.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: own.clone() }],
    });
    // Alice can still publish her own c2 (on a branch).
    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs2.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "alice".into(), expected: None, new: h.c2.clone() }],
    });
    let refs = alice.refs(&doc);
    assert!(refs.branches.contains(&("main".to_string(), own)));
    assert!(refs.branches.contains(&("alice".to_string(), h.c2.clone())));
}

/// A ref of a document can only point at that document's own history or at commits
/// uploaded for it on the same connection; version metadata comes from the hub; another
/// document's history cannot be read through a document you can edit.
#[test]
fn hub_refs_stay_inside_the_document_history() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let doc_a = alice.create_doc("Secret A");
    let ha = make_history(&doc_a, &alice);
    for objs in [&ha.objs1, &ha.objs2] {
        alice.ok(SyncRequestBody::PutObjects { doc_id: doc_a.clone(), objects: objs.clone() });
    }
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc_a.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: ha.c2.clone() }],
    });
    let doc_b = alice.create_doc("Shared B");
    alice.share(&doc_b, &bob, ShareRole::Editor.base_permissions());

    // Pointing doc B at doc A's commits without uploading them for B (new connection) is refused.
    let mut alice2 = Client::login(addr, "alice@example.com");
    let version = |commit: &str| VersionRef {
        name: "Leak".into(),
        description: String::new(),
        commit: commit.into(),
        created_by: "mallory@example.com".into(),
        created_at_ms: 1,
        branch: "main".into(),
    };
    for op in [
        RefOp::SetBranch { name: "main".into(), expected: None, new: ha.c2.clone() },
        RefOp::CreateVersion { version: version(&ha.c1) },
    ] {
        assert_eq!(alice2.err(SyncRequestBody::UpdateRefs { doc_id: doc_b.clone(), ops: vec![op] }), SyncErrorCode::MissingObjects);
    }
    // Uploads for another document do not count either.
    alice2.ok(SyncRequestBody::PutObjects { doc_id: doc_a.clone(), objects: ha.objs1.clone() });
    assert_eq!(
        alice2.err(SyncRequestBody::UpdateRefs { doc_id: doc_b.clone(), ops: vec![RefOp::CreateVersion { version: version(&ha.c1) }] }),
        SyncErrorCode::MissingObjects
    );
    let refs = alice.refs(&doc_b);
    assert!(refs.branches.is_empty() && refs.versions.is_empty(), "{refs:?}");
    // Bob (editor of B) cannot read A's history through B.
    assert_eq!(
        bob.err(SyncRequestBody::FetchCommits { doc_id: doc_b.clone(), heads: vec![ha.c2.clone()], have: vec![], limit: 10 }),
        SyncErrorCode::NotFound
    );

    // Uploaded for B on this connection: accepted; created_by / created_at are the hub's.
    alice2.ok(SyncRequestBody::PutObjects { doc_id: doc_b.clone(), objects: ha.objs1.clone() });
    let before = inventia_vault::now_ms();
    alice2.ok(SyncRequestBody::UpdateRefs { doc_id: doc_b.clone(), ops: vec![RefOp::CreateVersion { version: version(&ha.c1) }] });
    let refs = alice.refs(&doc_b);
    assert_eq!(refs.versions.len(), 1);
    assert_eq!(refs.versions[0].created_by, "alice@example.com");
    assert!(refs.versions[0].created_at_ms >= before);
    assert!(matches!(
        bob.req(SyncRequestBody::FetchCommits { doc_id: doc_b.clone(), heads: vec![ha.c1.clone()], have: vec![], limit: 10 }),
        SyncReplyBody::Commits { .. }
    ));
    assert_eq!(
        bob.err(SyncRequestBody::FetchCommits { doc_id: doc_b.clone(), heads: vec![ha.c2.clone()], have: vec![], limit: 10 }),
        SyncErrorCode::NotFound
    );
}

// ---------------------------------------------------------------------------------------------
// Auth & connections
// ---------------------------------------------------------------------------------------------

/// A second `Hello` after the handshake is refused (no skipped version check), and the
/// node's id / name are validated before they reach the log.
#[test]
fn hub_refuses_a_second_hello_and_bad_node_identities() {
    let addr = start(true);
    let mut c = Client::connect(addr);
    let code = c.err(SyncRequestBody::Hello { protocol_version: 999, node_id: "node".into(), node_name: "n".into() });
    assert_eq!(code, SyncErrorCode::ProtocolMismatch, "a second Hello is never answered with Welcome");
    c.assert_closed();
    let mut c = Client::connect(addr);
    let code =
        c.err(SyncRequestBody::Hello { protocol_version: CLOUD_PROTOCOL_VERSION, node_id: "node".into(), node_name: "n".into() });
    assert_eq!(code, SyncErrorCode::ProtocolMismatch);
    c.assert_closed();

    let long_id = "x".repeat(200);
    let long_name = "n".repeat(300);
    for (node_id, node_name) in [
        ("", "ok name"),
        (long_id.as_str(), "ok name"),
        ("bad id with spaces", "ok name"),
        ("node", ""),
        ("node", "line\nbreak: fake log entry"),
        ("node", "esc\u{1b}[31m"),
        ("node", long_name.as_str()),
    ] {
        let mut c = Client::raw(addr);
        let code = c.err(SyncRequestBody::Hello {
            protocol_version: CLOUD_PROTOCOL_VERSION,
            node_id: node_id.into(),
            node_name: node_name.into(),
        });
        assert_eq!(code, SyncErrorCode::ProtocolMismatch, "{node_id:?} / {node_name:?}");
        c.assert_closed();
    }
    // Real identities (a uuid-like id, a unicode name) still work.
    let mut c = Client::raw(addr);
    assert!(matches!(
        c.req(SyncRequestBody::Hello {
            protocol_version: CLOUD_PROTOCOL_VERSION,
            node_id: "3f2a-91c0_node.local:1".into(),
            node_name: "Werkstatt-Rechner (Jürgen) Ø".into(),
        }),
        SyncReplyBody::Welcome { .. }
    ));
}

/// Starts a hub on a fresh data directory with `edit` applied to the test configuration.
fn start_with(edit: impl FnOnce(&mut HubConfig)) -> (SocketAddr, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("inventia-hub-test-{}", new_random_id()));
    let mut cfg = HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        ..HubConfig::default()
    };
    edit(&mut cfg);
    (start_hub(cfg).expect("hub starts").local_addr, dir)
}

/// The hub honours `max_clients` and tells the excess peer why (an `Error` frame) instead
/// of dropping the socket; a closed connection frees its slot.
#[test]
fn hub_caps_connections_and_tells_refused_peers() {
    let (addr, _) = start_with(|c| c.max_clients = 2);
    let a = Client::connect(addr);
    let mut b = Client::connect(addr);
    let mut c = Client::raw(addr);
    c.send(1, SyncRequestBody::Hello { protocol_version: CLOUD_PROTOCOL_VERSION, node_id: "n".into(), node_name: "n".into() });
    match c.read(Duration::from_secs(5)) {
        Some(ServerResponse::Error { message }) => assert!(message.contains("too many connections"), "{message}"),
        other => panic!("expected an Error frame for the third connection, got {other:?}"),
    }
    c.assert_closed();
    assert_eq!(b.req(SyncRequestBody::Ping), SyncReplyBody::Pong, "admitted connections are untouched");
    drop(a);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut c = Client::raw(addr);
        c.send(1, SyncRequestBody::Hello { protocol_version: CLOUD_PROTOCOL_VERSION, node_id: "n".into(), node_name: "n".into() });
        match c.read(Duration::from_secs(5)) {
            Some(ServerResponse::Sync(SyncResponse::Reply { body: SyncReplyBody::Welcome { .. }, .. })) => break,
            Some(ServerResponse::Error { .. }) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            other => panic!("a freed slot must admit a new connection, got {other:?}"),
        }
    }
}

/// Per-address cap of `ConnLimits` (loopback peers only count toward the total), slots
/// released when the permit is dropped.
#[test]
fn hub_connection_limits_per_ip_and_total() {
    use super::{ConnLimits, ConnRefusal};
    use std::net::IpAddr;
    let lan: IpAddr = "192.168.1.20".parse().unwrap();
    let other: IpAddr = "10.0.0.7".parse().unwrap();
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    let limits = ConnLimits::new(5, 2);
    let p1 = limits.try_admit(Some(lan)).unwrap();
    let _p2 = limits.try_admit(Some(lan)).unwrap();
    assert_eq!(limits.try_admit(Some(lan)).err(), Some(ConnRefusal::PerIp));
    let _o = limits.try_admit(Some(other)).unwrap();
    let _l1 = limits.try_admit(Some(local)).unwrap();
    let _l2 = limits.try_admit(Some(local)).unwrap();
    assert_eq!(limits.active(), 5);
    assert_eq!(limits.try_admit(Some(local)).err(), Some(ConnRefusal::Full));
    drop(p1);
    assert_eq!(limits.active(), 4);
    let _p3 = limits.try_admit(Some(lan)).expect("the freed per-address slot is usable");
    assert_eq!(limits.try_admit(None).err(), Some(ConnRefusal::Full));
}

/// Self-registers `n` accounts on `addr` at the same time; returns the replies.
fn register_concurrently(addr: SocketAddr, n: usize, tag: &str) -> Vec<SyncReplyBody> {
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let email = format!("{tag}{i}@example.com");
            std::thread::spawn(move || {
                let mut c = Client::connect(addr);
                c.req(SyncRequestBody::Register { email, display_name: "Racer".into(), password: "correct horse".into() })
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().expect("register thread")).collect()
}

/// No network request creates a server admin. An invite-only hub without accounts refuses
/// every `Register`, also many at once (no first-account race); on an open hub nobody who
/// registers first becomes admin.
#[test]
fn hub_registration_never_creates_a_server_admin() {
    let (addr, _) = start_with(|c| c.registration_open = false);
    for reply in register_concurrently(addr, 8, "closed") {
        assert!(
            matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::RegistrationClosed, .. }),
            "invite-only hub accepted a registration: {reply:?}"
        );
    }
    let (addr, _) = start_with(|_| {});
    for reply in register_concurrently(addr, 6, "open") {
        match reply {
            SyncReplyBody::AuthOk { user, .. } => assert!(!user.is_server_admin, "{} became server admin", user.email),
            other => panic!("open registration: {other:?}"),
        }
    }
}

/// Second handle on the hub vault in `dir` (what the admin tools on the hub machine open).
fn hub_vault(dir: &std::path::Path) -> Vault {
    Vault::open(&dir.join("hub.sqlite3")).expect("hub vault")
}

/// The hub's first server admin, made like `inventia-server admin user create --admin` (on the hub's vault),
/// signed in with its temporary password changed to "correct horse".
fn first_admin(addr: SocketAddr, vault: &Vault, email: &str) -> Client {
    let (user, temporary) = super::create_first_admin(vault, email, "").expect("first admin");
    assert!(user.is_server_admin && user.must_change_password);
    let (mut c, reply) = login_with(addr, email, &temporary);
    assert!(matches!(reply, SyncReplyBody::AuthOk { ref user, .. } if user.must_change_password), "{reply:?}");
    match change_password(&mut c, &temporary, "correct horse") {
        SyncReplyBody::AuthOk { token, user } => {
            c.token = token;
            c.user = Some(user);
        }
        other => panic!("first admin password change: {other:?}"),
    }
    c
}

/// The first server admin is made on the hub machine (temporary password, once);
/// admins create accounts with `CreateAccount` -> `AccountCreated` (others get `Forbidden`).
#[test]
fn hub_first_admin_from_the_hub_machine_and_create_account() {
    let (addr, dir) = start_with(|c| c.registration_open = false);
    let tool = super::admin::AdminTool::open(&dir).expect("admin tools");
    let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let out = tool.run(&words(&["user", "create", "root@example.com", "--admin"]), &mut |_| false).expect("first admin");
    let temporary = out.lines().find_map(|l| l.strip_prefix("Temporary password: ")).expect("password printed").to_string();
    let user = hub_vault(&dir).find_user_by_email("root@example.com").unwrap().unwrap();
    assert!(user.is_server_admin && user.must_change_password);
    assert_eq!(temporary.len(), 32, "random temporary password");
    let err = super::create_first_admin(&hub_vault(&dir), "second@example.com", "").unwrap_err();
    assert!(err.contains("already exists"), "{err}");
    let (mut root, reply) = login_with(addr, "root@example.com", &temporary);
    assert!(matches!(reply, SyncReplyBody::AuthOk { .. }));
    let create = SyncRequestBody::CreateAccount {
        email: "eve@example.com".into(),
        display_name: "Eve".into(),
        temporary_password: "temporary-1".into(),
    };
    assert_eq!(root.err(create.clone()), SyncErrorCode::PasswordChangeRequired, "the temporary password first");
    assert!(matches!(change_password(&mut root, &temporary, "roots-own-password"), SyncReplyBody::AuthOk { .. }));
    match root.req(create.clone()) {
        SyncReplyBody::AccountCreated { user } => assert!(user.must_change_password && !user.is_server_admin),
        other => panic!("create account: {other:?}"),
    }
    assert_eq!(root.err(create), SyncErrorCode::AlreadyExists);
    let bad = SyncRequestBody::CreateAccount { email: "x@example.com".into(), display_name: "X".into(), temporary_password: "short".into() };
    assert_eq!(root.err(bad), SyncErrorCode::InvalidCredentials);

    let (mut eve, _) = login_with(addr, "eve@example.com", "temporary-1");
    assert!(matches!(change_password(&mut eve, "temporary-1", "eves-own-password"), SyncReplyBody::AuthOk { .. }));
    let by_eve = SyncRequestBody::CreateAccount {
        email: "mallory@example.com".into(),
        display_name: "M".into(),
        temporary_password: "temporary-2".into(),
    };
    assert_eq!(eve.err(by_eve), SyncErrorCode::Forbidden);
    let mut anon = Client::connect(addr);
    let by_anon = SyncRequestBody::CreateAccount {
        email: "mallory@example.com".into(),
        display_name: "M".into(),
        temporary_password: "temporary-2".into(),
    };
    assert_eq!(anon.err(by_anon), SyncErrorCode::NotAuthenticated);
}
/// Signing in again on a signed-in connection (Login / Register / ResumeSession with
/// another token) deletes the session it replaces instead of leaving it valid.
#[test]
fn hub_reauth_deletes_the_replaced_session() {
    let (addr, _) = start_with(|_| {});
    let mut c = Client::register(addr, "alice@example.com");
    let first = c.token.clone();
    let second = match c.req(SyncRequestBody::Login { email: "alice@example.com".into(), password: "correct horse".into() }) {
        SyncReplyBody::AuthOk { token, .. } => token,
        other => panic!("login: {other:?}"),
    };
    assert_ne!(first, second);
    let mut probe = Client::connect(addr);
    assert_eq!(probe.err(SyncRequestBody::ResumeSession { token: first }), SyncErrorCode::InvalidCredentials, "replaced session deleted");

    // Resume another session of the same account on this connection: `second` goes.
    let other = Client::login(addr, "alice@example.com");
    assert!(matches!(c.req(SyncRequestBody::ResumeSession { token: other.token.clone() }), SyncReplyBody::AuthOk { .. }));
    let mut probe = Client::connect(addr);
    assert_eq!(probe.err(SyncRequestBody::ResumeSession { token: second }), SyncErrorCode::InvalidCredentials);
    // Resuming the very session the connection already holds keeps it.
    assert!(matches!(c.req(SyncRequestBody::ResumeSession { token: other.token.clone() }), SyncReplyBody::AuthOk { .. }));
    assert!(matches!(c.req(SyncRequestBody::ListTeams), SyncReplyBody::Teams(_)));

    // Register on a signed-in connection: the old account's session on it is deleted too.
    let held = other.token.clone();
    match c.req(SyncRequestBody::Register { email: "bob@example.com".into(), display_name: "Bob".into(), password: "correct horse".into() }) {
        SyncReplyBody::AuthOk { user, .. } => assert_eq!(user.email, "bob@example.com"),
        other => panic!("register: {other:?}"),
    }
    let mut probe = Client::connect(addr);
    assert_eq!(probe.err(SyncRequestBody::ResumeSession { token: held }), SyncErrorCode::InvalidCredentials);
}

/// Failed sign-ins back off per account across connections: after 5 failures even
/// the right password is refused with `RateLimited` until the delay has passed.
#[test]
fn hub_sign_in_backoff_survives_reconnects() {
    let (addr, _) = start_with(|_| {});
    drop(Client::register(addr, "alice@example.com"));
    for _ in 0..5 {
        let (_, reply) = login_with(addr, "alice@example.com", "wrong password");
        assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }), "{reply:?}");
    }
    let (_, reply) = login_with(addr, "alice@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::RateLimited, .. }), "6th attempt after 5 failures: {reply:?}");
}

/// Hub with a [`FakeClock`] driving its sign-in backoff and registration limits.
fn start_clocked() -> (SocketAddr, std::sync::Arc<super::throttle::FakeClock>) {
    let dir = std::env::temp_dir().join(format!("inventia-hub-test-{}", new_random_id()));
    let cfg = HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "Test Hub".into(),
        ..HubConfig::default()
    };
    let clock = super::throttle::FakeClock::new();
    let tls = inventia_protocol::transport::TlsFiles::default();
    let addr = super::start_hub_with_clock(cfg, &tls, clock.clone()).expect("hub starts").local_addr;
    (addr, clock)
}

/// Sign-in backoff with a fake clock: the block lifts once its time has passed, doubles with each
/// further failure, a success clears the account's record; other accounts are not affected.
#[test]
fn hub_sign_in_backoff_lifts_with_time_and_doubles() {
    let (addr, clock) = start_clocked();
    drop(Client::register(addr, "alice@example.com"));
    drop(Client::register(addr, "bob@example.com"));
    let code = |email: &str, password: &str| match login_with(addr, email, password).1 {
        SyncReplyBody::Error { code, .. } => Some(code),
        SyncReplyBody::AuthOk { .. } => None,
        other => panic!("login: {other:?}"),
    };
    for _ in 0..5 {
        assert_eq!(code("alice@example.com", "wrong password"), Some(SyncErrorCode::InvalidCredentials));
    }
    assert_eq!(code("alice@example.com", "correct horse"), Some(SyncErrorCode::RateLimited), "blocked 1 s");
    assert_eq!(code("bob@example.com", "correct horse"), None, "another account is not blocked");
    clock.advance(Duration::from_millis(1100));
    assert_eq!(code("alice@example.com", "wrong password"), Some(SyncErrorCode::InvalidCredentials), "6th failure");
    clock.advance(Duration::from_millis(1100));
    assert_eq!(code("alice@example.com", "correct horse"), Some(SyncErrorCode::RateLimited), "now blocked 2 s");
    clock.advance(Duration::from_secs(1));
    assert_eq!(code("alice@example.com", "correct horse"), None, "allowed after the block");
    assert_eq!(code("alice@example.com", "wrong password"), Some(SyncErrorCode::InvalidCredentials), "success cleared it");
    assert_eq!(code("alice@example.com", "correct horse"), None);

    // A wrong current password on ChangePassword counts against the account too.
    let mut alice = Client::login(addr, "alice@example.com");
    for _ in 0..5 {
        assert!(matches!(
            change_password(&mut alice, "not my password", "new-password-1"),
            SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }
        ));
    }
    assert!(matches!(
        change_password(&mut alice, "correct horse", "new-password-1"),
        SyncReplyBody::Error { code: SyncErrorCode::RateLimited, .. }
    ));
    assert_eq!(code("alice@example.com", "correct horse"), Some(SyncErrorCode::RateLimited));
}

/// Registrations are limited per address (10 per hour; the hub's own clock moves).
#[test]
fn hub_limits_registrations_per_address() {
    let (addr, clock) = start_clocked();
    let register = |email: String| {
        let mut c = Client::connect(addr);
        c.req(SyncRequestBody::Register { email, display_name: "R".into(), password: "correct horse".into() })
    };
    for i in 0..super::throttle::REGISTRATIONS_PER_IP {
        assert!(matches!(register(format!("r{i}@example.com")), SyncReplyBody::AuthOk { .. }));
    }
    assert!(matches!(
        register("one-more@example.com".into()),
        SyncReplyBody::Error { code: SyncErrorCode::RateLimited, .. }
    ));
    clock.advance(super::throttle::REGISTRATION_WINDOW);
    assert!(matches!(register("one-more@example.com".into()), SyncReplyBody::AuthOk { .. }));
}

/// The throttle's keys and arithmetic (per address, loopback exempt, cap, forget).
#[test]
fn hub_throttle_keys_backoff_cap_and_forget() {
    use super::throttle::*;
    use std::net::IpAddr;
    let lan: IpAddr = "203.0.113.9".parse().unwrap();
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    assert_eq!(auth_keys(Some(" Alice@Example.com"), Some(local)), vec![ThrottleKey::Account("alice@example.com".into())]);
    assert_eq!(auth_keys(None, Some(lan)), vec![ThrottleKey::Ip(lan)]);
    assert_eq!(backoff_for(4), None);
    assert_eq!(backoff_for(5), Some(Duration::from_secs(1)));
    assert_eq!(backoff_for(7), Some(Duration::from_secs(4)));
    assert_eq!(backoff_for(40), Some(BACKOFF_MAX), "capped at 15 min");

    let clock = FakeClock::new();
    let t = AuthThrottle::new(clock.clone());
    // Per address: spraying many accounts from one address blocks the address.
    for i in 0..5 {
        let keys = auth_keys(Some(&format!("u{i}@x.io")), Some(lan));
        assert!(t.check(&keys).is_ok());
        t.record_failure(&keys);
    }
    assert!(t.check(&auth_keys(Some("fresh@x.io"), Some(lan))).is_err(), "the address is blocked");
    assert!(t.check(&auth_keys(Some("fresh@x.io"), Some(local))).is_ok(), "only that address");
    // Forgotten after an hour without failures.
    clock.advance(FORGET_AFTER);
    assert!(t.check(&auth_keys(None, Some(lan))).is_ok());
    t.record_failure(&auth_keys(None, Some(lan)));
    assert!(t.check(&auth_keys(None, Some(lan))).is_ok(), "the count started over");
}

/// At most `max` password hashes run at once; others wait, then give up.
#[test]
fn hub_hash_gate_caps_concurrent_hashes() {
    use super::throttle::HashGate;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let gate = std::sync::Arc::new(HashGate::new(2));
    let a = gate.acquire(Duration::ZERO).unwrap();
    let _b = gate.acquire(Duration::ZERO).unwrap();
    assert!(gate.acquire(Duration::from_millis(20)).is_none(), "a third hash is refused when busy");
    drop(a);
    assert!(gate.acquire(Duration::ZERO).is_some());
    drop(_b);
    let peak = std::sync::Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (gate, peak) = (gate.clone(), peak.clone());
            std::thread::spawn(move || {
                let _p = gate.acquire(Duration::from_secs(10)).expect("slot");
                peak.fetch_max(gate.busy(), Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(peak.load(Ordering::SeqCst) <= 2, "never more than 2 at once");
    assert_eq!(gate.busy(), 0);
}

/// Uploads `h`'s first commit to `doc_id` as branch `main` (owner `c`).
fn push_first_commit(c: &mut Client, doc_id: &str, h: &History) {
    c.ok(SyncRequestBody::PutObjects { doc_id: doc_id.into(), objects: h.objs1.clone() });
    c.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc_id.into(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
    });
}

fn fetch_objects(c: &mut Client, doc_id: &str, hashes: Vec<ObjectHash>) -> Vec<ObjectHash> {
    match c.req(SyncRequestBody::FetchObjects { doc_id: doc_id.into(), hashes }) {
        SyncReplyBody::Objects { objects: o, .. } => o.into_iter().map(|o| o.hash).collect(),
        other => panic!("fetch objects: {other:?}"),
    }
}

/// `FetchObjects` serves only objects of the named document's history (its commits and
/// their trees / tabs / features): naming a public document (anonymous) or one you may view
/// (signed in) does not open other documents' objects.
#[test]
fn hub_fetch_objects_stays_inside_the_named_document() {
    let (addr, _) = start_with(|_| {});
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let private = alice.create_doc("Secret part");
    let hp = make_history(&private, &alice);
    push_first_commit(&mut alice, &private, &hp);
    let public = bob.create_doc("Public part");
    let hb = make_history(&public, &bob);
    push_first_commit(&mut bob, &public, &hb);
    bob.req(SyncRequestBody::UpdateDocument {
        doc_id: public.clone(),
        patch: DocumentPatch { is_public: Some(true), ..Default::default() },
    });

    let secret: Vec<ObjectHash> = hp.objs1.iter().map(|o| o.hash.clone()).collect();
    let own: Vec<ObjectHash> = hb.objs1.iter().map(|o| o.hash.clone()).collect();
    let mut anon = Client::connect(addr);
    let mut got = fetch_objects(&mut anon, &public, own.clone());
    got.sort();
    let mut want = own.clone();
    want.sort();
    assert_eq!(got, want, "the public document's own objects are served");
    let foreign: Vec<ObjectHash> = secret.iter().filter(|h| !own.contains(h)).cloned().collect();
    assert!(!foreign.is_empty());
    assert!(fetch_objects(&mut anon, &public, foreign.clone()).is_empty(), "anonymous reader got another document's objects");
    assert!(fetch_objects(&mut bob, &public, foreign.clone()).is_empty(), "a viewer got another document's objects");
    // The owner reads them through their own document.
    assert_eq!(fetch_objects(&mut alice, &private, foreign.clone()).len(), foreign.len());
}

// ---------------------------------------------------------------------------------------------
// ACL and data exposure
// ---------------------------------------------------------------------------------------------

fn public_entry(c: &mut Client, doc_id: &str) -> Option<ShareEntry> {
    match c.req(SyncRequestBody::GetShares { doc_id: doc_id.into() }) {
        SyncReplyBody::Shares { entries, .. } => entries.into_iter().find(|e| e.principal == Principal::Public),
        other => panic!("shares: {other:?}"),
    }
}

/// Making a document public through `UpdateDocument` gives exactly the one
/// `PUBLIC_DEFAULT_PERMISSIONS`; an existing public grant is kept; un-publishing removes it.
#[test]
fn hub_public_patch_grants_exactly_the_public_default() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let doc = alice.create_doc("Public part");
    let public = |alice: &mut Client, on: bool| match alice.req(SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { is_public: Some(on), ..Default::default() },
    }) {
        SyncReplyBody::Document(d) => assert_eq!(d.is_public, on),
        other => panic!("{other:?}"),
    };
    public(&mut alice, true);
    assert_eq!(public_entry(&mut alice, &doc).expect("public entry").permissions, PUBLIC_DEFAULT_PERMISSIONS);
    public(&mut alice, false);
    assert!(public_entry(&mut alice, &doc).is_none());
    // A custom public grant survives a repeated "make public".
    alice.ok(SyncRequestBody::SetShare { doc_id: doc.clone(), principal: Principal::Public, permissions: Permissions::VIEW });
    public(&mut alice, true);
    assert_eq!(public_entry(&mut alice, &doc).expect("public entry").permissions, Permissions::VIEW);
}

/// Every handler validates document ids; ref names must equal their trimmed form;
/// display names with control characters are refused at registration and account creation.
#[test]
fn hub_validates_doc_ids_ref_names_and_display_names() {
    let (addr, dir) = start_with(|_| {});
    let mut alice = Client::register(addr, "alice@example.com");
    let doc = alice.create_doc("Part");
    let bad_ids = ["", "../etc", "a b", &"x".repeat(129)];
    for bad in bad_ids {
        let bad = bad.to_string();
        let bodies = vec![
            SyncRequestBody::GetDocument { doc_id: bad.clone() },
            SyncRequestBody::GetRefs { doc_id: bad.clone() },
            SyncRequestBody::GetShares { doc_id: bad.clone() },
            SyncRequestBody::UpdateDocument { doc_id: bad.clone(), patch: DocumentPatch::default() },
            SyncRequestBody::FetchObjects { doc_id: bad.clone(), hashes: vec![] },
            SyncRequestBody::Subscribe { doc_ids: vec![bad.clone()] },
            SyncRequestBody::Unsubscribe { doc_ids: vec![bad.clone()] },
            SyncRequestBody::Presence { doc_id: bad.clone(), presence: presence("alice@example.com") },
        ];
        for body in bodies {
            let what = format!("{body:?}");
            assert_eq!(alice.err(body), SyncErrorCode::InvalidObject, "{}", &what[..what.len().min(80)]);
        }
        let mut anon = Client::connect(addr);
        assert_eq!(anon.err(SyncRequestBody::GetDocument { doc_id: bad.clone() }), SyncErrorCode::InvalidObject);
        assert_eq!(anon.err(SyncRequestBody::Unsubscribe { doc_ids: vec![bad.clone()] }), SyncErrorCode::InvalidObject);
    }

    // Ref names: leading / trailing whitespace refused.
    let h = make_history(&doc, &alice);
    alice.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: h.objs1.clone() });
    for name in [" main", "main ", "\tdev"] {
        assert_eq!(
            alice.err(SyncRequestBody::UpdateRefs {
                doc_id: doc.clone(),
                ops: vec![RefOp::SetBranch { name: name.into(), expected: None, new: h.c1.clone() }],
            }),
            SyncErrorCode::InvalidObject,
            "{name:?}"
        );
        assert_eq!(
            alice.err(SyncRequestBody::UpdateDocument {
                doc_id: doc.clone(),
                patch: DocumentPatch { default_branch: Some(name.into()), ..Default::default() },
            }),
            SyncErrorCode::InvalidObject
        );
    }
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: None, new: h.c1.clone() }],
    });

    // Display names.
    for bad in ["bell\u{7}", "line\nbreak", &"x".repeat(MAX_DISPLAY_NAME_CHARS + 1)] {
        let mut c = Client::connect(addr);
        match c.req(SyncRequestBody::Register {
            email: format!("u{}@example.com", new_random_id()),
            display_name: bad.into(),
            password: "correct horse".into(),
        }) {
            SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::InvalidCredentials, "{bad:?}"),
            other => panic!("{bad:?} accepted: {other:?}"),
        }
    }
    let vault = hub_vault(&dir);
    let mut admin = first_admin(addr, &vault, "admin@example.com");
    match admin.req(SyncRequestBody::CreateAccount {
        email: "eve@example.com".into(),
        display_name: "Eve\u{1b}[31m".into(),
        temporary_password: "temporary pw".into(),
    }) {
        SyncReplyBody::Error { code, .. } => assert_eq!(code, SyncErrorCode::InvalidCredentials),
        other => panic!("control characters accepted: {other:?}"),
    }
}

fn doc_changed(c: &mut Client, doc_id: &str) -> Option<Option<DocumentInfo>> {
    let d = doc_id.to_string();
    match c.wait_event(Duration::from_secs(5), move |e| matches!(e, SyncEvent::DocumentChanged { doc_id, .. } if *doc_id == d)) {
        Some(SyncEvent::DocumentChanged { info, .. }) => Some(info),
        _ => None,
    }
}

fn teams_changed(c: &mut Client) -> bool {
    c.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::TeamsChanged)).is_some()
}

/// Team membership changes reach the documents of the team (owned by it or shared with
/// it): added members get `DocumentChanged` with access, removed members and members of a
/// deleted team get `DocumentChanged { info: None }` and lose their subscriptions, role changes
/// send the new permissions.
#[test]
fn hub_team_membership_changes_update_document_access() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let mut carol = Client::register(addr, "carol@example.com");
    alice.ok(SyncRequestBody::CreateTeam { name: "Design".into(), description: String::new() });
    let team_id = match alice.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => t[0].team_id.clone(),
        other => panic!("teams: {other:?}"),
    };
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: bob.email(), role: TeamRole::Member });
    // `shared`: alice's document shared with the team; `owned`: owned by the team.
    let shared = alice.create_doc("Shared with team");
    alice.ok(SyncRequestBody::SetShare {
        doc_id: shared.clone(),
        principal: Principal::Team { team_id: team_id.clone(), name: String::new() },
        permissions: Permissions::VIEW,
    });
    let owned = new_random_id();
    assert!(matches!(
        alice.req(SyncRequestBody::CreateDocument {
            doc_id: owned.clone(),
            name: "Team part".into(),
            description: String::new(),
            owner: DocOwner::Team { team_id: team_id.clone(), name: String::new() },
        }),
        SyncReplyBody::Document(_)
    ));
    let h = make_history(&shared, &alice);
    push_first_commit(&mut alice, &shared, &h);
    bob.ok(SyncRequestBody::Subscribe { doc_ids: vec![shared.clone(), owned.clone()] });
    bob.events.clear();
    carol.events.clear();

    // Added: carol is told she can now see both documents.
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: carol.email(), role: TeamRole::Member });
    assert!(teams_changed(&mut carol));
    assert!(matches!(doc_changed(&mut carol, &shared), Some(Some(i)) if i.my_permissions.can_view()), "added member: shared doc");
    assert!(matches!(doc_changed(&mut carol, &owned), Some(Some(i)) if i.my_permissions.can_view()), "added member: team doc");

    // Role change: bob gets the new permissions of the team document.
    alice.ok(SyncRequestBody::SetTeamMemberRole { team_id: team_id.clone(), user_id: bob.uid(), role: TeamRole::Guest });
    assert!(teams_changed(&mut bob));
    match doc_changed(&mut bob, &owned) {
        Some(Some(i)) => assert!(!i.my_permissions.can_edit(), "guest cannot edit"),
        other => panic!("role change not announced: {other:?}"),
    }

    // Removed: bob loses both documents and his subscriptions.
    alice.ok(SyncRequestBody::RemoveTeamMember { team_id: team_id.clone(), user_id: bob.uid() });
    assert!(teams_changed(&mut bob));
    assert_eq!(doc_changed(&mut bob, &shared), Some(None), "removed member: shared doc");
    assert_eq!(doc_changed(&mut bob, &owned), Some(None), "removed member: team doc");
    // Re-added, bob does not get ref updates until he subscribes again.
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team_id.clone(), email: bob.email(), role: TeamRole::Member });
    alice.ok(SyncRequestBody::PutObjects { doc_id: shared.clone(), objects: h.objs2.clone() });
    alice.ok(SyncRequestBody::UpdateRefs {
        doc_id: shared.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: h.c2.clone() }],
    });
    assert!(bob.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::RefsChanged(_))).is_none(), "subscription survived removal");

    // Deleted team: carol loses the shared document (not owned by the team) too.
    carol.events.clear();
    alice.ok(SyncRequestBody::DeleteTeam { team_id: team_id.clone() });
    assert!(teams_changed(&mut carol));
    assert_eq!(doc_changed(&mut carol, &shared), Some(None), "deleted team: shared doc");
    assert_eq!(doc_changed(&mut carol, &owned), Some(None), "deleted team: team doc");
}

fn create_team(c: &mut Client, name: &str) -> TeamId {
    c.ok(SyncRequestBody::CreateTeam { name: name.into(), description: String::new() });
    match c.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => t.into_iter().find(|t| t.name == name).expect("team").team_id,
        other => panic!("teams: {other:?}"),
    }
}

/// Ownership goes only to a team you admin or a user who already has access;
/// sharing with a team needs membership; a create retry passes only for the creator; unknown
/// permission bits are refused; "more rights than you" is judged on effective permissions.
#[test]
fn hub_owner_transfer_team_shares_retries_and_bits() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let carol = Client::register(addr, "carol@example.com");
    let doc = alice.create_doc("Bracket");
    let transfer = |to: &Client| SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { owner: Some(DocOwner::User { user_id: to.uid(), email: String::new() }), ..Default::default() },
    };

    // (a) No dumping documents on strangers.
    assert_eq!(alice.err(transfer(&carol)), SyncErrorCode::Forbidden, "transfer to a user without access");
    alice.share(&doc, &bob, Permissions::VIEW);
    match alice.req(transfer(&bob)) {
        SyncReplyBody::Document(d) => assert!(matches!(d.owner, DocOwner::User { ref user_id, .. } if *user_id == bob.uid())),
        other => panic!("transfer to a viewer: {other:?}"),
    }

    // (b) Sharing with someone else's team is refused (and does not reveal its name).
    let secret_team = create_team(&mut bob, "Secret");
    let mine = alice.create_doc("Mine");
    match alice.req(SyncRequestBody::SetShare {
        doc_id: mine.clone(),
        principal: Principal::Team { team_id: secret_team.clone(), name: String::new() },
        permissions: Permissions::VIEW,
    }) {
        SyncReplyBody::Error { code, message } => {
            assert_eq!(code, SyncErrorCode::NotFound);
            assert!(!message.contains("Secret"));
        }
        other => panic!("share with a foreign team: {other:?}"),
    }

    // (c) Only the creator's retry of CreateDocument is idempotent.
    let team = create_team(&mut alice, "Design");
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team.clone(), email: bob.email(), role: TeamRole::Admin });
    let team_doc = new_random_id();
    let create = |name: &str| SyncRequestBody::CreateDocument {
        doc_id: team_doc.clone(),
        name: name.into(),
        description: String::new(),
        owner: DocOwner::Team { team_id: team.clone(), name: String::new() },
    };
    assert!(matches!(alice.req(create("Team part")), SyncReplyBody::Document(_)));
    assert!(matches!(alice.req(create("Team part")), SyncReplyBody::Document(_)), "creator retry");
    assert_eq!(bob.err(create("Team part")), SyncErrorCode::AlreadyExists, "another team admin's retry");

    // (d) Unknown bits are refused, never read as "remove".
    for bits in [Permissions(1 << 8), Permissions(Permissions::VIEW.0 | 1 << 31)] {
        assert_eq!(
            alice.err(SyncRequestBody::SetShare {
                doc_id: mine.clone(),
                principal: Principal::User { user_id: bob.uid(), email: bob.email() },
                permissions: bits,
            }),
            SyncErrorCode::InvalidObject,
            "{bits:?}"
        );
    }

    // (e) Carol co-owns `mine` through the team; her direct VIEW row must not let a SHARE-only
    // user (dave) cut her direct access.
    let mut dave = Client::register(addr, "dave@example.com");
    alice.ok(SyncRequestBody::AddTeamMember { team_id: team.clone(), email: carol.email(), role: TeamRole::Member });
    alice.ok(SyncRequestBody::SetShare {
        doc_id: mine.clone(),
        principal: Principal::Team { team_id: team.clone(), name: String::new() },
        permissions: Permissions::ALL,
    });
    alice.share(&mine, &carol, Permissions::VIEW);
    alice.share(&mine, &dave, Permissions::VIEW | Permissions::SHARE);
    assert_eq!(
        dave.err(SyncRequestBody::SetShare {
            doc_id: mine.clone(),
            principal: Principal::User { user_id: carol.uid(), email: carol.email() },
            permissions: Permissions::NONE,
        }),
        SyncErrorCode::Forbidden
    );
}

/// Presence needs a live subscription, bounded strings and finite numbers; oversized
/// fetch / subscribe requests are refused instead of silently truncated.
#[test]
fn hub_presence_needs_a_subscription_and_requests_are_never_truncated() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let doc = alice.create_doc("Shared");
    alice.share(&doc, &bob, ShareRole::Editor.base_permissions());
    let h = make_history(&doc, &alice);
    push_first_commit(&mut alice, &doc, &h);
    alice.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });

    // Presence: not subscribed -> refused; subscribed -> relayed.
    let send = |c: &mut Client, p: PresenceInfo| c.req(SyncRequestBody::Presence { doc_id: doc.clone(), presence: p });
    assert!(
        matches!(send(&mut bob, presence("bob@example.com")), SyncReplyBody::Error { code: SyncErrorCode::Forbidden, .. }),
        "presence without a subscription"
    );
    assert!(alice.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::Presence { .. })).is_none());
    bob.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    let mut bad = Vec::new();
    for v in [f64::NAN, f64::INFINITY] {
        let mut p = presence("bob@example.com");
        p.eye_mm[1] = v;
        bad.push(p);
        let mut p = presence("bob@example.com");
        p.cursor_world_mm = Some([0.0, v, 0.0]);
        bad.push(p);
        let mut p = presence("bob@example.com");
        p.ortho_scale = v;
        bad.push(p);
    }
    let long = "x".repeat(257);
    for field in 0..3 {
        let mut p = presence("bob@example.com");
        match field {
            0 => p.branch = long.clone(),
            1 => p.tab_name = long.clone(),
            _ => p.session_id = long.clone(),
        }
        bad.push(p);
    }
    for p in bad {
        assert!(
            matches!(send(&mut bob, p.clone()), SyncReplyBody::Error { code: SyncErrorCode::InvalidObject, .. }),
            "{p:?}"
        );
    }
    assert!(alice.wait_event(no_extra_events(), |e| matches!(e, SyncEvent::Presence { .. })).is_none(), "invalid presence relayed");
    assert!(matches!(send(&mut bob, presence("bob@example.com")), SyncReplyBody::Ok));
    assert!(alice.wait_event(Duration::from_secs(5), |e| matches!(e, SyncEvent::Presence { .. })).is_some());

    // FetchCommits: too many heads / haves.
    assert_eq!(
        bob.err(SyncRequestBody::FetchCommits { doc_id: doc.clone(), heads: vec![h.c1.clone(); 257], have: vec![], limit: 10 }),
        SyncErrorCode::InvalidObject
    );
    assert_eq!(
        bob.err(SyncRequestBody::FetchCommits {
            doc_id: doc.clone(),
            heads: vec![h.c1.clone()],
            have: vec![h.c1.clone(); 10_001],
            limit: 10,
        }),
        SyncErrorCode::InvalidObject
    );
    // FetchObjects: too many hashes; a complete reply says so.
    assert_eq!(
        bob.err(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: vec![h.c1.clone(); 100_001] }),
        SyncErrorCode::InvalidObject
    );
    match bob.req(SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: vec![h.c1.clone()] }) {
        SyncReplyBody::Objects { objects, more } => {
            assert_eq!(objects.len(), 1);
            assert!(!more);
        }
        other => panic!("{other:?}"),
    }
    // Subscribe: more than the cap is refused, not cut.
    let many: Vec<DocId> = (0..10_001).map(|i| format!("d{i}")).collect();
    assert_eq!(bob.err(SyncRequestBody::Subscribe { doc_ids: many }), SyncErrorCode::RateLimited);
}

fn search(c: &mut Client, query: &str) -> Vec<String> {
    match c.req(SyncRequestBody::SearchUsers { query: query.into() }) {
        SyncReplyBody::Users(u) => u.into_iter().map(|u| u.email).collect(),
        other => panic!("search: {other:?}"),
    }
}

/// Non-admins find accounts by exact email only (no listing every email by
/// one-letter prefixes); server admins keep the prefix search.
#[test]
fn hub_user_search_is_exact_email_for_non_admins() {
    let (addr, dir) = start_with(|_| {});
    let mut carol = Client::register(addr, "carol@example.com");
    Client::register(addr, "bob@example.com");
    Client::register(addr, "bobby@example.com");
    for prefix in ["b", "bo", "bob", "bob@", "%", "_"] {
        assert!(search(&mut carol, prefix).is_empty(), "prefix {prefix:?} listed accounts");
    }
    assert_eq!(search(&mut carol, "bob@example.com"), vec!["bob@example.com"]);
    assert_eq!(search(&mut carol, "  BOB@Example.com "), vec!["bob@example.com"]);
    assert!(search(&mut carol, "nobody@example.com").is_empty());
    let mut admin = first_admin(addr, &hub_vault(&dir), "admin@example.com");
    assert_eq!(search(&mut admin, "bo"), vec!["bob@example.com", "bobby@example.com"]);
}

/// Only SHARE holders read a document's share list (collaborators' emails and
/// who granted what); a viewer of a public or shared document is refused.
#[test]
fn hub_share_list_needs_share_rights() {
    let addr = start(true);
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let carol = Client::register(addr, "carol@example.com");
    let mut dave = Client::register(addr, "dave@example.com");
    let doc = alice.create_doc("Public part");
    alice.share(&doc, &carol, ShareRole::Editor.base_permissions());
    alice.share(&doc, &dave, Permissions::VIEW);
    alice.req(SyncRequestBody::UpdateDocument {
        doc_id: doc.clone(),
        patch: DocumentPatch { is_public: Some(true), ..Default::default() },
    });
    let get = SyncRequestBody::GetShares { doc_id: doc.clone() };
    assert_eq!(bob.err(get.clone()), SyncErrorCode::Forbidden, "public viewer read the share list");
    assert_eq!(dave.err(get.clone()), SyncErrorCode::Forbidden, "direct viewer read the share list");
    alice.share(&doc, &dave, Permissions::VIEW | Permissions::SHARE);
    match dave.req(get) {
        SyncReplyBody::Shares { entries, .. } => assert!(entries.len() >= 3),
        other => panic!("SHARE holder: {other:?}"),
    }
}

/// A peer that sends requests but never reads the replies is not served without limit
/// (the hub would buffer every reply in memory): once `MAX_REPLY_BACKLOG` worth of its replies
/// waits for the socket, the hub stops reading its requests.
///
/// The peer sees this as a blocked send. The kernel buffers part of both directions (up to about
/// 36 MiB each on Linux), so the replies and the requests are each far larger than that.
#[test]
fn hub_stops_reading_a_peer_that_does_not_read_its_replies() {
    const MIB: usize = 1024 * 1024;
    let mut c = Client::register(start(true), "alice@example.com");
    let doc = c.create_doc("Big");
    let h = make_history(&doc, &c);
    push_first_commit(&mut c, &doc, &h);
    let (head, big) = commit_on(&doc, &h.c1, &h.objs1, &c.uid(), &"x".repeat(4 * MIB));
    c.ok(SyncRequestBody::PutObjects { doc_id: doc.clone(), objects: big.clone() });
    c.ok(SyncRequestBody::UpdateRefs {
        doc_id: doc.clone(),
        ops: vec![RefOp::SetBranch { name: "main".into(), expected: Some(h.c1.clone()), new: head }],
    });

    // Replies of 512 MiB in all that nobody reads.
    let reply_bytes: usize = big.iter().map(|o| o.bytes.len()).sum();
    assert!(reply_bytes >= 4 * MIB);
    let hashes: Vec<ObjectHash> = big.iter().map(|o| o.hash.clone()).collect();
    for id in 0..(512 * MIB).div_ceil(reply_bytes) {
        c.send(1000 + id as u64, SyncRequestBody::FetchObjects { doc_id: doc.clone(), hashes: hashes.clone() });
    }
    // Then 256 MiB of requests: they only all leave if the hub keeps reading.
    c.s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let filler = ClientRequest::Sync(SyncRequest { req_id: 7, body: SyncRequestBody::SearchUsers { query: "x".repeat(MIB) } });
    let blocked = (0..256).any(|_| write_frame(&mut c.s, &filler).is_err());
    assert!(blocked, "the hub read every request although the peer read no reply");
}

#[path = "admin_tests.rs"]
mod admin_tests;
