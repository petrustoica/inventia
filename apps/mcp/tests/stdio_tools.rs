//! The `inventia-mcp` binary over stdio against a real test node
//! (`inventia_server::start_node` on 127.0.0.1:0): `tools/list`, tool calls, and the gates
//! (edits / exports off by default, view-only documents, refused feature kinds).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use inventia_math::DatumPlane;
use inventia_protocol::cloud::{CloudRequest, CloudResponse, LOCAL_REMOTE_ID, OpenTarget};
use inventia_protocol::{ClientRequest, FeatureNode, ImportStepData, PlaneData, ServerResponse, SketchPlaneRef, read_frame, write_frame};
use inventia_server::{NodeHandle, ServerConfig, start_node};
use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inventia-mcp-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Test node with one local document (branch "main" plus a version "v1"). Returns its id.
fn node_with_document(dir: &Path) -> (NodeHandle, String) {
    let node = start_node(ServerConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    })
    .expect("test node");
    let mut s = TcpStream::connect(node.local_addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut call = |req: ClientRequest| -> Vec<ServerResponse> {
        write_frame(&mut s, &req).unwrap();
        write_frame(&mut s, &ClientRequest::Ping).unwrap();
        let mut out = Vec::new();
        loop {
            match read_frame::<_, ServerResponse>(&mut s).unwrap() {
                ServerResponse::Pong { .. } => return out,
                f => out.push(f),
            }
        }
    };
    let created = call(ClientRequest::Cloud(CloudRequest::CreateDocument {
        name: "MCP test".into(),
        description: String::new(),
        remote_id: LOCAL_REMOTE_ID.into(),
        owner: None,
    }));
    let doc_id = created
        .iter()
        .find_map(|f| match f {
            ServerResponse::Cloud(CloudResponse::DocumentCreated(info)) => Some(info.doc_id.clone()),
            _ => None,
        })
        .expect("document created");
    call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc_id.clone(), target: OpenTarget::Branch("main".into()) }));
    call(ClientRequest::CreateVersion { name: "v1".into() });
    (node, doc_id)
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_inventia-mcp")).env("INVENTIA_LOG_DIR", "off")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("inventia-mcp starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout, next_id: 1 }
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("a reply line");
        let reply: Value = serde_json::from_str(&line).expect("JSON reply");
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id, "replies come in order: {reply}");
        reply
    }

    /// `tools/call` result object; asserts it is a tool result, not a protocol error.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.request("tools/call", json!({ "name": name, "arguments": arguments }));
        assert!(reply.get("error").is_none(), "{name}: {reply}");
        let mut result = reply["result"].clone();
        result["json"] = result["content"][0]["text"].as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
        result
    }

    fn initialize(&mut self) -> Value {
        let r = self.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        r
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_error(result: &Value) -> bool {
    result["isError"].as_bool().expect("isError is set")
}

fn text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap_or_default().to_string()
}

fn plane(name: &str, offset_mm: f64) -> Value {
    let p = PlaneData::new_offset(0, name.into(), SketchPlaneRef::Datum(DatumPlane::Top), offset_mm);
    serde_json::to_value(FeatureNode::Plane(p)).unwrap()
}

#[test]
fn tools_list_and_calls_against_a_test_node() {
    let dir = temp_dir("tools");
    let (node, doc_id) = node_with_document(&dir);
    let export_dir = dir.join("exports");
    let node_arg = node.local_addr.to_string();
    let mut mcp = Mcp::spawn(&["--node", &node_arg, "--allow-edits", "--export-dir", export_dir.to_str().unwrap()]);

    let init = mcp.initialize();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let list = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, inventia_assistant::tools::TOOL_NAMES);
    for t in list["result"]["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }

    // Nothing is open yet.
    let r = mcp.tool("upsert_feature", json!({ "feature": plane("P0", 5.0) }));
    assert!(is_error(&r) && text(&r).contains("open_document"), "{r}");

    let r = mcp.tool("list_documents", json!({ "search": "mcp" }));
    assert!(!is_error(&r), "{r}");
    let docs = r["json"]["documents"].as_array().unwrap();
    assert!(docs.iter().any(|d| d["doc_id"] == doc_id.as_str() && d["name"] == "MCP test"), "{r}");
    let r = mcp.tool("list_documents", json!({ "search": "no such document" }));
    assert_eq!(r["json"]["documents"], json!([]), "{r}");

    let r = mcp.tool("open_document", json!({ "doc_id": doc_id }));
    assert!(!is_error(&r), "{r}");
    let opened = &r["json"];
    assert_eq!(opened["read_only"], false);
    assert_eq!(opened["document"]["doc_id"], doc_id.as_str());
    assert!(opened["document"]["my_permissions"].as_array().unwrap().iter().any(|p| p == "edit"), "{opened}");

    let r = mcp.tool("upsert_feature", json!({ "feature": plane("MCP Plane", 12.5) }));
    assert!(!is_error(&r), "{r}");
    let feature_id = r["json"]["feature_id"].as_u64().expect("new feature id");
    assert!(feature_id > 0);

    let r = mcp.tool("get_snapshot", json!({ "detail": true }));
    assert!(!is_error(&r), "{r}");
    let features = r["json"]["features"].as_array().unwrap().clone();
    let stored = features.iter().find(|f| f["Plane"]["id"] == feature_id).expect("the plane is in the snapshot");
    assert_eq!(stored["Plane"]["name"], "MCP Plane");
    assert_eq!(stored["Plane"]["offset_mm"], 12.5);
    assert!(!r["json"]["tabs"].as_array().unwrap().is_empty(), "{r}");

    // Replacing by id keeps one feature.
    let mut edited = stored.clone();
    edited["Plane"]["offset_mm"] = json!(20.0);
    let r = mcp.tool("upsert_feature", json!({ "feature": edited }));
    assert!(!is_error(&r), "{r}");
    let r = mcp.tool("get_snapshot", json!({ "detail": true }));
    let planes: Vec<&Value> =
        r["json"]["features"].as_array().unwrap().iter().filter(|f| f["Plane"]["id"] == feature_id).collect();
    assert_eq!(planes.len(), 1);
    assert_eq!(planes[0]["Plane"]["offset_mm"], 20.0);

    // Features that read local files or run Python never reach the node.
    let step = serde_json::to_value(FeatureNode::ImportStep(ImportStepData { id: 0, name: "S".into(), path: "C:/secret.step".into() })).unwrap();
    let r = mcp.tool("upsert_feature", json!({ "feature": step }));
    assert!(is_error(&r), "{r}");
    let r = mcp.tool("upsert_feature", json!({ "feature": { "NotAFeature": {} } }));
    assert!(is_error(&r) && text(&r).contains("FeatureNode"), "{r}");

    // Exports: plain names inside the export folder only.
    for bad in ["../escape.step", "sub/part.step", "C:\\x.step", ".hidden.step", "part.exe"] {
        let r = mcp.tool("export", json!({ "file_name": bad }));
        assert!(is_error(&r), "{bad}: {r}");
    }
    let r = mcp.tool("export", json!({ "file_name": "part.step" }));
    if !is_error(&r) {
        let path = PathBuf::from(r["json"]["path"].as_str().unwrap());
        assert!(path.starts_with(std::path::absolute(&export_dir).unwrap()), "{r}");
    }

    // A named version is view-only: edits are refused before they reach the node.
    let r = mcp.tool("open_document", json!({ "doc_id": doc_id, "version": "v1" }));
    assert!(!is_error(&r), "{r}");
    assert_eq!(r["json"]["read_only"], true);
    let r = mcp.tool("upsert_feature", json!({ "feature": plane("Nope", 1.0) }));
    assert!(is_error(&r) && text(&r).contains("Read-only"), "{r}");

    // Protocol errors.
    let r = mcp.request("tools/call", json!({ "name": "delete_everything", "arguments": {} }));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    let r = mcp.request("resources/list", json!({}));
    assert_eq!(r["error"]["code"], -32601, "{r}");
    let r = mcp.request("ping", json!({}));
    assert_eq!(r["result"], json!({}));

    drop(mcp);
    node.shutdown();
}

#[test]
fn edits_and_exports_are_off_by_default() {
    let dir = temp_dir("defaults");
    let (node, doc_id) = node_with_document(&dir);
    let node_arg = node.local_addr.to_string();
    let mut mcp = Mcp::spawn(&["--node", &node_arg]);
    mcp.initialize();
    let r = mcp.tool("open_document", json!({ "doc_id": doc_id }));
    assert!(!is_error(&r), "{r}");
    let r = mcp.tool("upsert_feature", json!({ "feature": plane("P", 1.0) }));
    assert!(is_error(&r) && text(&r).contains("--allow-edits"), "{r}");
    let r = mcp.tool("export", json!({ "file_name": "part.step" }));
    assert!(is_error(&r) && text(&r).contains("--export-dir"), "{r}");
    // The read tools still work.
    let r = mcp.tool("get_snapshot", json!({}));
    assert!(!is_error(&r), "{r}");
    drop(mcp);
    node.shutdown();
}

