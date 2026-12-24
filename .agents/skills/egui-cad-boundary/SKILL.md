---
name: egui-cad-boundary
description: Enforces clean input boundaries between immediate-mode egui panels and the wgpu 3D viewport, coalescing high-frequency events, preventing emoji tofu, and maintaining multi-CAD camera schemas.
---

# egui CAD Boundary

## Verified Invariants (`apps/desktop`)

1. **Input Exclusivity Between `egui` and the 3D Viewport**:
   - Guard 3D viewport pointer picking, hover raycasting, camera drag, and sketch drawing when `egui` claims pointer input (`wants_pointer_input()` / `is_pointer_over_area()`).
   - Guard global CAD keyboard shortcuts (`handle_shortcut` in `viewport_input.rs`) when `egui` claims keyboard focus (`wants_keyboard_input()`).
2. **Coalesced Preview & Drag RPCs**:
   - `RpcClientHandle::set_preview` coalesces `ClientRequest::SetPreviewFeature` so at most one preview request is queued while previous requests are in flight, and clears pending previews on document mutations (`is_document_mutation`).
   - `AssemblyDragSync` (`assembly_drag.rs`) rate-limits `DragAssemblyInstances { commit: false }` to one frame in flight and sends `commit: true` only on release when poses actually moved.
   - `PlaneResizeState` (`plane_resize.rs`) previews corner drags locally and `finish_drag` sends one request on release: `SetDatumDisplay` for default datum planes or `SetPlaneDisplayBounds` for user planes (UV bounds; the opposite corner stays fixed).
   - `draw_part_studio_tree_panel` (`tree_panel.rs`) stages part color picker changes in `pending_color_edit` and sends `SetPartColor` only after pointer release.
3. **Camera Navigation Schemas (`launcher.rs`, `view_nav.rs`, `main.rs`)**:
   - **`Onshape`**: Right-drag = Orbit (`+Z` up), Middle-drag (or `Ctrl+Right-drag`) = Pan, Scroll = Cursor-centered Zoom.
   - **`SolidWorks`**: Middle-drag = Orbit, `Ctrl+Middle-drag` = Pan, Scroll = Zoom.
   - **`Fusion360`**: `Shift+Middle-drag` = Orbit, Middle-drag = Pan, Scroll = Zoom.
4. **ASCII / Supported Glyphs Only (No Emoji Tofu `▯`)**:
   - `egui`'s default font does not include emoji glyphs. Use ASCII tags (`[V]`, `[X]`, `[+]`) or supported math symbols (`±`, `Ø`, `°`, `×`, `▲`, `▼`).
5. **Read-Only Workspace Gating**:
   - Respect `ClientUiState::is_read_only()` (`snapshot.read_only || !self.cloud.doc_permissions().can_edit()`) on mutating UI controls and dialogs.
