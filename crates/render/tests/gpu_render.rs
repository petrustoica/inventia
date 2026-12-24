//! Headless GPU pixel tests of the viewport renderer.
//!
//! Every test renders into an offscreen `Rgba8Unorm` texture, reads it back and asserts on
//! pixels. An adapter is requested on every backend, then with `force_fallback_adapter`
//! (WARP on Windows, lavapipe / llvmpipe elsewhere). Only when no adapter exists at all is a
//! test skipped, and it says so loudly.

use glam::{Mat4, Vec3};
use inventia_math::{Aabb3, DVec3, GpuPointSprite, Vec2};
use inventia_protocol::{BRepSceneMesh, EdgePolyline};
use inventia_render::scene_builder::point_sprite;
use inventia_render::{
    BuiltGpuGeometry, CadViewportRenderer, ChunkLimits, DrawableDesc, DrawableKind, InstanceHighlight, OrbitCamera,
    RetainedScene, SceneConfig, SceneSyncInput, SectionViewConfig,
};

const W: u32 = 256;
const H: u32 = 256;
const FMT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const BG: [f32; 3] = [0.24, 0.26, 0.29];
const TOP_FACE: u32 = 5;

struct Gpu {
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn gpu() -> Option<Gpu> {
    let only = std::env::var("INVENTIA_GPU_TEST_BACKENDS").ok().map(|s| wgpu::Backends::from_comma_list(&s));
    let attempts: [(wgpu::Backends, bool); 4] = [
        (wgpu::Backends::all(), false),
        (wgpu::Backends::all(), true),
        (wgpu::Backends::DX12, true),
        (wgpu::Backends::GL, false),
    ];
    // `INVENTIA_GPU_TEST_FALLBACK=1` forces the software adapter (WARP / lavapipe).
    let force_fallback = std::env::var_os("INVENTIA_GPU_TEST_FALLBACK").is_some();
    for (backends, fallback) in attempts {
        if force_fallback && !fallback {
            continue;
        }
        let backends = only.unwrap_or(backends);
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() });
        let Some(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: fallback,
        })) else {
            continue;
        };
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None)) else {
            continue;
        };
        let info = adapter.get_info();
        println!("[gpu-test] adapter: {} ({:?}, {:?}, fallback={fallback})", info.name, info.backend, info.device_type);
        return Some(Gpu { adapter, device, queue });
    }
    println!("[gpu-test] SKIPPED: no wgpu adapter (not even a software fallback) on this machine");
    None
}

/// Axis-aligned cube `[-h, h]^3` with per-face normals, face ids 1..=6 (+X, -X, +Y, -Y, +Z, -Z)
/// and the 12 box edges (edge ids 101..=112).
fn cube(h: f32) -> BRepSceneMesh {
    let mut m = BRepSceneMesh::default();
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
    ];
    for (fi, (n, u, v)) in faces.iter().enumerate() {
        let (n, u, v) = (Vec3::from_array(*n), Vec3::from_array(*u), Vec3::from_array(*v));
        let base = m.positions_mm.len() as u32;
        for (a, b) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            m.positions_mm.push(((n + u * a + v * b) * h).to_array());
            m.normals.push(n.to_array());
            m.vertex_face_ids.push(fi as u32 + 1);
        }
        // CCW seen from outside (u x v = n).
        m.indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    let c = |x: f32, y: f32, z: f32| [x * h, y * h, z * h];
    for (k, (a, b)) in [
        (c(-1., -1., -1.), c(1., -1., -1.)),
        (c(1., -1., -1.), c(1., 1., -1.)),
        (c(1., 1., -1.), c(-1., 1., -1.)),
        (c(-1., 1., -1.), c(-1., -1., -1.)),
        (c(-1., -1., 1.), c(1., -1., 1.)),
        (c(1., -1., 1.), c(1., 1., 1.)),
        (c(1., 1., 1.), c(-1., 1., 1.)),
        (c(-1., 1., 1.), c(-1., -1., 1.)),
        (c(-1., -1., -1.), c(-1., -1., 1.)),
        (c(1., -1., -1.), c(1., -1., 1.)),
        (c(1., 1., -1.), c(1., 1., 1.)),
        (c(-1., 1., -1.), c(-1., 1., 1.)),
    ]
    .into_iter()
    .enumerate()
    {
        let eid = 101 + k as u32;
        m.edges.push(EdgePolyline { edge_id: eid, part_id: 1, local_edge_index: eid - 100, points_mm: vec![a, b] });
    }
    m.bounds = Some(Aabb3::from_points(m.positions_mm.iter().map(|p| Vec3::from_array(*p))));
    m
}

fn translated(mut m: BRepSceneMesh, t: Vec3) -> BRepSceneMesh {
    for p in &mut m.positions_mm {
        *p = (Vec3::from_array(*p) + t).to_array();
    }
    for e in &mut m.edges {
        for p in &mut e.points_mm {
            *p = (Vec3::from_array(*p) + t).to_array();
        }
    }
    m.bounds = Some(Aabb3::from_points(m.positions_mm.iter().map(|p| Vec3::from_array(*p))));
    m
}

