# `inventia-client-core` (`crates/client`)

## Purpose
Platform-neutral client logic shared by:
- `apps/desktop` (package `inventia-client`): native `winit` + `egui` + `wgpu` studio.
- `apps/web` (package `inventia-web`): WebAssembly client, one instance per browser tab, talking to the hub's web gateway (D13).

Nothing here touches `winit`, `wgpu` surfaces, sockets, processes, threads or the filesystem. The crate builds for `wasm32-unknown-unknown`:
```powershell
rustup target add wasm32-unknown-unknown
cargo check --target wasm32-unknown-unknown -p inventia-client-core
```

## Modules (`src/`)
- `rpc.rs`: the client side of the node link, without the transport.
  - `RpcClientHandle` (what the UI holds): `with_transport`, `send`, `set_preview` (coalesced to the latest, one in flight), `try_recv`, `set_waker`, `is_busy`, `in_flight_count`, view-only gate (`set_view_only`, `is_view_only`, `take_diverted`: mutating requests never leave the client), `gateway_sign_in`; for tests and headless tools `detached_for_test`, `take_queued`, `pending_gateway_auth`.
  - `NetEvent` (`Connected` / `Disconnected` / `Response` / `SignInRequired` / `NodeSignedIn`), `is_mutating_request`.
  - `Transport` (trait; owned by the handle, `close` on drop) and `TransportLink` (what a transport drives, `Clone`): `next_request` (blocking) / `try_next_request` (non-blocking, for a browser), `on_connected`, `on_response` (rehydrates mesh stubs through `MeshStore` and queues `RequestMeshes` for missing ones before the UI sees the snapshot), `on_link_lost`, `emit`, `wait`, `wait_for_credentials`, `gateway_auth` / `set_gateway_auth`, `is_closed`, `notify_all`.
  - Desktop transport: `apps/desktop/src/rpc_client.rs` (TCP / TLS worker thread, node autospawn, pin store). Web transport: `apps/web/src/client.rs` `GatewayClient` (one WebSocket per tab, one bincode message per binary frame, gateway sign-in first); it calls `try_next_request` once per UI frame and `on_response` for each decoded message, never the blocking waits. Its `Transport` object is empty: browser sockets are not `Send`, so the socket stays in `GatewayClient`, which closes it on drop.
- `mesh_store.rs`: `MeshStore` (hash-keyed meshes, "mesh transfer once"; `insert`, `get`, `rehydrate_snapshot`, `on_meshes`, `on_reconnect`), `DEFAULT_BUDGET_BYTES` (512 MiB LRU of unreferenced meshes), `patch_stubs`, `apply_instance_poses`.
- `collab/`: `state.rs` `CloudState` and its sub-states (everything the node said about remotes, accounts, teams, documents, versions, plus the collaboration screens' UI state; see `apps/desktop/src/collab/README.md` for the API list), `node_sign_in.rs` `NodeSignInForm` + `CloudState::on_node_sign_in_required` / `on_node_signed_in`. `CloudState::tick` takes an `egui::Context` (repaint requests only).
- `selection.rs`: typed selection identity `GeomOwner`, `FaceKey`, `EdgeKey`, `ClickMode`, `ClickTarget`, `click`, `dedup_in_order`, `drag_instance_set`.
- `sketch_refs.rs`: projection of upstream geometry into a sketch plane (`ProjectedSketchRefs`, `UpstreamScope`, `plane_trace_uv`, ...; see `apps/desktop/docs/sketcher/README.md`).
- `variables_logic.rs`: `#var` helpers (`validate_identifier`, `var_kind`, `parse_choices`, `evaluate_table`, config rows, ...; see `apps/desktop/docs/dialogs-and-variables/README.md`).

The desktop keeps its module paths: `apps/desktop/src/main.rs` has `use inventia_client_core::{mesh_store, selection, sketch_refs, variables_logic};`, `rpc_client.rs` re-exports the `rpc` types, and `collab/state.rs` re-exports `collab::state::*`.

## Still in `apps/desktop`
- Modules importing `inventia_render` (`sketch_session.rs`, `ui_state.rs`, `scene_sync.rs`, `viewport_input.rs`, `view_only.rs`, `measure.rs`, ...): `inventia-render` now builds for wasm32 (protocol without `net`), so they can move once their other blockers below are gone. `apps/web/src/scene.rs` holds a reduced copy of `scene_sync.rs`'s drawable mapping meanwhile.
- `ui_state.rs` (`ClientUiState`) holds state types of desktop egui modules (`simulation_tab`, `drawing_tab`, `hover_list`, `box_select`, `feature_dialogs`, `inspector_panels`, `variables_panel`, `replicate`, `collab::doc_picker`, ...). Each needs its state split from its drawing code first.
- `sketch_session.rs` also uses `box_select::{SelectCombine, combine_ids}` (pure, can move with it).
- `std::time::Instant` is used across the desktop UI; core code uses `web_time::Instant` (same type on native, works in browsers). Moved code must switch too.
- egui screens (`collab/home.rs`, `share.rs`, ...): egui itself builds for wasm, but these import `rfd`, `image` and `std::fs`.

## Rules
- Depend only on `crates/*`, never on an app, and never on `inventia-kernel`, `inventia-vault` or `inventia-server` (keeps the kernel-in-browser option, D13).
- `inventia-protocol` without `net`: no sockets, no TLS here.
- Keep `#![forbid(unsafe_code)]`.

## Tests
Unit tests in `mesh_store`, `selection`, `variables_logic`, `collab::state`; `tests/rpc_link.rs` checks the transport-side contract (ordered requests before the latest preview, one preview in flight, view-only diversion, drop closes the link) through the public API.
```powershell
cargo test -p inventia-client-core
```

## Dependencies
`inventia-math`, `inventia-protocol` (no default features), `egui`, `web-time`.
