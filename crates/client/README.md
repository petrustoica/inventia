# `inventia-client-core` (`crates/client`)

## Purpose
Platform-neutral client logic shared by:
- `crates/studio`: the user interface (desktop and browser).
- `apps/web`: the browser's connection to the hub's web gateway (D13).

Nothing here touches `winit`, `wgpu` surfaces, sockets, processes, threads or the filesystem. The crate builds for `wasm32-unknown-unknown`:
```powershell
rustup target add wasm32-unknown-unknown
cargo check --target wasm32-unknown-unknown -p inventia-client-core
```

## Modules (`src/`)
- `rpc.rs`: the client side of the node link, without the transport.
  - `RpcClientHandle` (what the UI holds): `with_transport`, `send`, `set_preview` (coalesced to the latest, one in flight), `try_recv`, `set_waker`, `is_busy`, `in_flight_count`, view-only gate (`set_view_only`, `is_view_only`, `take_diverted`: mutating requests never leave the client), `gateway_sign_in`, `gateway_sign_out`; for tests and headless tools `detached_for_test`, `take_queued`, `pending_gateway_auth`.
  - `NetEvent` (`Connected` / `Disconnected` / `Response` / `SignInRequired` / `NodeSignedIn`), `is_mutating_request`.
  - `Transport` (trait; owned by the handle, `close` on drop) and `TransportLink` (what a transport drives, `Clone`): `next_request` (blocking) / `try_next_request` (non-blocking, for a browser), `on_connected`, `on_response` (rehydrates mesh stubs through `MeshStore` and queues `RequestMeshes` for missing ones before the UI sees the snapshot), `on_link_lost`, `emit`, `wait`, `wait_for_credentials`, `gateway_auth` / `set_gateway_auth`, `take_sign_out`, `is_closed`, `notify_all`.
  - Desktop transport: `crates/studio/src/tcp_link.rs` (TCP / TLS worker thread, node autospawn, pin store). Web transport: `apps/web/src/link.rs` `WebLink` (keeps one `GatewayClient` = one WebSocket open; sign-in, reconnect); it uses `try_next_request` and `on_response`, never the blocking waits. Its `Transport` object is empty: browser sockets are not `Send`.
- `mesh_store.rs`: `MeshStore` (hash-keyed meshes, "mesh transfer once"; `insert`, `get`, `rehydrate_snapshot`, `on_meshes`, `on_reconnect`), `DEFAULT_BUDGET_BYTES` (512 MiB LRU of unreferenced meshes), `patch_stubs`, `apply_instance_poses`.
- `collab/`: `state.rs` `CloudState` and its sub-states (everything the node said about remotes, accounts, teams, documents, versions, plus the collaboration screens' UI state; see `crates/studio/src/collab/README.md` for the API list), `node_sign_in.rs` `NodeSignInForm` + `CloudState::on_node_sign_in_required` / `on_node_signed_in`. `CloudState::tick` takes an `egui::Context` (repaint requests only).
- `selection.rs`: typed selection identity `GeomOwner`, `FaceKey`, `EdgeKey`, `ClickMode`, `ClickTarget`, `click`, `dedup_in_order`, `drag_instance_set`.
- `sketch_refs.rs`: projection of upstream geometry into a sketch plane (`ProjectedSketchRefs`, `UpstreamScope`, `plane_trace_uv`, ...; see `crates/studio/docs/sketcher/README.md`).
- `variables_logic.rs`: `#var` helpers (`validate_identifier`, `var_kind`, `parse_choices`, `evaluate_table`, config rows, ...; see `crates/studio/docs/dialogs-and-variables/README.md`).

`REMEMBER_KEY`: browser storage key of "Keep me signed in" (written by the sign-in form in `crates/studio`, read by `apps/web`).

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