/// Calls that must succeed, and what they answered.
fn ok(mcp: &mut Mcp, tool: &str, args: Value) -> Value {
    let mut args = args;
    let full = ["create_tab", "get_snapshot", "get_geometry", "add_sketch", "upsert_feature", "delete_items", "undo", "redo", "set_variables", "set_part", "insert_part"];
    if full.contains(&tool) {
        args["detail"] = json!(true);
    }
    short(mcp, tool, args)
}

/// The same with the short answer an agent gets.
fn short(mcp: &mut Mcp, tool: &str, args: Value) -> Value {
    let r = mcp.tool(tool, args.clone());
    assert!(!is_error(&r), "{tool} {args}: {}", text(&r));
    r["json"].clone()
}

fn session(tag: &str) -> (NodeHandle, Mcp, PathBuf) {
    let dir = temp_dir(tag);
    let (node, _) = node_with_document(&dir);
    let mut mcp = Mcp::spawn(&["--node", &node.local_addr.to_string(), "--allow-edits"]);
    mcp.initialize();
    ok(&mut mcp, "create_document", json!({ "name": format!("{tag} document") }));
    (node, mcp, dir)
}

fn near(v: &Value, want: f64) -> bool {
    v.as_f64().is_some_and(|x| (x - want).abs() <= want.abs() * 0.005 + 1e-6)
}

/// A resizable plate with holes, a boss on its top face, rounded corners, a chamfered rim and a
/// blind cut: drawn, checked, resized and undone only with what the tools answer.
#[test]
fn a_mounting_plate_is_modelled_from_an_empty_document() {
    let (node, mut mcp, _dir) = session("plate");
    ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "width", "expression": "80mm" }] }));
    let holes = [[8, 8], [72, 8], [8, 42], [72, 42]].map(|c| json!({ "circle": { "center": c, "diameter": 5 } }));
    let mut shapes = vec![json!({ "rect": { "x": 0, "y": 0, "width": "#width", "height": 50 } })];
    shapes.extend(holes);
    let sk = ok(&mut mcp, "add_sketch", json!({ "name": "Base", "plane": "Top", "shapes": shapes }));
    let regions = sk["feature"]["Sketch"]["regions"].as_array().unwrap();
    let plate = regions.iter().find(|g| g["holes"] == 4).unwrap_or_else(|| panic!("{regions:?}"))["index"].clone();
    let hole_area = std::f64::consts::PI * 2.5 * 2.5;

    let ex = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "name": "Plate", "sketch_id": sk["feature_id"], "selected_regions": [plate], "depth_mm": 6 } } }));
    let part = &ex["changes"]["parts"][0]["added"];
    assert!(near(&part["volume_mm3"], 6.0 * (80.0 * 50.0 - 4.0 * hole_area)), "{ex}");
    assert_eq!(part["bounds"]["size_mm"], json!([80.0, 50.0, 6.0]), "{ex}");
    let extrude_id = ex["feature_id"].clone();

    // Round the four vertical corner edges, found by their geometry.
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let corners: Vec<Value> = g["parts"][0]["edges"].as_array().unwrap().iter()
        .filter(|e| e["type"] == "line" && near(&e["length_mm"], 6.0) && e["from_mm"][2] != e["to_mm"][2])
        .map(|e| e["edge"].clone()).collect();
    assert_eq!(corners.len(), 4, "{g}");
    let f = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Fillet": { "edges": corners, "radius_mm": 5 } } }));
    assert_eq!(f["changes"]["ok"], true, "{f}");
    let lost = 6.0 * (4.0 - std::f64::consts::PI) * 25.0;
    assert!(near(&f["changes"]["parts"][0]["volume_change_mm3"], -lost), "{f}");

    // A boss on the top face, then a blind hole into it (negative depth).
    let top = |mcp: &mut Mcp, z: f64| {
        let g = ok(mcp, "get_geometry", json!({}));
        g["parts"][0]["faces"].as_array().unwrap().iter()
            .find(|f| f["type"] == "plane" && f["normal"] == json!([0.0, 0.0, 1.0]) && near(&f["center_mm"][2], z))
            .unwrap_or_else(|| panic!("no top face at {z}: {g}"))["face"].clone()
    };
    let face = top(&mut mcp, 6.0);
    let sk = ok(&mut mcp, "add_sketch", json!({ "name": "Boss", "plane": face, "shapes": [{ "circle": { "center": [0, 0], "diameter": 20 } }] }));
    let origin = &sk["feature"]["Sketch"]["frame"]["origin_mm"];
    assert!(near(&origin[2], 6.0), "{sk}");
    let boss = sk["feature"]["Sketch"]["regions"].as_array().unwrap().iter().map(|g| (g["index"].clone(), g["area_mm2"].as_f64().unwrap()))
        .min_by(|a, b| (a.1 - 314.0).abs().total_cmp(&(b.1 - 314.0).abs())).unwrap().0;
    // Put it in the middle of the plate whatever the face's origin is.
    let at = [40.0 - origin[0].as_f64().unwrap(), 25.0 - origin[1].as_f64().unwrap()];
    let sk = ok(&mut mcp, "add_sketch", json!({ "sketch_id": sk["feature_id"], "shapes": [{ "circle": { "center": at, "diameter": 20 } }] }));
    let b = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "name": "Boss", "sketch_id": sk["feature_id"], "selected_regions": [boss], "depth_mm": 10, "mode": "Add" } } }));
    assert_eq!(b["changes"]["part_count"], 1, "{b}");
    assert!(near(&b["changes"]["parts"][0]["volume_change_mm3"], std::f64::consts::PI * 1000.0), "{b}");

    let face = top(&mut mcp, 16.0);
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": face, "shapes": [{ "circle": { "center": [0, 0], "diameter": 8 } }] }));
    let o = &sk["feature"]["Sketch"]["frame"]["origin_mm"];
    let at = [40.0 - o[0].as_f64().unwrap(), 25.0 - o[1].as_f64().unwrap()];
    let sk = ok(&mut mcp, "add_sketch", json!({ "sketch_id": sk["feature_id"], "shapes": [{ "circle": { "center": at, "diameter": 8 } }] }));
    let hole = sk["feature"]["Sketch"]["regions"].as_array().unwrap().iter()
        .min_by(|a, b| a["area_mm2"].as_f64().unwrap().total_cmp(&b["area_mm2"].as_f64().unwrap())).unwrap()["index"].clone();
    let cut = |depth: f64, id: &Value| json!({ "feature": { "Extrude": { "id": id, "sketch_id": sk["feature_id"], "selected_regions": [hole], "depth_mm": depth, "mode": "Remove" } } });
    let wrong_way = ok(&mut mcp, "upsert_feature", cut(5.0, &json!(0)));
    assert_eq!(wrong_way["changes"]["ok"], false, "cutting into the air is refused: {wrong_way}");
    let c = ok(&mut mcp, "upsert_feature", cut(-5.0, &wrong_way["feature_id"]));
    assert!(near(&c["changes"]["parts"][0]["volume_change_mm3"], -std::f64::consts::PI * 16.0 * 5.0), "{c}");

    // Resizing through the variable keeps the features on it.
    let v = ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "width", "expression": "100mm" }] }));
    assert_eq!(v["changes"]["ok"], true, "{v}");
    assert_eq!(v["changes"]["parts"][0]["changed"]["bounds"]["size_mm"][0], 100.0, "{v}");
    let u = ok(&mut mcp, "undo", json!({}));
    assert_eq!(u["changes"]["parts"][0]["changed"]["bounds"]["size_mm"][0], 80.0, "{u}");
    let u = ok(&mut mcp, "redo", json!({}));
    assert_eq!(u["changes"]["parts"][0]["changed"]["bounds"]["size_mm"][0], 100.0, "{u}");

    // Changing one field of a feature keeps the others.
    let e = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "id": extrude_id, "depth_mm": 8 } } }));
    assert_eq!(e["feature"]["Extrude"]["name"], "Plate", "{e}");
    assert_eq!(e["changes"]["ok"], true, "{e}");

    // An impossible fillet is reported as a failure, and undo repairs the model.
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let edge = g["parts"][0]["edges"].as_array().unwrap().iter().find(|e| e["type"] == "circle").unwrap()["edge"].clone();
    let bad = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Fillet": { "edges": [edge], "radius_mm": 500 } } }));
    assert_eq!(bad["changes"]["ok"], false, "{bad}");
    assert!(bad["changes"]["error"].is_string() && bad["changes"]["hint"].is_string(), "{bad}");
    let u = ok(&mut mcp, "undo", json!({}));
    assert_eq!(u["changes"]["ok"], true, "{u}");

    let p = ok(&mut mcp, "set_part", json!({ "part_id": 1, "name": "Mount", "color": "#3366cc", "material": "aluminum 6061" }));
    assert_eq!((p["part"]["name"].as_str(), p["part"]["material"].as_str()), (Some("Mount"), Some("Aluminum 6061")), "{p}");
    assert!(p["part"]["mass_g"].as_f64().unwrap() > 50.0, "{p}");

    // Wrong references are refused with words, not guesses.
    for (tool, args) in [
        ("upsert_feature", json!({ "feature": { "Fillet": { "edges": ["1/9999/0"], "radius_mm": 1 } } })),
        ("upsert_feature", json!({ "feature": { "Extrude": { "id": 987654, "depth_mm": 1 } } })),
        ("add_sketch", json!({ "plane": "1/9999", "shapes": [{ "circle": { "center": [0, 0], "diameter": 1 } }] })),
        ("add_sketch", json!({ "plane": "Top", "shapes": [{ "circle": { "center": [0, 0], "diameter": "#nope" } }] })),
        ("set_variables", json!({ "variables": [{ "name": "x", "expression": "#nope + 1" }] })),
        ("delete_items", json!({ "feature_ids": [987654] })),
    ] {
        let r = mcp.tool(tool, args.clone());
        assert!(is_error(&r) && !text(&r).is_empty(), "{tool} {args}: {r}");
    }
    drop(mcp);
    node.shutdown();
}

