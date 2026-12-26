//! The four request formats: Claude (Messages), OpenAI (Responses: its newer models take tools
//! only there), Ollama (its own, the only one that can set the context size) and the
//! OpenAI-style Chat Completions that Gemini, OpenRouter and other programs speak.
//!
//! Each answer is kept exactly as the provider sent it ([`Assistant::raw`]) and sent back
//! unchanged with the next request: reasoning and signatures in it are only valid that way.
//! History is only ever appended to, for the same reason and so that providers can cache it.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::http::{self, HttpError};
use crate::provider::{Connection, Kind, Model, Pace, explain};

/// Answer length asked of Claude (streamed, so long answers do not time out).
const MAX_OUTPUT: u64 = 64_000;
/// Longest page read from the internet, in tokens.
const MAX_PAGE: u64 = 40_000;
/// Memory asked of Ollama, whose own default forgets the instructions after a few steps.
const LOCAL_CONTEXT: u64 = 32_768;

pub enum Item {
    /// Text, and pictures as PNG or JPEG files.
    User(String, Vec<Vec<u8>>),
    Assistant(Assistant),
    Results(Vec<Outcome>),
}

#[derive(Default)]
pub struct Assistant {
    pub raw: Value,
    pub text: String,
    pub calls: Vec<Call>,
}

pub struct Call {
    pub id: String,
    pub name: String,
    /// `Err` = the text the model sent, which is not a JSON object.
    pub args: Result<Value, String>,
}

pub struct Outcome {
    pub call_id: String,
    pub name: String,
    pub text: String,
    pub png: Option<Vec<u8>>,
    pub error: bool,
}

#[derive(Debug, PartialEq)]
pub enum Stop {
    Done,
    /// Cut off by the length limit: its calls may be incomplete and must not run.
    Length,
    /// The model declined.
    Refused(String),
    /// Not finished: ask again and it goes on (Claude, after many searches).
    Paused,
}

pub struct Reply {
    pub item: Assistant,
    pub stop: Stop,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

pub struct Ask<'a> {
    pub conn: &'a Connection,
    pub model: &'a Model,
    pub system: &'a str,
    /// `tools::tool_definitions`, chosen for this chat.
    pub tools: &'a [Value],
    pub history: &'a [Item],
    pub pace: Pace,
    /// It may search the internet. Must stay the same for a whole conversation, like `tools`:
    /// Claude refuses its own earlier thoughts when they were made with other tools.
    pub web: bool,
}

