//! MCP over stdio: JSON-RPC 2.0, one message per line (no batches). Implements `initialize`,
//! `ping`, `tools/list` and `tools/call`; notifications get no reply.

use std::io::{BufRead, Read, Write};

use base64::Engine;
use serde_json::{Value, json};

use crate::config::McpConfig;
use crate::tools::{Tools, tool_definitions};

/// Protocol revisions this server speaks; the newest is offered when the client asks for an
/// unknown one.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Longest accepted input line (one JSON-RPC message).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const INSTRUCTIONS: &str = "Inventia parametric CAD. Start with list_documents and open_document, or create_document. \
A part is made of features: add_sketch draws closed shapes, upsert_feature extrudes or revolves them \
and adds fillets and chamfers. Every edit answers with 'changes': check 'ok', 'warning' and the sizes, \
and look at the result with view. When an edit went wrong, undo it instead of piling on fixes. \
get_geometry gives the faces and edges that sketches, fillets and mates refer to; ask again after each \
edit. Name features and parts for what they are, and use set_variables for sizes a person may want to \
change. The person may be watching and editing the same document: do not touch what you were not asked \
to change. Lengths are mm, +Z is up, *_deg fields are degrees. You act as the local node's signed-in user: documents you may only view are read-only, and edits / exports may be disabled by the operator.";

pub struct McpServer {
    tools: Tools,
}

impl McpServer {
    pub fn new(cfg: McpConfig) -> Self {
        Self { tools: Tools::new(cfg) }
    }

    /// Answer one JSON-RPC message (`None` for notifications and responses).
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(error(Value::Null, INVALID_REQUEST, "expected one JSON-RPC object (batches are not supported)"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response to a request we never sent, or garbage: answer only if it has an id.
            return id.map(|id| error(id, INVALID_REQUEST, "missing method"));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let id = id?; // notifications (`notifications/initialized`, cancellations): no reply
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions(self.tools.config()) })),
            "tools/call" => self.tools_call(&params),
            other => Err((METHOD_NOT_FOUND, format!("method {other:?} not found"))),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => error(id, code, &message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params.get("protocolVersion").and_then(Value::as_str);
        let version = asked.filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v)).unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "inventia-mcp", "title": "Inventia CAD", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })
    }

    fn tools_call(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params.get("name").and_then(Value::as_str).ok_or((INVALID_PARAMS, "tools/call needs a tool name".to_string()))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(a @ Value::Object(_)) => a.clone(),
            Some(_) => return Err((INVALID_PARAMS, "arguments must be an object".into())),
        };
        let outcome = self.tools.call(name, &args).ok_or((INVALID_PARAMS, format!("unknown tool {name:?}")))?;
        Ok(match outcome {
            Ok(out) => {
                let mut content = vec![json!({ "type": "text", "text": out.json.to_string() })];
                if let Some(png) = out.png {
                    let data = base64::engine::general_purpose::STANDARD.encode(png);
                    content.push(json!({ "type": "image", "data": data, "mimeType": "image/png" }));
                }
                json!({ "content": content, "structuredContent": out.json, "isError": false })
            }
            Err(message) => json!({ "content": [{ "type": "text", "text": message }], "isError": true }),
        })
    }

    /// Serve until `input` ends: one message per line in, one reply per line out.
    pub fn run(&mut self, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        let mut input = input;
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = Read::take(input.by_ref(), MAX_MESSAGE_BYTES as u64 + 1).read_until(b'\n', &mut line)?;
            if n == 0 {
                return Ok(());
            }
            let reply = if line.len() > MAX_MESSAGE_BYTES && line.last() != Some(&b'\n') {
                // Skip the rest of the oversized line.
                let mut rest = Vec::new();
                input.read_until(b'\n', &mut rest)?;
                Some(error(Value::Null, INVALID_REQUEST, "message too large"))
            } else {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(text) {
                    Ok(msg) => self.handle(&msg),
                    Err(e) => Some(error(Value::Null, PARSE_ERROR, &format!("parse error: {e}"))),
                }
            };
            if let Some(r) = reply {
                serde_json::to_writer(&mut output, &r)?;
                output.write_all(b"\n")?;
                output.flush()?;
            }
        }
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}
