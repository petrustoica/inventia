//! The chat against stand-in providers that speak the real formats, and a real test node.
#![cfg(feature = "chat")]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use inventia_assistant::chat::{Chat, Decision, Event, Place, Question};
use inventia_assistant::provider::{Connection, Kind, Model, Pace};
use inventia_assistant::sign_in::SignIn;
use inventia_assistant::tools::{Tools, ToolsConfig};
use inventia_protocol::cloud::OpenTarget;
use inventia_server::{NodeHandle, ServerConfig, start_node};
use serde_json::{Value, json};

const KEY: &str = "test-key-123";

struct Seen {
    path: String,
    head: String,
    body: Value,
}

/// A provider that gives prepared answers in order and remembers what it was asked.
struct Provider {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Provider {
    /// Answers: status and body; the body "hang" sends one piece of text and then nothing.
    fn new(answers: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut answers: VecDeque<_> = answers.into();
            for stream in listener.incoming().flatten() {
                serve(stream, &mut answers, &log);
            }
        });
        Self { url, seen }
    }

    fn request(&self, i: usize) -> Value {
        self.seen.lock().unwrap()[i].body.clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn serve(mut stream: TcpStream, answers: &mut VecDeque<(u16, String)>, log: &Mutex<Vec<Seen>>) {
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let (mut head, mut length) = (String::new(), 0);
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
            break;
        }
        if let Some(n) = l.to_lowercase().strip_prefix("content-length:") {
            length = n.trim().parse().unwrap();
        }
        head += &l;
    }
    let mut body = vec![0; length];
    r.read_exact(&mut body).unwrap();
    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
    log.lock().unwrap().push(Seen { path, head, body: serde_json::from_slice(&body).unwrap_or(Value::Null) });
    let (status, body) = answers.pop_front().unwrap_or((500, "{}".into()));
    if body == "hang" {
        let part = "data: {\"choices\":[{\"delta\":{\"content\":\"Let me think\"}}]}\n\n";
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n{part}");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            drop(stream);
        });
        return;
    }
    let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
}

fn events(list: &[Value]) -> String {
    list.iter().map(|v| format!("event: x\ndata: {v}\n\n")).collect()
}

struct Bench {
    node: Option<NodeHandle>,
    dir: PathBuf,
    tools: Tools,
    place: Place,
}