/// What arrives while the model answers.
pub enum Piece<'a> {
    /// Visible text.
    Text(&'a str),
    /// The model thinks; empty when the provider keeps the words to itself.
    Thought(&'a str),
    /// It writes a tool call.
    Call,
    /// It looks something up: in words for the user.
    Lookup(String),
    /// A page the answer refers to: title, address.
    Source(&'a str, &'a str),
}

/// When things happened in one request, for the log: tells a slow service from a long thought.
struct Times {
    start: Instant,
    /// First sign of life, first thought, first text or call.
    first: [Option<Duration>; 3],
    /// Who computes it, where a service passes requests on (OpenRouter).
    host: String,
}

impl Times {
    fn mark(&mut self, i: usize) {
        let t = self.start.elapsed();
        self.first[i].get_or_insert(t);
    }

    /// No addresses, contents or messages of the provider: they do not belong in a log.
    fn log(&self, a: &Ask, end: &str) {
        let at = |i: usize| self.first[i].map_or("-".to_string(), |d| format!("{:.1} s", d.as_secs_f64()));
        let host = if self.host.is_empty() { String::new() } else { format!(" at {}", self.host) };
        log::info!(
            "{} {}{host}, {}: connected {}, thinking {}, answering {}, {end} {:.1} s",
            a.conn.kind.label(),
            a.model.id,
            a.pace.label().to_lowercase(),
            at(0),
            at(1),
            at(2),
            self.start.elapsed().as_secs_f64()
        );
    }
}

#[derive(Debug)]
pub enum Failure {
    Stopped,
    /// Worth another try (busy, overloaded, connection lost).
    Again(String),
    Final(String),
}

fn failure(who: &str, e: HttpError) -> Failure {
    let text = explain(who, &e);
    match e {
        HttpError::Stopped => Failure::Stopped,
        HttpError::Unreachable(_) | HttpError::Status { code: 429 | 500.., .. } if !text.contains("no credit left") => Failure::Again(text),
        _ => Failure::Final(text),
    }
}

/// Sends the conversation and streams the answer; `on` gets its pieces as they come.
pub fn ask(a: &Ask, stop: &AtomicBool, on: &mut dyn FnMut(Piece)) -> Result<Reply, Failure> {
    let mut times = Times { start: Instant::now(), first: [None; 3], host: String::new() };
    let result = exchange(a, stop, &mut times, on);
    times.log(
        a,
        &match &result {
            Ok(r) => format!("{} tokens sent, {} received, done", r.input_tokens, r.output_tokens),
            Err(Failure::Stopped) => "stopped after".into(),
            Err(_) => "failed after".into(),
        },
    );
    result
}

fn exchange(a: &Ask, stop: &AtomicBool, times: &mut Times, on: &mut dyn FnMut(Piece)) -> Result<Reply, Failure> {
    let (path, body): (&str, Value) = match a.conn.kind {
        Kind::Claude => ("/messages", claude_body(a)),
        Kind::OpenAi => ("/responses", openai_body(a)),
        Kind::Ollama => ("/api/chat", ollama_body(a)),
        _ => ("/chat/completions", chat_body(a)),
    };
    let who = a.conn.kind.label();
    // A local program may first have to load the model.
    let silence = Duration::from_secs(if a.conn.kind.is_local() { 900 } else { 300 });
    let mut parser: Box<dyn Parser> = match a.conn.kind {
        Kind::Claude => Box::<ClaudeParser>::default(),
        Kind::OpenAi => Box::<OpenAiParser>::default(),
        Kind::Ollama => Box::<OllamaParser>::default(),
        _ => Box::<ChatParser>::default(),
    };
    let mut result: Result<(), Failure> = Ok(());
    let mut finished = false;
    http::lines(a.conn.request(path, Some(body)), stop, silence, |line| {
        times.mark(0);
        // Server-sent events, or one JSON object per line (Ollama).
        let data = match line.strip_prefix("data:") {
            Some(d) => d.trim(),
            None if line.starts_with('{') => line,
            None => return true,
        };
        if data == "[DONE]" {
            finished = true;
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return true };
        if let Some(h) = v["provider"].as_str().filter(|_| times.host.is_empty()) {
            times.host = h.chars().take(40).collect();
        }
        let mut noted = |p: Piece| {
            match p {
                Piece::Thought(_) => times.mark(1),
                Piece::Text("") | Piece::Lookup(_) | Piece::Source(..) => {}
                _ => times.mark(2),
            }
            on(p);
        };
        match parser.event(&v, &mut noted) {
            Ok(done) => {
                finished |= done;
                !done
            }
            Err(e) => {
                result = Err(e.named(who));
                false
            }
        }
    })
    .map_err(|e| failure(who, e))?;
    result?;
    if !finished && !parser.complete() {
        return Err(Failure::Again(format!("The connection to {who} broke off in the middle of the answer.")));
    }
    Ok(parser.finish())
}

/// An error the provider reports inside the stream.
struct StreamError(Value);

impl StreamError {
    fn named(self, who: &str) -> Failure {
        let kind = self.0["type"].as_str().or(self.0["code"].as_str()).unwrap_or_default().to_string();
        let code = match (&self.0["code"], kind.as_str()) {
            (Value::Number(n), _) => n.as_u64().unwrap_or(400) as u16,
            (_, k) if k.contains("overloaded") || k.contains("server_error") || k == "api_error" => 500,
            (_, k) if k.contains("rate_limit") => 429,
            _ => 400,
        };
        failure(who, HttpError::Status { code, body: json!({ "error": self.0 }).to_string() })
    }
}

trait Parser {
    /// One event; `true` = the answer is complete.
    fn event(&mut self, v: &Value, on: &mut dyn FnMut(Piece)) -> Result<bool, StreamError>;
    /// The stream may end here (formats without a closing event).
    fn complete(&self) -> bool {
        false
    }
    fn finish(&mut self) -> Reply;
}

fn arguments(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(text.to_string()),
    }
}

fn append(v: &mut Value, more: &str) {
    match v {
        Value::String(s) => s.push_str(more),
        other => *other = Value::String(more.to_string()),
    }
}

