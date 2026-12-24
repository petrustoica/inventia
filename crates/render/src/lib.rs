#![forbid(unsafe_code)]

pub mod bvh;
pub mod camera;
pub mod picking;
pub mod scene_cache;
pub mod scene_gpu;
pub mod scene_pick;
pub mod sim_render;
pub(crate) mod pipeline;
pub mod scene_builder;
pub mod sketch_render;

pub use camera::OrbitCamera;
pub use picking::{
    ASSEMBLY_ORIGIN_OWNER, EdgePickHit, FacePickHit, HoverEntity, PartSummary, collect_hover_mate_references_for_entity,
    fit_circle_3d_from_polyline, pick_assembly_edge, pick_assembly_face, pick_assembly_instance,
    pick_assembly_vertex, pick_brep_edge, pick_brep_face, pick_brep_face_from_parts,
    pick_brep_vertex, pick_custom_plane, pick_datum_plane_filtered,
    pick_datum_plane_ray_filtered, pick_gizmo_axis, pick_implicit_or_explicit_mate_reference,
    pick_mate_reference_with_candidates, MateCandidatePickResult, pick_sketch_curve_3d,
    pick_sketch_dimension_2d, pick_sketch_region_3d,
};
pub use scene_builder::{
    BuiltGpuGeometry, OverlayBuildParams, SketchOverlayInput, assembly_instance_matrix,
    build_dynamic_overlay, plane_card_corners_uv,
};
pub use scene_cache::{
    ChunkLimits, DrawableDesc, DrawableKind, GpuEntityKey, InstanceHighlight, MeshKey, RetainedScene, SceneConfig,
    SceneStats, SceneSyncInput, mesh_fingerprint,
};
pub use scene_gpu::SceneFrameStats;
pub use sim_render::{
    SIM_FIXTURE_COLOR, SIM_LOAD_COLOR, SIM_MESH_EDGE_COLOR, SIM_MESH_PREVIEW_COLOR, SIM_RESULT_FACE_ID, SimDisplay,
    SimFaceTriangles, SimGlyphParams, SimLegend, SimQuantity, auto_deformation_scale, build_sim_boundary_glyphs,
    build_sim_mesh_preview_geometry, build_sim_result_geometry, sim_colormap, sim_legend, sim_result_face_triangles,
    sim_results_bounds, sim_value_at,
};
pub use scene_pick::{PickScene, SceneEdgeHit, SceneFaceHit, SceneHit, SceneVertexHit, ScreenProjector};
pub use sketch_render::{
    BadgeGlyph, append_sketch_constraint_badges, constraint_badge_anchor_and_glyph,
    pick_sketch_constraint_badge,
};

use inventia_math::{Aabb3, GpuCameraUniform, Vec2, Vec3};
use pipeline::{
    DEPTH_CLEAR, build_composite_bgl, build_composite_pipeline, build_line_pipeline, build_mesh_pipelines, build_point_pipeline,
    create_attachments, create_frame_cache,
};
use wgpu::util::DeviceExt;

#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct SectionViewConfig {
    pub enabled: bool,
    /// World-space unit normal pointing toward the clipped half-space.
    pub normal: Vec3,
    /// Clip fragments where `dot(world_pos, normal) > offset_mm` (world space, every pass).
    pub offset_mm: f32,
}

/// Viewport renderer: the retained instanced part scene (see `scene_gpu`) plus a dynamic
/// overlay (sketches, datums, gizmos, previews, section caps, point markers).
///
/// Depth is reversed-Z (`Depth32Float`, clear 0, `GreaterEqual`): perspective uses an
/// infinite far plane, orthographic a slab fitted to the drawn scene bounds every frame
/// (`OrbitCamera::scene_bounds`), so nothing is ever sliced by near / far planes.
pub struct CadViewportRenderer {
    pub background_rgb: [f32; 3],
    opaque_pipeline: wgpu::RenderPipeline,
    alpha_pipeline: wgpu::RenderPipeline,
    line_pipeline: wgpu::RenderPipeline,
    point_pipeline: wgpu::RenderPipeline,
    xray_line_pipeline: wgpu::RenderPipeline,
    xray_point_pipeline: wgpu::RenderPipeline,
    camera_buffer: wgpu::Buffer,
    camera_bind_group: wgpu::BindGroup,
    secondary_camera_buffer: wgpu::Buffer,
    secondary_camera_bind_group: wgpu::BindGroup,