/// `view` answers with a PNG of the model; different directions, sections and highlights differ.
#[test]
fn view_shows_the_model() {
    let (node, mut mcp, _dir) = session("view");
    let r = mcp.tool("view", json!({}));
    assert!(is_error(&r) && text(&r).contains("nothing to show"), "{r}");
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "slot": { "from": [0, 0], "to": [30, 0], "width": 12 } }] }));
    let e = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 8 } } }));
    assert!(near(&e["changes"]["parts"][0]["added"]["volume_mm3"], 8.0 * (30.0 * 12.0 + std::f64::consts::PI * 36.0)), "{e}");
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let faces = g["parts"][0]["faces"].as_array().unwrap();
    let face = faces.iter().find(|f| f["normal"] == json!([0.0, 0.0, 1.0])).unwrap()["face"].clone();
    let mut seen: Vec<String> = Vec::new();
    for args in [
        json!({}),
        json!({ "from": "top" }),
        json!({ "from": "front" }),
        json!({ "from": "iso", "section": { "axis": "y", "at_mm": 0 } }),
        json!({ "from": "iso", "highlight": [face] }),
    ] {
        let r = mcp.tool("view", args.clone());
        assert!(!is_error(&r), "{args}: {r}");
        let image = &r["content"][1];
        assert_eq!((image["type"].as_str(), image["mimeType"].as_str()), (Some("image"), Some("image/png")), "{args}");
        let data = image["data"].as_str().unwrap().to_string();
        assert!(data.starts_with("iVBORw0KGgo"), "a PNG file");
        assert!(!seen.contains(&data), "{args} looks like an earlier picture");
        seen.push(data);
    }
    let r = mcp.tool("view", json!({ "highlight": ["1/4242/0"] }));
    assert!(is_error(&r) && text(&r).contains("1/4242/0"), "{r}");
    drop(mcp);
    node.shutdown();
}

/// Two parts put together by their holes in an Assembly.
#[test]
fn an_assembly_is_put_together_with_mates() {
    let (node, mut mcp, _dir) = session("assembly");
    let snap = ok(&mut mcp, "get_snapshot", json!({}));
    let studio = snap["active_tab_id"].clone();
    let ring = |outer: f64, at: f64| json!({ "plane": "Top", "shapes": [{ "circle": { "center": [at, 0], "diameter": outer } }] });
    for (d, at, depth) in [(40.0, 0.0, 5.0), (10.0, 100.0, 20.0)] {
        let sk = ok(&mut mcp, "add_sketch", ring(d, at));
        ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": depth } } }));
    }
    let tab = ok(&mut mcp, "create_tab", json!({ "name": "Put together", "kind": "Assembly" }));
    assert_eq!(tab["snapshot"]["is_assembly"], true, "{tab}");
    assert_eq!(tab["snapshot"]["insertable_parts"].as_array().unwrap().len(), 2, "{tab}");
    let r = mcp.tool("insert_part", json!({ "tab_id": studio, "part_id": 99 }));
    assert!(is_error(&r) && text(&r).contains("Available"), "{r}");
    let a = ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 1, "grounded": true }));
    let b = ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 2, "position_mm": [0, 80, 30] }));
    let (a, b) = (a["instance"]["instance_id"].clone(), b["instance"]["instance_id"].clone());
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let face = |instance: &Value, up: f64| {
        let i = g["instances"].as_array().unwrap().iter().find(|i| i["instance_id"] == *instance).unwrap();
        i["part"]["faces"].as_array().unwrap().iter().find(|f| f["normal"] == json!([0.0, 0.0, up])).unwrap()["face"].clone()
    };
    let m = ok(&mut mcp, "add_mate", json!({
        "kind": "Fastened",
        "a": { "instance_id": a, "at": face(&a, 1.0) },
        "b": { "instance_id": b, "at": face(&b, -1.0) }
    }));
    assert_eq!(m["mate"]["problem"], Value::Null, "{m}");
    assert!(m["changes"]["ok"] == true && m["changes"]["mate_problems"].is_null(), "{m}");
    // The pin (modelled at x = 100) stands on the disc: its base centre is on the disc's top centre.
    let moved = m["changes"]["moved_instances"].as_array().unwrap().iter().find(|i| i["instance_id"] == b).unwrap_or_else(|| panic!("{m}"));
    let p: Vec<f64> = moved["position_mm"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
    let rz = moved["rotation_deg"][2].as_f64().unwrap().to_radians();
    let (rx, ry) = (moved["rotation_deg"][0].as_f64().unwrap(), moved["rotation_deg"][1].as_f64().unwrap());
    assert!(rx.abs() < 0.01 && ry.abs() < 0.01, "the pin stays upright: {moved}");
    assert!((p[0] + 100.0 * rz.cos()).abs() < 0.05 && (p[1] + 100.0 * rz.sin()).abs() < 0.05 && (p[2] - 5.0).abs() < 0.05, "{moved}");
    assert!(!is_error(&mcp.tool("view", json!({ "from": "front" }))));
    let d = ok(&mut mcp, "delete_items", json!({ "mate_ids": [m["mate"]["mate_id"]] }));
    assert_eq!(d["changes"]["ok"], true);
    drop(mcp);
    node.shutdown();
}

#[test]
fn a_node_on_another_machine_is_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_inventia-mcp")).env("INVENTIA_LOG_DIR", "off").args(["--node", "192.0.2.1:7878"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn without_a_node_tools_report_an_error_and_the_server_keeps_running() {
    // Port 1 on loopback: nothing listens there.
    let mut mcp = Mcp::spawn(&["--node", "127.0.0.1:1"]);
    mcp.initialize();
    let r = mcp.tool("get_snapshot", json!({}));
    assert!(is_error(&r) && text(&r).contains("node"), "{r}");
    let list = mcp.request("tools/list", json!({}));
    assert_eq!(list["result"]["tools"].as_array().map(Vec::len), Some(inventia_assistant::tools::TOOL_NAMES.len()));
}

/// The sketch region with the largest area, and its feature id, extruded by `depth`.
fn extrude(mcp: &mut Mcp, sketch: &Value, extra: Value) -> Value {
    let mut e = json!({ "sketch_id": sketch["feature_id"], "depth_mm": 10 });
    e.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    ok(mcp, "upsert_feature", json!({ "feature": { "Extrude": e } }))
}