fn data_url(picture: &[u8]) -> String {
    format!("data:{};base64,{}", mime(picture), base64_of(picture))
}

fn mime(picture: &[u8]) -> &'static str {
    if picture.starts_with(&[0xFF, 0xD8]) { "image/jpeg" } else { "image/png" }
}

fn claude_picture(p: &[u8]) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": mime(p), "data": base64_of(p) } })
}

/// A message of the user: plain text, or a list of parts when there are pictures.
fn user_content(text: &str, pictures: &[Vec<u8>], text_type: &str, picture: impl Fn(&[u8]) -> Value) -> Value {
    if pictures.is_empty() {
        return json!(text);
    }
    let mut parts: Vec<Value> = pictures.iter().map(|p| picture(p)).collect();
    parts.push(json!({ "type": text_type, "text": text }));
    Value::Array(parts)
}

fn searching(what: &str) -> Piece<'static> {
    Piece::Lookup(if what.is_empty() { "Searching the internet".into() } else { format!("Searching the internet: {what}") })
}

fn reading(url: &str) -> Piece<'static> {
    let host = url.split("://").nth(1).and_then(|u| u.split('/').next()).unwrap_or("a page");
    Piece::Lookup(format!("Reading {host}"))
}

fn base64_of(png: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(png)
}

fn system_message(a: &Ask) -> Value {
    json!({ "role": "system", "content": a.system })
}

/// `{type: function, function: {...}}`, as Chat Completions and Ollama want tools.
fn function_tools(a: &Ask) -> Vec<Value> {
    a.tools.iter().map(|t| json!({ "type": "function", "function": { "name": t["name"], "description": t["description"], "parameters": t["inputSchema"] } })).collect()
}

/// Tokens the model has for the whole conversation.
fn memory(a: &Ask) -> u64 {
    let known = a.model.context.unwrap_or(LOCAL_CONTEXT);
    match a.conn.kind {
        Kind::Ollama => known.min(LOCAL_CONTEXT),
        k if k.is_local() => known,
        _ => u64::MAX,
    }
}

/// Local models remember little: the oldest tool results are left out until the rest fits
/// (these formats carry no signatures, so changing old messages is allowed).
fn left_out(a: &Ask) -> Vec<bool> {
    let context = memory(a);
    let fixed = a.system.len() + a.tools.iter().map(|t| t.to_string().len()).sum::<usize>();
    // About three characters a token, with room for the answer.
    let budget = (context.saturating_mul(9) / 4).saturating_sub(fixed as u64);
    let size = |i: &Item| match i {
        Item::User(t, p) => t.len() + 3000 * p.len(),
        Item::Assistant(m) => m.raw.to_string().len(),
        Item::Results(r) => r.iter().map(|o| o.text.len() + if o.png.is_some() { 3000 } else { 0 }).sum(),
    } as u64;
    let mut total: u64 = a.history.iter().map(size).sum();
    let last = a.history.len().saturating_sub(1);
    a.history
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let drop = total > budget && i < last && matches!(item, Item::Results(_));
            if drop {
                total -= size(item);
            }
            drop
        })
        .collect()
}

const LEFT_OUT: &str = "(old result left out to save memory; call the tool again if you need it)";

// ------------------------------------------------------------------------------------ Claude

fn claude_body(a: &Ask) -> Value {
    let messages: Vec<Value> = a
        .history
        .iter()
        .map(|i| match i {
            Item::User(t, p) => json!({ "role": "user", "content": user_content(t, p, "text", claude_picture) }),
            Item::Assistant(m) => json!({ "role": "assistant", "content": m.raw }),
            Item::Results(r) => json!({ "role": "user", "content": r.iter().map(|o| {
                let mut content = vec![json!({ "type": "text", "text": o.text })];
                if let Some(png) = &o.png {
                    content.push(claude_picture(png));
                }
                json!({ "type": "tool_result", "tool_use_id": o.call_id, "is_error": o.error, "content": content })
            }).collect::<Vec<_>>() }),
        })
        .collect();
    let mut tools: Vec<Value> =
        a.tools.iter().map(|t| json!({ "name": t["name"], "description": t["description"], "input_schema": t["inputSchema"], "eager_input_streaming": true })).collect();
    if a.web {
        // The versions every model takes; newer ones run code in a container of their own.
        tools.push(json!({ "type": "web_search_20250305", "name": "web_search", "max_uses": 8 }));
        tools.push(json!({ "type": "web_fetch_20250910", "name": "web_fetch", "max_uses": 8, "max_content_tokens": MAX_PAGE }));
    }
    let mut body = json!({
        "model": a.model.id,
        "max_tokens": a.model.max_output.unwrap_or(MAX_OUTPUT).min(MAX_OUTPUT),
        "system": a.system,
        "tools": tools,
        "messages": messages,
        "stream": true,
        "cache_control": { "type": "ephemeral" },
    });
    if a.model.adaptive_thinking {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
    }
    if let Some(e) = a.model.effort(a.pace) {
        body["output_config"] = json!({ "effort": e });
    }
    body
}

