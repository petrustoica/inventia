#![forbid(unsafe_code)]

//! What a frame feeds the 3D renderer. The renderer's frame cache
//! (`CadViewportRenderer::render_ex`) only runs the 3D passes when its inputs change, so a frame
//! caused only by UI input (moving over the feature tree, hovering panels) must leave every
//! input below unchanged and upload no overlay; it then composites the cached 3D frame.
//!
//! The main fix is here too: hover picking only runs while the pointer is over the 3D viewport
//! itself ([`pointer_over_viewport`]). Before, a cursor over the tree (egui does not consume
//! plain cursor moves) picked the model hidden behind the panel and changed the hover
//! highlight, which forced full 3D frames.

use inventia_math::Vec2;
use inventia_render::{OrbitCamera, SectionViewConfig};

use crate::selection::{EdgeKey, FaceKey};
use crate::ui_state::ClientUiState;

/// Everything besides the retained scene content that decides the 3D image.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame3dInputs {
    /// Target, yaw, pitch, distance, fov, orthographic.
    pub camera: ([f32; 3], f32, f32, f32, f32, bool),
    /// `(hovered face, primary selected face, hovered edge)` overlay ids (Part Studio).
    pub overlay_keys: (u32, u32, u32),
    /// Instanced-scene highlight: hovered face, hovered edge, primary selected face.
    pub instance_highlight: (Option<FaceKey>, Option<EdgeKey>, Option<FaceKey>),
    pub section: SectionViewConfig,
    pub background_rgb: [f32; 3],
}

/// `(hovered face, primary selected face, hovered edge)` ids for the dynamic OVERLAY only
/// (Part Studio local ids; instanced geometry is highlighted through
/// `scene_sync::instance_highlight`, never through packed ids).
pub fn overlay_highlight_keys(ui: &ClientUiState) -> (u32, u32, u32) {
    if ui.snapshot.is_assembly {
        return (0, 0, 0);
    }
    let (hf, he) = crate::scene_sync::hovered_keys(ui);
    (
        hf.map(|k| k.face_id).unwrap_or(0),
        ui.primary_face().map(|k| k.face_id).unwrap_or(0),
        he.map(|k| k.edge_id).unwrap_or(0),
    )
}

pub fn frame_3d_inputs(ui: &ClientUiState, camera: &OrbitCamera, background_rgb: [f32; 3]) -> Frame3dInputs {
    let (hf, he) = crate::scene_sync::hovered_keys(ui);
    Frame3dInputs {
        camera: (
            camera.target.to_array(),
            camera.yaw_rad,
            camera.pitch_rad,
            camera.distance_mm,
            camera.fov_y_rad,
            camera.orthographic,
        ),
        overlay_keys: overlay_highlight_keys(ui),
        instance_highlight: (hf, he, ui.primary_face()),
        section: ui.section_view,
        background_rgb,
    }
}

/// `true` when the next frame must run the 3D passes: an input changed, or the overlay /
/// scene is rebuilt (`geometry_dirty` / `overlay_dirty` upload new buffers).
pub fn needs_3d_pass(prev: Option<&Frame3dInputs>, cur: &Frame3dInputs, ui: &ClientUiState) -> bool {
    ui.geometry_dirty || ui.overlay_dirty || prev != Some(cur)
}

/// `true` when `pos` (egui points) is over the 3D viewport: inside the central rect left by the
/// panels (`ClientUiState::viewport_rect`, set by `draw_ui`) and not over any egui window, popup
/// or the view cube (background-order layers are the viewport's own overlays).
pub fn pointer_over_viewport(ctx: &egui::Context, viewport: Option<egui::Rect>, pos: egui::Pos2) -> bool {
    viewport.is_some_and(|r| r.contains(pos))
        && ctx.layer_id_at(pos).is_none_or(|l| l.order == egui::Order::Background)
}

/// Clears every viewport hover (the pointer left the 3D viewport). Marks the overlay dirty
/// only when something was hovered.
pub fn clear_viewport_hover(ui: &mut ClientUiState) -> bool {
    let had = ui.hovered_face_id.is_some()
        || ui.hovered_face_part_id.is_some()
        || ui.hovered_edge.is_some()
        || ui.hovered_edge_instance_id.is_some()
        || ui.hovered_vertex_mm.is_some()
        || ui.hovered_region.is_some()
        || ui.hovered_datum.is_some()
        || ui.hovered_custom_plane.is_some()
        || ui.hovered_instance_id.is_some()
        || ui.hovered_gizmo_axis.is_some()
        || ui.hovered_mate_reference.is_some()
        || ui.hovered_sketch_curve_3d.is_some();
    if had {
        ui.hovered_face_id = None;
        ui.hovered_face_part_id = None;
        ui.hovered_edge = None;
        ui.hovered_edge_instance_id = None;
        ui.hovered_vertex_mm = None;
        ui.hovered_region = None;
        ui.hovered_datum = None;
        ui.hovered_custom_plane = None;
        ui.hovered_instance_id = None;
        ui.hovered_gizmo_axis = None;
        ui.hovered_mate_reference = None;
        ui.hovered_sketch_curve_3d = None;
        ui.overlay_dirty = true;
    }
    had
}