impl Bench {
    /// A node with an empty document, as the interface has it open.
    fn new(tag: &str) -> Self {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("inventia-chat-{tag}-{stamp}"));
        let node = start_node(ServerConfig { bind_addr: "127.0.0.1".into(), port: 0, data_dir: Some(dir.to_string_lossy().into_owned()), ..ServerConfig::default() }).unwrap();
        let mut tools = Tools::new(ToolsConfig { node_addr: node.local_addr.to_string(), allow_edits: true, ..ToolsConfig::default() });
        let made = tools.call("create_document", &json!({ "name": "Chat" })).unwrap().unwrap().json;
        let place = Place {
            doc_id: made["document"]["doc_id"].as_str().unwrap().to_string(),
            target: OpenTarget::Branch("main".into()),
            tab_id: made["snapshot"]["active_tab_id"].as_u64().unwrap(),
            read_only: false,
        };
        Self { node: Some(node), dir, tools, place }
    }

    fn chat(&self, conn: Connection) -> Chat {
        self.chat_with(conn, false)
    }

    fn chat_with(&self, conn: Connection, web: bool) -> Chat {
        let efforts = ["none", "low", "medium", "high"].map(String::from).to_vec();
        let model = Model { id: "test-model".into(), name: "Test".into(), sees: true, context: None, max_output: Some(9000), adaptive_thinking: true, efforts };
        Chat::start(conn, model, web, &self.node.as_ref().unwrap().local_addr.to_string()).unwrap()
    }

    fn question(&self, text: &str) -> Question {
        Question { text: text.into(), place: self.place.clone(), screen: "Part Studio 1".into(), pace: Pace::Normal, pictures: Vec::new() }
    }

    fn snapshot(&mut self) -> Value {
        self.tools.call("get_snapshot", &json!({})).unwrap().unwrap().json
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.node.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Everything until the answer ends, or a script waits for a decision.
fn wait(chat: &Chat) -> Vec<Event> {
    let start = Instant::now();
    let mut out = Vec::new();
    while start.elapsed() < Duration::from_secs(60) {
        let Some(e) = chat.poll() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        let end = matches!(e, Event::Done | Event::Stopped | Event::Failed { .. } | Event::Review { .. });
        out.push(e);
        if end {
            return out;
        }
    }
    panic!("no end: {out:?}");
}

fn said(events: &[Event]) -> String {
    events.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect()
}

fn failed(events: &[Event]) -> (&str, bool) {
    match events.last() {
        Some(Event::Failed { message, again }) => (message, *again),
        other => panic!("not failed: {other:?}"),
    }
}

/// Arguments of a call that draws a circle, in two pieces as a stream would cut them.
fn sketch_args() -> (String, String, String) {
    let whole = json!({ "name": "Disc", "plane": "Top", "shapes": [{ "circle": { "center": [0, 0], "diameter": 20 } }] }).to_string();
    let (a, b) = whole.split_at(17);
    (a.to_string(), b.to_string(), whole.clone())
}

/// (kind, answer that calls add_sketch, answer that calls view, final answer, what must come back untouched)
fn formats() -> Vec<(Kind, String, String, String, &'static str)> {
    let (a, b, whole) = sketch_args();
    let claude = |blocks: Vec<Value>, stop: &str| {
        let mut l = vec![json!({ "type": "message_start", "message": { "usage": { "input_tokens": 90, "cache_read_input_tokens": 10 } } })];
        l.extend(blocks);
        l.push(json!({ "type": "message_delta", "delta": { "stop_reason": stop }, "usage": { "output_tokens": 7 } }));
        l.push(json!({ "type": "message_stop" }));
        events(&l)
    };
    let d = |i: usize, delta: Value| json!({ "type": "content_block_delta", "index": i, "delta": delta });
    let openai = |items: Vec<Value>, text: &str| {
        let mut l = vec![json!({ "type": "response.created" })];
        l.extend(items.iter().map(|i| json!({ "type": "response.output_item.added", "item": { "type": i["type"] } })));
        if !text.is_empty() {
            l.push(json!({ "type": "response.output_text.delta", "delta": text }));
        }
        l.extend(items.into_iter().map(|i| json!({ "type": "response.output_item.done", "item": i })));
        l.push(json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 100, "output_tokens": 7 } } }));
        events(&l)
    };
    let chat = |deltas: Vec<Value>, finish: &str| {
        let mut l: Vec<Value> = deltas.into_iter().map(|d| json!({ "choices": [{ "delta": d }] })).collect();
        l.push(json!({ "choices": [{ "delta": {}, "finish_reason": finish }] }));
        l.push(json!({ "choices": [], "usage": { "prompt_tokens": 100, "completion_tokens": 7 } }));
        events(&l) + "data: [DONE]\n\n"
    };
    let lines = |l: Vec<Value>| l.iter().map(|v| format!("{v}\n")).collect::<String>();
    let end = json!({ "message": { "content": "" }, "done": true, "done_reason": "stop", "prompt_eval_count": 100, "eval_count": 7 });
    let whole_v: Value = serde_json::from_str(&whole).unwrap();
    vec![
        (
            Kind::Claude,
            claude(
                vec![
                    json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking", "thinking": "", "signature": "" } }),
                    d(0, json!({ "type": "thinking_delta", "thinking": "A circle" })),
                    d(0, json!({ "type": "signature_delta", "signature": "SIGNED" })),
                    json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "tool_use", "id": "t1", "name": "add_sketch", "input": {} } }),
                    d(1, json!({ "type": "input_json_delta", "partial_json": a })),
                    d(1, json!({ "type": "input_json_delta", "partial_json": b })),
                ],
                "tool_use",
            ),
            claude(vec![json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "tool_use", "id": "t2", "name": "view", "input": {} } })], "tool_use"),
            claude(vec![json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }), d(0, json!({ "type": "text_delta", "text": "A disc, " })), d(0, json!({ "type": "text_delta", "text": "20 mm." }))], "end_turn"),
            "SIGNED",
        ),
        (
            Kind::OpenAi,
            openai(vec![json!({ "type": "reasoning", "id": "r1", "summary": [], "encrypted_content": "SEALED" }), json!({ "type": "function_call", "id": "f1", "call_id": "t1", "name": "add_sketch", "arguments": whole })], ""),
            openai(vec![json!({ "type": "function_call", "id": "f2", "call_id": "t2", "name": "view", "arguments": "{}" })], ""),
            openai(vec![json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "A disc, 20 mm." }] })], "A disc, 20 mm."),
            "SEALED",
        ),
        (
            Kind::Gemini,
            chat(vec![
                json!({ "content": "", "reasoning": "A circle", "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "A circle" }] }),
                json!({ "tool_calls": [{ "index": 0, "id": "t1", "function": { "name": "add_sketch", "arguments": a }, "extra_content": { "google": { "thought_signature": "GSIGN" } } }] }),
                json!({ "tool_calls": [{ "index": 0, "function": { "arguments": b } }] }),
            ], "tool_calls"),
            chat(vec![json!({ "tool_calls": [{ "index": 0, "id": "t2", "function": { "name": "view", "arguments": "" } }] })], "tool_calls"),
            chat(vec![json!({ "content": "A disc, " }), json!({ "content": "20 mm." })], "stop"),
            "GSIGN",
        ),
        (
            Kind::Ollama,
            lines(vec![json!({ "message": { "content": "", "thinking": "MUSING" } }), json!({ "message": { "content": "", "tool_calls": [{ "function": { "name": "add_sketch", "arguments": whole_v } }] } }), end.clone()]),
            lines(vec![json!({ "message": { "content": "", "tool_calls": [{ "function": { "name": "view", "arguments": {} } }] } }), end.clone()]),
            lines(vec![json!({ "message": { "content": "A disc, " } }), json!({ "message": { "content": "20 mm." } }), end]),
            "MUSING",
        ),
    ]
}

