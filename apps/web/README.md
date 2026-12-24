# `inventia-web` (`apps/web`) — browser client (WebAssembly)

Inventia in the browser, for Chromium-based (Chrome, Edge, Brave) and Gecko-based (Firefox, Zen) browsers, built for `wasm32-unknown-unknown`. The interface is the desktop's ([`crates/studio`](../../crates/studio/README.md)); this crate adds the connection. Graphics: WebGPU where the browser has it, WebGL2 otherwise. It talks to the hub's web gateway (D13); all geometry, vault and sync run on the server.

**Each browser tab is its own program**: every tab loads its own wasm instance (own memory and state), opens its own WebSocket and becomes its own client registration on the account's node. Tabs of one account still collaborate on a document like two desktop clients.

Not in the browser: STEP import and custom Python features (they need files or programs on the server), documents on "this computer", a list of servers (the page belongs to one hub).

## Build
```powershell
rustup target add wasm32-unknown-unknown
cargo check --target wasm32-unknown-unknown -p inventia-web
python deploy/build_web.py            # -> dist/web/{index.html, inventia_web.js, inventia_web_bg.wasm, favicon.ico}
```
`deploy/build_web.py` runs `cargo build --target wasm32-unknown-unknown -p inventia-web --release` and `wasm-bindgen --target web`; it installs `wasm-bindgen-cli` (exactly the `wasm-bindgen` version in `Cargo.lock`) with `cargo install --locked` when needed. No OCCT is needed. `--dev` builds unoptimised.

