#![forbid(unsafe_code)]

use std::collections::HashMap;

use inventia_math::{DVec3, DatumPlane, PlaneFrame3, Vec2, Vec3};
use inventia_protocol::{
    AssemblyInstance, BooleanOp, ChamferMode, ClientRequest, DocumentSnapshot, EdgeRef,
    ExtrudeData, ExtrudeMode, FaceId, FaceRef, FaceSurfaceKind, FeatureId, FeatureNode,
    PartId, RegionRef, RevolveAxis, RevolveData, SavedStudioTab, SketchData,
    SketchPlaneRef, StudioTabId,
};
use inventia_render::{OrbitCamera, SectionViewConfig};

use crate::rpc_client::RpcClientHandle;
use crate::sketch_refs::ProjectedSketchRefs;
use crate::sketch_session::ActiveSketchSession;

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum MeasureEntity {
    /// A face of one owner (instance / part): never aliases across duplicate instances.
    Face(crate::selection::FaceKey),
    /// An edge of one owner; `eref` carries the picked world midpoint for labels.
    Edge(crate::selection::EdgeKey, EdgeRef),
    Point { label: String, pos_mm: [f64; 3] },
    Point3([f64; 3], String),
}

#[derive(Clone, Debug)]
pub struct GizmoDragState {
    pub instance_id: u64,
    pub axis: u8, // 0 = X, 1 = Y, 2 = Z, 3 = RotX, 4 = RotY, 5 = RotZ
    pub start_cursor_px: Vec2,
    pub start_translation_mm: [f64; 3],
    pub start_rotation_deg: [f64; 3],
    pub moved: bool,
    /// Drag-start poses of every instance moved rigidly with this one (incl. itself).
    pub group_start: Vec<crate::assembly_drag::InstancePose>,
}

#[derive(Clone, Debug)]
pub struct DirectInstanceDragState {
    pub instance_id: u64,
    pub start_cursor_px: Vec2,
    pub start_translation_mm: [f64; 3],
    pub start_rotation_deg: [f64; 3],
    /// WORLD-space point grabbed on the instance (kept under the cursor while dragging).
    pub start_hit_world_mm: [f64; 3],
    pub moved: bool,
    /// Drag-start poses of every instance moved rigidly with this one (incl. itself).
    pub group_start: Vec<crate::assembly_drag::InstancePose>,
    /// Plain click on something already in a multi-selection: if released without moving,
    /// the selection collapses to this target (standard click semantics).
    pub collapse_to: Option<crate::selection::ClickTarget>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum ContextTarget {
    Part(PartId),
    Face(FaceId),
    Sketch(FeatureId),
    Plane(FeatureId),
    Feature(FeatureId),
    AssemblyInstance(u64),
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub pos: Vec2,
    pub target: ContextTarget,
}

#[derive(Clone, Debug)]
pub struct DerivedDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub external_doc_path: Option<String>,
    pub source_tab_id: u64,
    pub available_parts: Vec<(PartId, String)>,
    pub selected_part_ids: Vec<PartId>,
    pub config_vars: Vec<(String, f64, String)>,
    /// Source picker for other documents (scope "This document" = same-document behavior).
    pub picker: crate::collab::doc_picker::DocPickerState,
}

#[derive(Clone, Debug)]
pub struct InsertPartDialogState {
    pub step: usize, // 0 = pick source tab / doc, 1 = pick part & configure
    pub external_doc_path: Option<String>,
    pub source_tab_id: StudioTabId,
    pub selected_part_id: Option<PartId>,
    pub config_vars: Vec<(String, f64, String)>,
    /// Source picker for other documents (scope "This document" = same-document behavior).
    pub picker: crate::collab::doc_picker::DocPickerState,
}

#[derive(Clone, Debug)]
pub struct AssemblyMateDialogState {
    pub editing_mate_id: Option<u64>,
    pub name: String,
    pub kind: inventia_math::AssemblyMateKind,
    pub instance_a: Option<u64>,
    pub connector_a: Option<inventia_math::MateFrame>,
    pub instance_b: Option<u64>,
    pub connector_b: Option<inventia_math::MateFrame>,
    pub offset_mm: f64,
    pub angle_deg: f64,
    pub flipped: bool,
    pub picking_first: bool,
}

/// The instance poses a mate dialog preview moved things to, and the poses to go back to.
#[derive(Clone, Debug)]
pub struct MatePreview {
    /// Poses before the preview (restored on cancel / when the mate is no longer complete).
    pub base: Vec<crate::assembly_drag::InstancePose>,
    /// Poses the preview wrote; if the instances no longer match, something else moved them.
    pub applied: Vec<crate::assembly_drag::InstancePose>,
    /// The dialog inputs the preview was solved for.
    pub key: String,
}

pub struct ExtrudeDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub sketch_id: FeatureId,
    pub selected_regions: Vec<RegionRef>,
    pub selected_faces: Vec<FaceRef>,
    pub depth_mm: f64,
    pub offset_mm: f64,
    pub depth_expr: String,
    pub offset_expr: String,
    pub symmetric: bool,
    pub mode: ExtrudeMode,
    pub target_parts: Vec<PartId>,
    pub merge_all: bool,
    /// The "Merge Scope" selection box has focus: viewport clicks on bodies toggle `target_parts`.
    pub picking_merge_scope: bool,
}

pub struct RevolveDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub sketch_id: FeatureId,
    pub selected_regions: Vec<RegionRef>,
    pub axis: RevolveAxis,
    pub angle_deg: f64,
    pub symmetric: bool,
    pub mode: ExtrudeMode,
    pub target_parts: Vec<PartId>,
    pub merge_all: bool,
    /// The "Merge Scope" selection box has focus: viewport clicks on bodies toggle `target_parts`.
    pub picking_merge_scope: bool,
}

pub struct PlaneDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub mode_index: usize, // 0 = Offset, 1 = Plane & Point, 2 = 3 Points, 3 = Line & Angle
    pub base: SketchPlaneRef,
    pub offset_mm: f64,
    pub offset_expr: String,
    pub tilt_u_deg: f64,
    pub tilt_v_deg: f64,
    pub picked_points_mm: Vec<[f64; 3]>,
    pub picked_line_mm: Option<([f64; 3], [f64; 3])>,
    pub angle_deg: f64,
}

pub struct FilletDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub selected_edges: Vec<EdgeRef>,
    pub radius_mm: f64,
}

pub struct ChamferDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub selected_edges: Vec<EdgeRef>,
    pub mode: ChamferMode,
    pub dist1_mm: f64,
    pub dist2_mm: f64,
    pub flip_direction: bool,
}

pub struct MirrorDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub target_parts: Vec<PartId>,
    pub mirror_plane: SketchPlaneRef,
    pub merge: bool,
    /// The "Target Bodies" selection box has focus: viewport clicks on bodies toggle `target_parts`.
    pub picking_merge_scope: bool,
}

pub struct BooleanDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub name: String,
    pub op: BooleanOp,
    pub targets: Vec<PartId>,
    pub tools: Vec<PartId>,
    pub keep_tools: bool,
}

#[derive(Clone, Debug)]
pub struct SweepDialogState {
    pub editing_feature_id: Option<FeatureId>,
    pub profile_sketch_id: Option<FeatureId>,
    pub selected_regions: Vec<RegionRef>,
    pub selected_faces: Vec<FaceRef>,
    pub path_sketch_id: Option<FeatureId>,
    pub path_curve_ids: Vec<u32>,
    pub path_edges: Vec<EdgeRef>,
    pub mode: ExtrudeMode,
    pub target_parts: Vec<PartId>,
    pub merge_all: bool,
    pub picking_slot: u8, // 0 = Profile, 1 = Path, 2 = Merge Scope
}