#[test]
fn every_provider_draws_looks_and_answers() {
    let mut bench = Bench::new("formats");
    for (n, (kind, draw, look, answer, untouched)) in formats().into_iter().enumerate() {
        let p = Provider::new(vec![(200, draw), (200, look), (200, answer)]);
        let chat = bench.chat(Connection::at(kind, &p.url, Some(KEY.into())));
        chat.ask(bench.question("Draw a disc"));
        let ev = wait(&chat);
        assert!(matches!(ev.last(), Some(Event::Done)), "{kind:?}: {ev:?}");
        assert_eq!(said(&ev).trim(), "A disc, 20 mm.", "{kind:?}");
        let steps: Vec<_> = ev.iter().filter_map(|e| if let Event::Step(s) = e { Some(s.as_str()) } else { None }).collect();
        assert_eq!(steps, ["Sketch \"Disc\"", "Looking at the model"], "{kind:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::StepDone { problem: None, png: Some(p) } if p.starts_with(b"\x89PNG"))), "{kind:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::Used(300, 21))), "{kind:?}: tokens of three answers");
        let thought: String = ev.iter().filter_map(|e| if let Event::Thought(t) = e { Some(t.as_str()) } else { None }).collect();
        let shown = match kind {
            // Its thoughts arrive encrypted: only that it thinks is known.
            Kind::OpenAi => "",
            Kind::Ollama => "MUSING",
            _ => "A circle",
        };
        assert_eq!(thought, shown, "{kind:?}");
        let mut order: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Event::Asked => Some("asked"),
                Event::Thought(_) => Some("thinks"),
                Event::Preparing => Some("prepares"),
                Event::Step(_) => Some("step"),
                _ => None,
            })
            .collect();
        order.dedup();
        // Ollama sends a call in one piece: there is nothing to announce.
        let first: &[&str] = if kind == Kind::Ollama { &["asked", "thinks", "step"] } else { &["asked", "thinks", "prepares", "step"] };
        assert!(order.starts_with(first), "{kind:?}: {order:?}");
        // It really happened in the document the user has open.
        assert_eq!(bench.snapshot()["features"].as_array().unwrap().len(), n + 1, "{kind:?}");

        // The question carries the screen; the tools that are not for the chat are not offered.
        let first = p.request(0).to_string();
        assert!(first.contains("On the screen: Part Studio 1") && first.contains("upsert_feature") && !first.contains("\"export\""), "{kind:?}");
        // The answer goes back untouched, with the result and the picture.
        let third = p.request(2).to_string();
        assert!(third.contains(untouched) && third.contains("feature_id") && third.contains("iVBORw0KGgo"), "{kind:?}: {}", &third[third.len().saturating_sub(1500)..]);
        let seen = p.seen.lock().unwrap();
        let head = seen[0].head.to_lowercase();
        let expected = if kind == Kind::Claude { format!("x-api-key: {KEY}") } else { format!("authorization: bearer {KEY}") };
        assert!(head.contains(&expected), "{head}");
        let path = match kind {
            Kind::Claude => "/messages",
            Kind::OpenAi => "/responses",
            Kind::Ollama => "/api/chat",
            _ => "/chat/completions",
        };
        assert_eq!(seen[0].path, path);
        // Earlier messages never change: signatures depend on them, and caching too.
        let list = |v: &Value| v["messages"].as_array().or(v["input"].as_array()).cloned().unwrap();
        let (one, two) = (list(&seen[1].body), list(&seen[2].body));
        assert_eq!(one[..], two[..one.len()], "{kind:?}");
    }
}