fn inst<'a>(id: u64, mesh: &'a BRepSceneMesh, part: u32, model: Mat4, color: [f32; 4]) -> DrawableDesc<'a> {
    DrawableDesc {
        kind: DrawableKind::Instance { instance_id: id },
        source_tab: 1,
        source_part: part,
        mesh,
        model,
        color,
        visible: true,
        transparent: false,
        selected: false,
        highlight_edges: false,
    }
}

/// Top view (looking down -Z, +X right, +Y up), `half_h` mm half height.
fn top_cam(half_h: f32, ortho: bool) -> OrbitCamera {
    let mut cam = OrbitCamera { orthographic: ortho, ..Default::default() };
    cam.set_view_direction(Vec3::Z);
    cam.distance_mm = half_h / (0.5 * cam.fov_y_rad).tan();
    cam
}

struct Frame {
    rgba: Vec<u8>,
}

impl Frame {
    fn px(&self, x: u32, y: u32) -> [f32; 3] {
        let i = ((y * W + x) * 4) as usize;
        [self.rgba[i] as f32 / 255.0, self.rgba[i + 1] as f32 / 255.0, self.rgba[i + 2] as f32 / 255.0]
    }
    /// Pixel of a world point under an orthographic top camera centered at the origin.
    fn at(&self, cam: &OrbitCamera, p: Vec3) -> [f32; 3] {
        let s = cam.world_to_screen(p.to_array(), Vec2::new(W as f32, H as f32)).expect("on screen");
        self.px(s.x as u32, s.y as u32)
    }
}

fn near(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

struct Harness {
    gpu: Gpu,
    renderer: CadViewportRenderer,
    target: wgpu::Texture,
    readback: wgpu::Buffer,
}

impl Harness {
    fn new() -> Option<Self> {
        let gpu = gpu()?;
        let mut renderer = CadViewportRenderer::new(&gpu.adapter, &gpu.device, FMT, W, H);
        renderer.set_background_color(BG);
        println!("[gpu-test] msaa samples: {}", renderer.msaa_samples());
        let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gpu_test_target"),
            size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FMT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gpu_test_readback"),
            size: (W * H * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Some(Self { gpu, renderer, target, readback })
    }

    fn scene(&self) -> RetainedScene {
        RetainedScene::new(SceneConfig { workers: 0, chunk_limits: self.renderer.chunk_limits(), ..Default::default() })
    }

    /// Syncs twice (ingest -> upload -> draw) so every mesh is resident.
    fn sync(&mut self, scene: &mut RetainedScene, input: &SceneSyncInput<'_>) {
        scene.sync(input);
        self.renderer.sync_retained_scene(&self.gpu.device, &self.gpu.queue, scene, u64::MAX);
        scene.sync(input);
        self.renderer.sync_retained_scene(&self.gpu.device, &self.gpu.queue, scene, u64::MAX);
    }

    fn render(&mut self, cam: &OrbitCamera, section: SectionViewConfig) -> Frame {
        let view = self.target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.renderer.render_ex(&self.gpu.queue, &mut enc, &view, cam, 0, 0, 0, section);
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &self.target, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(W * 4), rows_per_image: Some(H) },
            },
            wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        );
        self.gpu.queue.submit(Some(enc.finish()));
        let slice = self.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
        self.gpu.device.poll(wgpu::Maintain::Wait);
        let rgba = slice.get_mapped_range().to_vec();
        self.readback.unmap();
        Frame { rgba }
    }
}

const RED: [f32; 4] = [0.80, 0.10, 0.10, 1.0];
const GREEN: [f32; 4] = [0.15, 0.70, 0.20, 1.0];
const YELLOW: [f32; 4] = [0.90, 0.85, 0.10, 1.0];
const BLUE: [f32; 4] = [0.10, 0.20, 0.95, 1.0];