#[derive(Default)]
struct ClaudeParser {
    blocks: Vec<Value>,
    /// Arguments of each block's call, as text.
    inputs: Vec<String>,
    stop: String,
    detail: String,
    input: u64,
    output: u64,
}

impl Parser for ClaudeParser {
    fn event(&mut self, v: &Value, on: &mut dyn FnMut(Piece)) -> Result<bool, StreamError> {
        let index = v["index"].as_u64().unwrap_or(0) as usize;
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let u = &v["message"]["usage"];
                self.input = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().filter_map(|k| u[k].as_u64()).sum();
            }
            "content_block_start" => {
                self.blocks.push(v["content_block"].clone());
                self.inputs.push(String::new());
                match v["content_block"]["type"].as_str() {
                    Some("thinking" | "redacted_thinking") => on(Piece::Thought("")),
                    Some("tool_use") => on(Piece::Call),
                    _ => {}
                }
                // An answer with sources comes as many texts in a row: they are one paragraph.
                let before = self.blocks.len().checked_sub(2).map(|i| &self.blocks[i]["type"]);
                if before.is_some_and(|b| b != "text") && v["content_block"]["type"] == "text" {
                    on(Piece::Text("\n\n"));
                }
            }
            "content_block_delta" => {
                let (Some(block), Some(input)) = (self.blocks.get_mut(index), self.inputs.get_mut(index)) else { return Ok(false) };
                let d = &v["delta"];
                let text = |k: &str| d[k].as_str().unwrap_or_default();
                match d["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        append(&mut block["text"], text("text"));
                        on(Piece::Text(text("text")));
                    }
                    "input_json_delta" => input.push_str(text("partial_json")),
                    "thinking_delta" => {
                        append(&mut block["thinking"], text("thinking"));
                        on(Piece::Thought(text("thinking")));
                    }
                    "citations_delta" => {
                        let c = &d["citation"];
                        match &mut block["citations"] {
                            Value::Array(l) => l.push(c.clone()),
                            other => *other = json!([c]),
                        }
                        if let Some(url) = c["url"].as_str() {
                            on(Piece::Source(c["title"].as_str().unwrap_or_default(), url));
                        }
                    }
                    "signature_delta" => append(&mut block["signature"], text("signature")),
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let (Some(block), Some(input)) = (self.blocks.get_mut(index), self.inputs.get(index))
                    && block["type"] == "server_tool_use"
                {
                    if let Ok(i) = arguments(input) {
                        if !input.is_empty() {
                            block["input"] = i;
                        }
                    }
                    let i = &block["input"];
                    on(i["url"].as_str().map_or_else(|| searching(i["query"].as_str().unwrap_or_default()), reading));
                }
            }
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    self.stop = s.to_string();
                }
                self.detail = v["delta"]["stop_details"]["explanation"].as_str().unwrap_or_default().to_string();
                self.output = v["usage"]["output_tokens"].as_u64().unwrap_or(self.output);
            }
            "message_stop" => return Ok(true),
            "error" => return Err(StreamError(v["error"].clone())),
            _ => {}
        }
        Ok(false)
    }

    fn finish(&mut self) -> Reply {
        let mut item = Assistant::default();
        for (b, input) in self.blocks.iter_mut().zip(&self.inputs) {
            match b["type"].as_str() {
                Some("text") => item.text.push_str(b["text"].as_str().unwrap_or_default()),
                Some("tool_use") => {
                    let args = arguments(input);
                    b["input"] = args.clone().unwrap_or_else(|_| json!({}));
                    item.calls.push(Call { id: str_of(&b["id"]), name: str_of(&b["name"]), args });
                }
                _ => {}
            }
        }
        // An empty text block is not accepted back.
        self.blocks.retain(|b| b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.is_empty()));
        item.raw = Value::Array(std::mem::take(&mut self.blocks));
        let stop = match self.stop.as_str() {
            "refusal" => Stop::Refused(std::mem::take(&mut self.detail)),
            "pause_turn" => Stop::Paused,
            "end_turn" | "tool_use" | "stop_sequence" => Stop::Done,
            _ => Stop::Length,
        };
        Reply { item, stop, input_tokens: self.input, output_tokens: self.output }
    }
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