#[test]
fn pictures_reach_every_provider_in_its_format() {
    let bench = Bench::new("pictures");
    let (png, jpeg) = (b"\x89PNG".to_vec(), vec![0xFF, 0xD8, 0xFF]);
    for (kind, list, png_at, jpeg_at) in [
        (Kind::Claude, "messages", "/0/content/0/source/media_type=image/png", "/0/content/1/source/data=/9j/"),
        (Kind::OpenAi, "input", "/0/content/0/image_url=data:image/png;base64,iVBORw==", "/0/content/1/image_url=data:image/jpeg;base64,/9j/"),
        (Kind::OpenRouter, "messages", "/1/content/0/image_url/url=data:image/png;base64,iVBORw==", "/1/content/1/image_url/url=data:image/jpeg;base64,/9j/"),
        (Kind::Ollama, "messages", "/1/images/0=iVBORw==", "/1/images/1=/9j/"),
    ] {
        let p = Provider::new(vec![(400, "{}".into())]);
        let chat = bench.chat(Connection::at(kind, &p.url, Some(KEY.into())));
        chat.ask(Question { pictures: vec![png.clone(), jpeg.clone()], ..bench.question("Copy this") });
        wait(&chat);
        let sent = p.request(0);
        for at in [png_at, jpeg_at] {
            let (path, want) = at.split_once('=').unwrap();
            assert_eq!(sent[list].pointer(path).and_then(Value::as_str), Some(want), "{kind:?}: {}", sent[list]);
        }
        assert!(sent[list].to_string().contains("Copy this"), "{kind:?}");
    }
}

#[test]
fn the_internet_is_used_only_when_allowed() {
    let bench = Bench::new("web");
    let sent = |kind: Kind, web: bool| {
        let p = Provider::new(vec![(400, "{}".into())]);
        let chat = bench.chat_with(Connection::at(kind, &p.url, Some(KEY.into())), web);
        chat.ask(bench.question("hi"));
        wait(&chat);
        p.request(0)
    };
    for (kind, tools) in [
        (Kind::OpenRouter, vec!["openrouter:web_search", "openrouter:web_fetch"]),
        (Kind::Claude, vec!["web_search_20250305", "web_fetch_20250910"]),
        (Kind::OpenAi, vec!["web_search"]),
        (Kind::Gemini, vec![]),
        (Kind::Ollama, vec![]),
    ] {
        let own = |v: &Value| v["tools"].as_array().unwrap().iter().filter_map(|t| t["type"].as_str()).filter(|t| t.contains("web_")).map(String::from).collect::<Vec<_>>();
        let with = sent(kind, true);
        assert_eq!(own(&with), tools, "{kind:?}");
        assert_eq!(with.to_string().contains("You can search the internet"), !tools.is_empty(), "{kind:?}");
        let without = sent(kind, false);
        assert!(own(&without).is_empty(), "{kind:?}");
        // It can tell the user how to get it, where there is a way.
        assert_eq!(without.to_string().contains("no internet access"), !tools.is_empty(), "{kind:?}");
    }
}