#[test]
fn instanced_scene_pixels_depth_selection_highlight_and_points() {
    let Some(mut h) = Harness::new() else { return };
    let cube = cube(10.0);
    // Salted instance ids whose low 32 (and low 12) bits are identical.
    let id_a = (1u64 << 32) | 5;
    let id_b = (2u64 << 32) | 5;
    let rot45 = Mat4::from_rotation_z(std::f32::consts::FRAC_PI_4);
    let mirror_x = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let mut drawables = vec![
        inst(id_a, &cube, 1, Mat4::from_translation(Vec3::new(-40.0, 0.0, 0.0)), RED),
        inst(id_b, &cube, 1, Mat4::from_translation(Vec3::new(40.0, 0.0, 0.0)) * rot45, RED),
        // Below A, drawn after it: only a broken depth test would show it.
        inst(77, &cube, 1, Mat4::from_translation(Vec3::new(-40.0, 0.0, -30.0)), YELLOW),
        inst(79, &cube, 1, Mat4::from_translation(Vec3::new(-40.0, -60.0, 0.0)) * mirror_x, GREEN),
        inst(80, &cube, 1, Mat4::from_translation(Vec3::new(40.0, -60.0, 0.0)), GREEN),
    ];
    let mut glass = inst(78, &cube, 1, Mat4::from_translation(Vec3::new(0.0, 60.0, 0.0)), BLUE);
    glass.transparent = true;
    drawables.push(glass);

    let mut scene = h.scene();
    let input = SceneSyncInput { generation: 1, drawables: drawables.clone(), ..Default::default() };
    h.sync(&mut scene, &input);
    assert_eq!(scene.records().len(), 6);

    let cam = top_cam(100.0, true);
    let f = h.render(&cam, SectionViewConfig::default());
    let a = f.at(&cam, Vec3::new(-40.0, 0.0, 0.0));
    let b = f.at(&cam, Vec3::new(40.0, 0.0, 0.0));
    let bg = f.px(3, 3);
    let glass_px = f.at(&cam, Vec3::new(0.0, 60.0, 0.0));
    let mirrored = f.at(&cam, Vec3::new(-40.0, -60.0, 0.0));
    let plain = f.at(&cam, Vec3::new(40.0, -60.0, 0.0));
    let stats = h.renderer.scene_frame_stats().clone();
    println!("[gpu-test] bg {bg:?} A {a:?} B {b:?} glass {glass_px:?} mirrored {mirrored:?} plain {plain:?} stats {stats:?}");

    assert!(near(bg, BG, 0.02), "background {bg:?}");
    assert!(a[0] > 0.6 && a[1] < 0.3 && a[2] < 0.3, "A top must be red (not the yellow cube below): {a:?}");
    assert!(near(a, b, 0.03), "A and B share mesh + color: {a:?} vs {b:?}");
    assert!(glass_px[2] > bg[2] + 0.1 && glass_px[2] < 0.9 && glass_px[0] < bg[0], "transparent blue over background: {glass_px:?}");
    assert!((lum(mirrored) - lum(plain)).abs() < 0.04, "mirrored instance lit like the plain one: {mirrored:?} vs {plain:?}");
    assert_eq!(stats.instances_drawn, 6);

    // Edges: A's back edge (y = +10, between pixel centers) is drawn dark in front of its top face.
    let s = cam.world_to_screen([-40.0, 10.0, 10.0], Vec2::new(W as f32, H as f32)).expect("edge on screen");
    let col: Vec<[f32; 3]> = (s.y as u32 - 2..=s.y as u32 + 2).map(|y| f.px(s.x as u32, y)).collect();
    println!("[gpu-test] edge column around y={}: {col:?}", s.y);
    let darkest = col.iter().map(|c| lum(*c)).fold(1.0f32, f32::min);
    assert!(darkest < 0.7 * lum(bg).min(lum(a)), "edge line visible: {darkest}");

    // Hover A's top face: only A is tinted, B (same mesh, colliding id bits) stays identical.
    let key_a = scene.gpu_key(DrawableKind::Instance { instance_id: id_a }, TOP_FACE).expect("A drawn");
    h.renderer.set_instance_highlight(InstanceHighlight { hovered_face: Some(key_a), ..Default::default() });
    let f = h.render(&cam, SectionViewConfig::default());
    let (a_h, b_h) = (f.at(&cam, Vec3::new(-40.0, 0.0, 0.0)), f.at(&cam, Vec3::new(40.0, 0.0, 0.0)));
    println!("[gpu-test] hover A: A {a_h:?} B {b_h:?}");
    assert!(a_h[2] > a[2] + 0.15, "A hover tint: {a:?} -> {a_h:?}");
    assert!(near(b_h, b, 0.004), "B must not be tinted: {b:?} -> {b_h:?}");
    h.renderer.set_instance_highlight(InstanceHighlight::default());

    // Select B's top face through the typed selection: only B turns orange.
    let sel = [(DrawableKind::Instance { instance_id: id_b }, TOP_FACE)];
    h.sync(&mut scene, &SceneSyncInput { selected_faces: &sel, ..input.clone() });
    let f = h.render(&cam, SectionViewConfig::default());
    let (a_s, b_s) = (f.at(&cam, Vec3::new(-40.0, 0.0, 0.0)), f.at(&cam, Vec3::new(40.0, 0.0, 0.0)));
    println!("[gpu-test] select B: A {a_s:?} B {b_s:?}");
    assert!(near(a_s, a, 0.004), "A unchanged: {a:?} -> {a_s:?}");
    assert!(b_s[1] > 0.5 && b_s[0] > 0.85 && b_s[2] < 0.4, "B selected orange: {b_s:?}");

    // World-space section plane x <= 0 keeps A (x = -40), clips B (x = +40).
    let section = SectionViewConfig { enabled: true, normal: Vec3::X, offset_mm: 0.0 };
    h.sync(&mut scene, &input);
    let f = h.render(&cam, section);
    let (a_c, b_c) = (f.at(&cam, Vec3::new(-40.0, 0.0, 0.0)), f.at(&cam, Vec3::new(40.0, 0.0, 0.0)));
    println!("[gpu-test] section x>0 clipped: A {a_c:?} B {b_c:?}");
    assert!(near(a_c, a, 0.01), "A kept: {a_c:?}");
    assert!(near(b_c, BG, 0.03), "B (rotated instance) clipped in world space: {b_c:?}");

    // Screen-space point marker: filled disc of constant pixel radius at any zoom.
    let mut overlay = BuiltGpuGeometry::default();
    let p_world = [0.0, -12.0, 0.0];
    overlay.points.push(GpuPointSprite { outline: [0.0, 0.0, 0.0, 0.0], ..point_sprite(p_world, 5.0, [1.0, 0.0, 1.0, 1.0]) });
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &overlay);
    for half in [100.0, 25.0] {
        let cam = top_cam(half, true);
        let f = h.render(&cam, SectionViewConfig::default());
        let s = cam.world_to_screen(p_world, Vec2::new(W as f32, H as f32)).expect("point on screen");
        let (cx, cy) = (s.x as u32, s.y as u32);
        let center = f.px(cx, cy);
        let inside = f.px(cx + 3, cy);
        let outside = f.px(cx + 8, cy);
        println!("[gpu-test] point (half {half}): center {center:?} r3 {inside:?} r8 {outside:?}");
        assert!(near(center, [1.0, 0.0, 1.0], 0.05), "point fill: {center:?}");
        assert!(near(inside, [1.0, 0.0, 1.0], 0.05), "3 px from center is inside the 5 px disc: {inside:?}");
        assert!(!near(outside, [1.0, 0.0, 1.0], 0.3), "8 px from center is outside: {outside:?}");
    }
}

