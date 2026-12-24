//! 3D view (wasm32 only): the desktop's `CadViewportRenderer` (reversed-Z, MSAA when the
//! adapter allows it, retained instanced scene) drawn into an offscreen texture that egui shows
//! as an image. Works on WebGPU and on the WebGL2 fallback (no storage buffers, base vertex 0).
//!
//! Navigation: left / right drag = orbit, middle drag or Shift + left drag = pan, wheel / pinch =
//! zoom toward the model point under the cursor, double-click = fit.

#![forbid(unsafe_code)]

use eframe::egui_wgpu::RenderState;
use egui::{Color32, PointerButton, Pos2, Rect, Sense};
use inventia_math::Vec2;
use inventia_protocol::DocumentSnapshot;
use inventia_render::{CadViewportRenderer, OrbitCamera, RetainedScene, SectionViewConfig};

use crate::scene::Drawables;

/// sRGB storage, sampled as linear: the same convention as egui's own textures.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Mesh bytes uploaded per frame (keeps frames responsive while a big document streams in).
const UPLOAD_BUDGET_BYTES: u64 = 64 << 20;

pub struct Viewport {
    renderer: CadViewportRenderer,
    /// No worker threads in a browser: meshes are prepared inside `sync`.
    scene: RetainedScene,
    pub camera: OrbitCamera,
    target: Option<Target>,
    generation: u64,
    dirty: bool,
    fit_pending: bool,
}

struct Target {
    view: wgpu::TextureView,
    tex_id: egui::TextureId,
    size: (u32, u32),
}

impl Viewport {
    pub fn new(rs: &RenderState) -> Self {
        let renderer = CadViewportRenderer::new(&rs.adapter, &rs.device, FORMAT, 1, 1);
        let mut scene = RetainedScene::new_synchronous();
        scene.set_chunk_limits(renderer.chunk_limits());
        Self { renderer, scene, camera: OrbitCamera::default(), target: None, generation: 1, dirty: true, fit_pending: true }
    }

    /// The snapshot (or one of its meshes / poses / appearances) changed.
    pub fn on_snapshot_replaced(&mut self) {
        self.generation += 1;
        self.dirty = true;
    }

    /// Fit the view to the model once its meshes are on the GPU.
    pub fn request_fit(&mut self) {
        self.fit_pending = true;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, rs: &RenderState, snap: &DocumentSnapshot) {
        let rect = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let ppp = ui.ctx().pixels_per_point();
        let max_dim = rs.device.limits().max_texture_dimension_2d.max(1);
        let size = (
            ((rect.width() * ppp).round() as u32).clamp(1, max_dim),
            ((rect.height() * ppp).round() as u32).clamp(1, max_dim),
        );
        self.ensure_target(rs, size);
        let vp = Vec2::new(size.0 as f32, size.1 as f32);

        // Navigation (physical pixels, like the desktop).
        let shift = ui.input(|i| i.modifiers.shift);
        let delta = response.drag_delta() * ppp;
        let delta = Vec2::new(delta.x, delta.y);
        if response.dragged_by(PointerButton::Middle) || (response.dragged_by(PointerButton::Primary) && shift) {
            self.camera.pan(delta, vp);
        } else if response.dragged_by(PointerButton::Primary) || response.dragged_by(PointerButton::Secondary) {
            self.camera.orbit(delta);
        }
        if response.hovered() {
            let (scroll, pinch, pointer) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.hover_pos()));
            // Pinch: the same distance factor as the wheel (0.87 per line).
            let lines = scroll / 40.0 + if (pinch - 1.0).abs() > 1e-4 { pinch.ln() / 0.87_f32.recip().ln() } else { 0.0 };
            if lines.abs() > 1e-4
                && let Some(p) = pointer
            {
                let cursor = Vec2::new((p.x - rect.min.x) * ppp, (p.y - rect.min.y) * ppp);
                let (ro, rd) = self.camera.screen_ray(cursor, vp);
                match self.scene.pick_scene().pick_face(ro, rd) {
                    Some(hit) => self.camera.zoom_at_cursor_about(lines, cursor, vp, hit.hit_world_mm),
                    None => self.camera.zoom_at_cursor(lines, cursor, vp),
                }
            }
        }
        if response.double_clicked() {
            self.fit_pending = true;
        }

        // Scene: re-resolve drawables when the snapshot changed or meshes became resident.
        if self.dirty || self.scene.needs_resync() {
            let drawables = Drawables::from_snapshot(snap);
            self.scene.sync(&drawables.sync_input(self.generation));
            self.dirty = false;
        }
        self.renderer.sync_retained_scene(&rs.device, &rs.queue, &mut self.scene, UPLOAD_BUDGET_BYTES);
        if self.scene.needs_resync() || self.scene.is_busy() {
            ui.ctx().request_repaint();
        }
        if self.fit_pending
            && let Some(bounds) = self.renderer.scene_bounds()
        {
            self.camera.fit_bounds_in_view(Some(bounds), vp.x / vp.y.max(1.0));
            self.fit_pending = false;
        }
        self.camera.scene_bounds = self.renderer.scene_bounds();

        let Some(target) = &self.target else { return };
        let mut encoder = rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("inventia_web_viewport") });
        self.renderer.render_ex(&rs.queue, &mut encoder, &target.view, &self.camera, 0, 0, 0, SectionViewConfig::default());
        rs.queue.submit(Some(encoder.finish()));
        ui.painter().image(target.tex_id, rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
    }

    fn ensure_target(&mut self, rs: &RenderState, size: (u32, u32)) {
        if self.target.as_ref().is_some_and(|t| t.size == size) {
            return;
        }
        let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("inventia_web_viewport_target"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut egui_renderer = rs.renderer.write();
        let tex_id = match &self.target {
            Some(old) => {
                egui_renderer.update_egui_texture_from_wgpu_texture(&rs.device, &view, wgpu::FilterMode::Linear, old.tex_id);
                old.tex_id
            }
            None => egui_renderer.register_native_texture(&rs.device, &view, wgpu::FilterMode::Linear),
        };
        drop(egui_renderer);
        self.renderer.resize(&rs.device, size.0, size.1);
        self.target = Some(Target { view, tex_id, size });
    }

    /// Frees the egui texture (the document was closed).
    pub fn destroy(self, rs: &RenderState) {
        if let Some(t) = &self.target {
            rs.renderer.write().free_texture(&t.tex_id);
        }
    }
}