#[test]
fn searches_and_sources_are_reported_and_a_paused_answer_goes_on() {
    let bench = Bench::new("search");
    let found = |ev: &[Event]| {
        let looked: Vec<_> = ev.iter().filter_map(|e| if let Event::Lookup(l) = e { Some(l.clone()) } else { None }).collect();
        let source = ev.iter().any(|e| matches!(e, Event::Source { title, url } if title == "608" && url == "https://example.com/608.pdf"));
        (looked, source)
    };
    let d = |i: usize, delta: Value| json!({ "type": "content_block_delta", "index": i, "delta": delta });
    let block = |i: usize, b: Value| json!({ "type": "content_block_start", "index": i, "content_block": b });
    let end = |why: &str| [json!({ "type": "message_delta", "delta": { "stop_reason": why }, "usage": { "output_tokens": 1 } }), json!({ "type": "message_stop" })];
    let mut first = vec![
        block(0, json!({ "type": "server_tool_use", "id": "s1", "name": "web_search", "input": {} })),
        d(0, json!({ "type": "input_json_delta", "partial_json": "{\"query\": \"608 " })),
        d(0, json!({ "type": "input_json_delta", "partial_json": "bearing\"}" })),
        json!({ "type": "content_block_stop", "index": 0 }),
        block(1, json!({ "type": "web_search_tool_result", "tool_use_id": "s1", "content": [{ "type": "web_search_result", "encrypted_content": "SEALED" }] })),
    ];
    first.extend(end("pause_turn"));
    let mut second = vec![
        block(0, json!({ "type": "text", "text": "" })),
        d(0, json!({ "type": "text_delta", "text": "It is " })),
        block(1, json!({ "type": "text", "text": "", "citations": [] })),
        d(1, json!({ "type": "citations_delta", "citation": { "type": "web_search_result_location", "url": "https://example.com/608.pdf", "title": "608", "encrypted_index": "INDEX" } })),
        d(1, json!({ "type": "text_delta", "text": "22 mm." })),
    ];
    second.extend(end("end_turn"));
    let p = Provider::new(vec![(200, events(&first)), (200, events(&second)), (400, "{}".into())]);
    let chat = bench.chat_with(Connection::at(Kind::Claude, &p.url, Some(KEY.into())), true);
    chat.ask(bench.question("How wide is a 608 bearing?"));
    let ev = wait(&chat);
    assert!(matches!(ev.last(), Some(Event::Done)), "{ev:?}");
    assert_eq!(said(&ev), "It is 22 mm.", "one sentence, although it comes in two pieces");
    assert_eq!(found(&ev), (vec!["Searching the internet: 608 bearing".to_string()], true));
    // What it found and cited goes back as it came.
    let again = p.request(1)["messages"][1]["content"].clone();
    assert_eq!((again[0]["input"]["query"].as_str(), again[1]["content"][0]["encrypted_content"].as_str()), (Some("608 bearing"), Some("SEALED")));
    chat.ask(bench.question("thanks"));
    wait(&chat);
    assert!(p.request(2).to_string().contains("INDEX"));

    let note = json!({ "type": "url_citation", "url": "https://example.com/608.pdf", "title": "608" });
    let openai = events(&[
        json!({ "type": "response.output_item.done", "item": { "type": "web_search_call", "id": "w", "action": { "type": "search", "queries": ["608 bearing"] } } }),
        json!({ "type": "response.output_item.done", "item": { "type": "web_search_call", "id": "x", "action": { "type": "open_page", "url": "https://example.com/608.pdf" } } }),
        json!({ "type": "response.output_text.delta", "delta": "22 mm" }),
        json!({ "type": "response.output_item.done", "item": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "22 mm", "annotations": [note] }] } }),
        json!({ "type": "response.completed", "response": {} }),
    ]);
    let p = Provider::new(vec![(200, openai)]);
    let chat = bench.chat_with(Connection::at(Kind::OpenAi, &p.url, Some(KEY.into())), true);
    chat.ask(bench.question("608?"));
    assert_eq!(found(&wait(&chat)), (vec!["Searching the internet: 608 bearing".to_string(), "Reading example.com".to_string()], true));

    // OpenRouter does it by itself; should it mention the call, the chat must not answer it.
    let openrouter = events(&[
        json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "o", "function": { "name": "openrouter:web_search", "arguments": "{}" } }] } }] }),
        json!({ "choices": [{ "delta": { "content": "22 mm", "annotations": [{ "type": "url_citation", "url_citation": { "url": "https://example.com/608.pdf", "title": "608" } }] }, "finish_reason": "stop" }] }),
    ]);
    let p = Provider::new(vec![(200, openrouter)]);
    let chat = bench.chat_with(Connection::at(Kind::OpenRouter, &p.url, Some(KEY.into())), true);
    chat.ask(bench.question("608?"));
    let ev = wait(&chat);
    assert!(matches!(ev.last(), Some(Event::Done)) && said(&ev) == "22 mm" && found(&ev).1, "{ev:?}");
    assert_eq!(p.count(), 1);
}