/// Bug 1: a 10 m scene with 1 mm parts must never be sliced by near / far planes while
/// zoomed onto one part (ortho and perspective).
#[test]
fn large_span_scene_is_not_clipped_when_zoomed_in() {
    let Some(mut h) = Harness::new() else { return };
    let small = cube(0.5); // 1 mm part
    let plate = translated(cube(1.0), Vec3::ZERO);
    let drawables = vec![
        // Directly above the zoom target, 5 m toward the viewer.
        inst(1, &small, 1, Mat4::from_translation(Vec3::new(0.0, 0.0, 5000.0)), RED),
        // The part the user zoomed onto.
        inst(2, &small, 1, Mat4::from_translation(Vec3::ZERO), GREEN),
        // A large slab 5 m below, filling the view of the perspective camera.
        inst(3, &plate, 2, Mat4::from_translation(Vec3::new(0.0, 0.0, -5000.0)) * Mat4::from_scale(Vec3::new(4000.0, 4000.0, 1.0)), YELLOW),
        // Far extents of the 10 m scene.
        inst(4, &small, 1, Mat4::from_translation(Vec3::new(5000.0, 5000.0, 0.0)), BLUE),
        inst(5, &small, 1, Mat4::from_translation(Vec3::new(-5000.0, -5000.0, 0.0)), BLUE),
    ];
    let mut scene = h.scene();
    let input = SceneSyncInput { generation: 1, drawables, ..Default::default() };
    h.sync(&mut scene, &input);
    let b = h.renderer.scene_bounds().expect("scene bounds");
    assert!(b.max.z >= 5000.0 && b.min.z <= -5000.0 && b.max.x >= 5000.0, "bounds include transformed instances: {b:?}");

    // Ortho, zoomed to a 4 mm field on the target: the part 5 m toward the viewer covers it.
    let cam = top_cam(2.0, true);
    let f = h.render(&cam, SectionViewConfig::default());
    let c = f.px(W / 2, H / 2);
    println!("[gpu-test] ortho zoomed center {c:?}");
    assert!(c[0] > 0.6 && c[1] < 0.3, "the near part (5 m up) must not be clipped by the near plane: {c:?}");

    // Perspective from just above the target looking down past it: the slab 5 m below fills
    // the view (no far plane), and the 1 mm green part is drawn in front of it.
    let mut cam = top_cam(2.0, false);
    cam.distance_mm = 20.0;
    cam.target = Vec3::new(0.0, 0.0, 0.0);
    let mut hidden_red = input.drawables.clone();
    hidden_red[0].visible = false;
    h.sync(&mut scene, &SceneSyncInput { drawables: hidden_red, ..input.clone() });
    let f = h.render(&cam, SectionViewConfig::default());
    let c = f.px(W / 2, H / 2);
    let corner = f.px(10, 10);
    println!("[gpu-test] perspective center {c:?} corner {corner:?}");
    assert!(c[1] > 0.5 && c[0] < 0.4, "1 mm part at 20 mm visible in front: {c:?}");
    assert!(corner[0] > 0.6 && corner[1] > 0.6 && corner[2] < 0.3, "slab 5 m behind must not be cut by a far plane: {corner:?}");
}