/// Results that are not what was asked for are never reported as fine.
#[test]
fn wrong_results_are_reported() {
    let (node, mut mcp, _dir) = session("honest");
    ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "40" }] }));
    let refused = |mcp: &mut Mcp, tool: &str, args: Value, says: &str| {
        let r = mcp.tool(tool, args.clone());
        assert!(is_error(&r) && text(&r).contains(says), "{tool} {args}: {}", text(&r));
    };
    // Formulas that need themselves.
    refused(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "#w + 1" }] }), "circle");
    refused(&mut mcp, "set_variables", json!({ "variables": [{ "name": "a", "expression": "#b" }, { "name": "b", "expression": "#a" }] }), "circle");
    // Fields that would have been ignored.
    refused(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": 5, "height": 5, "corner_radius": 1 } }] }), "corner_radius");
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": "#w", "height": 30 } }, { "circle": { "center": [20, 15], "diameter": 6 } }] }));
    refused(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 5, "taper": 3 } } }), "taper");
    // Sizes that contradict each other.
    let mut again = sk["feature"]["Sketch"]["constraints"].as_array().unwrap().clone();
    let mut second = again.iter().find(|c| c["Dimension"]["kind"].get("Horizontal").is_some()).unwrap().clone();
    second["Dimension"]["id"] = json!(99);
    second["Dimension"]["value_mm"] = json!(55.0);
    second["Dimension"]["expression"] = Value::Null;
    again.push(second);
    refused(&mut mcp, "upsert_feature", json!({ "feature": { "Sketch": { "id": sk["feature_id"], "constraints": again } } }), "at once");

    let block = extrude(&mut mcp, &sk, json!({}));
    assert_eq!(block["changes"]["part_count"], 1, "{block}");
    // A cut into the air, from a sketch on the top face.
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let part = &g["parts"][0];
    let top = part["faces"].as_array().unwrap().iter().find(|f| f["normal"] == json!([0.0, 0.0, 1.0])).unwrap()["face"].clone();
    let on_top = ok(&mut mcp, "add_sketch", json!({ "plane": top, "shapes": [{ "circle": { "center": [3, 3], "diameter": 2 } }] }));
    let cut = extrude(&mut mcp, &on_top, json!({ "depth_mm": 3, "mode": "Remove" }));
    assert!(cut["changes"]["error"].as_str().is_some_and(|e| e.contains("does not meet any part")), "{cut}");
    ok(&mut mcp, "delete_items", json!({ "feature_ids": [on_top["feature_id"]] }));

    // A chamfer whose edge disappears fails; it does not move to another edge.
    let rim = part["edges"].as_array().unwrap().iter().find(|e| e["type"] == "circle" && near(&e["center_mm"][2], 10.0)).unwrap();
    let ch = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Chamfer": { "name": "Rim", "edges": [rim["edge"]], "dist1_mm": 1 } } }));
    assert_eq!(ch["changes"]["ok"], true, "{ch}");
    let no_hole = ok(&mut mcp, "add_sketch", json!({ "sketch_id": sk["feature_id"], "shapes": [{ "rect": { "x": 0, "y": 0, "width": "#w", "height": 30 } }] }));
    assert_eq!(no_hole["changes"]["ok"], false, "{no_hole}");
    let error = no_hole["changes"]["error"].as_str().unwrap();
    assert!(error.contains("Rim") && error.contains("exist"), "{error}");
    let v = &no_hole["changes"]["parts"][0]["changed"]["volume_mm3"];
    assert!(near(v, 40.0 * 30.0 * 10.0) && v.as_f64().unwrap() > 11999.0, "nothing else is chamfered: {no_hole}");
    drop(mcp);
    node.shutdown();
}

/// Positions given by formulas follow the variables, centred shapes stay centred, and
/// `target_parts` alone limits a cut.
#[test]
fn shapes_follow_the_variables() {
    let (node, mut mcp, _dir) = session("follow");
    ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "60" }, { "name": "h", "expression": "40" }] }));
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [
        { "rect": { "center": [0, 0], "width": "#w", "height": "#h" } },
        { "hole_grid": { "center": [0, 0], "columns": 2, "rows": 2, "dx": "#w - 16", "dy": "#h - 16", "diameter": 4 } },
        { "circle": { "center": ["#w / 6", 0], "diameter": 8 } },
    ] }));
    let plate = extrude(&mut mcp, &sk, json!({}));
    let hole = |d: f64| std::f64::consts::PI * d * d / 4.0;
    assert!(near(&plate["changes"]["parts"][0]["added"]["volume_mm3"], 10.0 * (2400.0 - 4.0 * hole(4.0) - hole(8.0))), "{plate}");
    let v = ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "120" }] }));
    assert_eq!(v["changes"]["ok"], true, "{v}");
    let b = &v["changes"]["parts"][0]["changed"]["bounds"];
    assert_eq!((&b["min_mm"], &b["max_mm"]), (&json!([-60.0, -20.0, 0.0]), &json!([60.0, 20.0, 10.0])), "{v}");
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let mut holes: Vec<(f64, f64)> = g["parts"][0]["edges"].as_array().unwrap().iter()
        .filter(|e| e["type"] == "circle" && near(&e["center_mm"][2], 10.0))
        .map(|e| (e["center_mm"][0].as_f64().unwrap().round(), e["center_mm"][1].as_f64().unwrap().round())).collect();
    holes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(holes, vec![(-52.0, -12.0), (-52.0, 12.0), (20.0, 0.0), (52.0, -12.0), (52.0, 12.0)]);

    // Two more blocks far away; the cut goes through both but is meant for one.
    let blocks = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 200, "y": 0, "width": 10, "height": 10 } }] }));
    extrude(&mut mcp, &blocks, json!({}));
    let above = extrude(&mut mcp, &blocks, json!({ "offset_mm": 20 }));
    assert_eq!(above["changes"]["part_count"], 3, "{above}");
    let drill = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "circle": { "center": [205, 5], "diameter": 4 } }] }));
    let c = extrude(&mut mcp, &drill, json!({ "depth_mm": 50, "mode": "Remove", "target_parts": [3] }));
    let changed: Vec<&Value> = c["changes"]["parts"].as_array().unwrap().iter().map(|p| &p["changed"]["part_id"]).collect();
    assert_eq!(changed, [&json!(3)], "{c}");
    drop(mcp);
    node.shutdown();
}

/// A lid mated rim to rim sits on the box, not upside down inside it.
#[test]
fn rims_of_holes_face_each_other() {
    let (node, mut mcp, _dir) = session("rims");
    let studio = ok(&mut mcp, "get_snapshot", json!({}))["active_tab_id"].clone();
    for x in [0.0, 100.0] {
        let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": x, "y": 0, "width": 30, "height": 30 } }, { "circle": { "center": [x + 10.0, 10], "diameter": 6 } }] }));
        extrude(&mut mcp, &sk, json!({}));
    }
    ok(&mut mcp, "create_tab", json!({ "name": "A", "kind": "Assembly" }));
    let r = mcp.tool("set_variables", json!({ "variables": [{ "name": "x", "expression": "1" }] }));
    assert!(is_error(&r) && text(&r).contains("Part Studio"), "{r}");
    let a = ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 1, "grounded": true }))["instance"]["instance_id"].clone();
    let b = ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 2, "position_mm": [0, 0, 50] }))["instance"]["instance_id"].clone();
    let g = ok(&mut mcp, "get_geometry", json!({}));
    let rim = |id: &Value, z: f64, axis: f64| {
        let i = g["instances"].as_array().unwrap().iter().find(|i| i["instance_id"] == *id).unwrap();
        let e = i["part"]["edges"].as_array().unwrap().iter().find(|e| e["type"] == "circle" && near(&e["center_mm"][2], z)).unwrap();
        assert_eq!(e["axis"], json!([0.0, 0.0, axis]), "a rim looks out of its face: {e}");
        e["edge"].clone()
    };
    let m = ok(&mut mcp, "add_mate", json!({ "kind": "Fastened", "a": { "instance_id": a, "at": rim(&a, 10.0, 1.0) }, "b": { "instance_id": b, "at": rim(&b, 0.0, -1.0) } }));
    let moved = m["changes"]["moved_instances"].as_array().unwrap().iter().find(|i| i["instance_id"] == b).unwrap_or_else(|| panic!("{m}"));
    assert!(near(&moved["position_mm"][2], 10.0), "on top of the box: {moved}");
    assert_eq!((&moved["rotation_deg"][0], &moved["rotation_deg"][1]), (&json!(0.0), &json!(0.0)), "upright: {moved}");
    drop(mcp);
    node.shutdown();
}