impl Default for SweepDialogState {
    fn default() -> Self {
        Self {
            editing_feature_id: None,
            profile_sketch_id: None,
            selected_regions: Vec::new(),
            selected_faces: Vec::new(),
            path_sketch_id: None,
            path_curve_ids: Vec::new(),
            path_edges: Vec::new(),
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
            picking_slot: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AssemblyPatternDialogState {
    pub is_circular: bool,
    pub instance_ids: Vec<u64>,
    pub dir_mm: [f64; 3],
    pub axis_origin_mm: [f64; 3],
    pub axis_dir: [f64; 3],
    pub count: u32,
    pub spacing_mm: f64,
    pub angle_deg: f64,
    pub count_2: u32,
    pub spacing_2_mm: f64,
    pub dir_2_mm: [f64; 3],
    pub picking_axis: bool,
}

impl Default for AssemblyPatternDialogState {
    fn default() -> Self {
        Self {
            is_circular: false,
            instance_ids: Vec::new(),
            dir_mm: [1.0, 0.0, 0.0],
            axis_origin_mm: [0.0, 0.0, 0.0],
            axis_dir: [0.0, 0.0, 1.0],
            count: 3,
            spacing_mm: 35.0,
            angle_deg: 360.0,
            count_2: 1,
            spacing_2_mm: 35.0,
            dir_2_mm: [0.0, 1.0, 0.0],
            picking_axis: false,
        }
    }
}

pub use inventia_protocol::features::CustomScriptManifest;

pub struct ClientUiState {
    pub connected: bool,
    pub status_banner: String,
    pub snapshot: DocumentSnapshot,
    pub geometry_dirty: bool,
    pub overlay_dirty: bool,
    /// Global "Planes" view toggle (per-datum visibility lives in `snapshot.datum_display`).
    pub show_datums: bool,
    /// Selected default datums (planes / origin / axes), tree or viewport. Same click rule as
    /// every other key (`click_datum`); plane datums are mirrored into `selected_datum` for
    /// sketch / plane tools.
    pub selected_datums: Vec<crate::selection::DatumKey>,
    /// Inline rename of a datum (tree double-click / F2 / context menu).
    pub rename_datum_dialog: Option<(inventia_protocol::DatumKind, String)>,
    /// Plane corner-handle hover / resize drag (see `plane_resize`).
    pub plane_resize: crate::plane_resize::PlaneResizeState,
    pub selected_datum: Option<DatumPlane>,
    pub hovered_datum: Option<DatumPlane>,
    /// Selected faces, typed by owner (instance / part). Last = primary.
    pub selected_faces: Vec<crate::selection::FaceKey>,
    pub hovered_face_id: Option<FaceId>,
    /// Part Studio part owning `hovered_face_id` (assemblies use `hovered_instance_id`).
    pub hovered_face_part_id: Option<PartId>,
    pub selected_custom_plane: Option<FeatureId>,
    pub hovered_custom_plane: Option<FeatureId>,
    pub hovered_edge: Option<EdgeRef>,
    /// Selected edges, typed by owner (instance / part).
    pub selected_edges: Vec<crate::selection::EdgeKey>,
    pub hovered_region: Option<RegionRef>,
    pub selected_regions: Vec<RegionRef>,
    pub selected_part_id: Option<PartId>,
    pub active_sketch: Option<ActiveSketchSession>,
    // Tool search and variables panel
    pub tool_search_query: String,
    /// The tool search list is showing (it stays closed after a click elsewhere).
    pub tool_search_open: bool,
    pub show_variables_panel: bool,
    /// Variables panel / configuration editors state (column widths, inline edits, popups).
    pub variables_ui: crate::variables_panel::VariablesUiState,
    #[allow(dead_code)]
    pub editing_dim_id: Option<u32>,
    #[allow(dead_code)]
    pub editing_dim_text: String,

    // Dialogs
    pub extrude_dialog: Option<ExtrudeDialogState>,
    pub revolve_dialog: Option<RevolveDialogState>,
    pub plane_dialog: Option<PlaneDialogState>,
    pub fillet_dialog: Option<FilletDialogState>,
    pub chamfer_dialog: Option<ChamferDialogState>,
    pub mirror_dialog: Option<MirrorDialogState>,
    pub boolean_dialog: Option<BooleanDialogState>,
    /// Hole, loft, surface, sheet metal or frame being made or edited.
    pub modelling_dialog: Option<crate::modelling_dialog::ModellingDialog>,
    pub cut_list_open: bool,
    pub derived_dialog: Option<DerivedDialogState>,
    pub insert_part_dialog: Option<InsertPartDialogState>,
    pub assembly_mate_dialog: Option<AssemblyMateDialogState>,
    /// Live preview of the mate being defined in the mate dialog.
    pub mate_preview: Option<MatePreview>,
    /// Mate reference under the cursor at the last LMB press while the mate dialog is open. It
    /// fills the dialog on a release without motion; a drag moves the instance instead.
    pub pending_mate_pick: Option<(u64, inventia_math::MateFrame)>,
    pub section_view: SectionViewConfig,
    pub section_dialog_open: bool,
    pub section_ref_label: String,
    /// Section view of the other tabs of this document (the active tab's lives in
    /// `section_view`); swapped on tab switch, cleared on document switch.
    pub section_by_tab: HashMap<StudioTabId, (SectionViewConfig, String)>,
    pub dragging_section_arrow: Option<(f32, [f64; 3], [f64; 3])>,
    pub selected_plane_id: Option<u64>,
    pub show_mate_references: bool,

    // Measure tool
    pub measure_open: bool,
    pub measure_items: Vec<MeasureEntity>,
    pub measure_line_mm: Option<([f32; 3], [f32; 3])>,

    // 3D Vertex hover & selection
    pub hovered_vertex_mm: Option<[f32; 3]>,
    pub selected_vertices_mm: Vec<[f32; 3]>,
    /// Assembly: the instance owning each vertex picked in the viewport (world position). Only
    /// entries whose position is still in `selected_vertices_mm` count.
    pub selected_vertex_owners: Vec<(u64, [f32; 3])>,

    pub pending_color_edit: Option<(PartId, [f32; 4])>,

    // Feature tree dragging, rollback & context menus
    #[allow(dead_code)]
    pub dragging_feature_id: Option<FeatureId>,
    #[allow(dead_code)]
    pub dragging_rollback_bar: bool,
    pub context_menu: Option<ContextMenuState>,
    pub rename_feature_dialog: Option<(FeatureId, String)>,
    pub rename_part_dialog: Option<(PartId, String)>,
    pub create_folder_dialog: Option<(String, String)>,

    // Assembly state
    pub selected_instance_id: Option<u64>,
    pub hovered_instance_id: Option<u64>,
    pub hovered_gizmo_axis: Option<u8>,
    pub gizmo_drag: Option<GizmoDragState>,
    pub active_direct_instance_drag: Option<DirectInstanceDragState>,
    pub hovered_mate_reference: Option<(u64, inventia_math::MateFrame)>,

    // Active sketch extra controls
    pub sketch_changing_plane: bool,
    pub sketch_construction_mode: bool,
    pub sketch_selected_constraints: Vec<usize>,
    pub sketch_hovered_constraint: Option<usize>,
    pub sketch_offset_distance_mm: f64,
    pub sketch_offset_flipped: bool,
    pub sketch_undo_stack: Vec<SketchData>,
    pub sketch_redo_stack: Vec<SketchData>,

    // Tab caching & project file
    pub cached_saved_tabs: HashMap<StudioTabId, SavedStudioTab>,
    /// View-only (read-only document) display overrides: never sent, reset on reopen.
    pub local_view: crate::view_only::LocalView,
    /// Drawing tabs: selected view, "Add view" form, sheet zoom / pan, export picker.
    pub drawing_tab: crate::drawing_tab::DrawingTabState,
    /// Simulation tabs: fixture / load editor, result display options, overlay cache.
    pub simulation_tab: crate::simulation_tab::SimulationTabState,
    pub rename_tab_dialog: Option<(StudioTabId, String)>,

    // Keyboard modifier and selection state
    pub ctrl_held: bool,
    pub shift_held: bool,
    pub selected_part_ids: Vec<PartId>,
    pub selected_instance_ids: Vec<u64>,
    pub gizmo_pivot_override_local: Option<(u64, [f64; 3])>,
    pub candidate_mate_points: Vec<[f32; 3]>,
    pub locked_mate_face: Option<(u64, u32)>,
    pub creating_mate_reference_part_studio: bool,
    /// Local offsets of the Part Studio mate reference being created (see `MateReferenceDef`).
    pub new_mc_offset_mm: [f64; 3],
    pub new_mc_rotation_deg: [f64; 3],
    pub new_mc_flip_z: bool,
    /// Parent part of the Part Studio mate reference being created (the parent-part box).
    pub new_mc_part_id: Option<PartId>,
    /// The dialog's parent-part box has focus: a viewport click on a part sets the parent
    /// (`select_new_mate_reference_parent`) instead of locking a frame.
    pub new_mc_picking_parent: bool,
    /// `(part_id, frame)` locked by a viewport click while creating a Part Studio mate reference.
    pub new_mc_locked: Option<(PartId, inventia_math::MateFrame)>,
    /// The locked pick is the Part Studio origin: the reference stays fixed in the part's
    /// coordinates, and choosing another parent part keeps it.
    pub new_mc_on_origin: bool,
    /// The mate reference being edited (`None` = a new one is being created).
    pub new_mc_editing: Option<inventia_protocol::MateReferenceDef>,
    pub new_mc_name: String,
    pub creating_mate_reference: bool,
    /// Viewport context menu position in egui logical points (not physical pixels).
    pub viewport_context_menu_pos: Option<[f32; 2]>,
    /// The sketch the viewport menu was opened on.
    pub context_menu_sketch: Option<FeatureId>,
    /// egui points per physical pixel of the window (DPI scale), set by the shell; converts
    /// physical cursor positions to egui points.
    pub pixels_per_point: f32,
    /// The visible 3D viewport in egui points: the central rect left by the top bar, status
    /// bar and side panels (set by `draw_ui` every frame; `None` before the first frame).
    pub viewport_rect: Option<egui::Rect>,
    /// The "AI chat" panel.
    #[cfg(not(target_arch = "wasm32"))]
    pub assistant: crate::assistant_panel::AssistantState,
    /// World bounds of what the renderer draws (`CadViewportRenderer::scene_bounds`, set by
    /// `main.rs` every frame): the Fit fallback when the snapshot has no bounds.
    pub renderer_scene_bounds: Option<inventia_math::Aabb3>,
    /// Open list of everything under the cursor; while open it owns the hover.
    pub hover_list: Option<crate::hover_list::HoverListState>,
    /// A left press went to the viewport (`handle_viewport_left_down_ray`) and its release
    /// (`handle_viewport_left_up`) is still due. A release whose press egui took (a popup row,
    /// a panel) finishes nothing.
    pub viewport_left_pressed: bool,
    pub right_mouse_down_pos: Option<[f32; 2]>,
    pub right_mouse_dragged: bool,
    pub isolated_part_id: Option<PartId>,
    pub isolated_instance_id: Option<u64>,
    pub pre_isolate_transparent_parts: Vec<(PartId, bool)>,
    pub copied_instances: Vec<AssemblyInstance>,
    pub revolve_picking_axis: bool,
    pub boolean_picking_slot: u8,
    pub editing_sweep: Option<SweepDialogState>,
    pub assembly_pattern_dialog: Option<AssemblyPatternDialogState>,
    /// Open Replicate dialog (seed + typed target faces; see `replicate`).
    pub assembly_replicate_dialog: Option<crate::replicate::ReplicateDialogState>,
    /// Last `ReplicateReport` from the node, shown until dismissed.
    pub replicate_report: Option<crate::replicate::ReplicateReportView>,
    pub config_popup_instance_id: Option<u64>,
    /// Parts the open Change Material popup applies to (the whole selection it was opened on).
    pub material_popup_part_ids: Vec<PartId>,
    /// Open Change Appearance popup (colour + transparency for every part it lists).
    pub appearance_popup: Option<crate::selection_actions::AppearancePopup>,
    pub mass_props_open: bool,

    // Tab cameras & Version control & custom scripts
    pub tab_cameras: std::collections::HashMap<StudioTabId, inventia_render::OrbitCamera>,
    pub selecting_sketch_plane: bool,
    pub show_all_sketch_constraints: bool,
    pub hovered_sketch_curve_3d: Option<(FeatureId, u32)>,
    pub selected_sketch_curves_3d: Vec<(FeatureId, u32)>,
    /// Custom script feature dialog (`feature_dialogs::open_custom_script_dialog`).
    pub custom_script_dialog: Option<crate::feature_dialogs::CustomScriptDialogState>,
    /// Python script editor window (`inspector_panels::draw_custom_script_editor`); `None` = closed.
    pub custom_script_editor: Option<crate::inspector_panels::CustomScriptEditorState>,
    /// Custom Script feature shown in the "Review script" window (`draw_script_review`).
    pub script_review: Option<FeatureId>,
    pub editing_script_manifest: Option<CustomScriptManifest>,
    /// Collaboration / document-management state (remotes, teams, documents, VC, toasts).
    pub cloud: crate::collab::CloudState,

    // Cross-file contract fields
    pub hovered_edge_instance_id: Option<u64>,
    pub plane_picking_base: bool,
    pub split_viewport_enabled: bool,
    pub secondary_camera: inventia_render::OrbitCamera,
    pub comments_panel_open: bool,
    pub new_comment_text: String,
    pub last_m_press_instant: Option<web_time::Instant>,
    pub current_camera: inventia_render::OrbitCamera,
    pub camera_override_pending: Option<inventia_render::OrbitCamera>,
    pub history_cameras: std::collections::HashMap<u64, (StudioTabId, inventia_render::OrbitCamera)>,
    pub movement_relation_dialog: Option<(u8, u64, u64, f64, bool)>,
    /// Focused mate slot of the movement relation dialog (0 = Mate 1, 1 = Mate 2): the next
    /// mate clicked in the tree fills it, then focus moves to the other slot.
    pub movement_relation_slot: u8,
    /// Mates whose two connector frames are drawn in the viewport (client-only view state;
    /// the tree's Show / Hide toggle).
    pub shown_mate_ids: Vec<u64>,
    pub last_selected_part_anchor: Option<PartId>,
    pub last_selected_instance_anchor: Option<u64>,

    // Live collaboration and spectating
    pub connected_peers: Vec<inventia_protocol::ConnectedPeerInfo>,
    pub spectator_count_for_you: u32,
    /// A long computation on the open document, as the server last reported it.
    pub work: Option<inventia_protocol::WorkProgress>,
    pub spectating_client_id: Option<u64>,
    /// The user's own materials, as the node keeps them.
    pub own_materials: Vec<inventia_protocol::PartMaterial>,
    pub material_editor: Option<crate::materials::MaterialEditor>,
    /// Our own entry in `connected_peers`.
    pub my_client_id: u64,
    pub spectated_cursor_world_mm: Option<[f64; 3]>,
    pub live_peers_popup_open: bool,
    pub status_message: String,

    // Viewport interaction (box select, orbit pivot, assembly drag sync, tree multi-select).
    /// Pending / active rectangle selection (see `box_select`).
    pub box_select: Option<crate::box_select::BoxSelectState>,
    /// Orbit-about-cursor pivot (see `view_nav`).
    pub orbit_nav: crate::view_nav::OrbitNavState,
    /// Client side of `DragAssemblyInstances` (see `assembly_drag`).
    pub assembly_drag: crate::assembly_drag::AssemblyDragSync,
    /// Features selected in the tree (multi-select; Delete acts on all of them).
    pub selected_feature_ids: Vec<FeatureId>,
    /// Assembly mates selected in the tree.
    pub selected_mate_ids: Vec<u64>,
    /// Tree folders selected in the tree (Delete removes the folder, not its items).
    pub selected_folder_ids: Vec<u64>,
    /// Mate references selected in the tree.
    pub selected_connector_ids: Vec<u64>,
    /// Sketch grid snap (mm) chosen in the sketch inspector; `None` = off. Applies to every
    /// sketch session started afterwards, not just the current one.
    pub sketch_grid_snap_mm: Option<f64>,
    /// A feature dialog closed without telling the node: clear the server preview next frame
    /// (see `reconcile_feature_preview`).
    pub preview_clear_pending: bool,
    /// Feature last plain-clicked in the Part Studio tree (a double-click needs the same row twice).
    pub last_feature_click: Option<FeatureId>,
    /// A sketch on a face, just finished with "Extrude...": its shapes are picked once the node
    /// has worked them out, because only the node knows the outline of the face.
    pub awaited_shapes: Option<SketchData>,
}

pub type UiState = ClientUiState;

fn default_section_view() -> (SectionViewConfig, String) {
    (SectionViewConfig { enabled: false, normal: Vec3::Z, offset_mm: 0.0 }, "Top Plane (XY)".to_string())
}

impl Default for ClientUiState {
    fn default() -> Self {
        Self::new("127.0.0.1:9099")
    }
}

/// Whether the outline of the face a sketch lies on belongs to its shapes.
fn takes_over_the_face(sketch: &SketchData) -> bool {
    sketch.imprint_face() && matches!(sketch.plane, SketchPlaneRef::PlanarFace { .. })
}

/// The regions of `sketch` that do not lie in a hole of another one. On a face only the shapes
/// that were drawn count: the rest of the face is there to be clicked, never picked by itself.
fn outer_regions(sketch: &SketchData) -> Vec<RegionRef> {
    let on_face = takes_over_the_face(sketch) && !sketch.curves.is_empty();
    let regions: Vec<_> = sketch.regions.iter().filter(|r| !on_face || is_drawn(sketch, r)).collect();
    let in_a_hole = |r: &&inventia_math::SketchRegion| {
        r.outer_ccw.first().is_some_and(|_| {
            let mid = r.outer_ccw.iter().copied().sum::<inventia_math::DVec2>() / r.outer_ccw.len() as f64;
            regions.iter().any(|o| o.index != r.index && o.holes_ccw.iter().any(|h| inventia_math::point_in_polygon(mid, h)))
        })
    };
    let kept = regions.iter().filter(|r| !in_a_hole(r));
    kept.map(|r| RegionRef { sketch_id: sketch.id, region_index: r.index, pin: Default::default() }).collect()
}

/// Whether the outline of `r` was drawn in the sketch, rather than taken over from the face the
/// sketch lies on.
fn is_drawn(sketch: &SketchData, r: &inventia_math::SketchRegion) -> bool {
    let lines: Vec<Vec<inventia_math::DVec2>> = sketch
        .curves
        .iter()
        .filter(|c| !sketch.construction_curves.contains(&c.id()))
        .map(|c| c.sample_polyline(&sketch.points, 256))
        .collect();
    let size = r.area_mm2.abs().sqrt();
    let near = |p: inventia_math::DVec2| {
        lines.iter().flat_map(|l| l.windows(2)).any(|w| {
            let d = w[1] - w[0];
            let t = ((p - w[0]).dot(d) / d.length_squared().max(1e-18)).clamp(0.0, 1.0);
            (w[0] + d * t - p).length() < 1e-3 * size.max(1e-3)
        })
    };
    // The middles of the sides: a corner alone may touch a drawn line.
    let n = r.outer_ccw.len();
    n > 0 && (0..n).all(|i| near(r.outer_ccw[i])) && (n > 8 || (0..n).all(|i| near((r.outer_ccw[i] + r.outer_ccw[(i + 1) % n]) * 0.5)))
}

impl ClientUiState {
    pub fn new(server_addr: &str) -> Self {
        Self {
            connected: false,
            status_banner: format!("Connecting to {server_addr}..."),
            snapshot: DocumentSnapshot::default(),
            geometry_dirty: true,
            overlay_dirty: true,
            show_datums: true,
            selected_datums: Vec::new(),
            rename_datum_dialog: None,
            plane_resize: Default::default(),
            selected_datum: None,
            hovered_datum: None,
            selected_faces: Vec::new(),
            hovered_face_id: None,
            hovered_face_part_id: None,
            selected_custom_plane: None,
            hovered_custom_plane: None,
            hovered_edge: None,
            selected_edges: Vec::new(),
            hovered_region: None,
            selected_regions: Vec::new(),
            selected_part_id: None,
            tool_search_query: String::new(),
            tool_search_open: false,
            show_variables_panel: false,
            variables_ui: Default::default(),
            editing_dim_id: None,
            editing_dim_text: String::new(),
            active_sketch: None,
            extrude_dialog: None,
            revolve_dialog: None,
            plane_dialog: None,
            fillet_dialog: None,
            chamfer_dialog: None,
            mirror_dialog: None,
            boolean_dialog: None,
            modelling_dialog: None,
            cut_list_open: false,
            derived_dialog: None,
            insert_part_dialog: None,
            assembly_mate_dialog: None,
            mate_preview: None,
            pending_mate_pick: None,
            section_view: SectionViewConfig {
                enabled: false,
                normal: Vec3::Z,
                offset_mm: 0.0,
            },
            section_dialog_open: false,
            section_ref_label: "Top Plane (XY)".to_string(),
            section_by_tab: HashMap::new(),
            dragging_section_arrow: None,
            selected_plane_id: None,
            show_mate_references: true,

            measure_open: false,
            measure_items: Vec::new(),
            measure_line_mm: None,

            hovered_vertex_mm: None,
            selected_vertices_mm: Vec::new(),
            selected_vertex_owners: Vec::new(),

            pending_color_edit: None,
            dragging_feature_id: None,
            dragging_rollback_bar: false,
            context_menu: None,
            rename_feature_dialog: None,
            rename_part_dialog: None,
            create_folder_dialog: None,

            selected_instance_id: None,
            hovered_instance_id: None,
            hovered_gizmo_axis: None,
            gizmo_drag: None,
            active_direct_instance_drag: None,
            hovered_mate_reference: None,

            sketch_changing_plane: false,
            sketch_construction_mode: false,
            sketch_selected_constraints: Vec::new(),
            sketch_hovered_constraint: None,
            sketch_offset_distance_mm: 5.0,
            sketch_offset_flipped: false,
            sketch_undo_stack: Vec::new(),
            sketch_redo_stack: Vec::new(),

            cached_saved_tabs: HashMap::new(),
            local_view: Default::default(),
            drawing_tab: Default::default(),
            simulation_tab: Default::default(),
            rename_tab_dialog: None,

            ctrl_held: false,
            shift_held: false,
            selected_part_ids: Vec::new(),
            selected_instance_ids: Vec::new(),
            gizmo_pivot_override_local: None,
            candidate_mate_points: Vec::new(),
            locked_mate_face: None,
            creating_mate_reference_part_studio: false,
            new_mc_offset_mm: [0.0; 3],
            new_mc_rotation_deg: [0.0; 3],
            new_mc_flip_z: false,
            new_mc_part_id: None,
            new_mc_picking_parent: false,
            new_mc_on_origin: false,
            new_mc_editing: None,
            new_mc_name: String::new(),
            new_mc_locked: None,
            creating_mate_reference: false,
            viewport_context_menu_pos: None,
            context_menu_sketch: None,
            pixels_per_point: 1.0,
            viewport_rect: None,
            #[cfg(not(target_arch = "wasm32"))]
            assistant: crate::assistant_panel::AssistantState::new(server_addr),
            renderer_scene_bounds: None,
            hover_list: None,
            viewport_left_pressed: false,
            right_mouse_down_pos: None,
            right_mouse_dragged: false,
            isolated_part_id: None,
            isolated_instance_id: None,
            pre_isolate_transparent_parts: Vec::new(),
            copied_instances: Vec::new(),
            revolve_picking_axis: false,
            boolean_picking_slot: 0,
            editing_sweep: None,
            assembly_pattern_dialog: None,
            assembly_replicate_dialog: None,
            replicate_report: None,
            config_popup_instance_id: None,
            material_popup_part_ids: Vec::new(),
            appearance_popup: None,
            mass_props_open: false,

            tab_cameras: HashMap::new(),
            selecting_sketch_plane: false,
            show_all_sketch_constraints: false,
            hovered_sketch_curve_3d: None,
            selected_sketch_curves_3d: Vec::new(),
            custom_script_dialog: None,
            custom_script_editor: None,
            editing_script_manifest: None,
            script_review: None,
            cloud: crate::collab::CloudState::new(),

            hovered_edge_instance_id: None,
            plane_picking_base: false,
            split_viewport_enabled: false,
            secondary_camera: OrbitCamera::default(),
            comments_panel_open: false,
            new_comment_text: String::new(),
            last_m_press_instant: None,
            current_camera: OrbitCamera::default(),
            camera_override_pending: None,
            history_cameras: HashMap::new(),
            movement_relation_dialog: None,
            movement_relation_slot: 0,
            shown_mate_ids: Vec::new(),
            last_selected_part_anchor: None,
            last_selected_instance_anchor: None,
            connected_peers: Vec::new(),
            spectator_count_for_you: 0,
            work: None,
            spectating_client_id: None,
            own_materials: Vec::new(),
            material_editor: None,
            my_client_id: 0,
            spectated_cursor_world_mm: None,
            live_peers_popup_open: false,
            status_message: String::new(),
            box_select: None,
            orbit_nav: Default::default(),
            assembly_drag: Default::default(),
            selected_feature_ids: Vec::new(),
            selected_mate_ids: Vec::new(),
            selected_folder_ids: Vec::new(),
            selected_connector_ids: Vec::new(),
            sketch_grid_snap_mm: Some(1.0),
            preview_clear_pending: false,
            last_feature_click: None,
            awaited_shapes: None,
        }
    }

    /// Workspace is read-only: viewing a version / history entry, or no EDIT permission.
    /// Primary (last clicked) selected face.
    pub fn primary_face(&self) -> Option<crate::selection::FaceKey> {
        self.selected_faces.last().copied()
    }

    /// Owner-local id of the primary selected face.
    pub fn primary_face_id(&self) -> Option<FaceId> {
        self.primary_face().map(|f| f.face_id)
    }

    /// Part that owns the primary selected face (an instance's source part in assemblies).
    pub fn primary_face_part_id(&self) -> Option<PartId> {
        self.primary_face().and_then(|f| self.owner_part(f.owner).map(|p| p.part_id))
    }

    /// Part body shown by a face / edge owner, in owner-local coordinates.
    pub fn owner_part(&self, owner: crate::selection::GeomOwner) -> Option<&inventia_protocol::PartBody> {
        match owner {
            crate::selection::GeomOwner::Part(pid) => self.snapshot.parts.iter().find(|p| p.part_id == pid),
            crate::selection::GeomOwner::Instance(id) => {
                let inst = self.snapshot.assembly_instances.iter().find(|i| i.instance_id == id)?;
                crate::measure::instance_part(self, inst)
            }
        }
    }

    /// World transform of a face / edge owner (identity for Part Studio parts).
    pub fn owner_matrix(&self, owner: crate::selection::GeomOwner) -> Option<inventia_math::DMat4> {
        match owner {
            crate::selection::GeomOwner::Part(_) => Some(inventia_math::DMat4::IDENTITY),
            crate::selection::GeomOwner::Instance(id) => {
                let inst = self.snapshot.assembly_instances.iter().find(|i| i.instance_id == id)?;
                Some(crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg))
            }
        }
    }

    /// Face key for a face picked on the current studio: `owner_instance` in assemblies, the
    /// part in Part Studios.
    pub fn face_key(&self, owner_instance: Option<u64>, part_id: PartId, face_id: FaceId) -> crate::selection::FaceKey {
        match owner_instance {
            Some(id) if self.snapshot.is_assembly => crate::selection::FaceKey::instance(id, face_id),
            _ => crate::selection::FaceKey::part(part_id, face_id),
        }
    }

    /// Opens the Replicate dialog seeded from the current selection.
    pub fn open_replicate_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        self.assembly_replicate_dialog = Some(crate::replicate::ReplicateDialogState::from_selection(self));
        self.overlay_dirty = true;
    }

    /// Clears the datum selection (default planes / origin / axes) and its plane mirror.
    pub fn clear_datum_selection(&mut self) {
        self.selected_datums.clear();
        self.selected_datum = None;
    }

    /// Clears every selection kind except datums (a plain datum click replaces these).
    fn clear_non_datum_selection(&mut self) {
        self.selected_faces.clear();
        self.selected_edges.clear();
        self.selected_vertices_mm.clear();
        self.selected_instance_ids.clear();
        self.selected_instance_id = None;
        self.selected_part_ids.clear();
        self.selected_part_id = None;
        self.selected_custom_plane = None;
        self.selected_plane_id = None;
        self.selected_sketch_curves_3d.clear();
        self.selected_feature_ids.clear();
        self.selected_mate_ids.clear();
        self.selected_folder_ids.clear();
        self.selected_connector_ids.clear();
    }

    /// Click on a datum (tree row or viewport plane), same rule as every other key: a plain
    /// click replaces the WHOLE selection, Ctrl / Shift toggles the datum. Plane datums are
    /// mirrored into `selected_datum` (sketch / plane tools).
    pub fn click_datum(&mut self, kind: crate::selection::DatumKey, mode: crate::selection::ClickMode) {
        if mode == crate::selection::ClickMode::Replace {
            self.clear_non_datum_selection();
        }
        crate::selection::click(&mut self.selected_datums, kind, mode);
        self.selected_datum = self.selected_datums.iter().rev().find_map(|k| k.plane());
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Closes the Part Studio mate reference dialog and forgets everything entered in it.
    pub fn close_mate_reference_dialog(&mut self) {
        self.creating_mate_reference_part_studio = false;
        self.new_mc_offset_mm = [0.0; 3];
        self.new_mc_rotation_deg = [0.0; 3];
        self.new_mc_flip_z = false;
        self.new_mc_part_id = None;
        self.new_mc_picking_parent = false;
        self.new_mc_locked = None;
        self.new_mc_on_origin = false;
        self.new_mc_editing = None;
        self.new_mc_name.clear();
        self.locked_mate_face = None;
        self.overlay_dirty = true;
    }

    /// Opens the mate reference dialog on an existing reference of this Part Studio.
    pub fn open_edit_mate_reference(&mut self, mc: &inventia_protocol::MateReferenceDef) {
        if self.snapshot.is_assembly || self.refuse_edit() {
            return;
        }
        self.close_all_feature_dialogs_only();
        self.creating_mate_reference_part_studio = true;
        self.new_mc_offset_mm = mc.offset_mm;
        self.new_mc_rotation_deg = mc.rotation_deg;
        self.new_mc_flip_z = mc.flip_z;
        self.new_mc_part_id = Some(mc.part_id);
        self.new_mc_locked = Some((mc.part_id, mc.frame));
        self.new_mc_on_origin = mc.anchor.as_ref().is_some_and(|a| a.kind == inventia_math::assembly_solver::MateAnchorKind::PartFrame);
        self.new_mc_name = mc.name.clone();
        self.new_mc_editing = Some(mc.clone());
    }

    /// Click on a mate reference tree row: a plain click replaces the WHOLE selection, Ctrl /
    /// Shift toggles the connector. Delete then removes it (`delete_selection_request`).
    pub fn click_connector(&mut self, id: u64, mode: crate::selection::ClickMode) {
        if mode == crate::selection::ClickMode::Replace {
            self.clear_non_datum_selection();
            self.clear_datum_selection();
        }
        crate::selection::click(&mut self.selected_connector_ids, id, mode);
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Reconciles the datum selection with `selected_datum` (which some tools set or clear
    /// directly): a plane set elsewhere replaces the datum selection, a cleared plane drops the
    /// plane datums, and the mirror always shows the last selected plane datum.
    pub fn sync_datum_selection(&mut self) {
        use inventia_protocol::DatumKind;
        match self.selected_datum.map(DatumKind::from_plane) {
            None => self.selected_datums.retain(|k| k.plane().is_none()),
            Some(k) if !self.selected_datums.contains(&k) => self.selected_datums = vec![k],
            Some(_) => {}
        }
        self.selected_datum = self.selected_datums.iter().rev().find_map(|k| k.plane());
    }

    /// Drops every selection / hover / measure reference to an entity that no longer exists in
    /// the snapshot (deleted instance, part, feature, mate). Must run after each snapshot.
    /// Default datums always exist: their selection is kept, only its plane mirror reconciled.
    pub fn prune_stale_selection(&mut self) {
        self.sync_datum_selection();
        if let Some(mut dlg) = self.assembly_replicate_dialog.take()
            && self.snapshot.is_assembly
        {
            dlg.prune(self);
            self.assembly_replicate_dialog = Some(dlg);
        }
        use crate::selection::GeomOwner;
        // Connectors the tab shows (an Assembly also those of its instances' parts).
        let connector_ids: Vec<u64> =
            crate::connector_tree::manual_connectors(self, self.snapshot.is_assembly).into_iter().map(|(_, mc)| mc.id).collect();
        let snap = &self.snapshot;
        let inst_ok = |id: u64| snap.assembly_instances.iter().any(|i| i.instance_id == id);
        let part_ok = |id: PartId| snap.parts.iter().any(|p| p.part_id == id);
        let owner_ok = |o: GeomOwner| match o {
            GeomOwner::Instance(id) => snap.is_assembly && inst_ok(id),
            GeomOwner::Part(id) => !snap.is_assembly && part_ok(id),
        };
        let before = (
            self.selected_faces.len(),
            self.selected_edges.len(),
            self.selected_instance_ids.len(),
            self.selected_part_ids.len(),
            self.measure_items.len(),
        );
        self.selected_faces.retain(|f| owner_ok(f.owner));
        self.selected_edges.retain(|e| owner_ok(e.owner));
        self.selected_instance_ids.retain(|&id| inst_ok(id));
        self.selected_vertex_owners.retain(|&(id, _)| snap.is_assembly && inst_ok(id));
        self.selected_part_ids.retain(|&id| !snap.is_assembly && part_ok(id));
        self.selected_feature_ids.retain(|&id| snap.features.iter().any(|f| f.id() == id));
        self.selected_mate_ids.retain(|&id| snap.assembly_mates.iter().any(|m| m.id == id));
        self.shown_mate_ids.retain(|&id| snap.assembly_mates.iter().any(|m| m.id == id));
        self.selected_folder_ids.retain(|&id| snap.folders.iter().any(|f| f.id == id));
        self.selected_connector_ids.retain(|id| connector_ids.contains(id));
        self.measure_items.retain(|m| match m {
            MeasureEntity::Face(k) => owner_ok(k.owner),
            MeasureEntity::Edge(k, _) => owner_ok(k.owner),
            _ => true,
        });
        if self.selected_instance_id.is_some_and(|id| !inst_ok(id)) {
            self.selected_instance_id = self.selected_instance_ids.last().copied();
        }
        if self.selected_part_id.is_some_and(|id| snap.is_assembly || !part_ok(id)) {
            self.selected_part_id = self.selected_part_ids.last().copied();
        }
        for slot in [&mut self.hovered_instance_id, &mut self.hovered_edge_instance_id] {
            if slot.is_some_and(|id| !inst_ok(id)) {
                *slot = None;
            }
        }
        if self.hovered_instance_id.is_none() && snap.is_assembly {
            self.hovered_face_id = None;
        }
        if self.hovered_edge_instance_id.is_none() && snap.is_assembly {
            self.hovered_edge = None;
        }
        if self.gizmo_pivot_override_local.is_some_and(|(id, _)| !inst_ok(id)) {
            self.gizmo_pivot_override_local = None;
        }
        if self.config_popup_instance_id.is_some_and(|id| !inst_ok(id)) {
            self.config_popup_instance_id = None;
        }
        if before
            != (
                self.selected_faces.len(),
                self.selected_edges.len(),
                self.selected_instance_ids.len(),
                self.selected_part_ids.len(),
                self.measure_items.len(),
            )
        {
            self.geometry_dirty = true;
            self.overlay_dirty = true;
        }
    }

    /// Every assembly instance the current selection refers to: instances selected directly
    /// plus the owners of selected faces / edges / vertices. Drives highlight, drag set and Delete.
    pub fn selected_instance_set(&self) -> Vec<u64> {
        let mut out: Vec<u64> = self.selected_instance_ids.clone();
        out.extend(self.selected_faces.iter().filter_map(|f| f.owner.instance_id()));
        out.extend(self.selected_edges.iter().filter_map(|e| e.owner.instance_id()));
        if self.snapshot.is_assembly {
            out.extend(
                self.selected_vertex_owners
                    .iter()
                    .filter(|(_, v)| self.selected_vertices_mm.iter().any(|s| vertex_close(s, v)))
                    .map(|(id, _)| *id),
            );
        }
        crate::selection::dedup_in_order(&mut out);
        out
    }

    /// `true` if `target` itself is selected, or (for geometry) its instance is.
    pub fn click_target_selected(&self, target: crate::selection::ClickTarget) -> bool {
        self.selected_instance_set().contains(&target.instance_id())
    }

    /// Applies one click on assembly `target` (the single selection rule shared by every
    /// pick path: plain click replaces, Ctrl / Shift toggles).
    pub fn apply_assembly_click(&mut self, target: crate::selection::ClickTarget, mode: crate::selection::ClickMode) {
        use crate::selection::{ClickMode, ClickTarget, click};
        if mode == ClickMode::Replace {
            self.selected_instance_ids.clear();
            self.selected_faces.clear();
            self.selected_edges.clear();
            self.selected_vertices_mm.clear();
            self.selected_vertex_owners.clear();
            self.selected_mate_ids.clear();
            self.selected_feature_ids.clear();
            self.clear_datum_selection();
        }
        match target {
            ClickTarget::Instance(id) => {
                click(&mut self.selected_instance_ids, id, mode);
            }
            ClickTarget::Face(k) => {
                click(&mut self.selected_faces, k, mode);
            }
            ClickTarget::Edge(k) => {
                click(&mut self.selected_edges, k, mode);
            }
            ClickTarget::Vertex(owner, v) => {
                if mode == ClickMode::Replace {
                    self.selected_vertex_owners.clear();
                }
                // Owners of vertices no longer selected are dropped first.
                let selected = std::mem::take(&mut self.selected_vertices_mm);
                self.selected_vertex_owners.retain(|(_, p)| selected.iter().any(|s| vertex_close(s, p)));
                self.selected_vertices_mm = selected;
                match self.selected_vertices_mm.iter().position(|a| vertex_close(a, &v)) {
                    Some(pos) if mode == ClickMode::Toggle => {
                        self.selected_vertices_mm.remove(pos);
                        self.selected_vertex_owners.retain(|(_, p)| !vertex_close(p, &v));
                    }
                    Some(_) => {}
                    None => {
                        self.selected_vertices_mm.push(v);
                        self.selected_vertex_owners.push((owner, v));
                    }
                }
            }
        }
        let set = self.selected_instance_set();
        self.selected_instance_id = if set.contains(&target.instance_id()) || matches!(target, ClickTarget::Vertex(..)) {
            Some(target.instance_id())
        } else {
            set.last().copied()
        };
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Active tab is about to change to `new_tab`: the section view is per tab.
    pub fn on_tab_switched(&mut self, new_tab: StudioTabId) {
        let old_tab = self.snapshot.active_tab_id;
        let current = (self.section_view, std::mem::take(&mut self.section_ref_label));
        if old_tab != 0 {
            self.section_by_tab.insert(old_tab, current);
        }
        let (view, label) = self.section_by_tab.remove(&new_tab).unwrap_or_else(default_section_view);
        self.section_view = view;
        self.section_ref_label = label;
        self.section_dialog_open = false;
        self.dragging_section_arrow = None;
        self.plane_resize = Default::default();
        // A fixture / load editor picks faces of its own study only.
        self.simulation_tab.editor = None;
        // The orbit pivot belongs to the tab's geometry; an empty assembly must not orbit
        // about a point left over from a Part Studio.
        self.orbit_nav.pivot = None;
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// A different document was opened: no section state survives, nor any view-only
    /// local display change.
    pub fn on_document_switched(&mut self) {
        self.local_view.clear();
        self.plane_resize = Default::default();
        self.shown_mate_ids.clear();
        self.orbit_nav.pivot = None;
        self.section_by_tab.clear();
        let (view, label) = default_section_view();
        self.section_view = view;
        self.section_ref_label = label;
        self.section_dialog_open = false;
        self.dragging_section_arrow = None;
    }

    /// Opens / closes the section tool. It turns ON only when exactly one face (or a plane)
    /// is selected, aligned to it; otherwise the dialog opens with the section off.
    pub fn toggle_section_tool(&mut self, camera: &OrbitCamera) {
        // The window was closed with the cut kept: the button takes the cut away.
        if !self.section_dialog_open && self.section_view.enabled {
            self.section_view.enabled = false;
            self.geometry_dirty = true;
            self.overlay_dirty = true;
            return;
        }
        self.section_dialog_open = !self.section_dialog_open;
        if !self.section_dialog_open {
            // Closing the tool turns the section off.
            self.section_view.enabled = false;
            self.dragging_section_arrow = None;
            self.geometry_dirty = true;
            self.overlay_dirty = true;
            return;
        }
        let one_face = self.selected_faces.len() == 1;
        let plane = self.selected_plane_id.is_some() || self.selected_custom_plane.is_some() || self.selected_datum.is_some();
        self.section_view.enabled = false;
        if one_face || plane {
            crate::viewport_input::apply_selection_to_section_view(self, camera);
        } else {
            // Nothing chosen: cut the model through its middle, so there is something to see.
            if (self.section_view.normal, self.section_view.offset_mm) == (Vec3::Z, 0.0) {
                let middle = self.snapshot.scene.bounds.or(self.renderer_scene_bounds).filter(|b| b.is_valid()).map_or(camera.target, |b| b.center());
                self.section_view.normal = Vec3::Y;
                self.section_view.offset_mm = middle.y;
                self.section_ref_label = "Front to back, through the middle".into();
            }
            self.section_view.enabled = true;
        }
        // Take away the half that hides the cut.
        if !one_face && self.section_view.normal.dot(camera.eye_position() - camera.target) < 0.0 {
            self.section_view.normal = -self.section_view.normal;
            self.section_view.offset_mm = -self.section_view.offset_mm;
        }
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Clears every selection, hover and measure item (tab / document switch).
    pub fn clear_all_selection(&mut self) {
        self.selected_datum = None;
        self.selected_datums.clear();
        self.rename_datum_dialog = None;
        self.plane_resize = Default::default();
        self.selected_custom_plane = None;
        self.selected_plane_id = None;
        self.selected_faces.clear();
        self.selected_edges.clear();
        self.selected_vertices_mm.clear();
        self.selected_regions.clear();
        self.selected_part_id = None;
        self.selected_part_ids.clear();
        self.selected_instance_id = None;
        self.selected_instance_ids.clear();
        self.selected_sketch_curves_3d.clear();
        self.selected_feature_ids.clear();
        self.selected_mate_ids.clear();
        self.selected_folder_ids.clear();
        self.selected_connector_ids.clear();
        self.hovered_face_id = None;
        self.hovered_edge = None;
        self.hovered_edge_instance_id = None;
        self.hovered_instance_id = None;
        self.hovered_vertex_mm = None;
        self.hovered_region = None;
        self.hovered_custom_plane = None;
        self.hovered_datum = None;
        self.hovered_gizmo_axis = None;
        self.hovered_mate_reference = None;
        self.gizmo_pivot_override_local = None;
        self.box_select = None;
        self.measure_items.clear();
        self.measure_line_mm = None;
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    pub fn is_read_only(&self) -> bool {
        self.snapshot.read_only || !self.cloud.doc_permissions().can_edit()
    }

    /// Every frame: mirrors [`Self::is_read_only`] into the RPC view-only gate and turns the
    /// requests it held back into client-local display overrides (hide / show / transparency);
    /// edits are dropped. Nothing a viewer does reaches the node.
    pub fn sync_view_only(&mut self, rpc: &RpcClientHandle) {
        let read_only = self.is_read_only();
        rpc.set_view_only(read_only);
        let held = rpc.take_diverted();
        let (mut display, mut dropped) = (false, false);
        for req in &held {
            if self.local_view.record(&self.snapshot, req) {
                display = true;
            } else {
                dropped = true;
            }
        }
        if display {
            self.reapply_local_view();
        }
        if dropped {
            self.status_banner = "View only: editing is disabled, nothing was sent".to_string();
        }
        if read_only && self.close_editing_ui() {
            // A sketch or feature dialog left open when the document turned read-only
            // (or opened by a path without its own guard) is closed before it can edit.
            self.status_banner = "View only: the sketch / feature editor was closed".to_string();
        }
        if !read_only && !self.local_view.is_empty() {
            // Edit rights arrived: the stored document is the truth again.
            self.local_view.clear();
            rpc.send(ClientRequest::GetSnapshot);
        }
    }

    /// `true` (with a status message) when the document is read-only, so the caller
    /// must not start editing (sketch, feature dialog, edit command). Every sketch / feature
    /// dialog entry point calls it first.
    pub fn refuse_edit(&mut self) -> bool {
        if !self.is_read_only() {
            return false;
        }
        self.status_banner = "View only: editing is disabled".to_string();
        true
    }

    /// A dialog or picker of the studio is open and owns the viewport clicks.
    pub fn has_open_dialog(&self) -> bool {
        self.selecting_sketch_plane
            || self.sketch_changing_plane
            || self.extrude_dialog.is_some()
            || self.revolve_dialog.is_some()
            || self.plane_dialog.is_some()
            || self.fillet_dialog.is_some()
            || self.chamfer_dialog.is_some()
            || self.mirror_dialog.is_some()
            || self.boolean_dialog.is_some()
            || self.modelling_dialog.is_some()
            || self.derived_dialog.is_some()
            || self.insert_part_dialog.is_some()
            || self.assembly_mate_dialog.is_some()
            || self.editing_sweep.is_some()
            || self.assembly_pattern_dialog.is_some()
            || self.assembly_replicate_dialog.is_some()
            || self.revolve_picking_axis
            || self.creating_mate_reference_part_studio
            || self.creating_mate_reference
            || self.rename_feature_dialog.is_some()
            || self.rename_part_dialog.is_some()
            || self.create_folder_dialog.is_some()
            || self.rename_datum_dialog.is_some()
            || self.rename_tab_dialog.is_some()
            || self.movement_relation_dialog.is_some()
    }

    /// Closes the sketch session and every editing dialog (not the context menus or the view
    /// tools). Returns `true` when anything was open. Used by [`Self::sync_view_only`].
    fn close_editing_ui(&mut self) -> bool {
        let open = self.active_sketch.is_some()
            || self.has_open_dialog();
        if !open {
            return false;
        }
        if self.has_active_feature_preview_dialog() {
            self.snapshot.preview_mesh = None;
            self.preview_clear_pending = true;
        }
        self.active_sketch = None;
        self.selecting_sketch_plane = false;
        self.sketch_changing_plane = false;
        self.extrude_dialog = None;
        self.revolve_dialog = None;
        self.plane_dialog = None;
        self.fillet_dialog = None;
        self.chamfer_dialog = None;
        self.mirror_dialog = None;
        self.boolean_dialog = None;
        self.modelling_dialog = None;
        self.derived_dialog = None;
        self.insert_part_dialog = None;
        self.assembly_mate_dialog = None;
        self.editing_sweep = None;
        self.assembly_pattern_dialog = None;
        self.assembly_replicate_dialog = None;
        self.revolve_picking_axis = false;
        self.close_mate_reference_dialog();
        self.creating_mate_reference = false;
        self.rename_feature_dialog = None;
        self.rename_part_dialog = None;
        self.create_folder_dialog = None;
        self.rename_datum_dialog = None;
        self.rename_tab_dialog = None;
        self.movement_relation_dialog = None;
        self.geometry_dirty = true;
        self.overlay_dirty = true;
        true
    }

    /// Re-applies the view-only overrides after the snapshot changed (server update).
    pub fn reapply_local_view(&mut self) {
        if self.local_view.is_empty() {
            return;
        }
        self.local_view.apply(&mut self.snapshot);
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Effective permissions on the open document (ALL in legacy single-document mode).
    pub fn doc_permissions(&self) -> inventia_protocol::cloud::Permissions {
        self.cloud.doc_permissions()
    }

    #[inline]
    pub fn is_assembly_mode(&self) -> bool {
        self.snapshot.is_assembly
    }

    /// Datum plane card shown (global "Planes" toggle and the tab's per-datum visibility).
    #[inline]
    pub fn is_datum_visible(&self, datum: DatumPlane) -> bool {
        self.show_datums && self.datum_shown(inventia_protocol::DatumKind::from_plane(datum))
    }

    /// Per-tab visibility of a datum (plane / origin / axis).
    pub fn datum_shown(&self, kind: inventia_protocol::DatumKind) -> bool {
        inventia_protocol::datum::datum_visible(&self.snapshot.datum_display, kind)
    }

    /// Display name of a datum in the active tab (custom or default).
    pub fn datum_name(&self, kind: inventia_protocol::DatumKind) -> String {
        inventia_protocol::datum::datum_name(&self.snapshot.datum_display, kind)
    }

    /// Display label of a sketch / mirror / base plane reference: custom datum names and
    /// user plane names.
    pub fn plane_ref_label(&self, plane: &SketchPlaneRef) -> String {
        match plane {
            SketchPlaneRef::Datum(d) => self.datum_name(inventia_protocol::DatumKind::from_plane(*d)),
            SketchPlaneRef::CustomPlane { plane_id, .. } => self
                .snapshot
                .features
                .iter()
                .find_map(|f| match f {
                    FeatureNode::Plane(p) if p.id == *plane_id => Some(p.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| plane.label()),
            SketchPlaneRef::PlanarFace { .. } => "Face of a part".to_string(),
        }
    }

    /// Hides / shows datums of the active tab (one undo step for the whole list). Showing a
    /// plane also turns the toolbar "Planes" toggle on, else nothing would appear.
    pub fn set_datums_visible(&mut self, rpc: &RpcClientHandle, datums: Vec<inventia_protocol::DatumKind>, visible: bool) {
        if datums.is_empty() {
            return;
        }
        if visible && !self.show_datums && datums.iter().any(|d| d.plane().is_some()) {
            self.show_datums = true;
            self.refresh_sketch_refs();
            self.geometry_dirty = true;
            self.overlay_dirty = true;
        }
        rpc.send(inventia_protocol::ClientRequest::SetDatumDisplay {
            tab_id: self.snapshot.active_tab_id,
            datums,
            name: None,
            visible: Some(visible),
            bounds_mm: None,
        });
    }

    pub fn next_feature_id(&self) -> FeatureId {
        self.snapshot
            .features
            .iter()
            .map(FeatureNode::id)
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn next_client_sketch_id(&self) -> FeatureId {
        self.next_feature_id()
    }

    pub fn find_sketch(&self, id: FeatureId) -> Option<&SketchData> {
        if let Some(s) = &self.active_sketch
            && s.sketch.id == id
        {
            return Some(&s.sketch);
        }
        self.snapshot.features.iter().find_map(|f| match f {
            FeatureNode::Sketch(s) if s.id == id => Some(s),
            _ => None,
        })
    }

    pub fn refresh_sketch_refs(&mut self) {
        if let Some(session) = &mut self.active_sketch {
            let refs = ProjectedSketchRefs::from_snapshot(
                session.sketch.id,
                session.sketch.plane.frame(),
                &self.snapshot,
                self.show_datums,
            );
            session.set_refs(refs);
        }
    }

    pub fn compute_quick_measure_summary(&self) -> Option<String> {
        if let Some((p0, p1)) = self.measure_line_mm {
            let dist = (((p1[0] - p0[0]) as f64).powi(2)
                + ((p1[1] - p0[1]) as f64).powi(2)
                + ((p1[2] - p0[2]) as f64).powi(2))
            .sqrt();
            return Some(format!("Dist: {:.2} mm", dist));
        }

        let find_face = |k: crate::selection::FaceKey| -> Option<&inventia_protocol::FaceDescriptor> {
            self.owner_part(k.owner)?.mesh.faces.iter().find(|f| f.face_id == k.face_id)
        };
        // World-space edge points on the edge's own owner.
        let edge_points = |k: crate::selection::EdgeKey| -> Option<Vec<DVec3>> {
            let part = self.owner_part(k.owner)?;
            crate::measure::edge_geometry(part, k.edge_id, &self.owner_matrix(k.owner)?).map(|g| g.0)
        };

        if self.selected_vertices_mm.len() >= 2 {
            let n = self.selected_vertices_mm.len();
            let v0 = self.selected_vertices_mm[n - 2];
            let v1 = self.selected_vertices_mm[n - 1];
            let dist = (((v1[0] - v0[0]) as f64).powi(2)
                + ((v1[1] - v0[1]) as f64).powi(2)
                + ((v1[2] - v0[2]) as f64).powi(2))
            .sqrt();
            return Some(format!("Dist: {:.2} mm", dist));
        }

        if let [only] = self.selected_edges[..]
            && self.selected_vertices_mm.is_empty()
            && self.selected_faces.is_empty()
            && let Some(pts) = edge_points(only)
        {
            let len_mm: f64 = pts.windows(2).map(|w| (w[1] - w[0]).length()).sum();
            return Some(format!("Length: {:.2} mm", len_mm));
        }

        if let [.., a, b] = self.selected_edges[..]
            && let (Some(pa), Some(pb)) = (edge_points(a), edge_points(b))
            && let Some((d, ..)) = crate::measure::min_distance(&pa, &pb)
        {
            return Some(format!("Dist: {:.2} mm", d));
        }

        if self.selected_faces.len() >= 2 {
            let total_area: f64 = self.selected_faces.iter().filter_map(|k| find_face(*k)).map(|f| f.area_mm2).sum();
            return Some(format!("{} Faces | Area: {:.1} mm²", self.selected_faces.len(), total_area));
        }
        if let Some(face) = self.primary_face().and_then(find_face) {
            return match face.kind {
                FaceSurfaceKind::Cylinder { radius_mm, .. } => {
                    Some(format!("Dia: {:.2} mm (R{:.2}) | Area: {:.1} mm²", radius_mm * 2.0, radius_mm, face.area_mm2))
                }
                _ => Some(format!("Area: {:.2} mm²", face.area_mm2)),
            };
        }

        if self.selected_vertices_mm.len() == 1 {
            let v = self.selected_vertices_mm[0];
            return Some(format!("Pt: [{:+.1}, {:+.1}, {:+.1}] mm", v[0], v[1], v[2]));
        }

        None
    }

    pub fn make_face_ref(&self, face_id: FaceId) -> Option<FaceRef> {
        for part in &self.snapshot.parts {
            if let Some(fd) = part.mesh.faces.iter().find(|f| f.face_id == face_id)
                && let FaceSurfaceKind::Plane { origin, normal } = fd.kind
            {
                return Some(FaceRef {
                    part_id: part.part_id,
                    face_id,
                    centroid_mm: [origin.x, origin.y, origin.z],
                    normal: [normal.x, normal.y, normal.z],
                    pin: Default::default(),
                });
            }
        }
        if let Some(fd) = self.snapshot.scene.faces.iter().find(|f| f.face_id == face_id)
            && let FaceSurfaceKind::Plane { origin, normal } = fd.kind
        {
            let part_id = self
                .snapshot
                .parts
                .iter()
                .find(|p| p.mesh.faces.iter().any(|f| f.face_id == face_id))
                .map(|p| p.part_id)
                .unwrap_or(0);
            return Some(FaceRef {
                part_id,
                face_id,
                centroid_mm: [origin.x, origin.y, origin.z],
                normal: [normal.x, normal.y, normal.z],
                pin: Default::default(),
            });
        }
        None
    }

    pub fn start_new_sketch_on_selection(&mut self, camera: &mut OrbitCamera) {
        if self.refuse_edit() {
            return;
        }
        let plane = if let Some(key) = self.primary_face()
            && key.owner.part_id().is_some()
            && let Some(fdesc) = self.owner_part(key.owner).and_then(|p| p.mesh.faces.iter().find(|f| f.face_id == key.face_id))
            && let FaceSurfaceKind::Plane { origin, normal } = fdesc.kind
        {
            let fid = key.face_id;
            Some(SketchPlaneRef::PlanarFace {
                source_face_id: fid,
                frame: PlaneFrame3::from_origin_normal(origin, normal),
                pin: Default::default(),
            })
        } else if let Some(pid) = self.selected_custom_plane
            && let Some(pl) = self.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == pid => Some(p),
                _ => None,
            })
        {
            Some(SketchPlaneRef::CustomPlane {
                plane_id: pl.id,
                frame: pl.frame,
            })
        } else {
            self.selected_datum.map(SketchPlaneRef::Datum)
        };

        if let Some(plane) = plane {
            self.selecting_sketch_plane = false;
            self.start_sketch_on_plane(plane, camera);
        } else {
            self.selecting_sketch_plane = true;
            self.status_banner = "Select a plane or planar part face to start sketching.".to_string();
        }
    }

    pub fn start_sketch_on_plane(&mut self, plane: SketchPlaneRef, camera: &mut OrbitCamera) {
        if self.refuse_edit() {
            return;
        }
        let id = self.next_client_sketch_id();
        let frame = plane.frame();
        let sk = SketchData::new(id, FeatureNode::new_name(&self.snapshot.features, "Sketch"), plane);
        let refs = ProjectedSketchRefs::from_snapshot(
            sk.id,
            frame,
            &self.snapshot,
            self.show_datums,
        );
        let mut session = ActiveSketchSession::new(sk);
        session.snap_grid_mm = self.sketch_grid_snap_mm;
        session.set_refs(refs);
        self.close_all_feature_dialogs_only();
        // The picked plane / face has done its job: it must not stay highlighted.
        self.clear_all_selection();
        self.sketch_changing_plane = false;
        self.sketch_construction_mode = false;
        self.sketch_selected_constraints.clear();
        self.sketch_hovered_constraint = None;
        self.sketch_undo_stack.clear();
        self.sketch_redo_stack.clear();
        self.active_sketch = Some(session);
        camera.view_normal_to(frame);
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    pub fn commit_active_sketch(&mut self, rpc: &RpcClientHandle) -> Option<FeatureId> {
        let mut session = self.active_sketch.take()?;
        session.commit_typed_dimensions(&self.snapshot.variables, true);
        let id = session.sketch.id;
        rpc.send(ClientRequest::UpsertSketch {
            sketch: session.sketch,
        });
        rpc.send(ClientRequest::SetRollback { before_feature_id: None });
        // Finishing a sketch opens no feature: nothing may stay previewed.
        self.drop_feature_preview(rpc);
        self.sketch_changing_plane = false;
        self.sketch_selected_constraints.clear();
        self.sketch_hovered_constraint = None;
        self.status_banner = "Ready".to_string();
        self.geometry_dirty = true;
        self.overlay_dirty = true;
        Some(id)
    }

    pub fn cancel_active_sketch(&mut self, rpc: &RpcClientHandle) {
        self.active_sketch = None;
        self.sketch_changing_plane = false;
        self.status_banner = "Ready".to_string();
        rpc.send(ClientRequest::SetRollback { before_feature_id: None });
        self.drop_feature_preview(rpc);
    }

    pub fn start_edit_sketch(&mut self, sketch_id: FeatureId, camera: &mut OrbitCamera, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let Some(sk) = self.snapshot.features.iter().find_map(|f| match f {
            FeatureNode::Sketch(s) if s.id == sketch_id => Some(s.clone()),
            _ => None,
        }) else { return; };

        let next_feature_id = self.snapshot.features.iter()
            .skip_while(|f| f.id() != sketch_id)
            .nth(1)
            .map(FeatureNode::id);
        
        rpc.send(ClientRequest::SetRollback { before_feature_id: next_feature_id });
        // Editing a sketch abandons any open feature dialog, and with it its preview.
        self.drop_feature_preview(rpc);

        camera.view_normal_to(sk.plane.frame());
        let mut s = ActiveSketchSession::new(sk.clone());
        s.snap_grid_mm = self.sketch_grid_snap_mm;
        s.set_refs(ProjectedSketchRefs::from_snapshot(sk.id, sk.plane.frame(), &self.snapshot, self.show_datums));
        self.close_all_feature_dialogs_only();
        self.clear_all_selection();
        self.sketch_changing_plane = false;
        self.sketch_construction_mode = false;
        self.sketch_selected_constraints.clear();
        self.sketch_hovered_constraint = None;
        self.sketch_undo_stack.clear();
        self.sketch_redo_stack.clear();
        self.active_sketch = Some(s);
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    pub fn open_extrude_dialog(&mut self, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let regions = self.selected_regions.clone();
        let sk_id = regions.first().map(|r| r.sketch_id).unwrap_or(0);
        let mut faces = Vec::new();
        if regions.is_empty()
            && let Some(fid) = self.primary_face_id()
            && let Some(fref) = self.make_face_ref(fid)
        {
            faces.push(fref);
        }
        // Nothing picked: the last sketch, when no feature uses it yet.
        if regions.is_empty()
            && faces.is_empty()
            && let Some(FeatureNode::Sketch(sk)) = self.snapshot.features.last()
        {
            let (id, regions) = (sk.id, outer_regions(sk));
            return self.open_extrude_impl(id, regions, faces, None, rpc);
        }
        self.open_extrude_impl(sk_id, regions, faces, None, rpc);
    }

    pub fn open_extrude_for_sketch(&mut self, sketch_id: FeatureId, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let regions = self.find_sketch(sketch_id).map(outer_regions).unwrap_or_default();
        self.open_extrude_impl(sketch_id, regions, Vec::new(), None, rpc);
    }

    /// The sketch window's "Extrude..." button: finish the active sketch and extrude what is
    /// most likely meant, its outer shapes (a plate with holes: the plate, not the holes).
    /// Clicks on regions change the choice.
    pub fn finish_sketch_and_open_extrude(&mut self, rpc: &RpcClientHandle) {
        if let Some(s) = &mut self.active_sketch {
            s.commit_typed_dimensions(&self.snapshot.variables, true);
        }
        let sketch = self.active_sketch.as_ref().map(|s| s.sketch.clone());
        let Some(sketch_id) = self.commit_active_sketch(rpc) else { return };
        // On a face the node adds the outline of the face, which renumbers the shapes.
        let awaited = sketch.clone().filter(takes_over_the_face);
        let regions = if awaited.is_some() { Vec::new() } else { sketch.as_ref().map(outer_regions).unwrap_or_default() };
        self.open_extrude_impl(sketch_id, regions, Vec::new(), None, rpc);
        self.awaited_shapes = awaited;
    }

    /// Picks the shapes of [`Self::awaited_shapes`] in the open Extrude window once the node has
    /// evaluated that sketch. `true` when it did: the preview must follow.
    pub fn pick_awaited_shapes(&mut self, dlg: &mut ExtrudeDialogState) -> bool {
        let Some(want) = &self.awaited_shapes else { return false };
        if dlg.sketch_id != want.id || !dlg.selected_regions.is_empty() || !dlg.selected_faces.is_empty() {
            self.awaited_shapes = None;
            return false;
        }
        let same = |s: &SketchData| {
            s.curves.len() == want.curves.len()
                && s.points.len() == want.points.len()
                && s.points.iter().zip(&want.points).all(|(a, b)| (*a - *b).length() < 1e-3)
                && s.curves.iter().zip(&want.curves).all(|(a, b)| {
                    a.id() == b.id() && (a.radius(&s.points).unwrap_or(0.0) - b.radius(&want.points).unwrap_or(0.0)).abs() < 1e-3
                })
        };
        let Some(regions) = self.find_sketch(want.id).filter(|s| same(s)).map(outer_regions) else { return false };
        self.awaited_shapes = None;
        dlg.selected_regions = regions;
        !dlg.selected_regions.is_empty()
    }

    pub fn open_extrude_impl(
        &mut self,
        sketch_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        selected_faces: Vec<FaceRef>,
        editing_feature_id: Option<FeatureId>,
        rpc: &RpcClientHandle,
    ) {
        if self.refuse_edit() {
            return;
        }
        let mode = if !self.snapshot.parts.is_empty() {
            ExtrudeMode::Add
        } else {
            ExtrudeMode::New
        };
        let (depth_mm, symmetric) = (25.0, false);
        // Nothing picked yet: no preview until a region or face is clicked.
        rpc.set_preview((!selected_regions.is_empty() || !selected_faces.is_empty()).then(|| {
            FeatureNode::Extrude(ExtrudeData {
                id: editing_feature_id.unwrap_or(0),
                name: "Preview Extrude".into(),
                sketch_id,
                selected_regions: selected_regions.clone(),
                selected_faces: selected_faces.clone(),
                depth_mm,
                depth_expr: None,
                offset_mm: 0.0,
                offset_expr: None,
                symmetric,
                mode,
                target_parts: Vec::new(),
                merge_all: true,
            })
        }));
        self.close_all_feature_dialogs_only();
        self.extrude_dialog = Some(ExtrudeDialogState {
            editing_feature_id,
            sketch_id,
            selected_regions,
            selected_faces,
            depth_mm,
            offset_mm: 0.0,
            depth_expr: "25".into(),
            offset_expr: "0".into(),
            symmetric,
            mode,
            target_parts: Vec::new(),
            merge_all: true,
            picking_merge_scope: false,
        });
        self.overlay_dirty = true;
    }

    pub fn open_revolve_dialog(&mut self, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let mut regions = self.selected_regions.clone();
        // Nothing picked: the last sketch, like Extrude.
        if regions.is_empty()
            && let Some(FeatureNode::Sketch(sk)) = self.snapshot.features.last()
        {
            regions = outer_regions(sk);
        }
        let sk_id = regions.first().map(|r| r.sketch_id).unwrap_or(0);
        self.open_revolve_impl(sk_id, regions, None, rpc);
    }

    pub fn open_revolve_for_sketch(&mut self, sketch_id: FeatureId, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let regions = self.find_sketch(sketch_id).map(outer_regions).unwrap_or_default();
        self.open_revolve_impl(sketch_id, regions, None, rpc);
    }

    fn open_revolve_impl(
        &mut self,
        sketch_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        editing_feature_id: Option<FeatureId>,
        rpc: &RpcClientHandle,
    ) {
        let mode = if !self.snapshot.parts.is_empty() {
            ExtrudeMode::Add
        } else {
            ExtrudeMode::New
        };
        let (axis, angle_deg, symmetric) = (RevolveAxis::SketchU, 360.0, false);
        rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
            id: editing_feature_id.unwrap_or(0),
            name: "Preview Revolve".into(),
            sketch_id,
            selected_regions: selected_regions.clone(),
            axis,
            angle_deg,
            symmetric,
            mode,
            target_parts: Vec::new(),
            merge_all: true,
        })));
        self.close_all_feature_dialogs_only();
        self.revolve_dialog = Some(RevolveDialogState {
            editing_feature_id,
            sketch_id,
            selected_regions,
            axis,
            angle_deg,
            symmetric,
            mode,
            target_parts: Vec::new(),
            merge_all: true,
            picking_merge_scope: false,
        });
        self.overlay_dirty = true;
    }

    pub fn open_plane_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let base = if let Some(fid) = self.primary_face_id()
            && let Some(fdesc) = self.snapshot.scene.faces.iter().find(|f| f.face_id == fid)
            && let FaceSurfaceKind::Plane { origin, normal } = fdesc.kind
        {
            SketchPlaneRef::PlanarFace {
                source_face_id: fid,
                frame: PlaneFrame3::from_origin_normal(origin, normal),
                pin: Default::default(),
            }
        } else if let Some(pid) = self.selected_custom_plane
            && let Some(pl) = self.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == pid => Some(p),
                _ => None,
            })
        {
            SketchPlaneRef::CustomPlane {
                plane_id: pl.id,
                frame: pl.frame,
            }
        } else {
            SketchPlaneRef::Datum(self.selected_datum.unwrap_or(DatumPlane::Top))
        };
        self.open_plane_dialog_with_base(base);
    }

    pub fn open_plane_dialog_with_base(&mut self, base: SketchPlaneRef) {
        if self.refuse_edit() {
            return;
        }
        self.close_all_feature_dialogs_only();
        self.plane_dialog = Some(PlaneDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Plane"),
            mode_index: 0,
            base,
            offset_mm: 25.0,
            offset_expr: "25".into(),
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            picked_points_mm: Vec::new(),
            picked_line_mm: None,
            angle_deg: 0.0,
        });
        self.overlay_dirty = true;
    }

    pub fn open_derived_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let default_tab_id = self.snapshot.tabs.iter()
            .find(|t| t.kind.is_part_studio() && t.id != self.snapshot.active_tab_id)
            .map(|t| t.id)
            .unwrap_or(0);
        let available_parts: Vec<(PartId, String)> = self.snapshot.part_catalog.iter()
            .filter(|c| c.tab_id == default_tab_id)
            .map(|c| (c.part.part_id, c.part.name.clone()))
            .collect();
        let config_vars: Vec<(String, f64, String)> = self.snapshot.studio_variables_catalog.iter()
            .find(|(tid, _)| *tid == default_tab_id)
            .map(|(_, vars)| {
                vars.iter()
                    .filter(|v| v.configurable)
                    .map(|v| (v.name.clone(), v.value_mm, v.expression.clone()))
                    .collect()
            })
            .unwrap_or_default();

        self.close_all_feature_dialogs_only();
        self.derived_dialog = Some(DerivedDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Derived"),
            external_doc_path: None,
            source_tab_id: default_tab_id,
            available_parts,
            selected_part_ids: Vec::new(),
            config_vars,
            picker: Default::default(),
        });
        self.overlay_dirty = true;
    }

    pub fn open_insert_part_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let default_tab_id = self.snapshot.tabs.iter()
            .find(|t| t.kind.is_part_studio())
            .map(|t| t.id)
            .unwrap_or(0);
        self.close_all_feature_dialogs_only();
        self.insert_part_dialog = Some(InsertPartDialogState {
            step: 0,
            external_doc_path: None,
            source_tab_id: default_tab_id,
            selected_part_id: None,
            config_vars: Vec::new(),
            picker: Default::default(),
        });
        self.overlay_dirty = true;
    }

    pub fn open_assembly_mate_dialog(&mut self, kind: inventia_math::AssemblyMateKind) {
        if self.refuse_edit() {
            return;
        }
        let count = self.snapshot.assembly_mates.len() + 1;
        let kind_name = match kind {
            inventia_math::AssemblyMateKind::Fastened => "Fastened",
            inventia_math::AssemblyMateKind::Revolute => "Revolute",
            inventia_math::AssemblyMateKind::Slider => "Slider",
            inventia_math::AssemblyMateKind::Cylindrical => "Cylindrical",
            inventia_math::AssemblyMateKind::Planar => "Planar",
            inventia_math::AssemblyMateKind::Parallel => "Parallel",
            inventia_math::AssemblyMateKind::Ball => "Ball",
        };
        self.close_all_feature_dialogs_only();
        self.assembly_mate_dialog = Some(AssemblyMateDialogState {
            editing_mate_id: None,
            name: format!("{kind_name} {count}"),
            kind,
            instance_a: None,
            connector_a: None,
            instance_b: None,
            connector_b: None,
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            picking_first: true,
        });
        self.overlay_dirty = true;
    }

    pub fn open_fillet_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let selected_edges = self.hovered_edge.into_iter().collect();
        self.close_all_feature_dialogs_only();
        self.fillet_dialog = Some(FilletDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Fillet"),
            selected_edges,
            radius_mm: 5.0,
        });
        self.overlay_dirty = true;
    }

    pub fn open_chamfer_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let selected_edges = self.hovered_edge.into_iter().collect();
        self.close_all_feature_dialogs_only();
        self.chamfer_dialog = Some(ChamferDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Chamfer"),
            selected_edges,
            mode: ChamferMode::EqualDistance,
            dist1_mm: 5.0,
            dist2_mm: 5.0,
            flip_direction: false,
        });
        self.overlay_dirty = true;
    }

    pub fn open_mirror_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let target_parts = self.selected_part_id.into_iter().collect();
        let mirror_plane = SketchPlaneRef::Datum(self.selected_datum.unwrap_or(DatumPlane::Front));
        self.close_all_feature_dialogs_only();
        self.mirror_dialog = Some(MirrorDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Mirror"),
            target_parts,
            mirror_plane,
            merge: true,
            picking_merge_scope: true,
        });
        self.overlay_dirty = true;
    }

    pub fn open_boolean_dialog(&mut self) {
        if self.refuse_edit() {
            return;
        }
        let targets = self.selected_part_id.into_iter().collect();
        self.close_all_feature_dialogs_only();
        self.boolean_dialog = Some(BooleanDialogState {
            editing_feature_id: None,
            name: FeatureNode::new_name(&self.snapshot.features, "Boolean"),
            op: BooleanOp::Union,
            targets,
            tools: Vec::new(),
            keep_tools: false,
        });
        self.overlay_dirty = true;
    }

    pub fn exit_isolate_mode(&mut self, rpc: &RpcClientHandle) {
        if self.isolated_part_id.is_some()
            || self.isolated_instance_id.is_some()
            || !self.pre_isolate_transparent_parts.is_empty()
        {
            let saved: Vec<(PartId, bool)> = self.pre_isolate_transparent_parts.drain(..).collect();
            for &(part_id, was_transparent) in &saved {
                if let Some(p) = self.snapshot.parts.iter_mut().find(|p| p.part_id == part_id) {
                    p.transparent = was_transparent;
                }
            }
            // One request per restored value, not one per part.
            for r in crate::selection_actions::restore_transparency_requests(&saved) {
                rpc.send(r);
            }
            self.isolated_part_id = None;
            self.isolated_instance_id = None;
            self.pre_isolate_transparent_parts.clear();
            self.geometry_dirty = true;
            self.overlay_dirty = true;
        }
    }

    /// `true` while a creation / edit dialog that owns a live preview is open. The preview
    /// mesh in the viewport exists only for as long as this is `true`.
    pub fn has_active_feature_preview_dialog(&self) -> bool {
        self.extrude_dialog.is_some()
            || self.revolve_dialog.is_some()
            || self.plane_dialog.is_some()
            || self.fillet_dialog.is_some()
            || self.chamfer_dialog.is_some()
            || self.mirror_dialog.is_some()
            || self.boolean_dialog.is_some()
            || self.modelling_dialog.is_some()
            || self.editing_sweep.is_some()
    }

    /// Label of the `[Preview]` tree row of the open feature dialog (`None` = no dialog).
    pub fn preview_row_label(&self) -> Option<String> {
        if let Some(d) = &self.modelling_dialog {
            return Some(format!("[Preview] {}{}", d.feature.name(), if d.editing() { " (editing)" } else { "" }));
        }
        let (tag, editing) = if let Some(d) = &self.extrude_dialog {
            ("Extrude", d.editing_feature_id)
        } else if let Some(d) = &self.revolve_dialog {
            ("Revolve", d.editing_feature_id)
        } else if let Some(d) = &self.editing_sweep {
            ("Sweep", d.editing_feature_id)
        } else if let Some(d) = &self.plane_dialog {
            ("Plane", d.editing_feature_id)
        } else if let Some(d) = &self.fillet_dialog {
            ("Fillet", d.editing_feature_id)
        } else if let Some(d) = &self.chamfer_dialog {
            ("Chamfer", d.editing_feature_id)
        } else if let Some(d) = &self.mirror_dialog {
            ("Mirror", d.editing_feature_id)
        } else if let Some(d) = &self.boolean_dialog {
            ("Boolean", d.editing_feature_id)
        } else {
            return None;
        };
        Some(if editing.is_some() { format!("[Preview] {tag} (editing)") } else { format!("[Preview] {tag}") })
    }

    /// Drops the preview (node and viewport mesh).
    pub fn drop_feature_preview(&mut self, rpc: &RpcClientHandle) {
        rpc.set_preview(None);
        self.snapshot.preview_mesh = None;
        self.preview_clear_pending = false;
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Every frame: a preview mesh without an open feature dialog is orphaned (no row in the
    /// tree, nothing to commit) - remove it, also on the node.
    pub fn reconcile_feature_preview(&mut self, rpc: &RpcClientHandle) {
        if self.has_active_feature_preview_dialog() {
            self.preview_clear_pending = false;
        } else if self.snapshot.preview_mesh.is_some() || self.preview_clear_pending {
            self.drop_feature_preview(rpc);
        }
    }

    /// Viewport click on a body while a "merge scope / target bodies" box has focus: toggles it
    /// in the dialog's `target_parts` and returns the refreshed preview. Check [`Self::picking_merge_scope_active`] first.
    pub fn toggle_merge_scope_part(&mut self, part_id: PartId) -> Option<FeatureNode> {
        fn toggle(v: &mut Vec<PartId>, id: PartId) {
            if let Some(pos) = v.iter().position(|&p| p == id) { v.remove(pos); } else { v.push(id); }
        }
        if let Some(d) = self.extrude_dialog.as_mut().filter(|d| d.picking_merge_scope) {
            toggle(&mut d.target_parts, part_id);
            d.merge_all = false;
            return Some(FeatureNode::Extrude(ExtrudeData {
                id: d.editing_feature_id.unwrap_or(0),
                name: "Preview Extrude".into(),
                sketch_id: d.sketch_id,
                selected_regions: d.selected_regions.clone(),
                selected_faces: d.selected_faces.clone(),
                depth_mm: d.depth_mm,
                depth_expr: Some(d.depth_expr.clone()).filter(|e| !e.is_empty()),
                offset_mm: d.offset_mm,
                offset_expr: Some(d.offset_expr.clone()).filter(|e| !e.is_empty()),
                symmetric: d.symmetric,
                mode: d.mode,
                target_parts: d.target_parts.clone(),
                merge_all: d.merge_all,
            }));
        }
        if let Some(d) = self.revolve_dialog.as_mut().filter(|d| d.picking_merge_scope) {
            toggle(&mut d.target_parts, part_id);
            d.merge_all = false;
            return Some(FeatureNode::Revolve(RevolveData {
                id: d.editing_feature_id.unwrap_or(0),
                name: "Preview Revolve".into(),
                sketch_id: d.sketch_id,
                selected_regions: d.selected_regions.clone(),
                axis: d.axis,
                angle_deg: d.angle_deg,
                symmetric: d.symmetric,
                mode: d.mode,
                target_parts: d.target_parts.clone(),
                merge_all: d.merge_all,
            }));
        }
        if let Some(d) = self.editing_sweep.as_mut().filter(|d| d.picking_slot == 2) {
            toggle(&mut d.target_parts, part_id);
            d.merge_all = false;
            return Some(FeatureNode::Sweep(inventia_protocol::SweepData {
                id: d.editing_feature_id.unwrap_or(0),
                name: "Preview Sweep".into(),
                profile_sketch_id: d.selected_regions.first().map(|r| r.sketch_id).unwrap_or(d.profile_sketch_id.unwrap_or(0)),
                selected_regions: d.selected_regions.clone(),
                selected_faces: d.selected_faces.clone(),
                path_sketch_id: d.path_sketch_id.unwrap_or(0),
                path_curve_ids: d.path_curve_ids.clone(),
                path_edges: d.path_edges.clone(),
                mode: d.mode,
                target_parts: d.target_parts.clone(),
                merge_all: d.merge_all,
            }));
        }
        if let Some(d) = self.mirror_dialog.as_mut().filter(|d| d.picking_merge_scope) {
            toggle(&mut d.target_parts, part_id);
            return Some(FeatureNode::Mirror(inventia_protocol::MirrorData {
                id: d.editing_feature_id.unwrap_or(0),
                name: d.name.clone(),
                target_parts: d.target_parts.clone(),
                mirror_plane: d.mirror_plane.clone(),
                merge: d.merge,
            }));
        }
        None
    }

    /// `true` when a viewport click should pick bodies for a dialog's merge scope.
    pub fn picking_merge_scope_active(&self) -> bool {
        self.extrude_dialog.as_ref().is_some_and(|d| d.picking_merge_scope)
            || self.revolve_dialog.as_ref().is_some_and(|d| d.picking_merge_scope)
            || self.mirror_dialog.as_ref().is_some_and(|d| d.picking_merge_scope)
            || self.editing_sweep.as_ref().is_some_and(|d| d.picking_slot == 2)
    }

    fn close_all_feature_dialogs_only(&mut self) {
        if self.has_active_feature_preview_dialog() {
            // The dialog's preview must not outlive it (the node is told by `reconcile_feature_preview`).
            self.snapshot.preview_mesh = None;
            self.preview_clear_pending = true;
        }
        self.extrude_dialog = None;
        self.revolve_dialog = None;
        self.plane_dialog = None;
        self.fillet_dialog = None;
        self.chamfer_dialog = None;
        self.mirror_dialog = None;
        self.boolean_dialog = None;
        self.modelling_dialog = None;
        self.derived_dialog = None;
        self.insert_part_dialog = None;
        self.assembly_mate_dialog = None;
        self.editing_sweep = None;
        self.assembly_pattern_dialog = None;
        self.assembly_replicate_dialog = None;
        self.revolve_picking_axis = false;
        self.close_mate_reference_dialog();
        self.creating_mate_reference = false;
        self.viewport_context_menu_pos = None;
        self.context_menu = None;
        self.rename_feature_dialog = None;
        self.rename_part_dialog = None;
        self.create_folder_dialog = None;
    }

    /// A feature dialog open on an EXISTING feature (Edit ...), which owns the rollback bar.
    pub fn editing_feature_dialog_open(&self) -> bool {
        self.extrude_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.revolve_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.plane_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.fillet_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.chamfer_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.mirror_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.boolean_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.modelling_dialog.as_ref().is_some_and(crate::modelling_dialog::ModellingDialog::editing)
            || self.derived_dialog.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
            || self.editing_sweep.as_ref().is_some_and(|d| d.editing_feature_id.is_some())
    }

    pub fn close_all_dialogs(&mut self, rpc: &RpcClientHandle) {
        rpc.set_preview(None);
        // Only a dialog that edits an existing feature moved the rollback bar (before that
        // feature, `tree_panel::start_edit_feature`); closing it returns the bar to the end. A
        // bar the user placed stays where it is.
        if self.snapshot.rollback_before.is_some() && self.editing_feature_dialog_open() {
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: None,
            });
        }
        self.exit_isolate_mode(rpc);
        self.close_all_feature_dialogs_only();
        self.sketch_changing_plane = false;
        self.overlay_dirty = true;
    }

    /// Normal-to (`N`, top bar): looks along the active sketch plane, else the selected planar
    /// face, else the selected custom plane, else the selected (or Top) datum, with that plane's
    /// origin at the centre of the visible viewport of `region`.
    pub fn view_normal_to_active_or_selected(&self, camera: &mut OrbitCamera, region: crate::view_fit::ViewportRegion) {
        let frame = if let Some(sk) = &self.active_sketch {
            sk.sketch.plane.frame()
        } else if let Some(fid) = self.primary_face_id()
            && let Some(fdesc) = self.snapshot.scene.faces.iter().find(|f| f.face_id == fid)
            && let FaceSurfaceKind::Plane { origin, normal } = fdesc.kind
        {
            PlaneFrame3::from_origin_normal(origin, normal)
        } else if let Some(pl) = self.selected_custom_plane.and_then(|pid| {
            self.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == pid => Some(p),
                _ => None,
            })
        }) {
            pl.frame
        } else {
            PlaneFrame3::from_datum(self.selected_datum.unwrap_or(DatumPlane::Top))
        };
        camera.view_normal_to(frame);
        crate::view_fit::centre_in_viewport(camera, frame.origin, region);
    }

    pub fn update_cached_tab_from_snapshot(&mut self) {
        let active_id = self.snapshot.active_tab_id;
        let tab_name = self
            .snapshot
            .tabs
            .iter()
            .find(|t| t.id == active_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| {
                if self.snapshot.is_assembly {
                    "Assembly 1".into()
                } else {
                    "Part Studio 1".into()
                }
            });
        let saved = SavedStudioTab {
            id: active_id,
            name: tab_name,
            kind: if self.snapshot.is_assembly {
                inventia_protocol::StudioTabKind::Assembly
            } else if self.snapshot.drawing.is_some() {
                inventia_protocol::StudioTabKind::Drawing
            } else if self.snapshot.simulation.is_some() {
                inventia_protocol::StudioTabKind::Simulation
            } else {
                inventia_protocol::StudioTabKind::PartStudio
            },
            drawing: self.snapshot.drawing.clone(),
            simulation: self.snapshot.simulation.clone(),
            features: self.snapshot.features.clone(),
            part_visibility: self
                .snapshot
                .parts
                .iter()
                .map(|p| (p.part_id, p.visible))
                .collect(),
            part_colors: self
                .snapshot
                .parts
                .iter()
                .map(|p| (p.part_id, p.color_rgba))
                .collect(),
            part_materials: self
                .snapshot
                .parts
                .iter()
                .filter_map(|p| Some((p.part_id, p.material.clone()?)))
                .collect(),
            part_transparencies: self
                .snapshot
                .parts
                .iter()
                .map(|p| (p.part_id, p.transparent))
                .collect(),
            part_names: self
                .snapshot
                .parts
                .iter()
                .map(|p| (p.part_id, p.name.clone()))
                .collect(),
            datum_display: self.snapshot.datum_display.clone(),
            assembly_instances: self.snapshot.assembly_instances.clone(),
            variables: self.snapshot.variables.clone(),
            assembly_mates: self.snapshot.assembly_mates.clone(),
            folders: self.snapshot.folders.clone(),
            mate_references: self.snapshot.mate_references.clone(),
            hidden_connectors: self.snapshot.hidden_connector_ids.clone(),
            part_ids: Vec::new(),
        };
        self.cached_saved_tabs.insert(active_id, saved);
    }

}