/// Bug 2 check on the drawing side: many unique meshes with distinct positions, packed into
/// shared arenas with tiny chunk limits, must appear exactly where their vertices say.
#[test]
fn many_unique_meshes_land_at_their_own_positions() {
    let Some(mut h) = Harness::new() else { return };
    let n = 30;
    let meshes: Vec<BRepSceneMesh> = (0..n)
        .map(|i| translated(cube(4.0), Vec3::new(-75.0 + (i % 6) as f32 * 30.0, -60.0 + (i / 6) as f32 * 30.0, 0.0)))
        .collect();
    let drawables: Vec<DrawableDesc> = meshes.iter().enumerate().map(|(i, m)| inst(i as u64 + 1, m, i as u32 + 1, Mat4::IDENTITY, GREEN)).collect();
    let mut scene = RetainedScene::new(SceneConfig {
        workers: 0,
        chunk_limits: ChunkLimits { max_vertices: 7, max_indices: 9, max_edge_vertices: 4 },
        ..Default::default()
    });
    let input = SceneSyncInput { generation: 1, drawables, ..Default::default() };
    h.sync(&mut scene, &input);
    let cam = top_cam(100.0, true);
    let f = h.render(&cam, SectionViewConfig::default());
    for i in 0..n {
        let c = Vec3::new(-75.0 + (i % 6) as f32 * 30.0, -60.0 + (i / 6) as f32 * 30.0, 0.0);
        let on = f.at(&cam, c);
        let off = f.at(&cam, c + Vec3::new(10.0, 10.0, 0.0));
        assert!(on[1] > 0.5 && on[0] < 0.4, "mesh {i} drawn at its own position: {on:?}");
        assert!(near(off, BG, 0.03), "nothing drawn between meshes (mesh {i}): {off:?}");
    }
    // Picking agrees with the drawing.
    let ps = scene.pick_scene();
    for i in 0..n {
        let c = DVec3::new(-75.0 + (i % 6) as f64 * 30.0, -60.0 + (i / 6) as f64 * 30.0, 0.0);
        let hit = ps.pick_face(c + DVec3::Z * 100.0, -DVec3::Z).expect("pick hit");
        assert_eq!(hit.kind, DrawableKind::Instance { instance_id: i as u64 + 1 });
        assert!((hit.hit_world_mm - (c + DVec3::Z * 4.0)).length() < 1e-4);
    }
}

/// Overlay pipelines (legacy mesh path for previews / caps, and point sprites) draw.
#[test]
fn overlay_triangle_and_point_sprite_draw() {
    let Some(mut h) = Harness::new() else { return };
    let mut overlay = BuiltGpuGeometry::default();
    overlay.points.push(point_sprite([0.0, 0.0, 0.0], 6.0, [1.0, 0.0, 1.0, 1.0]));
    let v = |x: f32, y: f32| inventia_math::GpuMeshVertex { pos_field: [x, y, 0.0, 0.0], normal_face: [0.0, 0.0, 1.0, 0.0], color: [0.0, 1.0, 0.0, 1.0] };
    overlay.opaque_verts = vec![v(30.0, 30.0), v(60.0, 30.0), v(30.0, 60.0)];
    overlay.opaque_indices = vec![0, 1, 2];
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &overlay);
    let cam = top_cam(100.0, true);
    let f = h.render(&cam, SectionViewConfig::default());
    let (pt, tri) = (f.at(&cam, Vec3::ZERO), f.at(&cam, Vec3::new(38.0, 38.0, 0.0)));
    println!("[gpu-test] overlay point {pt:?} tri {tri:?}");
    assert!(near(pt, [1.0, 0.0, 1.0], 0.05), "point sprite: {pt:?}");
    assert!(tri[1] > 0.5 && tri[0] < 0.3, "overlay triangle: {tri:?}");
}