#[test]
fn the_pace_is_asked_for_in_each_providers_words() {
    let bench = Bench::new("pace");
    let sent = |kind: Kind, pace: Pace| {
        // One failing answer is enough: the request is what counts.
        let p = Provider::new(vec![(400, "{}".into())]);
        let chat = bench.chat(Connection::at(kind, &p.url, Some(KEY.into())));
        chat.ask(Question { pace, ..bench.question("hi") });
        wait(&chat);
        p.request(0)
    };
    for (kind, field) in [
        (Kind::Claude, "/output_config/effort"),
        (Kind::OpenAi, "/reasoning/effort"),
        (Kind::OpenRouter, "/reasoning/effort"),
        (Kind::Gemini, "/reasoning_effort"),
        (Kind::Ollama, "/think"),
    ] {
        assert_eq!(sent(kind, Pace::Fast).pointer(field), Some(&json!("low")), "{kind:?}");
        assert_eq!(sent(kind, Pace::Normal).pointer(field), None, "{kind:?}: the provider's own setting");
        assert_eq!(sent(kind, Pace::Thorough).pointer(field), Some(&json!("high")), "{kind:?}");
    }
    assert_eq!(sent(Kind::OpenRouter, Pace::Fast)["provider"], json!({ "sort": "throughput" }));
    assert!(sent(Kind::OpenRouter, Pace::Normal)["provider"].is_null() && sent(Kind::Gemini, Pace::Fast)["provider"].is_null());
}

fn chat_call(name: &str, args: &Value) -> String {
    events(&[json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "c", "function": { "name": name, "arguments": args.to_string() } }] }, "finish_reason": "tool_calls" }] })])
}

fn chat_text(text: &str) -> String {
    events(&[json!({ "choices": [{ "delta": { "content": text }, "finish_reason": "stop" }] })])
}

#[test]
fn a_script_runs_only_after_the_user_allowed_it() {
    let mut bench = Bench::new("scripts");
    let script = |r: u32| json!({ "name": "Peg", "code": format!("import inventia_py as cad\ncad.extrude(cad.Sketch().circle([0, 0], {r}), 5)\n") });
    let turn = |r| [(200, chat_call("add_script", &script(r))), (200, chat_text("ok"))];
    let p = Provider::new([turn(2), turn(3), turn(4)].concat());
    let chat = bench.chat(Connection::at(Kind::Custom, &p.url, None));

    chat.ask(bench.question("peg"));
    let ev = wait(&chat);
    assert!(matches!(ev.last(), Some(Event::Review { name, code }) if name == "Peg" && code.contains("circle([0, 0], 2)")), "{ev:?}");
    assert!(bench.snapshot()["features"].as_array().unwrap().is_empty(), "nothing happens before the answer");
    chat.decide(Decision::Refuse);
    assert!(matches!(wait(&chat).last(), Some(Event::Done)));
    assert!(bench.snapshot()["features"].as_array().unwrap().is_empty());
    assert!(p.request(1).to_string().contains("did not allow it"));

    chat.ask(bench.question("again"));
    wait(&chat);
    chat.decide(Decision::RunAll);
    assert!(matches!(wait(&chat).last(), Some(Event::Done)));
    assert_eq!(bench.snapshot()["features"].as_array().unwrap().len(), 1);

    // "Do not ask again in this chat".
    chat.ask(bench.question("one more"));
    let ev = wait(&chat);
    assert!(matches!(ev.last(), Some(Event::Done)), "{ev:?}");
    assert_eq!(bench.snapshot()["features"].as_array().unwrap().len(), 2);
}