    msaa_samples: u32,
    color_format: wgpu::TextureFormat,
    size_px: (u32, u32),
    msaa_view: Option<wgpu::TextureView>,
    depth_view: wgpu::TextureView,

    opaque_vb: Option<wgpu::Buffer>,
    opaque_ib: Option<wgpu::Buffer>,
    opaque_index_count: u32,

    alpha_vb: Option<wgpu::Buffer>,
    alpha_ib: Option<wgpu::Buffer>,
    alpha_index_count: u32,

    line_vb: Option<wgpu::Buffer>,
    /// Depth-tested / x-ray (always on top) vertex ranges of `line_vb`.
    line_ranges: LayerRanges,

    point_vb: Option<wgpu::Buffer>,
    /// Depth-tested / x-ray instance ranges of `point_vb`.
    point_ranges: LayerRanges,

    /// Bounds of the dynamic overlay (world, mm).
    overlay_bounds: Option<Aabb3>,

    /// Retained instanced part meshes (see `scene_gpu`).
    gpu_scene: scene_gpu::GpuScene,

    /// Frame cache: the last resolved 3D frame, composited onto the target when
    /// nothing drawn changed.
    composite_pipeline: wgpu::RenderPipeline,
    composite_bgl: wgpu::BindGroupLayout,
    frame_view: wgpu::TextureView,
    frame_bind_group: wgpu::BindGroup,
    /// What the cached frame was drawn from; `None` = no valid cached frame.
    frame_key: Option<FrameKey>,
}

/// Everything the cached 3D frame depends on besides the overlay buffers (an upload clears
/// the key) and the GPU scene content (`scene_generation`).
#[derive(Clone, Copy, PartialEq)]
struct FrameKey {
    camera: [u8; core::mem::size_of::<GpuCameraUniform>()],
    background: [u32; 3],
    size_px: (u32, u32),
    scene_generation: u64,
}

/// Which path [`CadViewportRenderer::render_ex`] took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramePath {
    /// The 3D passes ran (into the frame cache), then the cache was composited.
    Full,
    /// Nothing drawn changed: only the cached frame was composited (no 3D passes).
    Composite,
}

fn camera_uniform(camera: &OrbitCamera, vp_size: Vec2, hov: u32, sel: u32, hov_edge: u32, section: SectionViewConfig) -> GpuCameraUniform {
    let eye = camera.eye_position();
    let sec_norm = section.normal.normalize_or_zero();
    let section_on = section.enabled && sec_norm != Vec3::ZERO;
    GpuCameraUniform {
        view_proj: camera.view_proj(vp_size).to_cols_array_2d(),
        eye_hover: [eye.x, eye.y, eye.z, f32::from_bits(hov)],
        selection_params: [f32::from_bits(sel), camera::LINE_DEPTH_BIAS, if section_on { 1.0 } else { 0.0 }, f32::from_bits(hov_edge)],
        section_plane: if section_on { [sec_norm.x, sec_norm.y, sec_norm.z, section.offset_mm] } else { [0.0, 0.0, 0.0, 1.0e9] },
        viewport: [vp_size.x.max(1.0), vp_size.y.max(1.0), 1.0 / vp_size.x.max(1.0), 1.0 / vp_size.y.max(1.0)],
    }
}

/// Splits `0..total` into depth-tested ranges and the x-ray ranges of the overlay.
#[derive(Default)]
struct LayerRanges {
    depth: Vec<std::ops::Range<u32>>,
    xray: Vec<std::ops::Range<u32>>,
}

impl LayerRanges {
    fn new(total: u32, xray: &[std::ops::Range<u32>]) -> Self {
        let mut xr: Vec<std::ops::Range<u32>> =
            xray.iter().map(|r| r.start.min(total)..r.end.min(total)).filter(|r| r.start < r.end).collect();
        xr.sort_by_key(|r| r.start);
        let mut depth = Vec::new();
        let mut cursor = 0;
        for r in &xr {
            if r.start > cursor {
                depth.push(cursor..r.start);
            }
            cursor = cursor.max(r.end);
        }
        if cursor < total {
            depth.push(cursor..total);
        }
        Self { depth, xray: xr }
    }
}

fn union_bounds(a: Option<Aabb3>, b: Option<Aabb3>) -> Option<Aabb3> {
    match (a, b) {
        (Some(mut x), Some(y)) => {
            x.include(y.min);
            x.include(y.max);
            Some(x)
        }
        (x, None) => x,
        (None, y) => y,
    }
}