/// Sketches stay visible through parts. A solid box sits between the camera and a
/// visible (exited) sketch on the Top plane; the sketch line and point are drawn on top of it.
#[test]
fn sketch_lines_and_points_show_through_solid_parts() {
    use inventia_math::{DatumPlane, DVec2, SketchCurve};
    use inventia_protocol::{SketchData, SketchPlaneRef};
    use inventia_render::{SketchOverlayInput, build_dynamic_overlay};

    let Some(mut h) = Harness::new() else { return };
    let cube = cube(20.0);
    let mut scene = h.scene();
    // Box spans z in [10, 50]: fully between the top camera and the sketch at z = 0.
    let input = SceneSyncInput {
        generation: 1,
        drawables: vec![inst(1, &cube, 1, Mat4::from_translation(Vec3::new(0.0, 0.0, 30.0)), RED)],
        ..Default::default()
    };
    h.sync(&mut scene, &input);

    let mut sketch = SketchData::new(7, "Behind".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![DVec2::new(-60.0, 0.3), DVec2::new(60.0, 0.3), DVec2::new(-8.0, 8.0)];
    sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
    sketch.user_points = vec![2];
    sketch.visible = true;
    let overlay = SketchOverlayInput { hovered_sketch_curve: Some(1), ..Default::default() };
    let geom = build_dynamic_overlay(&[&sketch], &overlay, None);
    assert!(!geom.xray_line_ranges.is_empty() && !geom.xray_point_ranges.is_empty(), "sketch is in the x-ray layer");
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &geom);

    let cam = top_cam(100.0, true);
    let f = h.render(&cam, SectionViewConfig::default());
    let vp = Vec2::new(W as f32, H as f32);
    let solid = f.at(&cam, Vec3::new(10.0, -10.0, 0.0));
    println!("[gpu-test] solid {solid:?}");
    assert!(solid[0] > 0.5 && solid[2] < 0.3, "the box covers the sketch area: {solid:?}");

    // Hovered sketch line (cyan) inside the box silhouette, x = 5.
    let s = cam.world_to_screen([5.0, 0.3, 0.0], vp).expect("line on screen");
    let col: Vec<[f32; 3]> = (s.y as u32 - 2..=s.y as u32 + 2).map(|y| f.px(s.x as u32, y)).collect();
    println!("[gpu-test] line column through the box: {col:?}");
    let cyan = col.iter().map(|c| c[2] - c[0]).fold(f32::MIN, f32::max);
    assert!(cyan > 0.4, "sketch line visible through the part: {col:?}");

    // User point (blue dot, 4 px) inside the box silhouette.
    let pt = f.at(&cam, Vec3::new(-8.0, 8.0, 0.0));
    println!("[gpu-test] sketch point through the box: {pt:?}");
    assert!(pt[2] > 0.8 && pt[0] < 0.4, "sketch point visible through the part: {pt:?}");
}