/// The coalesced hover update of one frame: pick when the pointer is over the viewport,
/// otherwise drop the hover once.
pub fn update_viewport_hover(
    ui: &mut ClientUiState,
    over_viewport: bool,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) {
    if ui.hover_list.is_some() {
        // The open hover list owns the hover (its hovered row).
        return;
    }
    if over_viewport {
        crate::viewport_input::update_hover_and_sketch_cursor(ui, camera, cursor_px, vp_size);
    } else {
        clear_viewport_hover(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherState;
    use crate::profiler_window::ProfilerTelemetry;
    use crate::rpc_client::RpcClientHandle;
    use crate::test_ui::UiHarness;
    use crate::ui_panels::draw_ui;

    const BG: [f32; 3] = [0.2, 0.2, 0.2];

    /// Runs one studio frame with the pointer at `pos`, then the hover update `main.rs` runs
    /// for that cursor (window = 1280 x 800 px at 1 px per point).
    fn frame_at(h: &mut UiHarness, ui: &mut ClientUiState, cam: &mut OrbitCamera, pos: egui::Pos2) {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        let mut telemetry = ProfilerTelemetry::new();
        let rpc = RpcClientHandle::detached_for_test();
        h.frame(vec![egui::Event::PointerMoved(pos)], |ctx| draw_ui(ctx, ui, cam, &rpc, &mut launcher, &mut telemetry));
        let over = pointer_over_viewport(h.ctx(), ui.viewport_rect, pos);
        update_viewport_hover(ui, over, cam, Vec2::new(pos.x, pos.y), Vec2::new(1280.0, 800.0));
    }

    /// What `rebuild_gpu_scene_if_dirty` does after uploading.
    fn uploaded(ui: &mut ClientUiState) {
        ui.geometry_dirty = false;
        ui.overlay_dirty = false;
    }

    fn plate_studio() -> (ClientUiState, OrbitCamera) {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![crate::measure::tests::plate_part()];
        let mut cam = OrbitCamera::default();
        cam.target = inventia_math::Vec3::new(5.0, 5.0, 0.0);
        // Zoomed in so the plate fills the whole window: the model is behind every panel too.
        cam.distance_mm = 3.0;
        (ui, cam)
    }

    #[test]
    fn ui_only_frames_leave_the_3d_inputs_unchanged() {
        let (mut ui, mut cam) = plate_studio();
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let tree = egui::pos2(60.0, 300.0);
        frame_at(&mut h, &mut ui, &mut cam, tree);
        frame_at(&mut h, &mut ui, &mut cam, tree);
        let vp = ui.viewport_rect.expect("draw_ui records the viewport rect");
        assert!(!vp.contains(tree), "the tree point is outside the 3D viewport {vp:?}");
        uploaded(&mut ui);
        let before = frame_3d_inputs(&ui, &cam, BG);
        // The plate is behind the tree too; it must not get hovered through the panel.
        for y in [120.0, 200.0, 300.0, 400.0, 500.0] {
            for x in [20.0, 80.0, 140.0, 200.0] {
                frame_at(&mut h, &mut ui, &mut cam, egui::pos2(x, y));
                assert_eq!(ui.hovered_face_id, None, "the plate behind the tree is not hovered at ({x}, {y})");
                let cur = frame_3d_inputs(&ui, &cam, BG);
                assert!(!needs_3d_pass(Some(&before), &cur, &ui), "UI-only frame at ({x}, {y}) needs 3D: {cur:?}");
            }
        }
        // Hovering the top bar and the status bar: still composite only.
        for pos in [egui::pos2(640.0, 10.0), egui::pos2(640.0, 795.0)] {
            frame_at(&mut h, &mut ui, &mut cam, pos);
            assert!(!needs_3d_pass(Some(&before), &frame_3d_inputs(&ui, &cam, BG), &ui), "at {pos:?}");
        }
    }

    #[test]
    fn viewport_hover_camera_and_selection_changes_need_the_3d_pass() {
        let (mut ui, mut cam) = plate_studio();
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let empty = egui::pos2(60.0, 300.0);
        frame_at(&mut h, &mut ui, &mut cam, empty);
        frame_at(&mut h, &mut ui, &mut cam, empty);
        uploaded(&mut ui);
        let base = frame_3d_inputs(&ui, &cam, BG);

        // Hover over the plate (window centre, inside the viewport).
        frame_at(&mut h, &mut ui, &mut cam, egui::pos2(640.0, 400.0));
        assert_eq!(ui.hovered_face_id, Some(7), "the plate face is hovered");
        let hovered = frame_3d_inputs(&ui, &cam, BG);
        assert!(needs_3d_pass(Some(&base), &hovered, &ui), "hover highlight changed");
        uploaded(&mut ui);

        // Back over the tree: the hover is dropped once (one 3D frame), then nothing.
        frame_at(&mut h, &mut ui, &mut cam, empty);
        assert_eq!(ui.hovered_face_id, None, "leaving the viewport clears the hover");
        let left = frame_3d_inputs(&ui, &cam, BG);
        assert!(needs_3d_pass(Some(&hovered), &left, &ui));
        uploaded(&mut ui);
        frame_at(&mut h, &mut ui, &mut cam, egui::pos2(80.0, 320.0));
        assert!(!needs_3d_pass(Some(&left), &frame_3d_inputs(&ui, &cam, BG), &ui));

        // Camera change.
        let mut moved = cam.clone();
        moved.orbit(Vec2::new(10.0, 0.0));
        assert!(needs_3d_pass(Some(&left), &frame_3d_inputs(&ui, &moved, BG), &ui));

        // Selection change (primary face highlight).
        ui.selected_faces = vec![FaceKey::part(1, 7)];
        assert!(needs_3d_pass(Some(&left), &frame_3d_inputs(&ui, &cam, BG), &ui));
        ui.selected_faces.clear();

        // Overlay rebuild (e.g. a sketch edit).
        ui.overlay_dirty = true;
        assert!(needs_3d_pass(Some(&left), &frame_3d_inputs(&ui, &cam, BG), &ui));
    }
}
