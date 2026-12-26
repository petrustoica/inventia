# `inventia-studio`

## Purpose
The whole user interface of Inventia (`winit` + `egui` + `wgpu`, `#![forbid(unsafe_code)]`), one
code base for two programs:
- **Desktop** (`apps/desktop`, binary `inventia-client`): `run_desktop(addr, autospawn)` opens a
  window and talks to a local `inventia-server` node over framed TCP (default
  `DEFAULT_SERVER_ADDR`, auto-spawned when absent; a non-loopback node is reached over TLS with
  its certificate pinned on first use in `<data dir>/known_nodes.json`, see Part 1). Command line:
  `--no-autospawn`, any other argument is the node address. Release builds use the Windows GUI
  subsystem (no console).
- **Browser** (`apps/web`, wasm32): `run_web(canvas, addr, connect)` draws on a `<canvas>`; the
  caller brings the connection (`RpcClientHandle` plus a `pump` called on every event, since a
  browser has no threads).

### What a browser does differently
Kept in `platform.rs` (`IS_WEB`, files, downloads, settings, clipboard, page messages) and
`gpu_host.rs` (`start_on_canvas`: WebGPU, else WebGL2; the GPU starts asynchronously). Also:
- `CloudState::in_browser`: no documents on "this computer", new documents go to the server; no
  STEP import, no server list to edit; "Sign out" ends the page's session.
- Exports: the node answers `FileExported` with the bytes and the browser downloads them.
- No "AI chat" (`assistant_panel.rs`, `inventia-assistant` are native only).
- No worker threads: `RetainedScene::new_synchronous()`; no update check, window size, VSync or
  GPU choice in Settings; settings live in `localStorage`.
- Use `web_time::{Instant, SystemTime}`, never the `std` ones (they panic in a browser).
  `tcp_link.rs` is native only.

## Parts and module map
Every `src/*.rs` module belongs to exactly one part:

| Part | Modules |
| :--- | :--- |
| [Part 1: Shell & Viewport](./docs/shell-and-viewport/README.md) | `app.rs`, `platform.rs`, `gpu_host.rs`, `frame3d.rs`, `frame_pacing.rs`, `profiler_window.rs`, `logo.rs`, `tcp_link.rs`, `scene_sync.rs`, `view_only.rs`, `viewport_input.rs`, `box_select.rs`, `hover_list.rs`, `view_nav.rs`, `view_cube.rs`, `view_fit.rs`, `plane_resize.rs`, `assembly_drag.rs`, `measure.rs`, `test_ui.rs` (test-only egui harness) |
| [Part 2: Sketcher](./docs/sketcher/README.md) | `sketch_session.rs` |
| [Part 3: Studio Panels](./docs/studio-panels/README.md) | `ui_state.rs`, `ui_panels.rs`, `tree_panel.rs`, `connector_tree.rs`, `mate_tree.rs`, `datum_tree.rs`, `selection_actions.rs`, `inspector_panels.rs`, `materials.rs`, `assistant_panel.rs`, `assistant_pictures.rs`, `drawing_tab.rs`, `simulation_tab.rs` |
| [Part 4: Dialogs & Variables](./docs/dialogs-and-variables/README.md) | `feature_dialogs.rs`, `dialogs.rs`, `replicate.rs`, `variables_panel.rs`, `config_panel.rs`, `launcher.rs`, `updater.rs`, `widgets.rs` |
| [Part 5: Collaboration & Cloud UI](./src/collab/README.md) | `collab/` (`mod.rs`, `state.rs` (re-export), `home.rs`, `accounts.rs`, `share.rs`, `versions.rs`, `doc_picker.rs`, `dialogs.rs`, `toasts.rs`, `util.rs`) |