#[test]
fn a_read_only_document_stays_as_it_is() {
    let mut bench = Bench::new("readonly");
    bench.place.read_only = true;
    let args: Value = serde_json::from_str(&sketch_args().2).unwrap();
    let p = Provider::new(vec![(200, chat_call("add_sketch", &args)), (200, chat_text("I cannot change it"))]);
    let chat = bench.chat(Connection::at(Kind::Custom, &p.url, None));
    chat.ask(bench.question("draw"));
    let ev = wait(&chat);
    assert!(ev.iter().any(|e| matches!(e, Event::StepDone { problem: Some(_), .. })), "{ev:?}");
    assert!(bench.snapshot()["features"].as_array().unwrap().is_empty());
}

#[test]
fn problems_are_explained_and_busy_servers_tried_again() {
    let bench = Bench::new("errors");
    let error = |m: &str| json!({ "error": { "message": m } }).to_string();
    // Busy once, then fine.
    let p = Provider::new(vec![(529, error("Overloaded")), (200, chat_text("Hello"))]);
    let chat = bench.chat(Connection::at(Kind::OpenRouter, &p.url, Some(KEY.into())));
    chat.ask(bench.question("hi"));
    let ev = wait(&chat);
    assert!(matches!(ev.last(), Some(Event::Done)) && ev.iter().any(|e| matches!(e, Event::Waiting(_))), "{ev:?}");

    for (status, body, want, again) in [
        (401, error("invalid x-api-key"), "did not accept the key", false),
        (400, error("Your credit balance is too low"), "no credit left", false),
        (400, error("prompt is too long: 1000001 tokens"), "Start a new chat", false),
        (200, events(&[json!({ "choices": [{ "delta": { "content": "Half an ans" } }] })]), "broke off", true),
    ] {
        let p = Provider::new(vec![(status, body), (200, chat_text("Now it works"))]);
        let chat = bench.chat(Connection::at(Kind::Gemini, &p.url, Some(KEY.into())));
        chat.ask(bench.question("hi"));
        let ev = wait(&chat);
        let (message, may_retry) = failed(&ev);
        assert!(message.contains(want) && may_retry == again && !message.contains(KEY), "{message}");
        // "Try again" continues without asking the question a second time.
        chat.go_on(Pace::Normal);
        assert_eq!(said(&wait(&chat)), "Now it works");
        assert_eq!(p.request(1).to_string().matches("On the screen").count(), 1);
    }
}

