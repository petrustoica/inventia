#![forbid(unsafe_code)]

//! `inventia-server` executable: a local-first node (default) or a collaboration hub (`--hub`),
//! configured by `inventia-server.toml` + environment + flags (see `inventia_server::config`
//! and `inventia-server --help`).

use std::env;
use std::process::ExitCode;
use std::time::Duration;

use inventia_server::config::{self, Mode};

/// `--exit-when-unused`: how long the node waits for its first client, and after the last one
/// (long enough for a client to reconnect or for a restart of the desktop app).
const FIRST_CLIENT_WAIT: Duration = Duration::from_secs(60);
const UNUSED_GRACE: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("admin") {
        return admin(&args[1..]);
    }
    let cli = match config::parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("inventia-server: {e}\nRun `inventia-server --help` for usage.");
            return ExitCode::from(2);
        }
    };
    if cli.help {
        print!("{}", config::HELP);
        return ExitCode::SUCCESS;
    }
    if cli.version {
        println!("inventia-server {} (AGPL-3.0-or-later, {})", inventia_protocol::APP_VERSION_LABEL, inventia_protocol::SOURCE_URL);
        return ExitCode::SUCCESS;
    }
    if cli.print_default_config {
        print!("{}", config::DEFAULT_CONFIG_TOML);
        return ExitCode::SUCCESS;
    }
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let get_env = |k: &str| env::var(k).ok();
    let settings = match config::resolve(&cli, &get_env, &cwd, config::platform_config_dir()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("inventia-server: configuration error: {e}");
            return ExitCode::from(2);
        }
    };
    let running = match config::init_logging(&settings) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("inventia-server: logging setup failed: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(d) = running.log_file.as_ref().and_then(|p| p.parent()) {
        inventia_kernel::work::write_crash_dumps(d);
    }
    match &settings.config_file {
        Some(p) => log::info!("Configuration loaded from {}", p.display()),
        None => log::info!("No configuration file found; using defaults (see --print-default-config)"),
    }

    // Clients of the gateway have their nodes in this process too.
    let data_dir = match settings.mode {
        Mode::Node => Some(settings.node.resolved_data_dir()),
        Mode::Hub => settings.gateway.enabled.then(|| settings.hub.data_dir.clone().into()),
    };
    let geometry = data_dir.and_then(|d: std::path::PathBuf| {
        let _ = std::fs::create_dir_all(&d);
        inventia_server::geometry_cache::open(&d.join("geometry.sqlite3"))
    });
    if let Some(g) = &geometry {
        inventia_kernel::cache::share(std::sync::Arc::clone(g));
    }

    let _maintenance = config::spawn_maintenance(settings.database_path(), settings.gc_interval, settings.backup.clone());
    match settings.mode {
        Mode::Hub => {
            if !settings.default_remotes.is_empty() {
                log::warn!("[node] default_remotes is ignored in hub mode");
            }
            let addr = format!("{}:{}", settings.hub.bind_addr, settings.hub.port);
            match inventia_server::hub::start_hub_with_tls(settings.hub.clone(), &settings.tls) {
                Ok(h) => {
                    let gateway = if settings.gateway.enabled {
                        let g = &settings.gateway;
                        // The hub of this process: loopback (plaintext) unless it is bound to one
                        // specific non-loopback address.
                        let mut hub_addr = h.local_addr;
                        if hub_addr.ip().is_unspecified() {
                            hub_addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
                        }
                        let mut cfg = inventia_server::gateway::GatewayConfig::new(&settings.hub.data_dir, hub_addr.to_string());
                        cfg.bind_addr = g.bind_addr.clone();
                        cfg.port = g.port;
                        cfg.hub_name = settings.hub.hub_name.clone();
                        cfg.allowed_origins = g.allowed_origins.clone();
                        cfg.max_clients = g.max_clients;
                        cfg.tls = settings.tls.clone();
                        match inventia_server::gateway::start_gateway(cfg) {
                            Ok(gw) => Some(gw),
                            Err(err) => {
                                eprintln!("inventia-server web gateway failed to start on {}:{}: {err}", g.bind_addr, g.port);
                                return ExitCode::FAILURE;
                            }
                        }
                    } else {
                        None
                    };
                    let mut listeners = vec![("hub", h.local_addr)];
                    if let Some(gw) = &gateway {
                        listeners.push(("gateway", gw.local_addr));
                    }
                    print_startup(Mode::Hub, &listeners);
                    let _ = h.join.join();
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("inventia-server hub fatal error on {addr}: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Node => {
            let addr = settings.node.socket_addr_string();
            match inventia_server::start_node(settings.node.clone()) {
                Ok(handle) => {
                    print_startup(Mode::Node, &[("node", handle.local_addr)]);
                    if let Some(hub) = settings.node.remote_hub.as_deref().filter(|_| settings.node.allow_remote) {
                        println!("  remote clients sign in with accounts of hub {hub}");
                    }
                    for r in &settings.default_remotes {
                        if let Err(e) = handle.node.sync.add_remote(&r.name, &r.address) {
                            log::warn!("Cannot add default remote {}: {e}", r.address);
                        }
                    }
                    // A node that serves other computers stays up for them.
                    if cli.exit_when_unused && !settings.node.allow_remote {
                        handle.wait_until_unused(FIRST_CLIENT_WAIT, UNUSED_GRACE);
                        log::info!("No client left; exiting (--exit-when-unused)");
                        handle.shutdown();
                        if let Some(g) = &geometry {
                            g.flush(Duration::from_secs(20));
                        }
                    }
                    handle.join();
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("inventia-server fatal error on {addr}: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// `inventia-server admin ...`: hub administration on the hub machine, on the
/// hub data folder of the resolved configuration (never over the network).
fn admin(args: &[String]) -> ExitCode {
    let resolved = config::split_admin_args(args).and_then(|(server, admin)| {
        let cli = config::parse_args(&server)?;
        let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
        let get_env = |k: &str| env::var(k).ok();
        let settings = config::resolve(&cli, &get_env, &cwd, config::platform_config_dir())?;
        Ok((settings, admin))
    });
    match resolved {
        Ok((settings, admin)) => inventia_server::hub::admin::run_cli(std::path::Path::new(&settings.hub.data_dir), &admin),
        Err(e) => {
            eprintln!("inventia-server admin: {e}");
            ExitCode::from(2)
        }
    }
}

/// Tell the user what runs and where (stdout, also when logging goes to a file).
fn print_startup(mode: Mode, listeners: &[(&str, std::net::SocketAddr)]) {
    for line in config::startup_lines(mode, listeners, inventia_server::util::primary_lan_ip()) {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpStream;

    use inventia_protocol::{ClientRequest, ServerResponse, read_frame, write_frame};
    use inventia_server::{CollabHub, ServerConfig, ServerEngine, start_node};

    fn read_next_non_peer_frame(stream: &mut TcpStream) -> ServerResponse {
        loop {
            let resp: ServerResponse = read_frame(stream).unwrap();
            if !matches!(resp, ServerResponse::PeersListUpdated { .. } | ServerResponse::Cloud(_)) {
                return resp;
            }
        }
    }

    /// Creates a local document; returns its id.
    fn create_doc(stream: &mut TcpStream) -> String {
        use inventia_protocol::cloud::{CloudRequest, CloudResponse, LOCAL_REMOTE_ID};
        let req = CloudRequest::CreateDocument { name: "Test".into(), description: String::new(), remote_id: LOCAL_REMOTE_ID.into(), owner: None };
        write_frame(stream, &ClientRequest::Cloud(req)).unwrap();
        loop {
            if let ServerResponse::Cloud(CloudResponse::DocumentCreated(info)) = read_frame(stream).unwrap() {
                return info.doc_id;
            }
        }
    }

    /// Opens `doc_id` (engine requests need an open document); returns after its snapshot.
    fn open_doc(stream: &mut TcpStream, doc_id: &str) {
        use inventia_protocol::cloud::{CloudRequest, OpenTarget};
        let req = CloudRequest::OpenDocument { doc_id: doc_id.into(), target: OpenTarget::Branch("main".into()) };
        write_frame(stream, &ClientRequest::Cloud(req)).unwrap();
        while !matches!(read_frame::<_, ServerResponse>(stream).unwrap(), ServerResponse::Snapshot(_)) {}
    }

    /// Send the demo bracket as `UpsertFeature` requests; returns the last non-peer frame.
    fn send_bracket(stream: &mut TcpStream) -> ServerResponse {
        let mut ids = inventia_vault::IdAllocator::new_random();
        let feats = inventia_server::demo_bracket_features(&mut ids);
        let n = feats.len();
        let mut last = None;
        for (i, f) in feats.into_iter().enumerate() {
            write_frame(stream, &ClientRequest::UpsertFeature { feature: f }).unwrap();
            let r = read_next_non_peer_frame(stream);
            if i + 1 == n {
                last = Some(r);
            }
        }
        last.unwrap()
    }

    fn engine_bracket(engine: &mut ServerEngine, tab_id: u64) -> ServerResponse {
        engine.load_demo_bracket_in_tab(tab_id);
        ServerResponse::Snapshot(Box::new(engine.snapshot_for_tab(tab_id, 1)))
    }

    fn temp_node_config(tag: &str) -> ServerConfig {
        let dir = std::env::temp_dir().join(format!(
            "inv_node_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
        ));
        ServerConfig {
            bind_addr: "127.0.0.1".into(),
            port: 0,
            data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
            ..ServerConfig::default()
        }
    }

    #[test]
    fn tcp_client_server_roundtrip() {
        let node = start_node(temp_node_config("roundtrip")).unwrap();
        let mut client = TcpStream::connect(node.local_addr).unwrap();
        let doc = create_doc(&mut client);
        open_doc(&mut client, &doc);
        let resp = send_bracket(&mut client);
        match resp {
            ServerResponse::Snapshot(snap) => {
                assert!(snap.kernel_version.contains("8.0"));
                assert_eq!(snap.features.len(), 4);
                assert!(!snap.parts.is_empty() && !snap.parts[0].mesh.indices.is_empty());
                assert!(!snap.parts[0].mesh.edges.is_empty());
                // Vault document, committed history.
                assert!(snap.document.is_some());
                assert!(snap.history_log.iter().any(|h| h.label.contains("Extrude 2")));
            }
            other => panic!("Unexpected server response: {other:?}"),
        }
        drop(client);
        node.shutdown();
    }

    #[test]
    fn multi_client_tcp_collab_broadcast() {
        let node = start_node(temp_node_config("multi")).unwrap();
        let addr = node.local_addr;

        let mut client_a = TcpStream::connect(addr).unwrap();
        let doc = create_doc(&mut client_a);
        open_doc(&mut client_a, &doc);
        write_frame(&mut client_a, &ClientRequest::RequestPeersList).unwrap();
        // Ensure client A is fully registered before client B connects
        let init_a: ServerResponse = read_frame(&mut client_a).unwrap();
        match init_a {
            ServerResponse::PeersListUpdated { peers, .. } => {
                assert_eq!(peers.len(), 1);
            }
            other => panic!("Expected initial PeersListUpdated on Client A, got {other:?}"),
        }

        let mut client_b = TcpStream::connect(addr).unwrap();
        open_doc(&mut client_b, &doc);

        let resp_connect_a = read_next_non_peer_frame(&mut client_a);
        match resp_connect_a {
            ServerResponse::Snapshot(snap) => {
                assert_eq!(snap.connected_clients, 2);
            }
            other => panic!("Expected connection count update on Client A, got {other:?}"),
        }

        let resp_a = send_bracket(&mut client_a);
        match resp_a {
            ServerResponse::Snapshot(snap) => {
                assert_eq!(snap.features.len(), 4);
            }
            other => panic!("Unexpected response on Client A: {other:?}"),
        }

        // B gets broadcasts per feature (queued ones may be coalesced): read up to the one
        // carrying all 4 features.
        client_b.set_read_timeout(Some(std::time::Duration::from_secs(60))).unwrap();
        let resp_b = loop {
            let r = read_next_non_peer_frame(&mut client_b);
            if matches!(&r, ServerResponse::Snapshot(s) if s.features.len() == 4) {
                break r;
            }
        };
        match resp_b {
            ServerResponse::Snapshot(snap) => {
                assert_eq!(snap.features.len(), 4, "Client B must receive the broadcast snapshot with 4 features!");
                assert!(!snap.parts.is_empty() && !snap.parts[0].mesh.indices.is_empty());
                assert_eq!(snap.connected_clients, 2);
            }
            other => panic!("Unexpected broadcast response on Client B: {other:?}"),
        }

        drop(client_a);
        drop(client_b);
        node.shutdown();
    }

    #[test]
    fn fast_part_appearance_and_transparency_broadcast() {
        let mut engine = ServerEngine::default();
        let mut tab_id = engine.active_tab_default;

        let resp_load = engine_bracket(&mut engine, tab_id);
        let snap = match resp_load {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Unexpected: {other:?}"),
        };
        let target_part_id = snap.parts[0].part_id;

        // 1. Fast SetPartColor
        let new_color = [0.1, 0.8, 0.2, 1.0];
        let (resp_color, broadcast) = engine.handle_client_request(
            1,
            &mut tab_id,
            ClientRequest::SetPartColor {
                part_ids: vec![target_part_id],
                color_rgba: new_color,
            },
            2,
        );
        assert!(broadcast);
        match &resp_color {
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                assert_eq!(parts[0].part_id, target_part_id);
                assert_eq!(parts[0].color_rgba, new_color);
            }
            other => panic!("Expected PartAppearanceUpdated, got {other:?}"),
        }

        // 2. CollabHub broadcasts PartAppearanceUpdated to other clients
        let hub = CollabHub::new();
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        let (tx_b, rx_b) = std::sync::mpsc::channel();
        let id_a = hub.register(tab_id, tx_a);
        let _id_b = hub.register(tab_id, tx_b);

        hub.broadcast_response_to_others(id_a, resp_color);
        // Client B receives it
        let b_msg = rx_b.try_recv().expect("Client B must receive appearance broadcast");
        match b_msg {
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                assert_eq!(parts[0].part_id, target_part_id);
                assert_eq!(parts[0].color_rgba, new_color);
            }
            other => panic!("Unexpected message for B: {other:?}"),
        }
        // Client A must NOT receive its own broadcast
        assert!(rx_a.try_recv().is_err());

        // 3. Fast SetPartTransparency
        let (resp_trans, broadcast_trans) = engine.handle_client_request(
            1,
            &mut tab_id,
            ClientRequest::SetPartTransparency {
                part_ids: vec![target_part_id],
                transparent: true,
            },
            2,
        );
        assert!(broadcast_trans);
        match resp_trans {
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                assert_eq!(parts[0].part_id, target_part_id);
                assert!(parts[0].transparent);
            }
            other => panic!("Expected PartAppearanceUpdated for transparency, got {other:?}"),
        }

        // 4. Fast RenamePart
        let (resp_rename, broadcast_rename) = engine.handle_client_request(
            1,
            &mut tab_id,
            ClientRequest::RenamePart {
                part_id: target_part_id,
                name: "Mount Bracket".into(),
            },
            2,
        );
        assert!(broadcast_rename);
        match resp_rename {
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                assert_eq!(parts[0].part_id, target_part_id);
                assert_eq!(parts[0].name, "Mount Bracket");
            }
            other => panic!("Expected PartAppearanceUpdated for rename, got {other:?}"),
        }
    }

    #[test]
    fn server_engine_variables_and_isolate_part() {
        let mut engine = ServerEngine::default();
        let mut tab_id = engine.active_tab_default;

        let resp = engine_bracket(&mut engine, tab_id);
        let snap = match resp {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert!(!snap.parts.is_empty());
        assert!(snap.scene.indices.is_empty(), "Part Studio scene mesh must be de-duplicated");

        let p0_id = snap.parts[0].part_id;

        // Isolate part 0
        let (resp_iso, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::IsolatePart { part_id: Some(p0_id) }, 1);
        let snap_iso = match resp_iso {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        for p in &snap_iso.parts {
            if p.part_id == p0_id {
                assert!(p.visible);
            } else {
                assert!(!p.visible);
            }
        }

        // Un-isolate
        let (resp_uniso, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::IsolatePart { part_id: None }, 1);
        let snap_uniso = match resp_uniso {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        for p in &snap_uniso.parts {
            assert!(p.visible);
        }

        // UpsertVariables
        let vars = vec![inventia_math::StudioVariable {
            name: "bracket_len".into(),
            expression: "60.0".into(),
            value_mm: 60.0,
            is_angle: false,
            configurable: false,
        }];
        let (resp_vars, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertVariables { variables: vars }, 1);
        let snap_vars = match resp_vars {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap_vars.variables.len(), 1);
        assert_eq!(snap_vars.variables[0].name, "bracket_len");
    }

    #[test]
    fn test_assembly_instances_monotonic_id_and_tag_naming() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 2; // Assembly 1

        let inst1 = inventia_protocol::AssemblyInstance {
            instance_id: 0,
            name: "Bracket".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: true,
            source_version_tag: None,
            sub: None,
        };
        let (resp1, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertAssemblyInstance { instance: inst1 }, 1);
        let snap1 = match resp1 {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap1.assembly_instances.len(), 1);
        let id1 = snap1.assembly_instances[0].instance_id;
        assert!(id1 >= 1000);
        assert_eq!(snap1.assembly_instances[0].name, "Bracket <1>");

        let inst2 = inventia_protocol::AssemblyInstance {
            instance_id: 0,
            name: "Bracket".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [10.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let (resp2, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertAssemblyInstance { instance: inst2 }, 1);
        let snap2 = match resp2 {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap2.assembly_instances.len(), 2);
        let id2 = snap2.assembly_instances[1].instance_id;
        assert!(id2 > id1, "Monotonic counter must strictly increase");
        assert_eq!(snap2.assembly_instances[1].name, "Bracket <2>");

        let (resp_del, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::DeleteAssemblyInstance { instance_id: id1 }, 1);
        let snap_del = match resp_del {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap_del.assembly_instances.len(), 1);

        let inst3 = inventia_protocol::AssemblyInstance {
            instance_id: 0,
            name: "Bracket".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [20.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let (resp3, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertAssemblyInstance { instance: inst3 }, 1);
        let snap3 = match resp3 {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        let id3 = snap3.assembly_instances.iter().find(|i| i.instance_id != id2).unwrap().instance_id;
        assert!(id3 > id2, "Instance ID must never decrement or reuse deleted IDs");

        let mut ps_tab_id = 1;
        let (resp_rename1, _) = engine.handle_client_request(1, &mut ps_tab_id, ClientRequest::RenamePart { part_id: 1, name: "Motor Bracket <1>".to_string() }, 1);
        match resp_rename1 {
            ServerResponse::PartAppearanceUpdated { parts, .. } => assert_eq!(parts[0].name, "Motor Bracket"),
            other => panic!("Expected PartAppearanceUpdated, got {other:?}"),
        }
        let (resp_rename2, _) = engine.handle_client_request(1, &mut ps_tab_id, ClientRequest::RenamePart { part_id: 1, name: "Arm (copy)".to_string() }, 1);
        match resp_rename2 {
            ServerResponse::PartAppearanceUpdated { parts, .. } => assert_eq!(parts[0].name, "Arm"),
            other => panic!("Expected PartAppearanceUpdated, got {other:?}"),
        }
    }

    #[test]
    fn test_orphaned_mates_cleanup_on_instance_deletion() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 2; // Assembly 1

        let inst1 = inventia_protocol::AssemblyInstance {
            instance_id: 1001,
            name: "A <1>".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: true,
            source_version_tag: None,
            sub: None,
        };
        let inst2 = inventia_protocol::AssemblyInstance {
            instance_id: 1002,
            name: "B <1>".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [50.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertAssemblyInstances {
            instances: vec![inst1, inst2],
            fixed_instance_id: Some(1001),
        }, 1);

        let mate = inventia_math::AssemblyMateSpec {
            id: 201,
            name: "Mate1".to_string(),
            kind: inventia_math::AssemblyMateKind::Fastened,
            instance_a: 1001,
            connector_a: inventia_math::MateFrame::default(),
            instance_b: 1002,
            connector_b: inventia_math::MateFrame::default(),
            offset_mm: 10.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let (resp_mate, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertAssemblyMate { mate }, 1);
        let snap_mate = match resp_mate {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap_mate.assembly_mates.len(), 1);

        let (resp_del, _) = engine.handle_client_request(1, &mut tab_id, ClientRequest::DeleteAssemblyInstance { instance_id: 1001 }, 1);
        let snap_del = match resp_del {
            ServerResponse::Snapshot(s) => s,
            other => panic!("Expected snapshot, got {other:?}"),
        };
        assert_eq!(snap_del.assembly_instances.len(), 1);
        assert_eq!(snap_del.assembly_mates.len(), 0, "Orphaned mate referencing instance 1001 must be automatically cleaned up!");
    }

    #[test]
    fn test_export_face_dxf_in_assembly_and_server_resilience() {
        let mut engine = ServerEngine::default();
        let tab_id = 1;
        engine_bracket(&mut engine, tab_id);

        let snap = engine.snapshot_for_tab(1, 1);
        let first_face_id = snap.parts.iter().flat_map(|p| p.mesh.faces.iter().map(|f| f.face_id)).next().unwrap();

        let mut asm_tab_id = 2;
        let temp_dxf = std::env::temp_dir().join("test_asm_export.dxf");
        let (resp_dxf, _) = engine.handle_client_request(1, &mut asm_tab_id, ClientRequest::ExportFaceDxf {
            path: temp_dxf.to_str().unwrap().to_string(),
            face_ids: vec![first_face_id],
        }, 1);

        match resp_dxf {
            ServerResponse::StepExported { bytes_written, .. } => {
                assert!(bytes_written > 0, "ExportFaceDxf from assembly must export DXF successfully");
                let _ = std::fs::remove_file(temp_dxf);
            }
            other => panic!("Expected StepExported, got {other:?}"),
        }

        let resp_unknown = engine.handle_request(ClientRequest::SelectTab { tab_id: 99999 });
        match resp_unknown {
            ServerResponse::Snapshot(s) => {
                assert!(s.last_error.is_some(), "last_error must be populated on invalid request");
            }
            other => panic!("handle_request must return Snapshot on error resilience, got {other:?}"),
        }
    }

    #[test]
    fn test_version_control_history_branching_and_custom_script() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 1;

        // Verify initial state
        assert_eq!(engine.active_branch, "main");
        assert_eq!(engine.branches.len(), 1);
        assert_eq!(engine.history_log.len(), 1);
        assert!(engine.custom_scripts.is_empty(), "no built-in custom scripts");
        engine.active_user_email = "alice@test.cad".into();

        // Mutations get recorded
        let mut ids = inventia_vault::IdAllocator::new_random();
        for f in inventia_server::demo_bracket_features(&mut ids) {
            engine.handle_client_request(1, &mut tab_id, ClientRequest::UpsertFeature { feature: f }, 1);
        }
        assert!(engine.history_log.len() >= 2);
        let last_log = engine.history_log.last().unwrap();
        assert!(last_log.label.contains("Extrude 2"));
        assert_eq!(last_log.author_email, "alice@test.cad");
        assert!(!last_log.label.contains("alice@test.cad"));

        // Create landmark version
        engine.handle_client_request(1, &mut tab_id, ClientRequest::CreateVersion { name: "V1.0-release".into() }, 1);
        assert_eq!(engine.history_log[engine.history_log.len() - 2].version_tag, Some("V1.0-release".into()));

        // Create branch "feature-flange"
        engine.handle_client_request(1, &mut tab_id, ClientRequest::CreateBranch {
            branch_name: "feature-flange".into(),
            from_entry_id: None,
        }, 1);
        assert_eq!(engine.active_branch, "feature-flange");
        assert_eq!(engine.branches.len(), 2);

        // Switch back to "main"
        engine.handle_client_request(1, &mut tab_id, ClientRequest::SwitchBranch {
            branch_name: "main".into(),
        }, 1);
        assert_eq!(engine.active_branch, "main");

        // Register custom script
        let custom_manifest = inventia_protocol::CustomScriptManifest {
            uuid: "custom-test-widget".into(),
            name: "Test Widget".into(),
            description: "A test parametric widget".into(),
            author_email: "alice@test.cad".into(),
            params: vec![],
            script_py: "print('{}')".into(),
        };
        engine.handle_client_request(1, &mut tab_id, ClientRequest::RegisterCustomScript {
            manifest: custom_manifest,
        }, 1);
        assert_eq!(engine.custom_scripts.len(), 1);
        assert!(engine.custom_scripts.iter().any(|m| m.uuid == "custom-test-widget"));
    }
}