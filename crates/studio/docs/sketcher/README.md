# 2D Sketcher Session & Reference Projection (`inventia-studio` Part 2)

## Purpose
The client-side sketch editor: an `ActiveSketchSession` owns a working copy of the sketch,
runs tools, snapping, constraints, smart dimensions, offset / pattern / mirror / trim, local
LM drag solving (`inventia_math::solve_sketch_with_drag`), undo / redo and region (loop)
extraction. `sketch_refs.rs` projects upstream geometry into the sketch plane as `(u, v)`
references that can be materialized into the sketch.

## Entry points by module file
- `sketch_session.rs`
  - Session: `ActiveSketchSession::new`, `set_view_metrics`, `set_refs`, `set_sketch_plane`, `set_sketch_plane_with_snapshot`, `rebind_external_refs`, `set_tool`, `cancel_or_escape`, `undo` / `redo` / `can_undo` / `can_redo`, `solve`, `refresh_loops`.
  - Pointer: `update_cursor`, `on_left_press`, `on_left_drag`, `on_left_release`, `on_left_click`; box select `is_box_selecting`, `box_moved`, `set_box_region`, `box_region`, `region_hits`, `select_in_region`.
  - References: `hover_external_source`, `project_external_source`, `project_external_entity_into_sketch`, `project_external_entity_into_sketch_as_construction`, `hover_plane`, `select_plane`.
  - Edits: `delete_selected_or_hovered`, `delete_selected_constraints`, `delete_dimension_by_id`, `toggle_construction_key`, `trigger_constraint`, `apply_fix` / `apply_coincident` / `apply_concentric` / `apply_horizontal` / `apply_vertical` / `apply_tangent` / `apply_equal` / `apply_parallel_cmd` / `apply_midpoint_cmd` / `apply_symmetric_cmd`, `apply_mirror`, `apply_offset_to_selection`, `apply_linear_pattern`, `apply_circular_pattern`, `trim_curve_at`.
  - Dimensions: `dimension_preview`, `update_dimension_value`, `update_dimension_kind`, `update_dimension_expression`, `toggle_dimension_driven`, `set_dimension_tolerance`, `set_dimension_circle_anchor`.
  - Drawing: `preview_segments`, `preview_offset_segments`, `preview_linear_pattern_segments`, `preview_circular_pattern_segments`, `preview_trim_segments`, `dimension_shape_segments`.
  - Free functions: `choose_snap`, `calc_circle_anchor`, `classify_linear_dim_orientation`, `compute_chained_offset_lines`, `intersect_curve_with_sketch`, `describe_constraint`, `constraint_entities`, `dedupe_constraints`.
- `sketch_refs` (in `inventia-client-core`, `crates/client/src/sketch_refs.rs`; `app.rs` imports it as `crate::sketch_refs`): `ProjectedSketchRefs` (alias `ExternalSketchRefs`; `from_snapshot`, `build_projected_sketch_refs`, `entity_for_source`, `find_nearest_point`, `find_nearest_curve`, `hover_preview_lines`), `ExternalRefEntity`, `ExternalRefPoint`, `ExternalRefCurve`, `ExternalRefCurveKind`, `UpstreamScope` (`new`, `feature_is_upstream`), `plane_trace_uv`.
- Key types: `TangentHint` (`ActiveSketchSession::tangent_hint`), `SketchTool` (Select, Line, Rectangle, Circle, Arc, CenterPointArc, TangentArc, Spline, Point, Slot, Offset, SmartDimension, UseProject, Mirror, Construction, Trim, Polygon, LinearPattern, CircularPattern), `ConstraintTool`, `ConstraintPickMode`, `SnapKind` (incl. `Tangent(curve)`), `SnapResult`, `SnapClass`, `DimStage`, `PendingDim`, `DimensionPreview`, `MaterializedRef`, `SketchViewMetrics`, `PickedEntity`, `LinearDimOrientation`.
- Part 1 boundary: `viewport_input.rs` builds `ProjectedSketchRefs::from_snapshot` and `SketchViewMetrics` (`sketch_view_metrics`), turns cursor rays into `(u, v)`, 3D-picks reference sources for `hover_external_source`, and dispatches sketch shortcuts; `app.rs` draws `preview_segments()` and the session's hover / selection overlays.