/// Simulation results through the overlay pipeline. A flat plate (top view) whose von
/// Mises stress rises along +X is drawn blue -> green -> red; scaling the displacement moves
/// it; fixture anchors and load arrows are drawn in their glyph colours.
#[test]
fn simulation_results_colour_map_deformation_and_glyphs() {
    use inventia_protocol::{
        SimBodyRef, SimBodyResult, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind,
        SimulationDef,
    };
    use inventia_render::{SimDisplay, SimGlyphParams, build_sim_boundary_glyphs, build_sim_result_geometry, sim_result_face_triangles};

    let Some(mut h) = Harness::new() else { return };
    let body = SimBodyRef::Part { part_id: 1 };
    // 9 x 5 nodes over x in [-40, 40], y in [-20, 20]; stress 0 -> 100 MPa and +Y
    // displacement 0 -> 30 mm along +X. Face 1 = x < 0, face 2 = x > 0.
    let (nx, ny) = (9usize, 5usize);
    let mut b = SimBodyResult::empty(body);
    for j in 0..ny {
        for i in 0..nx {
            let x = -40.0 + 80.0 * i as f32 / (nx - 1) as f32;
            let y = -20.0 + 40.0 * j as f32 / (ny - 1) as f32;
            let t = (x + 40.0) / 80.0;
            b.node_positions_mm.push([x, y, 0.0]);
            b.node_displacements_mm.push([0.0, 30.0 * t, 0.0]);
            b.node_von_mises_mpa.push(100.0 * t);
        }
    }
    let id = |i: usize, j: usize| (j * nx + i) as u32;
    for j in 0..ny - 1 {
        for i in 0..nx - 1 {
            for tri in [[id(i, j), id(i + 1, j), id(i + 1, j + 1)], [id(i, j), id(i + 1, j + 1), id(i, j + 1)]] {
                b.surface_triangle_elements.push(b.element_von_mises_mpa.len() as u32);
                b.element_von_mises_mpa.push(0.0);
                b.surface_triangles.push(tri);
                b.surface_triangle_face_ids.push(if i < (nx - 1) / 2 { 1 } else { 2 });
            }
        }
    }
    let bodies = [b];
    let cam = top_cam(60.0, true);

    let (geom, legend) = build_sim_result_geometry(&bodies, &SimDisplay::default());
    assert_eq!((legend.min, legend.max), (0.0, 100.0));
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &geom);
    let f = h.render(&cam, SectionViewConfig::default());
    let (low, mid, high) = (f.at(&cam, Vec3::new(-37.0, 0.0, 0.0)), f.at(&cam, Vec3::new(0.0, 0.0, 0.0)), f.at(&cam, Vec3::new(37.0, 0.0, 0.0)));
    println!("[gpu-test] sim colour map: low {low:?} mid {mid:?} high {high:?}");
    assert!(low[2] > 0.6 && low[0] < 0.25 && low[1] < 0.4, "low stress blue: {low:?}");
    assert!(mid[1] > 0.6 && mid[0] < 0.3 && mid[2] < 0.3, "mid stress green: {mid:?}");
    assert!(high[0] > 0.6 && high[1] < 0.4 && high[2] < 0.25, "high stress red: {high:?}");

    // Deformed at true scale: the right end moves ~28 mm up (+Y).
    let (geom, _) = build_sim_result_geometry(&bodies, &SimDisplay { deformation_scale: 1.0, ..Default::default() });
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &geom);
    let f = h.render(&cam, SectionViewConfig::default());
    let (vacated, reached) = (f.at(&cam, Vec3::new(35.0, -17.0, 0.0)), f.at(&cam, Vec3::new(35.0, 40.0, 0.0)));
    println!("[gpu-test] sim deformed: vacated {vacated:?} reached {reached:?}");
    assert!(near(vacated, BG, 0.03), "undeformed area is empty once deformed: {vacated:?}");
    assert!(reached[0] > 0.6 && reached[2] < 0.25, "deformed right end is drawn (red): {reached:?}");

    // Glyphs only (on the background): anchors on face 1, force arrows (+X) on face 2.
    let def = SimulationDef {
        fixtures: vec![SimFixture { id: 1, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body, face_id: 1 }] }],
        loads: vec![SimLoad {
            id: 2,
            name: "Pull".into(),
            kind: SimLoadKind::Force { faces: vec![SimFaceRef { body, face_id: 2 }], direction: SimForceDirection::Vector { dir: [1.0, 0.0, 0.0] }, magnitude_n: 50.0 },
        }],
        ..Default::default()
    };
    let faces = sim_result_face_triangles(&bodies, 0.0);
    let glyphs = build_sim_boundary_glyphs(&def, &faces, &SimGlyphParams { glyph_size_mm: 10.0, max_glyphs_per_face: 6, gravity_anchor: None });
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &glyphs);
    let f = h.render(&cam, SectionViewConfig::default());
    let (mut fixture_px, mut load_px, mut misplaced) = (0, 0, 0);
    for y in 0..H {
        for x in 0..W {
            let c = f.px(x, y);
            let is_fixture = c[1] > 0.4 && c[1] > c[0] + 0.2 && c[1] > c[2] + 0.1;
            let is_load = c[0] > 0.45 && c[2] > 0.45 && c[1] < 0.3;
            let left = x < W / 2;
            if is_fixture {
                fixture_px += 1;
                misplaced += usize::from(!left);
            }
            if is_load {
                load_px += 1;
            }
        }
    }
    println!("[gpu-test] sim glyph pixels: fixture {fixture_px} load {load_px} misplaced fixture {misplaced}");
    assert!(fixture_px > 20, "fixture anchors drawn: {fixture_px}");
    assert!(load_px > 20, "load arrows drawn: {load_px}");
    assert_eq!(misplaced, 0, "anchors only on the fixed (left) face");

    // Results + glyphs merged into one overlay: both still drawn.
    let (mut merged, _) = build_sim_result_geometry(&bodies, &SimDisplay::default());
    merged.append(&glyphs);
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &merged);
    let f = h.render(&cam, SectionViewConfig::default());
    let low = f.at(&cam, Vec3::new(-37.0, 0.0, 0.0));
    assert!(low[2] > 0.6 && low[0] < 0.25, "results under the glyphs: {low:?}");
}

/// A mate reference behind a solid box (seen from the top) is still drawn: its puck ring
/// and centre dot are in the x-ray layer (depth compare `Always`, after opaque geometry).
#[test]
fn mate_reference_behind_a_box_is_visible() {
    use inventia_math::MateFrame;
    use inventia_render::{SketchOverlayInput, build_dynamic_overlay};

    let Some(mut h) = Harness::new() else { return };
    let cube = cube(20.0);
    let mut scene = h.scene();
    // Box spans z in [10, 50], the connector sits at z = 0 under its centre.
    let input = SceneSyncInput {
        generation: 1,
        drawables: vec![inst(1, &cube, 1, Mat4::from_translation(Vec3::new(0.0, 0.0, 30.0)), RED)],
        ..Default::default()
    };
    h.sync(&mut scene, &input);
    let cam = top_cam(100.0, true);
    let mc = [MateFrame { origin_local_mm: [2.0, -3.0, 0.0], ..Default::default() }];
    let overlay = SketchOverlayInput { mate_references_3d: &mc, camera_distance_mm: cam.distance_mm, ..Default::default() };
    let geom = build_dynamic_overlay(&[], &overlay, None);
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &geom);
    let f = h.render(&cam, SectionViewConfig::default());

    let solid = f.at(&cam, Vec3::new(12.0, 12.0, 0.0));
    let dot = f.at(&cam, Vec3::new(2.0, -3.0, 0.0));
    println!("[gpu-test] connector: solid {solid:?} dot {dot:?}");
    assert!(solid[0] > 0.5 && solid[2] < 0.3, "the box covers the connector: {solid:?}");
    // Centre dot: light grey fill over the red box.
    assert!(dot[1] > 0.6 && dot[2] > 0.6, "connector dot visible through the box: {dot:?}");
    // Puck ring (light grey): some pixel on the ring circle around the origin is light.
    let r = 3.5 * inventia_render::scene_builder::mate_marker_scale(cam.distance_mm);
    let ring_light = (0..32).any(|k| {
        let a = k as f32 / 32.0 * std::f32::consts::TAU;
        let c = f.at(&cam, Vec3::new(2.0 + r * a.cos(), -3.0 + r * a.sin(), 0.0));
        c[1] > 0.6 && c[2] > 0.6
    });
    assert!(ring_light, "connector puck ring visible through the box");
}