#[test]
fn python_scripts_make_parts_when_the_operator_allows_them() {
    let code = "import inventia_py as cad\nn = int(cad.param('count', 3))\npeg = cad.extrude(cad.Sketch().circle([0, 0], 2), 10)\ncad.pattern_linear(peg, [1, 0, 0], 10, n)\ncad.set_name(cad.bodies(), 'Peg')\n";
    let (node, mut mcp, dir) = session("scripts-off");
    let refused = mcp.tool("add_script", json!({ "name": "Pegs", "code": code }));
    assert!(is_error(&refused) && text(&refused).contains("--allow-scripts"), "{refused}");
    drop(mcp);
    if inventia_script_python_missing() {
        eprintln!("SKIPPED: no Python 3");
        return;
    }

    let mut mcp = Mcp::spawn(&["--node", &node.local_addr.to_string(), "--allow-edits", "--allow-scripts"]);
    mcp.initialize();
    ok(&mut mcp, "create_document", json!({ "name": "Scripts" }));
    let reference = ok(&mut mcp, "script_api", json!({}));
    assert!(reference["reference"].as_str().unwrap().contains("pattern_linear"));

    let made = ok(&mut mcp, "add_script", json!({ "name": "Pegs", "code": code, "params": [{ "name": "count", "value": 3, "label": "Number of pegs", "unit": "" }] }));
    assert_eq!((&made["changes"]["ok"], &made["changes"]["part_count"]), (&json!(true), &json!(3)), "{made}");
    let id = made["feature_id"].as_u64().unwrap();

    // Only a setting changes: the code does not have to be sent again.
    let more = ok(&mut mcp, "add_script", json!({ "feature_id": id, "params": [{ "name": "count", "value": 5 }] }));
    assert_eq!(more["changes"]["part_count"], 5, "{more}");
    // One undo takes exactly that back.
    let back = ok(&mut mcp, "undo", json!({}));
    assert_eq!(back["changes"]["part_count"], 3, "{back}");

    // A mistake answers with the Python error and its line, and is fixed in place.
    let broken = ok(&mut mcp, "add_script", json!({ "feature_id": id, "code": "import inventia_py as cad\ncad.extrude(cad.Sketch().circle([0, 0], missing), 3)\n" }));
    let error = broken["changes"]["error"].as_str().unwrap_or_default();
    assert!(broken["changes"]["ok"] == false && error.contains("missing") && error.contains("line 2"), "{broken}");
    let undone = ok(&mut mcp, "undo", json!({}));
    assert_eq!((&undone["changes"]["ok"], &undone["changes"]["part_count"]), (&json!(true), &json!(3)), "{undone}");

    let not_ours = mcp.tool("add_script", json!({ "name": "x", "code": "print('hello')" }));
    assert!(text(&not_ours).contains("inventia_py"), "{not_ours}");
    drop(mcp);
    drop(node);
    let _ = std::fs::remove_dir_all(dir);
}

/// A part made in one call: later steps use what earlier ones made, one undo takes all of it
/// back, and a failing step leaves nothing behind.
#[test]
fn a_batch_is_one_step_and_all_or_nothing() {
    let (node, mut mcp, _dir) = session("batch");
    let steps = |radius: f64| json!([
        { "tool": "set_variables", "args": { "variables": [{ "name": "w", "expression": "40" }] } },
        { "tool": "add_sketch", "as": "outline", "args": { "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": "#w", "height": 30 } }] } },
        { "tool": "upsert_feature", "as": "body", "args": { "feature": { "Extrude": { "name": "Body", "sketch_id": "$outline", "depth_mm": 10 } } } },
        { "tool": "upsert_feature", "as": "round", "args": { "feature": { "Fillet": { "radius_mm": radius, "edges": { "find": { "kind": "edge", "type": "line", "direction": "z", "made_by": "$body" } } } } } },
        { "tool": "add_sketch", "as": "drill", "args": { "plane": { "find": { "kind": "face", "direction": "+z", "extreme": "+z" } }, "shapes": [{ "circle": { "center": [0, 0], "diameter": 6 } }] } },
        { "tool": "upsert_feature", "args": { "feature": { "Extrude": { "sketch_id": "$drill", "depth_mm": -10, "mode": "Remove", "target_parts": ["$body.part"] } } } },
        { "tool": "set_part", "args": { "part_id": "$body.part", "name": "Base", "color": "#204080", "material": "Aluminum 6061" } },
    ]);
    let r = mcp.tool("batch", json!({ "steps": steps(500.0) }));
    assert!(is_error(&r) && text(&r).contains("step 4") && text(&r).contains("Nothing was changed"), "{r}");
    let s = short(&mut mcp, "get_snapshot", json!({}));
    assert_eq!((&s["features"], &s["undo_steps"]), (&json!([]), &json!(0)), "{s}");

    let b = short(&mut mcp, "batch", json!({ "steps": steps(5.0) }));
    assert_eq!((&b["changes"]["ok"], &b["changes"]["part_count"]), (&json!(true), &json!(1)), "{b}");
    let pi = std::f64::consts::PI;
    let want = 10.0 * (1200.0 - (4.0 - pi) * 25.0 - pi * 9.0);
    let part = &b["changes"]["parts"][0]["added"];
    assert!(near(&part["volume_mm3"], want) && part["name"] == "Base" && part["material"] == "Aluminum 6061", "{b}");
    assert!(b.to_string().len() < 1500, "the answer stays short: {}", b.to_string().len());

    // What was made can be found by who made it.
    let g = short(&mut mcp, "get_geometry", json!({ "made_by": b["steps"][3]["id"], "kind": "face" }));
    assert_eq!(g["faces"].as_array().unwrap().len(), 4, "the four rounded corners: {g}");
    let holes = short(&mut mcp, "get_geometry", json!({ "kind": "edge", "type": "circle", "radius_mm": 3, "at": { "z": 10 } }));
    assert_eq!(holes["edges"].as_array().unwrap().len(), 1, "{holes}");

    let u = short(&mut mcp, "undo", json!({}));
    assert_eq!((&u["undo_steps_left"], &u["changes"]["part_count"]), (&json!(0), &json!(0)), "one step: {u}");
    ok(&mut mcp, "redo", json!({}));

    // keep_on_error: what worked stays.
    let k = short(&mut mcp, "batch", json!({ "keep_on_error": true, "steps": [
        { "tool": "add_sketch", "as": "s", "args": { "plane": "Top", "shapes": [{ "rect": { "x": 100, "y": 0, "width": 5, "height": 5 } }] } },
        { "tool": "upsert_feature", "args": { "feature": { "Extrude": { "sketch_id": "$nothing", "depth_mm": 1 } } } },
    ] }));
    assert!(k["failed"].as_str().unwrap().contains("$nothing") && k["steps"].as_array().unwrap().len() == 1, "{k}");
    // Scripts are read by a person one at a time.
    let r = mcp.tool("batch", json!({ "steps": [{ "tool": "add_script", "args": { "name": "x", "code": "import inventia_py" } }] }));
    assert!(is_error(&r), "{r}");
    drop(mcp);
    node.shutdown();
}

/// Everything an ordinary modelling session asks for fits in short answers.
#[test]
fn answers_are_short_unless_detail_is_asked() {
    let (node, mut mcp, _dir) = session("short");
    let holes: Vec<Value> = (0..10).map(|i| json!({ "circle": { "center": [8 + 10 * i, 10], "diameter": 5 } })).collect();
    let mut shapes = vec![json!({ "rect": { "x": 0, "y": 0, "width": 110, "height": 20 } })];
    shapes.extend(holes);
    let sk = short(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": shapes }));
    assert_eq!(sk["regions"].as_array().unwrap().len(), 11, "{sk}");
    assert!(sk["feature"].is_null() && sk.to_string().len() < 1200, "{}", sk.to_string().len());
    let e = short(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 4 } } }));
    assert!(e.to_string().len() < 400 && e["changes"]["ok"] == true, "{e}");
    let s = short(&mut mcp, "get_snapshot", json!({}));
    assert!(s["features"][1].as_str().unwrap().contains("depth_mm 4"), "{s}");
    let one = short(&mut mcp, "get_snapshot", json!({ "feature_ids": [e["feature_id"]] }));
    assert_eq!(one["features"][0]["Extrude"]["depth_mm"], 4.0, "{one}");
    drop(mcp);
    node.shutdown();
}

