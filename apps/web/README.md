# `inventia-web` (`apps/web`) — browser client (WebAssembly)

A browser build of the Inventia client for Chromium-based (Chrome, Edge, Brave) and Gecko-based (Firefox, Zen) browsers, built for `wasm32-unknown-unknown` with `eframe` / `egui` and the desktop's `wgpu` viewport (`inventia-render`): WebGPU where the browser has it, WebGL2 otherwise. It talks to the hub's web gateway (D13); all geometry, vault and sync run on the server.

**Each browser tab is its own program**: every tab loads its own wasm instance (own memory and state), opens its own WebSocket and becomes its own client registration on the account's node. Tabs of one account still collaborate on a document like two desktop clients.

Status: sign-in, document list / open, read-only 3D view with orbit / pan / zoom. Editing is not in the browser app yet (see "Left to do").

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
- Gateway address: the "Server" field on the sign-in screen, `?gateway=wss://host:port/` in the page URL, else the last one used in this browser (`localStorage`), else `wss://<page host>:7880/` (`ws://` when the page is plain HTTP).

## Module map (`src/`)
| File | Target | Role |
| :--- | :--- | :--- |
| `lib.rs` | all | crate docs; wasm32: `start(canvas_id)` (`#[wasm_bindgen]`, called by `index.html`) runs `eframe::WebRunner` |
| `wire.rs` | all | `encode_request` / `decode_response` (one bincode value per binary WebSocket message, no length prefix), `GatewaySession` sign-in state machine (`Phase`: `Connecting` -> `CheckingVersion` (`Ping` / `Pong`, refuses another `WIRE_PROTOCOL_VERSION`) -> `SigningIn` (`GatewayAuth`; the password is dropped once sent) -> `SignedIn` / `Ended`), `Step` |
| `client.rs` | all | `GatewayClient<S: FrameSink>`: the core `Transport` for one WebSocket. Owns the `RpcClientHandle` and its `TransportLink`; `on_open` / `on_binary` / `on_text` / `on_closed` from socket events, `flush` each frame (`TransportLink::try_next_request`, only after sign-in), `on_response` for node traffic (mesh rehydration), `SessionEvent` (`SignedIn { token, user }`, `Failed { error, token_refused }`), `sign_out`; dropping it closes the socket |
| `scene.rs` | all | `Drawables::from_snapshot`: Part Studio parts / assembly instances (catalog, per-instance entries) / merged scene mesh -> `DrawableDesc` + server mesh hashes + pending stubs (same mapping as the desktop's `scene_sync.rs`, without selection / simulation) |
| `ws.rs` | wasm32 | `BrowserSocket` (`web_sys::WebSocket`, `arraybuffer` binary type, `FrameSink`); handlers only queue `SocketEvent`s in the socket's own `Inbox` and wake egui |
| `viewport.rs` | wasm32 | `Viewport`: `CadViewportRenderer` + `RetainedScene::new_synchronous()` drawn into an offscreen `Rgba8UnormSrgb` texture shown as an egui image; navigation (left / right drag orbit, middle or Shift + left drag pan, wheel / pinch zoom toward the picked point, double-click fit), fit on open / tab change |
| `app.rs` | wasm32 | `WebApp` (`eframe::App`): sign-in screen, change-password screen (temporary passwords), document list (scopes, search), document view (tabs, parts / instances, Fit, Perspective, view only badge); handles `Snapshot`, `Meshes` (`patch_stubs`), `InstancePosesUpdated`, `PartAppearanceUpdated`, cloud responses |

`index.html` (static page: full-window canvas, loads `inventia_web.js`, calls `start` with the canvas id).

## Connection flow (per tab)
1. `BrowserSocket::open(url)`; `GatewayClient::new(socket, url, auth)` with `GatewayAuth::Password` (sign-in form) or `GatewayAuth::Token` (saved token).
2. Open -> `Ping`; `Pong` with the same `WIRE_PROTOCOL_VERSION` -> `GatewayAuth`; `GatewaySignedIn { token, user }` -> the token goes to `sessionStorage` (this tab, survives reloads; "Keep me signed in" also writes `localStorage` so new tabs resume without the password); `TransportLink::on_connected` -> `NetEvent::Connected`.
3. The app sends `Cloud(ListRemotes)` and `Cloud(ListDocuments)`; Open -> `Cloud(OpenDocument { Branch(default) })` -> `DocumentOpened { read_only }` (sets the core view-only gate) -> `GetSnapshot`; later snapshots / mesh / pose / appearance deltas update the view.
4. A refused token is forgotten; a lost connection returns to the sign-in screen ("Resume the saved session"). Sign out = forget the token and close the socket (the gateway refuses `Logout`; the hub session stays valid until it expires).
5. `user.must_change_password` (temporary password) -> the change-password screen sends `Cloud(ChangePassword)` before anything else.

## Dependencies
- All targets: `inventia-client-core`, `inventia-math`, `inventia-protocol` (without `net`: no rustls / ring / sockets), `inventia-render`, `glam`, `log`.
- wasm32 only: `eframe` 0.31.1 (`wgpu` + `default_fonts`, no glow painter; MIT OR Apache-2.0), `egui`, `wgpu` 24 with `webgpu` + `webgl`, `wasm-bindgen` 0.2.130, `wasm-bindgen-futures`, `js-sys`, `web-sys` 0.3.107 (all MIT OR Apache-2.0). Build tool: `wasm-bindgen-cli` 0.2.130 (MIT OR Apache-2.0). `cargo deny check`: advisories, bans, licenses, sources ok.

Apps depend on `crates/*`, never the other way around. The web app must not depend on `inventia-kernel`, `inventia-vault` or `inventia-server`.

## Tests
Native (no browser): `cargo test -p inventia-web`: `wire` unit tests (frame round trip, sign-in order, version mismatch, refused password / token, garbage), `scene` unit tests (parts, assembly instances via the catalog, stubs), `tests/gateway_client.rs` (handshake on the socket, nothing of the core queue leaves before sign-in, requests / responses / disconnect through the core link, refused token closes the socket, drop closes the socket). The gateway side is tested in `apps/server/tests/web_gateway.rs`.

MANUAL (needs a browser): build, serve as above, then in Chrome and in Firefox: sign in, open a document with parts and an assembly, orbit / pan / zoom / fit, switch tabs; open a second tab (it is its own connection: both show up as peers), reload a tab (resumes from `sessionStorage`), sign out.

## Left to do
- Editing: feature tree, sketcher, feature dialogs, assembly drag / mates, part appearance, variables, versions / branches, sharing, document creation. Most of it needs the desktop's `ClientUiState` split from its egui drawing code and the desktop modules switched to `web_time::Instant` (see `crates/client/README.md`).
- Selection, hover highlight and measuring in the 3D view (the `PickScene` is already built for zoom-to-cursor), section view, sketches / datums overlay, Drawing and Simulation tabs.
- Exports / imports in the browser need requests that carry file bytes (the gateway refuses server paths).
- Automatic reconnect with the saved token after a dropped connection (today: one click).
- Text input on touch devices relies on eframe's hidden text agent; not tried on phones / tablets.

## Kernel in the browser later: trade-offs
Today all geometry runs on the server; the browser only renders meshes it receives.
- **A (built)**: small download (about 8 MB wasm), works on weak devices, one kernel build, the hub's permissions apply to every edit. Costs: server CPU / RAM per active account (one node, OCCT rebuilds), latency on every edit and drag, nothing works offline.
- **B (OCCT compiled to wasm)**: edits run locally (low latency, less server load, offline possible). Costs: OCCT is large C++ (tens of MB of wasm, slow first load), needs an Emscripten build of OCCT and of the C++ shim, wasm32 memory limits (4 GiB) for big assemblies, no threads without cross-origin isolation (COOP / COEP headers), no Python custom features (no subprocess in a browser), and the vault / sync would also have to run in the browser (IndexedDB instead of SQLite).
- Kept possible: the app talks only `ClientRequest` / `ServerResponse` through `GatewayClient` / the core `TransportLink` (never kernel types), `inventia-client-core` and this crate stay free of `inventia-kernel`, and `ServerEngine` sits behind the same request / response messages, so a local in-browser engine could answer them through another `FrameSink` / `Transport` instead of the gateway. Plan for B: Emscripten OCCT build spike and size budget, an engine crate split from `inventia-server` that compiles to wasm, a browser vault, and a decision on what happens to Python features.