## Invariants & rules
- All sketch geometry and snapping is `f64` `DVec2` in sketch-plane `(u, v)` mm.
- **Upstream only**: `UpstreamScope::new` limits references to features before the active sketch (or everything evaluated, for a new sketch) and sets `parts_are_upstream = false` when a non-`Sketch` / non-`Plane` feature lies between the sketch and the rollback bar, hiding part geometry.
- **Exact circles**: a closed edge on a cylinder whose axis is parallel to the sketch normal projects as that cylinder's exact circle (`exact_cylinder_circle`); other circular edges are fitted from mesh samples.
- **References are locked**: `materialize_external_ref` adds points with `FixPoint` and lines / circles to `construction_curves` with `FixCurve`, plus an `ExternalRefBinding`; an existing reference to the same source is reused. Reference items are not dragged, trimmed or toggled to normal geometry.
- **Delete compacts**: `cleanup_after_deletion` cascades deleted curves -> dangling constraints, drops points no curve / user point / lone reference uses, then remaps point / curve / constraint / binding indices.
- **Endpoints belong to their curves**: coincident endpoints share one point index, so deleting a point a surviving curve uses never deletes curves; it only drops the point's `user_points` flag (a Point placed on the endpoint). Free user points and lone reference points are deleted. `delete_with_undo` records an undo state only when the sketch changed.
- **Undo** keeps at most 100 states. Tools allocate a gesture's points (`alloc_or_snap_point`) before `push_undo`, so `undo` / `redo` (`restore_state`) prune orphan points from the restored state.
- **Origin snap**: a point created on `SnapKind::Origin` gets `FixPoint { target_uv: (0, 0) }`.
- **Tangent inference**: `update_cursor` = `update_cursor_snaps` then `infer_tangent`. A Line whose start (`chain_last_idx`) is an arc end point or lies on an arc / circle (`PointOnCurve`), or a 3-point Arc whose first or second point is one, drawn within `TANGENT_INFER_DEG = 5` of tangency snaps the cursor exactly tangent (`SnapKind::Tangent`, one inference line) and sets `tangent_hint`; the click adds `Tangent { new, curve }` and solves. Only free-cursor snaps (none / grid / H-V guides) are overridden; a point or curve snap wins. `dialogs.rs` shows a "Tangent" badge at the pointer and "Snap: Tangent". CenterPointArc is not inferred (its centre is picked first; use the tangent arc). With no such start and no other snap, a line whose END comes near an arc or circle snaps to the point where it touches it tangent (`infer_tangent_touch`, `SnapKind::TangentPoint`); committing adds the point-on-curve and tangent constraints.
- **Shift** (`set_shift_held`, `draws_free`) in a drawing tool: only the grid applies; no snap, guide, tangent inference, welding to an existing point or automatic horizontal / vertical. The start of a tangent arc still snaps. In Select, Shift adds to a box selection.
- **Tangent arc** (`drawing_tangent_arc`, `tangent_arc_to`, `commit_tangent_arc`): starts at `chain_last_idx`, leaves along the line / arc there (`leaving_directions`) and gets a `Tangent` constraint. The `TangentArc` tool chains arcs; the Line tool switches between line and tangent arc each time the cursor goes back to the segment's start point (`ChainArc`), and every new segment starts as a line.
- **Spline** (key B, `add_spline_point`): each click adds a span; the last point again (or Esc) ends it, the first one closes it smoothly, with Shift in a corner. Trim takes out the span between two points. Splines take Fix, Coincident and (at a shared end) Tangent; everything else goes on their points. They cannot be offset or projected.
- **Centerpoint arc**: `arc_sweep` follows the cursor round the centre, so the arc can go either way and past 180 degrees.
- **Planes as references**: a plane is used as the line it makes in the sketch. It is picked on that line, by the plane's border in 3D, anywhere on the plane while a constraint or Mirror waits (`pick_sketch_plane_3d`), or by its tree row (`select_plane_in_sketch`, also when hidden). A plane parallel to the sketch has no line. For Symmetric and Mirror a single selected plane is always the axis (`plane_last`); Coincident of two lines makes them collinear.
- **Smart Dimension** needs a placement click once two entities are picked (`DimStage::Placing`); for two points the placement picks `Horizontal` / `Vertical` / direct. A click on a circle's rim is an anchor pick (`calc_circle_anchor`), on its centre a point pick. `dimension_preview()` is exactly what the click commits.
- **Dimension picking** (`update_cursor`, `pick_constraint_at`) is `inventia_render::pick_sketch_dimension_2d` at `CURVE_SNAP_PX`: the same witness / dimension line / arc / label shapes `sketch_render` draws (label zone 2.2x the tolerance). Do not add a client-side hit test.
- **Cursor ownership** (`constraint_pick_mode`): badges and dimensions are pickable only in Select with no constraint tool (`All`), badges only in Trim, dimension labels only in Smart Dimension; otherwise clicks go to geometry.
- **Snapping** is in screen pixels via `SketchViewMetrics`: `POINT_SNAP_PX = 8`, `CURVE_SNAP_PX = 6`, `INFERENCE_SNAP_PX = 6`, `WAKE_PX = 10`, `DRAG_START_PX = 3`, `TRIM_PICK_PX = 8`, `DIM_LABEL_PICK_PX = 12`; `choose_snap` ranks by distance plus `SnapClass::bias_px`.
- **Sketch shortcuts** (`viewport_input::handle_shortcut`): Enter commit, Esc cancel, Ctrl+Z / Ctrl+Y / Ctrl+Shift+Z, Delete, Q construction, L line, R rectangle, C circle, A arc (again: centerpoint arc, then tangent arc), P point, O offset, D smart dimension, U use / project, M mirror, S symmetric, I coincident, T tangent, E equal (M then E: measure), H horizontal, V vertical.
- **View only**: a read-only document never has a sketch session: `start_new_sketch_on_selection` / `start_sketch_on_plane` / `start_edit_sketch` refuse (`ClientUiState::refuse_edit`) and `sync_view_only` closes a session left open when edit rights go away, so sketch geometry cannot be dragged or committed. Sketches can still be hidden / shown (local override).

## Gotchas
- `materialize_external_ref` ignores its `_construction` argument: both projection entry points produce construction references.
- `SketchViewMetrics::from_legacy_radius` / `LEGACY_SNAP_RADIUS_PX = 18` are still how `viewport_input` passes a snap radius to `update_cursor` / `on_left_press` / `on_left_drag`.
- `refresh_loops` writes `sketch.segments` from the curves; callers must call it after edits that change geometry.
- `sketch_refs.rs` has no unit tests; projection is covered through `sketch_session` / `viewport_input` tests.

## Tests
```powershell
cargo test -p inventia-client sketch_session
```