// ------------------------------------------------------------------------- OpenAI (Responses)

fn openai_body(a: &Ask) -> Value {
    let mut input = Vec::new();
    for i in a.history {
        match i {
            Item::User(t, p) => input.push(json!({ "role": "user", "content": user_content(t, p, "input_text", |p| json!({ "type": "input_image", "image_url": data_url(p) })) })),
            Item::Assistant(m) => input.extend(m.raw.as_array().cloned().unwrap_or_default()),
            Item::Results(r) => input.extend(r.iter().map(|o| {
                let output = match &o.png {
                    None => json!(o.text),
                    Some(png) => json!([{ "type": "input_text", "text": o.text }, { "type": "input_image", "image_url": data_url(png) }]),
                };
                json!({ "type": "function_call_output", "call_id": o.call_id, "output": output })
            })),
        }
    }
    let mut tools: Vec<Value> =
        a.tools.iter().map(|t| json!({ "type": "function", "name": t["name"], "description": t["description"], "parameters": t["inputSchema"], "strict": false })).collect();
    if a.web {
        tools.push(json!({ "type": "web_search" }));
    }
    // Nothing is kept at OpenAI (`store`), so its reasoning travels along, encrypted.
    let mut body = json!({ "model": a.model.id, "instructions": a.system, "input": input, "tools": tools, "stream": true, "store": false, "include": ["reasoning.encrypted_content"] });
    if let Some(e) = a.model.effort(a.pace) {
        body["reasoning"] = json!({ "effort": e });
    }
    body
}

#[derive(Default)]
struct OpenAiParser {
    items: Vec<Value>,
    refusal: Option<String>,
    cut: bool,
    input: u64,
    output: u64,
}

impl Parser for OpenAiParser {
    fn event(&mut self, v: &Value, on: &mut dyn FnMut(Piece)) -> Result<bool, StreamError> {
        let mut usage = |r: &Value| {
            self.input = r["usage"]["input_tokens"].as_u64().unwrap_or(0);
            self.output = r["usage"]["output_tokens"].as_u64().unwrap_or(0);
        };
        match v["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => on(Piece::Text(v["delta"].as_str().unwrap_or_default())),
            "response.output_item.added" => match v["item"]["type"].as_str() {
                Some("reasoning") => on(Piece::Thought("")),
                Some("function_call") => on(Piece::Call),
                _ => {}
            },
            "response.output_item.done" => {
                let i = &v["item"];
                if i["type"] == "web_search_call" {
                    let a = &i["action"];
                    let query = a["queries"][0].as_str().or(a["query"].as_str()).unwrap_or_default();
                    on(a["url"].as_str().map_or_else(|| searching(query), reading));
                }
                for n in i["content"].as_array().into_iter().flatten().filter_map(|c| c["annotations"].as_array()).flatten() {
                    if let Some(url) = n["url"].as_str() {
                        on(Piece::Source(n["title"].as_str().unwrap_or_default(), url));
                    }
                }
                self.items.push(i.clone());
            }
            "response.completed" => {
                usage(&v["response"]);
                return Ok(true);
            }
            "response.incomplete" => {
                usage(&v["response"]);
                if v["response"]["incomplete_details"]["reason"] == "content_filter" {
                    self.refusal = Some(String::new());
                }
                self.cut = true;
                return Ok(true);
            }
            "response.failed" => return Err(StreamError(v["response"]["error"].clone())),
            "error" => return Err(StreamError(if v["error"].is_object() { v["error"].clone() } else { v.clone() })),
            _ => {}
        }
        Ok(false)
    }