/// Polylines, arcs and slots follow variables too, and round corners stay tangent.
#[test]
fn outlines_and_round_corners_follow_the_variables() {
    let (node, mut mcp, _dir) = session("outline");
    let pi = std::f64::consts::PI;
    ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "60" }, { "name": "r", "expression": "5" }] }));
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [
        { "polyline": { "closed": true, "points": [[0, 0, "#r"], ["#w", 0, "#r"], ["#w", 40, "#r"], [0, 40]] } },
        { "slot": { "from": [15, 20], "to": ["#w - 15", 20], "width": "#r * 2" } },
    ] }));
    let e = extrude(&mut mcp, &sk, json!({ "depth_mm": 1 }));
    let area = |w: f64, r: f64| w * 40.0 - 0.75 * (4.0 - pi) * r * r - ((w - 30.0) * 2.0 * r + pi * r * r);
    assert!(near(&e["changes"]["parts"][0]["added"]["volume_mm3"], area(60.0, 5.0)), "{e}");
    let v = ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "w", "expression": "90" }, { "name": "r", "expression": "8" }] }));
    assert_eq!(v["changes"]["ok"], true, "{v}");
    assert!(near(&v["changes"]["parts"][0]["changed"]["volume_mm3"], area(90.0, 8.0)), "{v}");

    // A variable in use is not deleted; an unused one is.
    let r = mcp.tool("delete_items", json!({ "variables": ["r"] }));
    assert!(is_error(&r) && text(&r).contains("still used"), "{r}");
    ok(&mut mcp, "set_variables", json!({ "variables": [{ "name": "spare", "expression": "1" }] }));
    ok(&mut mcp, "delete_items", json!({ "variables": ["spare"] }));
    let s = short(&mut mcp, "get_snapshot", json!({}));
    assert_eq!(s["variables"], json!(["#w = 90", "#r = 8"]), "{s}");

    let arc = ok(&mut mcp, "add_sketch", json!({ "plane": "Front", "shapes": [
        { "polyline": { "points": [[0, 10], [0, 0], [20, 0], [20, 10]] } },
        { "arc": { "center": [10, 10], "start": [20, 10], "end": [0, 10], "tangent": true } },
    ] }));
    assert!(near(&arc["feature"]["Sketch"]["regions"][0]["area_mm2"], 200.0 + pi * 50.0), "{arc}");
    let tangents = arc["feature"]["Sketch"]["constraints"].as_array().unwrap().iter().filter(|c| c.get("Tangent").is_some()).count();
    assert_eq!(tangents, 2, "{arc}");
    let r = mcp.tool("add_sketch", json!({ "plane": "Top", "shapes": [{ "polyline": { "closed": true, "points": [[0, 0, 9], [10, 0, 9], [10, 10], [0, 10]] } }] }));
    assert!(is_error(&r) && text(&r).contains("do not fit"), "{r}");
    drop(mcp);
    node.shutdown();
}

#[test]
fn bodies_are_measured_and_overlaps_found() {
    let (node, mut mcp, _dir) = session("measure");
    let studio = ok(&mut mcp, "get_snapshot", json!({}))["active_tab_id"].clone();
    for (x, w) in [(0.0, 20.0), (18.0, 10.0), (40.0, 10.0)] {
        let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": x, "y": 0, "width": w, "height": 10 } }] }));
        extrude(&mut mcp, &sk, json!({}));
    }
    let o = short(&mut mcp, "check_overlaps", json!({}));
    let list = o["overlaps"].as_array().unwrap();
    assert!(list.len() == 1 && near(&list[0]["overlap_mm3"], 200.0) && list[0]["a"]["id"] == 1 && list[0]["b"]["id"] == 2, "{o}");
    let o = short(&mut mcp, "check_overlaps", json!({ "clearance_mm": 15 }));
    assert!(near(&o["closer_than_clearance"][0]["distance_mm"], 12.0), "{o}");
    let d = short(&mut mcp, "measure", json!({ "a": { "part_id": 1 }, "b": { "part_id": 3 } }));
    assert!(near(&d["distance_mm"], 20.0), "{d}");
    let side = |part: u64, dir: &str| json!({ "find": { "part_ids": [part], "kind": "face", "direction": dir } });
    let d = short(&mut mcp, "measure", json!({ "a": side(1, "-x"), "b": side(3, "+x") }));
    assert!(near(&d["distance_mm"], 50.0) && near(&d["angle_deg"], 0.0), "{d}");
    let d = short(&mut mcp, "measure", json!({ "a": side(1, "-x"), "b": side(3, "+z") }));
    assert!(near(&d["angle_deg"], 90.0), "{d}");

    // In an Assembly the instances count, where they stand; moving one answers normally.
    ok(&mut mcp, "create_tab", json!({ "name": "A", "kind": "Assembly" }));
    ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 1, "grounded": true }));
    let b = ok(&mut mcp, "insert_part", json!({ "tab_id": studio, "part_id": 3 }))["instance"]["instance_id"].clone();
    for (x, volume) in [(-30.0, 1000.0), (-25.0, 500.0), (-20.0, 0.0)] {
        let m = short(&mut mcp, "insert_part", json!({ "instance_id": b, "position_mm": [x, 0, 0] }));
        assert_eq!(m["instance"]["position_mm"][0], x, "{m}");
        let o = short(&mut mcp, "check_overlaps", json!({}));
        let found = o["overlaps"].as_array().unwrap().first().map_or(0.0, |p| p["overlap_mm3"].as_f64().unwrap());
        assert!((found - volume).abs() < 1.0, "{x}: {o}");
    }
    drop(mcp);
    node.shutdown();
}

/// Drawing, cutting outline, stress study, version and branch of one bracket.
#[test]
fn a_finished_part_is_drawn_studied_and_versioned() {
    let dir = temp_dir("finish");
    let (node, _) = node_with_document(&dir);
    let out = dir.join("out");
    let mut mcp = Mcp::spawn(&["--node", &node.local_addr.to_string(), "--allow-edits", "--export-dir", out.to_str().unwrap()]);
    mcp.initialize();
    ok(&mut mcp, "create_document", json!({ "name": "Beam" }));
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": 100, "height": 10 } }] }));
    extrude(&mut mcp, &sk, json!({}));
    let studio = short(&mut mcp, "get_snapshot", json!({}))["active_tab_id"].clone();

    let d = short(&mut mcp, "make_drawing", json!({ "name": "Sheet", "notes": ["All edges deburred"] }));
    assert!(d["problems"].is_null() && d["scale"] == 1.0 && d["dimensions_shown"].as_u64() > Some(0), "{d}");
    let top = json!({ "find": { "kind": "face", "direction": "+z" } });
    for (name, extra) in [("sheet.pdf", json!({ "tab_id": d["drawing_tab_id"] })), ("sheet.dxf", json!({ "tab_id": d["drawing_tab_id"] })), ("cut.dxf", json!({ "faces": top })), ("beam.step", json!({ "part_ids": [1] }))] {
        let mut args = json!({ "file_name": name });
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let r = short(&mut mcp, "export", args);
        assert!(r["bytes_written"].as_u64() > Some(100) && out.join(name).exists(), "{name}: {r}");
    }

    // A steel beam held at one end, 100 N down at the other: F L^3 / (3 E I).
    let study = json!({
        "fixed": [{ "find": { "kind": "face", "direction": "-x" } }],
        "loads": [{ "faces": { "find": { "kind": "face", "direction": "+x" } }, "force_n": [0, 0, -100] }],
    });
    let r = mcp.tool("simulate", study.clone());
    assert!(is_error(&r) && text(&r).contains("material"), "{r}");
    let mut with = study;
    with["material"] = json!("Aluminum 6061");
    let s = short(&mut mcp, "simulate", with);
    assert_eq!(s["status"], "done", "{s}");
    let e_mpa = inventia_protocol::PartMaterial::library().into_iter().find(|m| m.name == "Aluminum 6061").unwrap().youngs_modulus_mpa;
    let bend = 100.0 * 1e6 / (3.0 * e_mpa * 10_000.0 / 12.0);
    let got = s["max_displacement_mm"].as_f64().unwrap();
    assert!((got - bend).abs() < 0.08 * bend, "{got} instead of {bend}: {s}");
    let now = short(&mut mcp, "get_snapshot", json!({}));
    assert_eq!(now["active_tab_id"], studio, "modelling goes on where it was");
    let kinds = |k: &str| now["tabs"].as_array().unwrap().iter().filter(|t| t["kind"] == k).count();
    assert_eq!((kinds("Drawing"), kinds("Simulation")), (1, 1), "the refused study left no tab: {}", now["tabs"]);

    short(&mut mcp, "versions", json!({ "action": "create_version", "name": "v1" }));
    short(&mut mcp, "versions", json!({ "action": "create_branch", "name": "longer" }));
    let sketch = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "circle": { "center": [0, 50], "diameter": 5 } }] }));
    extrude(&mut mcp, &sketch, json!({}));
    short(&mut mcp, "versions", json!({ "action": "switch_branch", "name": "main" }));
    ok(&mut mcp, "get_snapshot", json!({ "tab_id": studio }));
    assert_eq!(short(&mut mcp, "get_snapshot", json!({}))["parts"].as_array().unwrap().len(), 1);
    let m = short(&mut mcp, "versions", json!({ "action": "merge", "name": "longer" }));
    assert_eq!((&m["merged"], &m["ok"]), (&json!(true), &json!(true)), "{m}");
    let s = short(&mut mcp, "get_snapshot", json!({ "tab_id": studio }));
    assert_eq!(s["parts"].as_array().unwrap().len(), 2, "{s}");
    let l = short(&mut mcp, "versions", json!({ "action": "list" }));
    assert!(l["branches"].as_array().unwrap().len() == 2 && l["versions"][0]["name"] == "v1", "{l}");
    drop(mcp);
    node.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

