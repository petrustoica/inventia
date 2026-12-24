---
name: cad-network-protocol
description: Enforces deterministic binary serialization, framed TCP RPC limits, delta state synchronizations, and wire schemas in inventia-protocol.
---

# CAD Network Protocol

## Verified Invariants (`crates/protocol`)

1. **Single Source of Wire Truth (`inventia-protocol`)**: All client-node RPC variants (`ClientRequest`, `ServerResponse`, `WIRE_PROTOCOL_VERSION = 19`), node-hub sync and cloud contracts (`CloudRequest`, `CloudResponse`, `SyncRequest`, `SyncResponse`, `CLOUD_PROTOCOL_VERSION = 12`), snapshots (`DocumentSnapshot`), features (`FeatureNode`), shared meshes (`SharedMesh`, `MeshStubInfo`), datum display overrides (`DatumDisplayTable`), mate anchors (`MateAnchor`, `MateAnchorSignature`), and `#var` reference helpers (`var_refs`) live in `crates/protocol` under `#![forbid(unsafe_code)]`.
2. **Framed TCP Bounds (`MAX_FRAME_BYTES = 1 GiB`)**: `write_frame` and `read_frame` prefix Bincode payloads with a 4-byte little-endian `u32` byte length. `read_frame` rejects frames exceeding `MAX_FRAME_BYTES = 1024 * 1024 * 1024` with `ProtocolError::FrameTooLarge`; `read_frame_limited(r, PRE_AUTH_MAX_FRAME_BYTES)` (64 KiB) is used for unauthenticated hub connections and unregistered LAN node peers. The payload buffer grows while reading (never pre-allocated from the header).
3. **Delta Updates & Content-Addressed Mesh Stubs**:
   - Appearance changes (`SetPartColor`, `SetPartVisibility`, `SetPartTransparency` take `part_ids` and are one undo step per request; `RenamePart`) emit one `ServerResponse::PartAppearanceUpdated { parts }` without rebuilding or re-tessellating B-Rep solids.
   - Assembly drags stream `ServerResponse::InstancePosesUpdated`.
   - `SharedMesh` caches a 128-bit content hash (`compute_mesh_hash`) and serializes as `{ hash, stub, mesh }`. `MeshLedger` replaces resident meshes in outgoing `Snapshot`s with `MeshStubInfo` (`stub = Some(..), mesh = None`), and clients fetch misses via `ClientRequest::RequestMeshes` -> `ServerResponse::Meshes`.
4. **Cross-Document & Associative References**:
   - `ExternalRefBinding` / `ExternalRefSource` track associative sketch projections from upstream 3D parts, sketches, and planes.
   - `ExternalDocRef` parses and formats `inventia://<doc_id>/<commit>[?branch=<branch>]` URIs used by `DerivedData` and `AssemblyInstance`.

## Rules

- Bump `WIRE_PROTOCOL_VERSION` or `CLOUD_PROTOCOL_VERSION` whenever Bincode wire enums/structs change.
- Call `DocumentState::canonicalize()` and `canonicalize_datum_display()` before hashing or committing document state.
- Use `SharedMesh::make_mut` / `DerefMut` for any mesh mutation so cached hashes and `stub` metadata are invalidated on write.
- Verify `blake3(bytes) == hash` when receiving `WireObject` payloads.