    fn finish(&mut self) -> Reply {
        let mut item = Assistant::default();
        for i in &self.items {
            match i["type"].as_str() {
                Some("message") => {
                    for c in i["content"].as_array().into_iter().flatten() {
                        item.text.push_str(c["text"].as_str().unwrap_or_default());
                        if let Some(r) = c["refusal"].as_str() {
                            self.refusal = Some(r.to_string());
                        }
                    }
                }
                Some("function_call") => {
                    item.calls.push(Call { id: str_of(&i["call_id"]), name: str_of(&i["name"]), args: arguments(i["arguments"].as_str().unwrap_or_default()) });
                }
                _ => {}
            }
        }
        item.raw = Value::Array(std::mem::take(&mut self.items));
        let stop = match self.refusal.take() {
            Some(r) => Stop::Refused(r),
            None if self.cut => Stop::Length,
            None => Stop::Done,
        };
        Reply { item, stop, input_tokens: self.input, output_tokens: self.output }
    }
}

// ----------------------------------------------- Chat Completions (Gemini, OpenRouter, others)

fn chat_body(a: &Ask) -> Value {
    let mut messages = vec![system_message(a)];
    for (i, dropped) in a.history.iter().zip(left_out(a)) {
        match i {
            Item::User(t, p) => messages.push(json!({ "role": "user", "content": user_content(t, p, "text", |p| json!({ "type": "image_url", "image_url": { "url": data_url(p) } })) })),
            Item::Assistant(m) => messages.push(m.raw.clone()),
            Item::Results(r) => {
                messages.extend(r.iter().map(|o| json!({ "role": "tool", "tool_call_id": o.call_id, "content": if dropped { LEFT_OUT } else { &o.text } })));
                // Tool messages carry text only in this format: pictures follow as a message.
                let pictures: Vec<Value> = r.iter().filter(|_| !dropped).filter_map(|o| o.png.as_ref()).map(|p| json!({ "type": "image_url", "image_url": { "url": data_url(p) } })).collect();
                if !pictures.is_empty() {
                    let mut content = vec![json!({ "type": "text", "text": "The picture from the view tool:" })];
                    content.extend(pictures);
                    messages.push(json!({ "role": "user", "content": content }));
                }
            }
        }
    }
    let mut tools = function_tools(a);
    if a.web {
        // OpenRouter carries these out itself, for any model; pages may be PDF files.
        tools.push(json!({ "type": "openrouter:web_search", "parameters": { "max_results": 5, "max_uses": 8 } }));
        tools.push(json!({ "type": "openrouter:web_fetch", "parameters": { "max_uses": 8, "max_content_tokens": MAX_PAGE } }));
    }
    let mut body = json!({ "model": a.model.id, "messages": messages, "tools": tools, "stream": true, "stream_options": { "include_usage": true } });
    let effort = a.model.effort(a.pace);
    if a.conn.kind == Kind::OpenRouter {
        if let Some(e) = effort {
            body["reasoning"] = json!({ "effort": e });
        }
        if a.pace == Pace::Fast {
            // Many companies run the same model for OpenRouter, at very different speeds.
            body["provider"] = json!({ "sort": "throughput" });
        }
    } else if let Some(e) = effort {
        body["reasoning_effort"] = json!(e);
    }
    body
}

#[derive(Default)]
struct ChatParser {
    text: String,
    calls: Vec<Value>,
    /// Fields that must go back as they came (reasoning, signatures).
    extra: Map<String, Value>,
    finish: String,
    input: u64,
    output: u64,
}

impl ChatParser {
    fn call_delta(&mut self, d: &Value) {
        let id = d["id"].as_str().filter(|i| !i.is_empty());
        let at = d["index"].as_u64().map(|i| i as usize);
        // Some servers send whole calls, all with the same index: a new id is a new call.
        let known = self.calls.iter().rposition(|c| match (id, at) {
            (Some(id), _) if c["id"] == id => true,
            (Some(_), _) if c["id"].as_str().is_some_and(|s| !s.is_empty()) => false,
            (_, Some(at)) => c["at"].as_u64() == Some(at as u64),
            (_, None) => true,
        });
        let i = known.unwrap_or_else(|| {
            self.calls.push(json!({ "at": at.unwrap_or(self.calls.len()), "id": "", "type": "function", "function": { "name": "", "arguments": "" } }));
            self.calls.len() - 1
        });
        let c = &mut self.calls[i];
        if let Some(id) = id {
            c["id"] = json!(id);
        }
        let f = &d["function"];
        if let Some(n) = f["name"].as_str().filter(|n| !n.is_empty()) {
            c["function"]["name"] = json!(n);
        }
        match &f["arguments"] {
            Value::String(s) => append(&mut c["function"]["arguments"], s),
            o @ Value::Object(_) => c["function"]["arguments"] = json!(o.to_string()),
            _ => {}
        }
        if !d["extra_content"].is_null() {
            c["extra_content"] = d["extra_content"].clone();
        }
    }