#[test]
fn stop_ends_a_hanging_answer_and_the_chat_goes_on() {
    let bench = Bench::new("stop");
    let p = Provider::new(vec![(200, "hang".into()), (200, chat_text("Back"))]);
    let chat = bench.chat(Connection::at(Kind::Custom, &p.url, None));
    chat.ask(bench.question("think"));
    let start = Instant::now();
    while !matches!(chat.poll(), Some(Event::Text(_))) {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
    let pressed = Instant::now();
    chat.stop();
    assert!(matches!(wait(&chat).last(), Some(Event::Stopped)));
    assert!(pressed.elapsed() < Duration::from_secs(1));
    chat.ask(bench.question("hello?"));
    assert_eq!(said(&wait(&chat)), "Back");
}

#[test]
fn a_cut_off_call_does_not_run() {
    let mut bench = Bench::new("cut");
    let args: Value = serde_json::from_str(&sketch_args().2).unwrap();
    let cut = chat_call("add_sketch", &args).replace("\"finish_reason\":\"tool_calls\"", "\"finish_reason\":\"length\"");
    let p = Provider::new(vec![(200, cut), (200, chat_text("ok"))]);
    let chat = bench.chat(Connection::at(Kind::Custom, &p.url, None));
    chat.ask(bench.question("draw"));
    assert!(matches!(wait(&chat).last(), Some(Event::Done)));
    assert!(bench.snapshot()["features"].as_array().unwrap().is_empty());
    assert!(p.request(1).to_string().contains("smaller steps"));
}

#[test]
fn models_that_can_use_tools_are_listed_best_first() {
    let data = |l: Value| (200, json!({ "data": l }).to_string());
    let ids = |m: Vec<Model>| m.into_iter().map(|m| (m.id, m.sees)).collect::<Vec<_>>();
    let p = Provider::new(vec![data(json!([
        { "id": "claude-haiku-5-5", "display_name": "Claude Haiku 5.5" },
        { "id": "claude-opus-5-6", "display_name": "Claude Opus 5.6", "max_tokens": 128000, "capabilities": { "thinking": { "types": { "adaptive": { "supported": true } } } } }
    ]))]);
    let m = Connection::at(Kind::Claude, &p.url, Some(KEY.into())).models().unwrap();
    assert_eq!((m[0].name.as_str(), m[0].adaptive_thinking, m.len()), ("Claude Opus 5.6", true, 2));

    let p = Provider::new(vec![data(json!([{ "id": "gpt-6-luna", "created": 1 }, { "id": "gpt-6.3-astra", "created": 2 }, { "id": "gpt-image-3", "created": 3 }, { "id": "whisper-1" }]))]);
    assert_eq!(ids(Connection::at(Kind::OpenAi, &p.url, Some(KEY.into())).models().unwrap()), [("gpt-6.3-astra".into(), true), ("gpt-6-luna".into(), true)]);

    let p = Provider::new(vec![
        (200, json!({ "models": [{ "name": "qwen3:8b" }, { "name": "old:7b" }] }).to_string()),
        (200, json!({ "capabilities": ["completion", "tools"], "model_info": { "qwen3.context_length": 40960 } }).to_string()),
        (200, json!({ "capabilities": ["completion"] }).to_string()),
    ]);
    let m = Connection::at(Kind::Ollama, &p.url, None).models().unwrap();
    assert_eq!((m.len(), m[0].id.as_str(), m[0].sees, m[0].context), (1, "qwen3:8b", false, Some(40960)));

    // What each one says about how hard it can think; only paces that change something are offered.
    let model = |id: &str, reasoning: Value| json!({ "id": id, "supported_parameters": ["tools"], "reasoning": reasoning });
    let p = Provider::new(vec![
        (200, "{}".into()),
        data(json!([model("a", json!({ "supported_efforts": ["max", "high", "low", "none"] })), model("b", json!({ "supported_efforts": null })), model("c", json!({ "mandatory": true })), model("d", Value::Null)])),
    ]);
    let c = Connection::at(Kind::OpenRouter, &p.url, Some(KEY.into()));
    let paces: Vec<_> = c.models().unwrap().iter().map(|m| c.paces(m)).collect();
    let (all, two) = (vec![Pace::Fast, Pace::Normal, Pace::Thorough], vec![Pace::Fast, Pace::Normal]);
    assert_eq!(paces, [all.clone(), all, two.clone(), two]);

    // OpenRouter's list is public: a wrong key must still be noticed.
    let p = Provider::new(vec![(401, "{}".into())]);
    let e = Connection::at(Kind::OpenRouter, &p.url, Some("wrong".into())).models().unwrap_err();
    assert!(e.contains("did not accept the key"), "{e}");
}

#[test]
fn browser_sign_in_gets_a_key_and_ignores_strangers() {
    let p = Provider::new(vec![(200, json!({ "key": "or-key" }).to_string())]);
    let s = SignIn::start_at(&p.url).unwrap();
    let part = |k: &str| s.url.split(['?', '&']).find_map(|q| q.strip_prefix(k)?.strip_prefix('=')).unwrap().to_string();
    let port: u16 = part("callback_url").split("%3A").last().unwrap().split("%2F").next().unwrap().parse().unwrap();
    let visit = |path: &str| {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut page = String::new();
        c.read_to_string(&mut page).unwrap();
        page
    };
    assert!(visit("/inventia?code=forged&state=guess").contains("404"));
    assert!(s.poll().is_none() && p.count() == 0);
    assert!(visit(&format!("/inventia?code=good&state={}", part("state"))).contains("Connected"));
    let start = Instant::now();
    let key = loop {
        if let Some(k) = s.poll() {
            break k;
        }
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(key.unwrap(), "or-key");
    let sent = p.request(0);
    assert_eq!((sent["code"].as_str(), sent["code_challenge_method"].as_str()), (Some("good"), Some("S256")));
    assert!(sent["code_verifier"].as_str().unwrap().len() >= 43);
}