/// The renderer caches the last 3D frame. An unchanged frame only composites the
/// cache (no 3D passes) and its output equals the last full render; camera, overlay, scene
/// and highlight changes each force the full path.
#[test]
fn unchanged_frames_composite_the_cached_frame() {
    use inventia_render::FramePath;

    let Some(mut h) = Harness::new() else { return };
    let cube = cube(10.0);
    let mut scene = h.scene();
    let input = SceneSyncInput {
        generation: 1,
        drawables: vec![inst(1, &cube, 1, Mat4::IDENTITY, RED), inst(2, &cube, 1, Mat4::from_translation(Vec3::new(40.0, 0.0, 0.0)), GREEN)],
        ..Default::default()
    };
    h.sync(&mut scene, &input);
    let mut overlay = BuiltGpuGeometry::default();
    overlay.points.push(point_sprite([-40.0, 0.0, 0.0], 6.0, [1.0, 0.0, 1.0, 1.0]));
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &overlay);

    let cam = OrbitCamera { orthographic: false, distance_mm: 220.0, ..Default::default() };
    // Renders and returns (path, pixels); the target is cleared to black first so a
    // composite that drew nothing could never pass.
    let render = |h: &mut Harness, cam: &OrbitCamera| -> (FramePath, Vec<u8>) {
        let view = h.target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = h.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        drop(enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear_black"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        }));
        let path = h.renderer.render_ex(&h.gpu.queue, &mut enc, &view, cam, 0, 0, 0, SectionViewConfig::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &h.target, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &h.readback, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(W * 4), rows_per_image: Some(H) } },
            wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        );
        h.gpu.queue.submit(Some(enc.finish()));
        let slice = h.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
        h.gpu.device.poll(wgpu::Maintain::Wait);
        let rgba = slice.get_mapped_range().to_vec();
        h.readback.unmap();
        (path, rgba)
    };

    let (p0, full) = render(&mut h, &cam);
    assert_eq!(p0, FramePath::Full);
    let frame = Frame { rgba: full.clone() };
    let bg = frame.px(2, 2);
    assert!(near(bg, BG, 0.02), "full frame drawn: {bg:?}");
    let (p1, cached) = render(&mut h, &cam);
    assert_eq!(p1, FramePath::Composite, "nothing changed: composite only");
    assert!(cached == full, "composite-only output equals the last full render");
    // A no-op scene sync / unchanged highlight keeps the cache.
    h.sync(&mut scene, &input);
    h.renderer.set_instance_highlight(InstanceHighlight::default());
    assert_eq!(render(&mut h, &cam).0, FramePath::Composite);

    // Camera change.
    let mut moved = cam.clone();
    moved.orbit(Vec2::new(15.0, 0.0));
    assert_eq!(render(&mut h, &moved).0, FramePath::Full);
    assert_eq!(render(&mut h, &moved).0, FramePath::Composite);
    // Highlight change.
    let key = scene.gpu_key(DrawableKind::Instance { instance_id: 1 }, TOP_FACE).expect("drawn");
    h.renderer.set_instance_highlight(InstanceHighlight { hovered_face: Some(key), ..Default::default() });
    assert_eq!(render(&mut h, &moved).0, FramePath::Full);
    assert_eq!(render(&mut h, &moved).0, FramePath::Composite);
    // Overlay upload.
    h.renderer.upload_dynamic_overlay(&h.gpu.device, &overlay);
    assert_eq!(render(&mut h, &moved).0, FramePath::Full);
    // Scene change (instance hidden).
    let mut hidden = input.drawables.clone();
    hidden[1].visible = false;
    h.sync(&mut scene, &SceneSyncInput { drawables: hidden, ..input.clone() });
    assert_eq!(render(&mut h, &moved).0, FramePath::Full);
    // Background change.
    h.renderer.set_background_color([0.1, 0.1, 0.1]);
    assert_eq!(render(&mut h, &moved).0, FramePath::Full);
    // Explicit invalidation.
    h.renderer.invalidate_frame();
    let (p, a) = render(&mut h, &moved);
    let (q, b) = render(&mut h, &moved);
    assert_eq!((p, q), (FramePath::Full, FramePath::Composite));
    assert!(a == b, "composite equals the full render it reuses");
}