    /// OpenRouter sends its reasoning in pieces: pieces of one entry are joined.
    fn reasoning(&mut self, pieces: &[Value]) {
        let list = self.extra.entry("reasoning_details").or_insert_with(|| json!([]));
        let Value::Array(list) = list else { return };
        for p in pieces {
            let same = list.last_mut().filter(|l| l["type"] == p["type"] && l["index"] == p["index"] && !p["index"].is_null());
            let (Some(l), Some(o)) = (same, p.as_object()) else {
                list.push(p.clone());
                continue;
            };
            for (k, v) in o {
                match v.as_str() {
                    Some(s) if matches!(k.as_str(), "text" | "summary" | "data") => append(&mut l[k], s),
                    _ if !v.is_null() => l[k] = v.clone(),
                    _ => {}
                }
            }
        }
    }
}

impl Parser for ChatParser {
    fn event(&mut self, v: &Value, on: &mut dyn FnMut(Piece)) -> Result<bool, StreamError> {
        if !v["error"].is_null() {
            return Err(StreamError(v["error"].clone()));
        }
        if let Some(u) = v["usage"].as_object() {
            self.input = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(self.input);
            self.output = u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(self.output);
        }
        let choice = &v["choices"][0];
        let d = &choice["delta"];
        if let Some(t) = d["content"].as_str() {
            self.text.push_str(t);
            on(Piece::Text(t));
        }
        // Several names for the same words; a service may send more than one of them.
        let details = d["reasoning_details"].as_array();
        let named = ["reasoning", "reasoning_content"].iter().find_map(|k| d[k].as_str().filter(|t| !t.is_empty()));
        match (named, details) {
            (Some(t), _) => on(Piece::Thought(t)),
            (None, Some(l)) => l.iter().for_each(|p| on(Piece::Thought(p["text"].as_str().or(p["summary"].as_str()).unwrap_or_default()))),
            _ => {}
        }
        if d["tool_calls"].as_array().is_some_and(|c| !c.is_empty()) {
            on(Piece::Call);
        }
        for c in d["tool_calls"].as_array().into_iter().flatten() {
            self.call_delta(c);
        }
        if let Some(r) = d["reasoning_details"].as_array() {
            self.reasoning(r);
        }
        for n in d["annotations"].as_array().into_iter().flatten() {
            let c = &n["url_citation"];
            if let Some(url) = c["url"].as_str() {
                on(Piece::Source(c["title"].as_str().unwrap_or_default(), url));
            }
        }
        if !d["extra_content"].is_null() {
            self.extra.insert("extra_content".into(), d["extra_content"].clone());
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            self.finish = f.to_string();
        }
        // The token counts follow the last piece: wait for `[DONE]` or the end.
        Ok(false)
    }

    fn complete(&self) -> bool {
        !self.finish.is_empty()
    }