fn inventia_script_python_missing() -> bool {
    !["python", "python3"].iter().any(|p| Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success()))
}

fn new_studio(mcp: &mut Mcp) {
    ok(mcp, "create_tab", json!({ "name": "Next", "kind": "PartStudio" }));
}

fn feature(mcp: &mut Mcp, f: Value) -> Value {
    let r = short(mcp, "upsert_feature", json!({ "feature": f }));
    assert_eq!(r["changes"]["ok"], true, "{r}");
    r
}

fn sketch(mcp: &mut Mcp, plane: &str, shape: Value) -> Value {
    short(mcp, "add_sketch", json!({ "plane": plane, "shapes": [shape] }))["feature_id"].clone()
}

/// Volumes of the parts, by name.
fn volumes(mcp: &mut Mcp) -> Vec<(String, f64)> {
    let s = short(mcp, "get_snapshot", json!({}));
    s["parts"].as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap().into(), p["volume_mm3"].as_f64().unwrap_or(0.0))).collect()
}

/// An agent makes holes, lofts, surfaces, a folded box and a frame with the short forms.
#[test]
fn holes_lofts_surfaces_sheets_and_frames_are_made_in_short_form() {
    let (_node, mut mcp, _dir) = session("modelling");
    let m = &mut mcp;
    // Holes for M6 screws, then threads instead.
    let s = sketch(m, "Top", json!({ "rect": { "center": [0, 0], "width": 60, "height": 40 } }));
    feature(m, json!({ "Extrude": { "sketch_id": s, "depth_mm": 10 } }));
    let top = short(m, "get_geometry", json!({ "kind": "face", "direction": "+z" }));
    let top = top["faces"][0].as_str().unwrap().split_whitespace().next().unwrap().trim_end_matches(':').to_string();
    let h = feature(m, json!({ "Hole": { "plane": top, "at_mm": [[-20, 0, 10], [20, 0, 10]], "screw": "M6" } }));
    let area = |d: f64| std::f64::consts::PI * d * d / 4.0;
    assert!((volumes(m)[0].1 - (24000.0 - 2.0 * 10.0 * area(6.6))).abs() < 1.0);
    feature(m, json!({ "Hole": { "id": h["feature_id"], "screw": "M6", "fit": "Tapped", "depth_mm": 6, "tip_angle_deg": 0 } }));
    assert!((volumes(m)[0].1 - (24000.0 - 2.0 * 6.0 * area(5.0))).abs() < 1.0);
    let snap = short(m, "get_snapshot", json!({ "feature_ids": [h["feature_id"]] })).to_string();
    assert!(snap.contains("M6x1") && !snap.contains("\"pin\""), "{snap}");

    // Another screw takes its own head size; heads and axes may be named plainly.
    feature(m, json!({ "Hole": { "id": h["feature_id"], "screw": "M4", "style": "Counterbore", "depth_mm": null } }));
    feature(m, json!({ "Hole": { "id": h["feature_id"], "screw": "M6" } }));
    let snap = short(m, "get_snapshot", json!({ "feature_ids": [h["feature_id"]] })).to_string();
    assert!(snap.contains("Counterbore") && snap.contains("11.0") && !snap.contains("8.0"), "{snap}");
    new_studio(m);
    let l = sketch(m, "Front", json!({ "polyline": { "points": [[10, 0], [10, 30]], "closed": false } }));
    let r = feature(m, json!({ "Surface": { "op": "Revolve", "curves": l, "axis": "z" } }));
    assert!(near(&r["changes"]["parts"][0]["added"]["area_mm2"], std::f64::consts::TAU * 300.0), "{r}");

    // A loft from a square to a smaller one.
    new_studio(m);
    let a = sketch(m, "Top", json!({ "rect": { "center": [0, 0], "width": 20, "height": 20 } }));
    let up = feature(m, json!({ "Plane": { "base": "Top", "offset_mm": 30 } }))["feature_id"].to_string();
    let b = sketch(m, &up, json!({ "rect": { "center": [0, 0], "width": 10, "height": 10 } }));
    feature(m, json!({ "Loft": { "sections": [a, b], "ruled": true } }));
    assert!((volumes(m)[0].1 - 7000.0).abs() < 1.0);

    // A skin, thickened; then split in two.
    new_studio(m);
    let l = sketch(m, "Top", json!({ "polyline": { "points": [[-10, 0], [20, 0]], "closed": false } }));
    let r = feature(m, json!({ "Surface": { "op": "Extrude", "curves": l, "depth_mm": 10 } }));
    let skin = &r["changes"]["parts"][0]["added"];
    assert!(skin["surface"] == true && near(&skin["area_mm2"], 300.0), "{r}");
    feature(m, json!({ "Surface": { "op": "Thicken", "part_id": skin["part_id"], "thickness_mm": 2, "symmetric": true } }));
    let part = short(m, "get_snapshot", json!({}))["parts"][0]["part_id"].clone();
    feature(m, json!({ "Surface": { "op": "Cut", "targets": [part], "tool": "Right", "keep": "Both" } }));
    feature(m, json!({ "Plane": { "base": "Top", "offset_mm": 4 } }));

    // A bracket, folded and flat.
    new_studio(m);
    let s = sketch(m, "Top", json!({ "rect": { "center": [30, 20], "width": 60, "height": 40 } }));
    let r = feature(m, json!({ "SheetMetal": { "op": "Base", "sketch_id": s, "thickness_mm": 2, "radius_mm": 3 } }));
    let plate = r["changes"]["parts"][0]["added"]["part_id"].clone();
    let edges = json!({ "find": { "kind": "edge", "type": "line", "direction": "y", "near": [60, 20, 2], "limit": 1 } });
    feature(m, json!({ "SheetMetal": { "op": "Flange", "edges": edges, "length_mm": 25 } }));
    let r = feature(m, json!({ "SheetMetal": { "op": "FlatPattern", "part_id": plate, "k_factor": 0.4 } }));
    let flat = &r["changes"]["parts"][0]["added"];
    let bend = std::f64::consts::FRAC_PI_2 * 3.8;
    assert!(near(&flat["size_mm"][0], 80.0 + bend) && flat["bends"].as_array().unwrap().len() == 1, "{r}");

    // A table frame with its cut list.
    new_studio(m);
    let s = sketch(m, "Top", json!({ "rect": { "center": [0, 0], "width": 500, "height": 300 } }));
    feature(m, json!({ "Frame": { "paths": [s], "profile": "Square tube 40x40x3" } }));
    let legs = json!([[[-250, -150, 0], [-250, -150, -400]], [[250, 150, 0], [250, 150, -400]]]);
    feature(m, json!({ "Frame": { "lines_mm": legs, "profile": "round tube 33.7x2.6" } }));
    let snap = short(m, "get_snapshot", json!({}));
    let list = snap["cut_list"].as_array().unwrap();
    assert!(list.len() == 3 && list.iter().any(|l| l.as_str().unwrap().starts_with("2 x Square tube 40x40x3, 540.0 mm, ends cut 45.0 / 45.0")), "{snap}");
    // Without its sketch the frame goes too, the legs stay.
    short(m, "delete_items", json!({ "feature_ids": [s] }));
    assert_eq!(volumes(m).len(), 2);
}

#[test]
fn mistakes_in_short_forms_are_explained() {
    let (_node, mut mcp, _dir) = session("modelling-errors");
    for (f, says) in [
        (json!({ "Hole": { "sketch_id": 5 } }), "screw or a diameter_mm"),
        (json!({ "Hole": { "sketch_id": 5, "screw": "M7" } }), "unknown screw"),
        (json!({ "Hole": { "screw": "M6" } }), "needs sketch_id"),
        (json!({ "Surface": { "curves": 5 } }), "needs an op: Extrude"),
        (json!({ "SheetMetal": { "op": "Flange", "edges": [], "length_mm": 5, "height": 3 } }), "unknown field \"height\""),
        (json!({ "SheetMetal": { "op": "FlatPattern", "part_id": 4 } }), "there is no part 4"),
        (json!({ "Frame": { "paths": [5], "profile": "Pipe" } }), "unknown profile"),
    ] {
        let r = mcp.tool("upsert_feature", json!({ "feature": f }));
        assert!(is_error(&r) && text(&r).contains(says), "{f}: {}", text(&r));
    }
}

