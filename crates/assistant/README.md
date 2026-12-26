# `inventia-assistant` (`crates/assistant`)

AI access to Inventia: the CAD tools an agent works with, and the chat with a model the user connects. `#![forbid(unsafe_code)]`, native only (threads, sockets, credential store).

## Tools (`tools/`, always built)
Shared by `inventia-mcp` and the chat; the list, the rules for references, reported changes and units are in [`apps/mcp/README.md`](../../apps/mcp/README.md).
- `mod.rs`: `ToolsConfig { node_addr, allow_edits, allow_scripts, export_dir }` (all off by default), `check_loopback`, `TOOL_NAMES`, `tool_definitions` (JSON schemas), `Tools::{call, bind, active_tab}`, `script_to_review`.
- `node.rs`: `NodeLink`, a TCP connection to a node on this computer (`Ping` barrier per call). A call waits 45 s at most (`PATIENCE`; opening, batches and simulations `LONG_PATIENCE`); then it answers what is still computed, and the tool `wait` gets the result later or stops it.
- `geometry.rs`, `sketch.rs`, `picture.rs`: references and measurements, `add_sketch` shapes, PNG pictures without a GPU.
- `find.rs`: the search for faces and edges behind `get_geometry` and every `{"find": {...}}`. `batch.rs`, `measure.rs`, `study.rs` (`make_drawing`, `simulate`), `versions.rs`: the tools of these names.
- `modelling.rs`: short forms of holes, lofts, surfaces, sheet metal and frames (`complete`), screws and profiles by name, the cut list; `without_pins` leaves the kernel's reference notes out of answers.
- `script.rs`: `add_script`. New code is sent as `RegisterCustomScript`, which also trusts exactly that source in the node, so it needs `allow_scripts`. Changing only parameters sends no code. `script_api` returns `inventia_script::runtime::SCRIPT_API_MD`.
- `GUIDE` (`lib.rs`): the working rules every agent gets.

## Chat (feature `chat`, used by `inventia-studio`)
- `chat.rs`: `Chat::{start, ask, go_on, decide, stop, poll}`. A worker thread owns the conversation and its own node connection, bound to the document, branch and tab on the user's screen (`Place`). Steps are reported as `Event`s. Not offered to the model: `list_documents`, `create_document`, `open_document`, `versions`, `export`; `view` only to models that see pictures.
- **Scripts wait for the user**: every `add_script` with code sends `Event::Review` and runs only after `Decision::Run`, or without asking after `RunAll` (this chat only). Scripts are not sandboxed, and text in a document may come from somebody else.
- Limits: 80 answers per question, then it pauses; long tool results are cut; calls of an answer cut off by its length limit do not run; two retries when a provider is busy.
- While the model answers: `Event::Asked` (nothing back yet), `Thought` (pieces of its thoughts, empty where the provider hides them), `Preparing` (writes a tool call), `Text`.
- **Pace** (`Question::pace`): `Fast` asks for the lowest thinking level that is not "off", `Thorough` for the highest, `Normal` sends nothing. Levels come from the provider's model list (`Model::efforts`; for OpenAI and Gemini, whose lists say nothing, from the name). With OpenRouter, `Fast` also sorts its hosts by speed (`provider.sort = throughput`). `Connection::paces` = the ones that change something.
- **Internet** (`Chat::start(.., web, ..)`, `Kind::has_web`): the provider searches and reads pages (PDF files too) itself: OpenRouter's `openrouter:web_search` / `web_fetch` for any model, Claude's and OpenAI's own tools. Not for Gemini's compatible address (no such option there) and local programs. It is fixed for a whole chat: Claude refuses its earlier thoughts once the tools differ. Reported as `Event::Lookup` and `Event::Source`; OpenRouter does not report its searches while they run. A paused answer (`Stop::Paused`) is asked to go on.
- **Pictures** (`Question::pictures`, PNG or JPEG) go in front of the text of a message.
- **Log**: one line per request (`wire.rs`, `Times`): provider, model, pace, OpenRouter's host, and the seconds until the first sign of life, the first thought, the first text or call, and the end. Never addresses, contents or the provider's messages.
- `provider.rs`: `Kind`, `Connection` (its `Debug` never prints the key), `Connection::models` (models that can use tools, best first), `find_local`, error texts.
- `wire.rs`: one request format per provider family:

| Provider | Format | Why |
| :--- | :--- | :--- |
| Claude | Messages, streamed | its own format; prompt caching, adaptive thinking |
| OpenAI | Responses, `store: false` | newer models take tools only there |
| Ollama | `/api/chat` | the only way to set the context size (`num_ctx`) |
| Gemini, OpenRouter, LM Studio, other servers | Chat Completions | what they share |

- Answers are kept as sent and returned unchanged (reasoning and signatures are only valid that way); history is only appended to. Local models have little memory: their oldest tool results are replaced by a note when the rest would not fit.
- `http.rs`: `ureq` on a thread of its own, so Stop never waits for the network. No redirects (a key could leave with one). `http://` only to this computer or a private network address (`check_url`).
- `keys.rs`: keys in the system's credential store (service "Inventia AI"), never in a file or log.
- `sign_in.rs`: OpenRouter sign-in in the browser (OAuth, PKCE, `state` checked); the answer comes to a port on `127.0.0.1` that is open for this one sign-in.

## Adding a provider
Add a `Kind` (label, address, key page, models). If it speaks Chat Completions, that is all; otherwise add a body builder and a `Parser` in `wire.rs`. Add its answers to `formats()` in `tests/chat.rs`.

## Tests
```powershell
cargo test -p inventia-assistant --features chat
```
`tests/chat.rs` runs the chat against stand-in providers that speak the real formats and a real test node: each format draws, looks and answers; script approval; read-only documents; errors, retries, Stop; model lists; browser sign-in. No test calls a real provider.