Platform-neutral logic lives in [`inventia-client-core`](../../crates/client/README.md) (`crates/client`, builds for wasm32, shared with `apps/web`): the RPC queue / view-only gate / mesh rehydration (`rpc`, behind the `Transport` trait; `tcp_link.rs` here is the TCP / TLS transport), `mesh_store`, `collab::state` (`CloudState`), `NodeSignInForm`, `selection`, `sketch_refs`, `variables_logic`. `lib.rs` imports those modules by their old names (`use inventia_client_core::{mesh_store, selection, sketch_refs, variables_logic}`), so `crate::selection::..` paths are unchanged; the parts below still document their APIs.

## How the parts connect
- **Frame loop** (`app.rs`): `about_to_wait` drains `NetEvent`s into `ClientUiState` (`drain_network`, which also runs `process_cloud_effects`), turns the startup update check's answer into a toast (Part 4) and asks `FramePacer` when to redraw; `RedrawRequested` syncs the retained scene, runs `draw_ui` (Part 3) and `collab::draw_global` (Part 5), then renders.
- **Home vs document**: while `LauncherState::in_launcher`, `draw_launcher_screen` shows `collab::home::draw_home`; `CloudEffect::EnterWorkspace` / `DocumentClosed` switch between Home and the studio.
- **Tab kinds**: `snapshot.drawing` / `snapshot.simulation` swap the Part Studio toolbar and tree for `drawing_tab` / `simulation_tab`; a Drawing tab gets no 3D input at all.
- **Read-only**: `ClientUiState::is_read_only()` feeds the `RpcClientHandle` view-only gate every frame; display changes become client-local overrides (`view_only.rs`), edits are dropped. Sketch / feature-dialog entry points refuse (`refuse_edit`), `sync_view_only` closes an open sketch or editing dialog, and `handle_shortcut` keeps only view keys (Part 1 / Part 3).
- **Remote node**: a non-loopback node needs a hub account; `rpc_client` asks via `NetEvent::SignInRequired` and Part 5's `node_sign_in` form answers (Part 1).
- **External references**: Derived / Insert dialogs (Part 4) own a `collab::doc_picker::DocPickerState`; `config_panel` reads `CloudState::cached_outline` / `request_outline_quiet`.

## Invariants & rules
- Kernel rebuilds, hub sync and mesh rehydration never run on the UI thread: requests are queued to the RPC writer thread and replies are rehydrated on the reader thread (`TransportLink::on_response`, called by the `rpc_client` reader).
- egui text is ASCII or supported symbols (`±`, `Ø`, `°`, `×`, `▲`, `▼`); default fonts show emoji as tofu (AGENTS.md §3).
- `+Z` up, mm, angles in degrees in `*_deg` fields (AGENTS.md §2).
- Hit tests for things `inventia-render` draws (sketch dimensions, badges, scene picking) call `inventia_render` picking, never a client copy, so what is picked is what is drawn.

## Gotchas
- `apps/desktop/build.rs` embeds `assets/inventia.ico` (repo root) as the `.exe` icon on Windows targets via `embed-resource`; a missing file only warns. The file is generated by `logo::ico_bytes` (Part 1).
- `ProfilerTelemetry` always measures; its window opens from Settings ("Performance window"). `frame_log.rs` writes a line per minute and one per very slow frame to the log; `platform::Watch` reports when the window does not answer for 2 s.
- `inventia-client --tour <document>` (`tour.rs`) opens a document and goes round its tabs, turning, zooming and pointing through real window events, until it is closed: comparable frame times in the log.

## Tests
Unit `#[cfg(test)]` modules only (no `tests/` dir); egui widget tests use `test_ui::UiHarness`. Tests of the moved modules run with `cargo test -p inventia-client-core`.
```powershell
cargo test -p inventia-studio
```

## Dependencies
`inventia-client-core` (path dependency), `inventia-math`, `inventia-protocol`, `inventia-render`, `glam`, `wgpu`, `winit`, `egui`, `egui-wgpu`, `egui-winit`, `pollster`, `log`, `serde`, `serde_json`, `web-time`; native only `rfd` (file dialogs), `resvg` (logo rasterising, no default features), `image` (PNG avatars), `ureq` (update check, `rustls` only); wasm32 only `wasm-bindgen`, `wasm-bindgen-futures`, `js-sys`, `web-sys`.