/// Long lists are cut and say so; the rest comes by page or by name. A cut that eats a whole
/// part is reported.
#[test]
fn long_lists_come_in_pages_and_a_part_cut_away_is_reported() {
    let (node, mut mcp, _dir) = session("pages");
    let steps: Vec<Value> = (0..46)
        .map(|i| json!({ "tool": "add_sketch", "args": { "name": format!("Row {i}"), "plane": "Top", "shapes": [{ "rect": { "center": [i * 20, 0], "width": 10, "height": 10 } }] } }))
        .collect();
    ok(&mut mcp, "batch", json!({ "steps": steps }));
    let all = short(&mut mcp, "get_snapshot", json!({}));
    assert_eq!(all["features"].as_array().unwrap().len(), 40, "{all}");
    assert_eq!(all["more"]["features"], "1-40 of 46");
    let rest = short(&mut mcp, "get_snapshot", json!({ "offset": 40 }));
    assert_eq!((rest["features"].as_array().unwrap().len(), &rest["more"]["features"]), (6, &json!("41-46 of 46")));
    let one = short(&mut mcp, "get_snapshot", json!({ "search": "row 45" }));
    assert!(one["features"].as_array().unwrap().len() == 1 && one["more"].is_null(), "{one}");
    let id: u64 = one["features"][0].as_str().unwrap().split_whitespace().next().unwrap().parse().unwrap();

    short(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": id, "depth_mm": 5 } } }));
    let other = short(&mut mcp, "get_snapshot", json!({ "search": "row 44" }))["features"][0].as_str().unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap();
    short(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": other, "depth_mm": 5 } } }));
    let cut = short(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "center": [900, 0], "width": 30, "height": 30 } }] }));
    let r = short(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": cut["feature_id"], "depth_mm": 5, "mode": "Remove" } } }));
    assert!(r["changes"]["warning"].as_str().unwrap_or_default().contains("The cut left nothing of"), "{r}");
    drop(mcp);
    node.shutdown();
}

/// A material the agent makes up needs only a density; it can be used again by its name.
#[test]
fn a_part_gets_a_material_of_its_own() {
    let (node, mut mcp, _dir) = session("material");
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": 100, "height": 100 } }, { "circle": { "center": [200, 0], "diameter": 50 } }] }));
    ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 10 } } }));
    let r = short(&mut mcp, "set_part", json!({ "part_id": 1, "material": { "name": "Depron", "density_g_cm3": 0.033 } }));
    assert!(r["part"]["material"] == "Depron" && near(&r["part"]["mass_g"], 3.3), "{r}");
    let r = short(&mut mcp, "set_part", json!({ "part_id": 2, "material": "depron" }));
    assert_eq!(r["part"]["material"], "Depron", "{r}");
    let r = mcp.tool("set_part", json!({ "part_id": 2, "material": "Unobtainium" }));
    assert!(is_error(&r) && text(&r).contains("density_g_cm3"), "{r}");
    let r = mcp.tool("set_part", json!({ "part_id": 2, "material": { "name": "X", "density": 1 } }));
    assert!(is_error(&r) && text(&r).contains("unknown field"), "{r}");
    drop(mcp);
    node.shutdown();
}

/// Hollow, repeat, copy and delete, in the agent's short form.
#[test]
fn whole_parts_are_shelled_repeated_and_deleted() {
    let (node, mut mcp, _dir) = session("bodies");
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": 100, "height": 60 } }] }));
    ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 20 } } }));
    let volume = |mcp: &mut Mcp| -> Vec<f64> {
        ok(mcp, "get_snapshot", json!({}))["parts"].as_array().unwrap().iter().map(|p| p["volume_mm3"].as_f64().unwrap()).collect()
    };
    let feature = |mcp: &mut Mcp, f: Value| ok(mcp, "upsert_feature", json!({ "feature": f }));
    let hole = feature(&mut mcp, json!({ "Hole": { "plane": "Top", "at_mm": [[10, 10, 0]], "diameter_mm": 4, "flip": true } }));
    feature(&mut mcp, json!({ "Body": { "op": "Linear", "features": [hole["feature_id"]], "axis": "X", "spacing_mm": 20, "count": 5, "axis2": "Y", "spacing2_mm": 40, "count2": 2 } }));
    let drilled = 100.0 * 60.0 * 20.0 - 10.0 * std::f64::consts::PI * 4.0 * 20.0;
    assert!((volume(&mut mcp)[0] - drilled).abs() < 0.1, "{:?} is not {drilled}", volume(&mut mcp));
    feature(&mut mcp, json!({ "Body": { "op": "Move", "parts": [1], "by_mm": [0, 0, 50], "copy": true } }));
    feature(&mut mcp, json!({ "Body": { "op": "Shell", "part_id": 1, "thickness_mm": 1 } }));
    let v = volume(&mut mcp);
    assert!(v.len() == 2 && v[0] < 0.3 * v[1] && (v[1] - drilled).abs() < 0.1, "{v:?}");
    feature(&mut mcp, json!({ "Body": { "op": "Delete", "parts": [1] } }));
    assert_eq!(volume(&mut mcp).len(), 1);
    let bad = mcp.tool("upsert_feature", json!({ "feature": { "Body": { "op": "Shell", "part_id": 2, "wall_mm": 1 } } }));
    assert!(is_error(&bad) && text(&bad).contains("thickness_mm"), "{bad}");
    drop(mcp);
    node.shutdown();
}

/// A whole assembly goes into another one, and rows of the tree go into folders.
#[test]
fn assemblies_are_inserted_whole_and_rows_get_folders() {
    let (node, mut mcp, _dir) = session("subassembly");
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Top", "shapes": [{ "rect": { "x": 0, "y": 0, "width": 10, "height": 10 } }] }));
    let ex = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 10 } } }));
    let f = ok(&mut mcp, "set_folder", json!({ "name": "Base", "features": [sk["feature_id"], ex["feature_id"]] }));
    assert_eq!(f["folder"]["holds"], "feature", "{f}");
    // A row is in one folder only.
    ok(&mut mcp, "set_folder", json!({ "name": "Solid", "features": [ex["feature_id"]] }));
    let s = short(&mut mcp, "get_snapshot", json!({}));
    assert_eq!(s["folders"][0]["ids"], json!([sk["feature_id"]]), "{s}");
    let part_tab = s["active_tab_id"].clone();
    ok(&mut mcp, "delete_items", json!({ "folder_ids": [f["folder"]["folder_id"]] }));
    let make = |mcp: &mut Mcp, name: &str| ok(mcp, "create_tab", json!({ "name": name, "kind": "Assembly" }))["tab_id"].clone();
    let leg = make(&mut mcp, "Leg");
    for x in [0, 20] {
        ok(&mut mcp, "insert_part", json!({ "tab_id": part_tab, "part_id": 1, "position_mm": [x, 0, 0] }));
    }
    make(&mut mcp, "Table");
    let r = short(&mut mcp, "insert_part", json!({ "tab_id": leg, "position_mm": [0, 0, 50] }));
    assert_eq!(r["instances"].as_array().map(Vec::len), Some(2), "{r}");
    let one = r["instances"][0]["instance_id"].clone();
    ok(&mut mcp, "insert_part", json!({ "instance_id": one, "position_mm": [0, 0, 70] }));
    let s = short(&mut mcp, "get_snapshot", json!({}));
    assert!(s["instances"].as_array().unwrap().iter().all(|i| i["position_mm"][2] == 70.0), "{s}");
    drop(mcp);
    node.shutdown();
}

/// A wing section: a smooth curve that ends in a sharp corner, extruded and cut.
#[test]
fn splines_make_smooth_solids() {
    let (node, mut mcp, _dir) = session("spline");
    let wing = json!([[100, 0], [60, 8], [20, 9], [0, 0], [20, -5], [60, -3], [100, 0]]);
    let sk = ok(&mut mcp, "add_sketch", json!({ "plane": "Front", "shapes": [{ "spline": { "points": wing } }] }));
    let r = ok(&mut mcp, "upsert_feature", json!({ "feature": { "Extrude": { "sketch_id": sk["feature_id"], "depth_mm": 50 } } }));
    assert_eq!(r["changes"]["ok"], true, "{r}");
    let g = ok(&mut mcp, "get_geometry", json!({}));
    assert_eq!(g["parts"][0]["face_count"], 8, "six smooth sides and two ends: {g}");
    drop(mcp);
    node.shutdown();
}