/// Same vertex (world mm) within the viewport pick tolerance.
fn vertex_close(a: &[f32; 3], b: &[f32; 3]) -> bool {
    (0..3).all(|i| (a[i] - b[i]).abs() < 1e-2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::{FaceDescriptor, FaceSurfaceKind, PartBody};

    #[test]
    fn test_make_face_ref_planar() {
        let mut ui_state = ClientUiState::new("127.0.0.1:9099");
        let part = PartBody {
            info: Default::default(),
            part_id: 42,
            name: "Part 1".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mate_references: Vec::new(),
            mesh: inventia_protocol::BRepSceneMesh {
                faces: vec![FaceDescriptor {
                    face_id: 101,
                    kind: FaceSurfaceKind::Plane {
                        origin: inventia_math::DVec3::new(10.0, 20.0, 30.0),
                        normal: inventia_math::DVec3::Z,
                    },
                    area_mm2: 100.0,
                }],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: Default::default(),
        };
        ui_state.snapshot.parts.push(part);

        let fref = ui_state.make_face_ref(101).expect("planar face should create FaceRef");
        assert_eq!(fref.part_id, 42);
        assert_eq!(fref.face_id, 101);
        assert_eq!(fref.centroid_mm, [10.0, 20.0, 30.0]);
        assert_eq!(fref.normal, [0.0, 0.0, 1.0]);

        assert!(ui_state.make_face_ref(999).is_none());
    }

    #[test]
    fn test_start_new_sketch_on_selection_planar_face() {
        let mut ui_state = ClientUiState::new("127.0.0.1:9099");
        let part = PartBody {
            info: Default::default(),
            part_id: 10,
            name: "Part 10".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mate_references: Vec::new(),
            mesh: inventia_protocol::BRepSceneMesh {
                faces: vec![FaceDescriptor {
                    face_id: 202,
                    kind: FaceSurfaceKind::Plane {
                        origin: inventia_math::DVec3::new(0.0, 0.0, 50.0),
                        normal: inventia_math::DVec3::Z,
                    },
                    area_mm2: 50.0,
                }],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: Default::default(),
        };
        ui_state.snapshot.parts.push(part);
        ui_state.selected_faces = vec![crate::selection::FaceKey::part(10, 202)];

        let mut camera = inventia_render::OrbitCamera::default();
        ui_state.start_new_sketch_on_selection(&mut camera);

        assert!(!ui_state.selecting_sketch_plane);
        let session = ui_state.active_sketch.as_ref().expect("sketch session should be active");
        match &session.sketch.plane {
            SketchPlaneRef::PlanarFace { source_face_id, frame, .. } => {
                assert_eq!(*source_face_id, 202);
                assert_eq!(frame.origin, inventia_math::DVec3::new(0.0, 0.0, 50.0));
            }
            _ => panic!("expected PlanarFace sketch plane"),
        }
    }

    #[test]
    fn test_start_new_sketch_on_selection_empty_prompts_plane_selection() {
        let mut ui_state = ClientUiState::new("127.0.0.1:9099");
        ui_state.selected_faces.clear();
        ui_state.selected_custom_plane = None;
        ui_state.selected_datum = None;

        let mut camera = inventia_render::OrbitCamera::default();
        ui_state.start_new_sketch_on_selection(&mut camera);

        assert!(ui_state.selecting_sketch_plane);
        assert!(ui_state.active_sketch.is_none());
        assert_eq!(ui_state.status_banner, "Select a plane or planar part face to start sketching.");
    }

    #[test]
    fn test_compute_quick_measure_summary() {
        let mut ui_state = ClientUiState::new("127.0.0.1:9099");
        assert_eq!(ui_state.compute_quick_measure_summary(), None);

        // Point measurement
        ui_state.selected_vertices_mm.push([10.0, 20.0, 30.0]);
        assert_eq!(ui_state.compute_quick_measure_summary(), Some("Pt: [+10.0, +20.0, +30.0] mm".to_string()));

        // Two points distance
        ui_state.selected_vertices_mm.push([10.0, 20.0, 40.0]);
        assert_eq!(ui_state.compute_quick_measure_summary(), Some("Dist: 10.00 mm".to_string()));

        // Line measure override
        ui_state.measure_line_mm = Some(([0.0, 0.0, 0.0], [3.0, 4.0, 0.0]));
        assert_eq!(ui_state.compute_quick_measure_summary(), Some("Dist: 5.00 mm".to_string()));
    }

    fn test_part(id: u32, name: &str) -> PartBody {
        PartBody {
            part_id: id,
            name: name.into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mate_references: Vec::new(),
            mesh: inventia_protocol::BRepSceneMesh::default().into(),
            material: None,
            mass_props: Default::default(),
            info: Default::default(),
        }
    }

    fn sketch_feature(id: u64) -> FeatureNode {
        FeatureNode::Sketch(SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(DatumPlane::Top)))
    }

    fn some_preview_mesh() -> inventia_protocol::BRepSceneMesh {
        inventia_protocol::BRepSceneMesh::default()
    }

    #[test]
    fn merge_scope_box_focus_resets_on_open_and_picks_bodies() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts.push(test_part(1, "A"));
        ui.snapshot.parts.push(test_part(2, "B"));
        ui.snapshot.features.push(sketch_feature(7));

        // Extrude: the box starts unfocused, a click on it is modelled by the flag.
        ui.open_extrude_for_sketch(7, &rpc);
        assert!(!ui.picking_merge_scope_active());
        assert_eq!(ui.toggle_merge_scope_part(1), None, "unfocused box does not consume body picks");
        ui.extrude_dialog.as_mut().unwrap().picking_merge_scope = true;
        assert!(ui.picking_merge_scope_active());
        let preview = ui.toggle_merge_scope_part(1).expect("preview");
        assert!(matches!(preview, FeatureNode::Extrude(ref e) if e.target_parts == vec![1] && !e.merge_all));
        ui.toggle_merge_scope_part(2);
        ui.toggle_merge_scope_part(1);
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().target_parts, vec![2]);
        // Re-opening resets the focus and the picked bodies.
        ui.open_extrude_for_sketch(7, &rpc);
        let d = ui.extrude_dialog.as_ref().unwrap();
        assert!(!d.picking_merge_scope && d.target_parts.is_empty() && d.merge_all);
        // Closing clears it entirely.
        ui.extrude_dialog.as_mut().unwrap().picking_merge_scope = true;
        ui.close_all_dialogs(&rpc);
        assert!(!ui.picking_merge_scope_active());

        // Revolve.
        ui.open_revolve_for_sketch(7, &rpc);
        ui.revolve_dialog.as_mut().unwrap().picking_merge_scope = true;
        assert!(matches!(ui.toggle_merge_scope_part(2), Some(FeatureNode::Revolve(r)) if r.target_parts == vec![2]));
        ui.close_all_dialogs(&rpc);
        assert!(ui.revolve_dialog.is_none() && !ui.picking_merge_scope_active());

        // Mirror: the target-bodies box has focus from the start.
        ui.open_mirror_dialog();
        assert!(ui.picking_merge_scope_active());
        assert!(matches!(ui.toggle_merge_scope_part(1), Some(FeatureNode::Mirror(m)) if m.target_parts == vec![1]));
        ui.close_all_dialogs(&rpc);
        assert!(!ui.picking_merge_scope_active());

        // Sweep: slot 2 is the merge-scope box.
        ui.editing_sweep = Some(SweepDialogState::default());
        assert!(!ui.picking_merge_scope_active());
        ui.editing_sweep.as_mut().unwrap().picking_slot = 2;
        assert!(ui.picking_merge_scope_active());
        assert!(matches!(ui.toggle_merge_scope_part(2), Some(FeatureNode::Sweep(sw)) if sw.target_parts == vec![2]));
        ui.close_all_dialogs(&rpc);
        assert!(ui.editing_sweep.is_none() && !ui.picking_merge_scope_active());
    }

    #[test]
    fn start_edit_sketch_drops_the_open_extrude_preview() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.features.push(sketch_feature(7));
        ui.open_extrude_for_sketch(7, &rpc);
        rpc.take_queued();
        ui.snapshot.preview_mesh = Some(some_preview_mesh());

        ui.start_edit_sketch(7, &mut cam, &rpc);

        assert!(ui.extrude_dialog.is_none());
        assert!(ui.snapshot.preview_mesh.is_none());
        assert!(ui.active_sketch.is_some());
        let (_, preview) = rpc.take_queued();
        assert!(matches!(preview, Some(None)), "SetPreviewFeature {{ feature: None }} must be sent");
    }

    #[test]
    fn sketch_grid_snap_choice_sticks_across_sketches() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.features.push(sketch_feature(7));
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, Some(1.0));

        ui.sketch_grid_snap_mm = None; // the inspector checkbox was switched off
        ui.commit_active_sketch(&rpc);
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, None);
        ui.cancel_active_sketch(&rpc);
        ui.start_edit_sketch(7, &mut cam, &rpc);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, None);

        ui.sketch_grid_snap_mm = Some(1.0);
        ui.cancel_active_sketch(&rpc);
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, Some(1.0));
    }

    #[test]
    fn preview_lives_only_while_a_feature_dialog_is_open() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.features.push(sketch_feature(7));
        assert!(!ui.has_active_feature_preview_dialog());
        assert_eq!(ui.preview_row_label(), None);

        ui.open_extrude_for_sketch(7, &rpc);
        assert!(ui.has_active_feature_preview_dialog());
        assert_eq!(ui.preview_row_label().as_deref(), Some("[Preview] Extrude"));
        ui.snapshot.preview_mesh = Some(some_preview_mesh());
        rpc.take_queued();
        ui.reconcile_feature_preview(&rpc);
        assert!(ui.snapshot.preview_mesh.is_some(), "kept while the dialog is open");
        assert!(rpc.take_queued().1.is_none());

        // close_all_dialogs clears the mesh.
        ui.close_all_dialogs(&rpc);
        assert!(!ui.has_active_feature_preview_dialog());
        assert!(ui.snapshot.preview_mesh.is_none());

        // close_all_feature_dialogs_only (opening a sketch) clears it too.
        ui.open_extrude_for_sketch(7, &rpc);
        ui.snapshot.preview_mesh = Some(some_preview_mesh());
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Top), &mut OrbitCamera::default());
        assert!(ui.snapshot.preview_mesh.is_none());
        rpc.take_queued();
        ui.reconcile_feature_preview(&rpc);
        assert!(matches!(rpc.take_queued().1, Some(None)), "node preview cleared too");

        // A late PreviewUpdated for a closed dialog is orphaned: reconcile removes it.
        ui.snapshot.preview_mesh = Some(some_preview_mesh());
        ui.reconcile_feature_preview(&rpc);
        assert!(ui.snapshot.preview_mesh.is_none());
        assert!(matches!(rpc.take_queued().1, Some(None)));
    }

    #[test]
    fn switching_tab_or_document_clears_the_orbit_pivot() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.orbit_nav.pivot = Some(inventia_math::DVec3::new(5.0, 6.0, 7.0));
        ui.on_tab_switched(9);
        assert_eq!(ui.orbit_nav.pivot, None);
        ui.orbit_nav.pivot = Some(inventia_math::DVec3::new(5.0, 6.0, 7.0));
        ui.on_document_switched();
        assert_eq!(ui.orbit_nav.pivot, None);
    }
}