## Serve it
The output is static files; any static web server works (no special headers: the app uses no threads, so no COOP / COEP).
- **Local try-out**: `inventia-server --hub --gateway --gateway-origin http://127.0.0.1:8080` and `python -m http.server 8080 --bind 127.0.0.1 --directory dist/web`, then open `http://127.0.0.1:8080/`. The page derives `ws://127.0.0.1:7880/` (plain `ws://` is accepted from loopback only).
- **Real deployment**: serve `dist/web` over HTTPS (nginx, Caddy, any static host) at e.g. `https://cad.example.com`, run the hub with `--gateway --gateway-origin https://cad.example.com` (or `[gateway] allowed_origins = ["https://cad.example.com"]`, `INVENTIA_GATEWAY_ORIGINS`), and give the hub a browser-trusted `[tls]` certificate (Let's Encrypt): browsers refuse self-signed `wss://` certificates, which shows up as "connection failed" (WebSocket close 1006). The page uses `wss://<page host>:7880/` by default.
- The `Origin` must match exactly (`scheme://host[:port]`); a page on another origin gets HTTP 403 on the WebSocket handshake (also shown as close 1006).
- WebGPU needs a secure context (HTTPS or `127.0.0.1` / `localhost`); on plain HTTP from another host the app falls back to WebGL2.
- Gateway address: `?gateway=wss://host:port/` in the page URL, else `wss://<page host>:7880/` (`ws://` when the page is plain HTTP).

## Module map (`src/`)
| File | Target | Role |
| :--- | :--- | :--- |
| `lib.rs` | all | crate docs; wasm32: `start(canvas_id)` (`#[wasm_bindgen]`, called by `index.html`) runs `inventia_studio::run_web` |
| `wire.rs` | all | `encode_request` / `decode_response` (one bincode value per binary WebSocket message, no length prefix), `GatewaySession` sign-in state machine (`Phase`: `Connecting` -> `CheckingVersion` (`Ping` / `Pong`, refuses another `WIRE_PROTOCOL_VERSION`) -> `SigningIn` (`GatewayAuth`; the password is dropped once sent) -> `SignedIn` / `Ended`), `Step` |
| `client.rs` | all | `GatewayClient<S: FrameSink>`: one WebSocket connection driving the core `TransportLink`. `on_open` / `on_binary` / `on_text` / `on_closed` from socket events, `flush` (queued requests, only after sign-in), `on_response` for node traffic (mesh rehydration), `SessionEvent` (`SignedIn { token, user }`, `Failed { error, token_refused }`); dropping it closes the socket |
| `link.rs` | all | `WebLink<P: Page>`: opens connections, asks for the sign-in (`NetEvent::SignInRequired`), stores the session token, reconnects with it after `RETRY_AFTER`, signs out; `pump` is called on every event of the page. `Page` = sockets, token storage and clock (tests use a fake one); `SocketEvent`, `Inbox` |
| `ws.rs` | wasm32 | `BrowserSocket` (`web_sys::WebSocket`, `arraybuffer` binary type, `FrameSink`); handlers only queue `SocketEvent`s in the socket's own `Inbox` and wake the interface |
| `page.rs` | wasm32 | `BrowserPage` (`Page` with `sessionStorage` / `localStorage`), `gateway_url` |

`index.html` (static page: full-window canvas, loads `inventia_web.js`, calls `start` with the canvas id).

## Connection flow (per tab)
1. No stored token: the interface shows its sign-in form; its answer (`RpcClientHandle::gateway_sign_in`) opens the socket. A stored token signs in at once.
2. Open -> `Ping`; `Pong` with the same `WIRE_PROTOCOL_VERSION` -> `GatewayAuth`; `GatewaySignedIn { token, user }` -> the token goes to `sessionStorage` (this tab, survives reloads; "Keep me signed in on this browser" also writes `localStorage`, so new tabs sign in without the password); `NetEvent::Connected` and `NodeSignedIn`.
3. From there the interface sends what the desktop sends.
4. A refused token or password returns to the form. A lost connection reconnects by itself with the token. Sign out (Servers & accounts) forgets the token and closes the socket (the gateway refuses `Logout`; the hub session stays valid until it expires).
5. A temporary password must be changed before anything else (the interface's own dialog).

## Dependencies
- All targets: `inventia-client-core`, `inventia-protocol` (without `net`: no rustls / ring / sockets).
- wasm32 only: `inventia-studio`, `log`, `console_log`, `console_error_panic_hook`, `wasm-bindgen`, `js-sys`, `web-sys` (all MIT OR Apache-2.0). Build tool: `wasm-bindgen-cli` (MIT OR Apache-2.0), the version in `Cargo.lock`.

Apps depend on `crates/*`, never the other way around. The web app must not depend on `inventia-kernel`, `inventia-vault` or `inventia-server`.

## Tests
Native (no browser): `cargo test -p inventia-web`: `wire` unit tests (frame round trip, sign-in order, version mismatch, refused password / token, garbage), `tests/gateway_client.rs` (handshake on the socket, nothing of the core queue leaves before sign-in, requests / responses / disconnect through the core link, refused token closes the socket, drop closes the socket; `WebLink`: the form is asked once, wrong password, reconnect with the token, expired token, sign-out). The gateway side is tested in `apps/server/tests/web_gateway.rs`.

MANUAL (needs a browser): build, serve as above, then in Chrome and in Firefox: sign in, create a document, sketch and extrude, export STEP (downloads), copy / paste text, reload the tab (still signed in), restart the server (reconnects), sign out.

## Left to do
- STEP import: needs a request that carries the file's bytes (the gateway refuses server paths).
- Signing out covers one tab: other open tabs keep the session (the hub is not told to end it).
- Phones and tablets: no on-screen keyboard for text fields, touch gestures not tried.

## Kernel in the browser later: trade-offs
Today all geometry runs on the server; the browser only renders meshes it receives.
- **A (built)**: small download (about 8 MB wasm), works on weak devices, one kernel build, the hub's permissions apply to every edit. Costs: server CPU / RAM per active account (one node, OCCT rebuilds), latency on every edit and drag, nothing works offline.
- **B (OCCT compiled to wasm)**: edits run locally (low latency, less server load, offline possible). Costs: OCCT is large C++ (tens of MB of wasm, slow first load), needs an Emscripten build of OCCT and of the C++ shim, wasm32 memory limits (4 GiB) for big assemblies, no threads without cross-origin isolation (COOP / COEP headers), no Python custom features (no subprocess in a browser), and the vault / sync would also have to run in the browser (IndexedDB instead of SQLite).
- Kept possible: the app talks only `ClientRequest` / `ServerResponse` through `GatewayClient` / the core `TransportLink` (never kernel types), `inventia-client-core` and this crate stay free of `inventia-kernel`, and `ServerEngine` sits behind the same request / response messages, so a local in-browser engine could answer them through another `FrameSink` / `Transport` instead of the gateway. Plan for B: Emscripten OCCT build spike and size budget, an engine crate split from `inventia-server` that compiles to wasm, a browser vault, and a decision on what happens to Python features.