fn geometry_bounds(geom: &BuiltGpuGeometry) -> Option<Aabb3> {
    let mut b = Aabb3::EMPTY;
    let pts = geom
        .opaque_verts
        .iter()
        .chain(&geom.alpha_verts)
        .map(|v| v.pos_field)
        .chain(geom.line_verts.iter().map(|v| v.pos_id))
        .chain(geom.points.iter().map(|p| p.pos_radius));
    for p in pts {
        let v = Vec3::new(p[0], p[1], p[2]);
        if v.is_finite() {
            b.include(v);
        }
    }
    b.is_valid().then_some(b)
}

impl CadViewportRenderer {
    pub fn new(adapter: &wgpu::Adapter, device: &wgpu::Device, color_format: wgpu::TextureFormat, width: u32, height: u32) -> Self {
        let flags = adapter.get_texture_format_features(color_format).flags;
        let msaa_samples = if flags.sample_count_supported(4) { 4 } else { 1 };

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("inventia_viewport_wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders.wgsl").into()),
        });

        let cam_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("inventia_cam_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let make_cam = |label: &str| {
            let buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: core::mem::size_of::<GpuCameraUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &cam_bgl,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() }],
            });
            (buf, bg)
        };
        let (camera_buffer, camera_bind_group) = make_cam("inventia_cam_ubo");
        let (secondary_camera_buffer, secondary_camera_bind_group) = make_cam("inventia_secondary_cam_ubo");

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("inventia_vp_layout"),
            bind_group_layouts: &[&cam_bgl],
            push_constant_ranges: &[],
        });

        let (opaque_pipeline, alpha_pipeline) = build_mesh_pipelines(device, &pipeline_layout, &shader, color_format, msaa_samples);
        let line_pipeline = build_line_pipeline(device, &pipeline_layout, &shader, color_format, msaa_samples, false);
        let point_pipeline = build_point_pipeline(device, &pipeline_layout, &shader, color_format, msaa_samples, false);
        let xray_line_pipeline = build_line_pipeline(device, &pipeline_layout, &shader, color_format, msaa_samples, true);
        let xray_point_pipeline = build_point_pipeline(device, &pipeline_layout, &shader, color_format, msaa_samples, true);

        let w = width.max(1);
        let h = height.max(1);
        let (msaa_view, depth_view) = create_attachments(device, color_format, w, h, msaa_samples);
        let gpu_scene = scene_gpu::GpuScene::new(device, color_format, msaa_samples, &camera_buffer, &secondary_camera_buffer);
        let composite_bgl = build_composite_bgl(device);
        let composite_pipeline = build_composite_pipeline(device, &composite_bgl, color_format);
        let (frame_view, frame_bind_group) = create_frame_cache(device, &composite_bgl, color_format, w, h);

        Self {
            background_rgb: [0.24, 0.26, 0.29],
            opaque_pipeline,
            alpha_pipeline,
            line_pipeline,
            point_pipeline,
            xray_line_pipeline,
            xray_point_pipeline,
            camera_buffer,
            camera_bind_group,
            secondary_camera_buffer,
            secondary_camera_bind_group,
            msaa_samples,
            color_format,
            size_px: (w, h),
            msaa_view,
            depth_view,
            opaque_vb: None,
            opaque_ib: None,
            opaque_index_count: 0,
            alpha_vb: None,
            alpha_ib: None,
            alpha_index_count: 0,
            line_vb: None,
            line_ranges: LayerRanges::default(),
            point_vb: None,
            point_ranges: LayerRanges::default(),
            overlay_bounds: None,
            gpu_scene,
            composite_pipeline,
            composite_bgl,
            frame_view,
            frame_bind_group,
            frame_key: None,
        }
    }

    pub fn set_background_color(&mut self, rgb: [f32; 3]) {
        self.background_rgb = rgb;
    }

    /// MSAA sample count used by every pipeline and attachment (4 when supported).
    pub fn msaa_samples(&self) -> u32 {
        self.msaa_samples
    }

    pub fn resize(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.size_px == (w, h) {
            return;
        }
        self.size_px = (w, h);
        let (msaa, depth) = create_attachments(device, self.color_format, w, h, self.msaa_samples);
        self.msaa_view = msaa;
        self.depth_view = depth;
        (self.frame_view, self.frame_bind_group) = create_frame_cache(device, &self.composite_bgl, self.color_format, w, h);
        self.frame_key = None;
    }

    /// Forces the next [`Self::render_ex`] to run the 3D passes (the frame cache is otherwise
    /// invalidated automatically by camera, viewport, background, overlay, scene and
    /// highlight changes).
    pub fn invalidate_frame(&mut self) {
        self.frame_key = None;
    }

    /// Chunk limits matching this device's arena sizes (pass to `RetainedScene`).
    pub fn chunk_limits(&self) -> ChunkLimits {
        self.gpu_scene.chunk_limits()
    }

    /// Uploads ready meshes (bounded by `upload_budget_bytes`), frees evicted ones and writes
    /// changed instance records / selection keys. Cheap when nothing changed. Returns the
    /// number of meshes that became resident (call `RetainedScene::sync` again to draw them).
    pub fn sync_retained_scene(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, scene: &mut RetainedScene, upload_budget_bytes: u64) -> usize {
        self.gpu_scene.apply(device, queue, scene, upload_budget_bytes)
    }

    /// Hover / active highlight of the instanced scene, keyed by
    /// [`RetainedScene::gpu_key`]. Set it every frame (cheap; uploaded only on change).
    pub fn set_instance_highlight(&mut self, highlight: InstanceHighlight) {
        self.gpu_scene.set_highlight(&highlight);
    }

    /// World bounds of everything drawn (visible instances + overlay). The renderer fits the
    /// orthographic depth slab to it; set `OrbitCamera::scene_bounds` to the same value for
    /// pick rays that start exactly on the drawn near plane.
    pub fn scene_bounds(&self) -> Option<Aabb3> {
        union_bounds(self.gpu_scene.world_bounds(), self.overlay_bounds)
    }

    /// The camera actually used for drawing (scene bounds filled in).
    pub fn draw_camera(&self, camera: &OrbitCamera) -> OrbitCamera {
        let mut cam = camera.clone();
        cam.scene_bounds = union_bounds(camera.scene_bounds, self.scene_bounds());
        cam
    }

    /// Counters of the last rendered frame (draw calls, instances, culling, uploads).
    pub fn scene_frame_stats(&self) -> &SceneFrameStats {
        self.gpu_scene.last_frame_stats()
    }

    /// Replaces the dynamic overlay (sketches, datums, previews, section caps, points).
    pub fn upload_dynamic_overlay(&mut self, device: &wgpu::Device, geom: &BuiltGpuGeometry) {
        let vb = |label: &str, data: &[u8], usage| device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some(label), contents: data, usage });
        let tri = |verts: &[inventia_math::GpuMeshVertex], idx: &[u32], name: &str| {
            (!verts.is_empty() && !idx.is_empty()).then(|| {
                (
                    vb(name, bytemuck::cast_slice(verts), wgpu::BufferUsages::VERTEX),
                    vb(name, bytemuck::cast_slice(idx), wgpu::BufferUsages::INDEX),
                )
            })
        };
        let (ovb, oib) = tri(&geom.opaque_verts, &geom.opaque_indices, "overlay_opaque").unzip();
        self.opaque_vb = ovb;
        self.opaque_ib = oib;
        self.opaque_index_count = geom.opaque_indices.len() as u32;
        let (avb, aib) = tri(&geom.alpha_verts, &geom.alpha_indices, "overlay_alpha").unzip();
        self.alpha_vb = avb;
        self.alpha_ib = aib;
        self.alpha_index_count = geom.alpha_indices.len() as u32;
        self.line_ranges = LayerRanges::new(geom.line_verts.len() as u32, &geom.xray_line_ranges);
        self.line_vb = (!geom.line_verts.is_empty()).then(|| vb("overlay_lines", bytemuck::cast_slice(&geom.line_verts), wgpu::BufferUsages::VERTEX));
        self.point_ranges = LayerRanges::new(geom.points.len() as u32, &geom.xray_point_ranges);
        self.point_vb = (!geom.points.is_empty()).then(|| vb("overlay_points", bytemuck::cast_slice(&geom.points), wgpu::BufferUsages::VERTEX));
        self.overlay_bounds = geometry_bounds(geom);
        self.frame_key = None;
    }

    fn draw_layers<'a>(&'a self, rpass: &mut wgpu::RenderPass<'a>, secondary: bool, stats: &mut SceneFrameStats) {
        let cam_bg = if secondary { &self.secondary_camera_bind_group } else { &self.camera_bind_group };
        self.gpu_scene.draw_opaque(rpass, secondary, stats);
        if let (Some(vb), Some(ib)) = (&self.opaque_vb, &self.opaque_ib) {
            rpass.set_pipeline(&self.opaque_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, vb.slice(..));
            rpass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
            rpass.draw_indexed(0..self.opaque_index_count, 0, 0..1);
            stats.draw_calls += 1;
        }
        self.gpu_scene.draw_edges(rpass, secondary, stats);
        if let Some(lvb) = &self.line_vb
            && !self.line_ranges.depth.is_empty()
        {
            rpass.set_pipeline(&self.line_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, lvb.slice(..));
            for r in &self.line_ranges.depth {
                rpass.draw(r.clone(), 0..1);
                stats.draw_calls += 1;
            }
        }
        self.gpu_scene.draw_alpha(rpass, secondary, stats);
        if let (Some(vb), Some(ib)) = (&self.alpha_vb, &self.alpha_ib) {
            rpass.set_pipeline(&self.alpha_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, vb.slice(..));
            rpass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
            rpass.draw_indexed(0..self.alpha_index_count, 0, 0..1);
            stats.draw_calls += 1;
        }
        if let Some(pvb) = &self.point_vb
            && !self.point_ranges.depth.is_empty()
        {
            rpass.set_pipeline(&self.point_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, pvb.slice(..));
            for r in &self.point_ranges.depth {
                rpass.draw(0..6, r.clone());
                stats.draw_calls += 1;
            }
        }
        // X-ray layer last: sketches stay visible through parts.
        if let Some(lvb) = &self.line_vb
            && !self.line_ranges.xray.is_empty()
        {
            rpass.set_pipeline(&self.xray_line_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, lvb.slice(..));
            for r in &self.line_ranges.xray {
                rpass.draw(r.clone(), 0..1);
                stats.draw_calls += 1;
            }
        }
        if let Some(pvb) = &self.point_vb
            && !self.point_ranges.xray.is_empty()
        {
            rpass.set_pipeline(&self.xray_point_pipeline);
            rpass.set_bind_group(0, cam_bg, &[]);
            rpass.set_vertex_buffer(0, pvb.slice(..));
            for r in &self.point_ranges.xray {
                rpass.draw(0..6, r.clone());
                stats.draw_calls += 1;
            }
        }
    }

    fn begin_pass<'a>(&'a self, encoder: &'a mut wgpu::CommandEncoder, target_view: &'a wgpu::TextureView, label: &str) -> wgpu::RenderPass<'a> {
        let clear = wgpu::Color {
            r: f64::from(self.background_rgb[0]),
            g: f64::from(self.background_rgb[1]),
            b: f64::from(self.background_rgb[2]),
            a: 1.0,
        };
        let (color_view, resolve_target) = match &self.msaa_view {
            Some(msaa) => (msaa, Some(target_view)),
            None => (target_view, None),
        };
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.depth_view,
                depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(DEPTH_CLEAR), store: wgpu::StoreOp::Store }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        })
    }

    /// Draws one view. `hovered_face_id` / `selected_face_id` / `hovered_edge_id` only apply
    /// to overlay geometry (sketch / preview ids); instanced parts are highlighted through
    /// [`Self::set_instance_highlight`].
    ///
    /// Frame cache: the 3D passes render into an offscreen resolved texture that is
    /// then composited onto `target_view` (same size as the renderer). When nothing the frame
    /// depends on changed since (camera uniform incl. hover ids / section / viewport,
    /// background, overlay upload, retained scene content, instance highlight), only the
    /// composite runs ([`FramePath::Composite`]): mouse moves that change nothing cost one blit.
    #[allow(clippy::too_many_arguments)]
    pub fn render_ex(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        camera: &OrbitCamera,
        hovered_face_id: u32,
        selected_face_id: u32,
        hovered_edge_id: u32,
        section: SectionViewConfig,
    ) -> FramePath {
        let vp_size = Vec2::new(self.size_px.0 as f32, self.size_px.1 as f32);
        let cam = self.draw_camera(camera);
        let ubo = camera_uniform(&cam, vp_size, hovered_face_id, selected_face_id, hovered_edge_id, section);
        let mut key_camera = [0u8; core::mem::size_of::<GpuCameraUniform>()];
        key_camera.copy_from_slice(bytemuck::bytes_of(&ubo));
        let key = FrameKey {
            camera: key_camera,
            background: self.background_rgb.map(f32::to_bits),
            size_px: self.size_px,
            scene_generation: self.gpu_scene.content_generation(),
        };
        let path = if self.frame_key == Some(key) { FramePath::Composite } else { FramePath::Full };
        if path == FramePath::Full {
            self.gpu_scene.prepare_runs(&cam, vp_size, true);
            self.gpu_scene.flush_highlight(queue);
            queue.write_buffer(&self.camera_buffer, 0, bytemuck::bytes_of(&ubo));
            let mut stats = SceneFrameStats::default();
            {
                let mut rpass = self.begin_pass(encoder, &self.frame_view, "inventia_3d_pass");
                self.draw_layers(&mut rpass, false, &mut stats);
            }
            self.gpu_scene.end_frame(stats);
            self.frame_key = Some(key);
        }
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("inventia_composite_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        rpass.set_pipeline(&self.composite_pipeline);
        rpass.set_bind_group(0, &self.frame_bind_group, &[]);
        rpass.draw(0..3, 0..1);
        path
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_split_ex(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        left_camera: &OrbitCamera,
        right_camera: &OrbitCamera,
        hovered_face_id: u32,
        selected_face_id: u32,
        hovered_edge_id: u32,
        section: SectionViewConfig,
    ) {
        let total_w = self.size_px.0 as f32;
        let h = self.size_px.1 as f32;
        let half_w = (total_w * 0.5).floor().max(1.0);
        let right_w = (total_w - half_w).max(1.0);
        let left = self.draw_camera(left_camera);
        let right = self.draw_camera(right_camera);
        // Culling is per camera; the split view draws every visible instance instead.
        self.gpu_scene.prepare_runs(&left, Vec2::new(half_w, h), false);
        self.gpu_scene.flush_highlight(queue);
        let left_ubo = camera_uniform(&left, Vec2::new(half_w, h), hovered_face_id, selected_face_id, hovered_edge_id, section);
        let right_ubo = camera_uniform(&right, Vec2::new(right_w, h), hovered_face_id, selected_face_id, hovered_edge_id, section);
        queue.write_buffer(&self.camera_buffer, 0, bytemuck::bytes_of(&left_ubo));
        queue.write_buffer(&self.secondary_camera_buffer, 0, bytemuck::bytes_of(&right_ubo));

        let (half_w_u32, right_w_u32, h_u32) = (half_w as u32, right_w as u32, self.size_px.1);
        let mut stats = SceneFrameStats::default();
        {
            let mut rpass = self.begin_pass(encoder, target_view, "inventia_split_3d_pass");
            rpass.set_viewport(0.0, 0.0, half_w, h, 0.0, 1.0);
            rpass.set_scissor_rect(0, 0, half_w_u32, h_u32);
            self.draw_layers(&mut rpass, false, &mut stats);
            rpass.set_viewport(half_w, 0.0, right_w, h, 0.0, 1.0);
            rpass.set_scissor_rect(half_w_u32.min(self.size_px.0 - 1), 0, right_w_u32, h_u32);
            self.draw_layers(&mut rpass, true, &mut stats);
        }
        self.gpu_scene.end_frame(stats);
        // The split view draws straight to the target and rewrites the camera buffers.
        self.frame_key = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_wgsl(src: &str) {
        let module = wgpu::naga::front::wgsl::parse_str(src).expect("WGSL parses");
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("WGSL validates");
    }

    #[test]
    fn wgsl_shaders_validate_with_naga() {
        validate_wgsl(include_str!("shaders.wgsl"));
        validate_wgsl(include_str!("instanced.wgsl"));
        validate_wgsl(include_str!("composite.wgsl"));
    }

    #[test]
    fn host_shared_layout_sizes() {
        use crate::scene_cache::{GpuEdgeVertex, GpuInstanceRecord, GpuSceneVertex, GpuSelectionUniform};
        assert_eq!(core::mem::size_of::<GpuSceneVertex>(), 32);
        assert_eq!(core::mem::size_of::<GpuEdgeVertex>(), 16);
        assert_eq!(core::mem::size_of::<GpuInstanceRecord>(), 96);
        // WGSL: vec4<u32> counts + array<vec4<u32>, 128>.
        assert_eq!(core::mem::size_of::<GpuSelectionUniform>(), 16 + 128 * 16);
        assert_eq!(core::mem::size_of::<crate::scene_cache::GpuHighlightUniform>(), 32);
        assert_eq!(core::mem::size_of::<GpuCameraUniform>(), 128);
        assert_eq!(core::mem::size_of::<inventia_math::GpuPointSprite>(), 48);
        assert_eq!(core::mem::offset_of!(GpuInstanceRecord, color), 64);
        assert_eq!(core::mem::offset_of!(GpuInstanceRecord, ids), 80);
    }
}