    fn finish(&mut self) -> Reply {
        let mut item = Assistant { text: std::mem::take(&mut self.text), ..Default::default() };
        // Tools the service runs itself are not ours to answer.
        self.calls.retain(|c| !c["function"]["name"].as_str().is_some_and(|n| n.starts_with("openrouter:")));
        for (n, c) in self.calls.iter_mut().enumerate() {
            if let Some(o) = c.as_object_mut() {
                o.remove("at");
            }
            if c["id"] == "" {
                c["id"] = json!(format!("call_{n}"));
            }
            let args = arguments(c["function"]["arguments"].as_str().unwrap_or_default());
            if args.is_err() || c["function"]["arguments"] == "" {
                // Servers refuse a history with broken arguments.
                c["function"]["arguments"] = json!("{}");
            }
            item.calls.push(Call { id: str_of(&c["id"]), name: str_of(&c["function"]["name"]), args });
        }
        let mut raw = std::mem::take(&mut self.extra);
        raw.insert("role".into(), json!("assistant"));
        raw.insert("content".into(), json!(item.text));
        if !self.calls.is_empty() {
            raw.insert("tool_calls".into(), Value::Array(std::mem::take(&mut self.calls)));
        }
        item.raw = Value::Object(raw);
        let stop = match self.finish.as_str() {
            "length" => Stop::Length,
            "content_filter" => Stop::Refused(String::new()),
            _ => Stop::Done,
        };
        Reply { item, stop, input_tokens: self.input, output_tokens: self.output }
    }
}

// ------------------------------------------------------------------------------------ Ollama

fn ollama_body(a: &Ask) -> Value {
    let mut messages = vec![system_message(a)];
    for (i, dropped) in a.history.iter().zip(left_out(a)) {
        match i {
            Item::User(t, p) if p.is_empty() => messages.push(json!({ "role": "user", "content": t })),
            Item::User(t, p) => messages.push(json!({ "role": "user", "content": t, "images": p.iter().map(|p| base64_of(p)).collect::<Vec<_>>() })),
            Item::Assistant(m) => messages.push(m.raw.clone()),
            Item::Results(r) => {
                messages.extend(r.iter().map(|o| json!({ "role": "tool", "tool_name": o.name, "content": if dropped { LEFT_OUT } else { &o.text } })));
                let pictures: Vec<String> = r.iter().filter(|_| !dropped).filter_map(|o| o.png.as_deref()).map(base64_of).collect();
                if !pictures.is_empty() {
                    messages.push(json!({ "role": "user", "content": "The picture from the view tool:", "images": pictures }));
                }
            }
        }
    }
    let mut body = json!({ "model": a.model.id, "messages": messages, "tools": function_tools(a), "stream": true, "options": { "num_ctx": memory(a) } });
    if let Some(e) = a.model.effort(a.pace) {
        body["think"] = if e == "none" { json!(false) } else { json!(e) };
    }
    body
}

#[derive(Default)]
struct OllamaParser {
    text: String,
    thinking: String,
    calls: Vec<Value>,
    cut: bool,
    input: u64,
    output: u64,
}

impl Parser for OllamaParser {
    fn event(&mut self, v: &Value, on: &mut dyn FnMut(Piece)) -> Result<bool, StreamError> {
        if !v["error"].is_null() {
            return Err(StreamError(if v["error"].is_object() { v["error"].clone() } else { json!({ "message": v["error"] }) }));
        }
        let m = &v["message"];
        if let Some(t) = m["content"].as_str().filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            on(Piece::Text(t));
        }
        if let Some(t) = m["thinking"].as_str().filter(|t| !t.is_empty()) {
            self.thinking.push_str(t);
            on(Piece::Thought(t));
        }
        self.calls.extend(m["tool_calls"].as_array().cloned().unwrap_or_default());
        if v["done"] == true {
            self.cut = v["done_reason"] == "length";
            self.input = v["prompt_eval_count"].as_u64().unwrap_or(0);
            self.output = v["eval_count"].as_u64().unwrap_or(0);
            return Ok(true);
        }
        Ok(false)
    }

    fn finish(&mut self) -> Reply {
        let mut raw = json!({ "role": "assistant", "content": self.text });
        if !self.thinking.is_empty() {
            raw["thinking"] = json!(self.thinking);
        }
        let calls = self.calls.iter().enumerate().map(|(n, c)| {
            let args = &c["function"]["arguments"];
            let args = if args.is_object() { Ok(args.clone()) } else { arguments(args.as_str().unwrap_or_default()) };
            Call { id: format!("call_{n}"), name: str_of(&c["function"]["name"]), args }
        });
        let calls = calls.collect();
        if !self.calls.is_empty() {
            raw["tool_calls"] = Value::Array(std::mem::take(&mut self.calls));
        }
        Reply {
            item: Assistant { raw, text: std::mem::take(&mut self.text), calls },
            stop: if self.cut { Stop::Length } else { Stop::Done },
            input_tokens: self.input,
            output_tokens: self.output,
        }
    }
}
