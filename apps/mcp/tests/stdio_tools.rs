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
        let mut child = Command::new(env!("CARGO_BIN_EXE_inventia-mcp"))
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
        reply["result"].clone()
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
    assert_eq!(names, ["open_document", "get_snapshot", "upsert_feature", "export_step"]);
    for t in list["result"]["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }

    // Nothing is open yet.
    let r = mcp.tool("upsert_feature", json!({ "feature": plane("P0", 5.0) }));
    assert!(is_error(&r) && text(&r).contains("open_document"), "{r}");

    let r = mcp.tool("open_document", json!({ "doc_id": doc_id }));
    assert!(!is_error(&r), "{r}");
    let opened = &r["structuredContent"];
    assert_eq!(opened["read_only"], false);
    assert_eq!(opened["document"]["doc_id"], doc_id.as_str());
    assert!(opened["document"]["my_permissions"].as_array().unwrap().iter().any(|p| p == "edit"), "{opened}");

    let r = mcp.tool("upsert_feature", json!({ "feature": plane("MCP Plane", 12.5) }));
    assert!(!is_error(&r), "{r}");
    let feature_id = r["structuredContent"]["feature_id"].as_u64().expect("new feature id");
    assert!(feature_id > 0);

    let r = mcp.tool("get_snapshot", json!({}));
    assert!(!is_error(&r), "{r}");
    let features = r["structuredContent"]["features"].as_array().unwrap().clone();
    let stored = features.iter().find(|f| f["Plane"]["id"] == feature_id).expect("the plane is in the snapshot");
    assert_eq!(stored["Plane"]["name"], "MCP Plane");
    assert_eq!(stored["Plane"]["offset_mm"], 12.5);
    assert!(!r["structuredContent"]["tabs"].as_array().unwrap().is_empty(), "{r}");

    // Replacing by id keeps one feature.
    let mut edited = stored.clone();
    edited["Plane"]["offset_mm"] = json!(20.0);
    let r = mcp.tool("upsert_feature", json!({ "feature": edited }));
    assert!(!is_error(&r), "{r}");
    let planes: Vec<&Value> =
        r["structuredContent"]["snapshot"]["features"].as_array().unwrap().iter().filter(|f| f["Plane"]["id"] == feature_id).collect();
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
        let r = mcp.tool("export_step", json!({ "file_name": bad }));
        assert!(is_error(&r), "{bad}: {r}");
    }
    let r = mcp.tool("export_step", json!({ "file_name": "part.step" }));
    if !is_error(&r) {
        let path = PathBuf::from(r["structuredContent"]["path"].as_str().unwrap());
        assert!(path.starts_with(std::path::absolute(&export_dir).unwrap()), "{r}");
    }

    // A named version is view-only: edits are refused before they reach the node.
    let r = mcp.tool("open_document", json!({ "doc_id": doc_id, "version": "v1" }));
    assert!(!is_error(&r), "{r}");
    assert_eq!(r["structuredContent"]["read_only"], true);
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
    let r = mcp.tool("export_step", json!({ "file_name": "part.step" }));
    assert!(is_error(&r) && text(&r).contains("--export-dir"), "{r}");
    // The read tools still work.
    let r = mcp.tool("get_snapshot", json!({}));
    assert!(!is_error(&r), "{r}");
    drop(mcp);
    node.shutdown();
}

#[test]
fn a_node_on_another_machine_is_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_inventia-mcp")).args(["--node", "192.0.2.1:7878"]).output().unwrap();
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
    assert_eq!(list["result"]["tools"].as_array().map(Vec::len), Some(4));
}
