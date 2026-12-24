#![forbid(unsafe_code)]

//! Fit: every Fit in the client (top bar Iso / Fit, view cube double click, `F`,
//! `Shift+7`) frames the model inside the VISIBLE 3D viewport (the central rect left by the
//! top bar, status bar and side panels), not the whole window, with even margins.

use inventia_math::{Aabb3, DVec3};
use inventia_render::OrbitCamera;
use inventia_render::camera::FIT_MARGIN;

use crate::ui_state::ClientUiState;

/// The visible 3D viewport inside the window, both in egui points (the camera draws over the
/// whole window; only `viewport` is not covered by panels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportRegion {
    pub window: egui::Rect,
    pub viewport: egui::Rect,
}

impl ViewportRegion {
    /// `viewport` = `ClientUiState::viewport_rect` (`None` before the first UI frame: the window).
    pub fn new(window: egui::Rect, viewport: Option<egui::Rect>) -> Self {
        let viewport = viewport.map(|v| v.intersect(window)).filter(|v| v.width() >= 1.0 && v.height() >= 1.0).unwrap_or(window);
        Self { window, viewport }
    }

    pub fn of(ctx: &egui::Context, ui: &ClientUiState) -> Self {
        Self::new(ctx.screen_rect(), ui.viewport_rect)
    }
}

/// What Fit frames: a Simulation tab's model / results, else the snapshot bounds (assemblies
/// carry them too), else what the renderer draws (`CadViewportRenderer::scene_bounds`).
pub fn fit_bounds(ui: &ClientUiState) -> Option<Aabb3> {
    if crate::simulation_tab::is_simulation_tab(&ui.snapshot) {
        return crate::simulation_tab::model_bounds(ui).or(ui.renderer_scene_bounds);
    }
    ui.snapshot.scene.bounds.filter(|b| b.is_valid()).or(ui.renderer_scene_bounds)
}

/// Fits [`fit_bounds`] into the visible viewport of `region`.
pub fn fit_view(ui: &ClientUiState, camera: &mut OrbitCamera, region: ViewportRegion) {
    fit_to_viewport(camera, fit_bounds(ui), region);
}

/// Moves the camera target within the view plane (direction, distance and projection
/// unchanged) so `point` projects to the centre of `region.viewport`: Normal-to centres its
/// target in the visible viewport as Fit does, not in the whole window.
pub fn centre_in_viewport(camera: &mut OrbitCamera, point: DVec3, region: ViewportRegion) {
    let win = region.window;
    let (ww, wh) = (f64::from(win.width().max(1.0)), f64::from(win.height().max(1.0)));
    let c = region.viewport.center();
    // The viewport centre in NDC of the full-window projection (y up).
    let cx = 2.0 * f64::from(c.x - win.left()) / ww - 1.0;
    let cy = 1.0 - 2.0 * f64::from(c.y - win.top()) / wh;
    // Half height of the view at the target's depth (orthographic: of the view volume).
    let half_h = f64::from(camera.distance_mm) * (0.5 * f64::from(camera.fov_y_rad)).tan();
    let (r, u, _) = camera.basis();
    camera.target = (point - r.as_dvec3() * (cx * half_h * ww / wh) - u.as_dvec3() * (cy * half_h)).as_vec3();
}

/// Projected screen box `(min, max)` of the 8 corners of `b` over the whole window.
#[cfg(test)]
fn projected_box(camera: &OrbitCamera, b: &Aabb3, window: inventia_math::Vec2) -> Option<(inventia_math::Vec2, inventia_math::Vec2)> {
    let mut lo = inventia_math::Vec2::splat(f32::INFINITY);
    let mut hi = inventia_math::Vec2::splat(f32::NEG_INFINITY);
    for i in 0..8 {
        let p = DVec3::new(
            f64::from(if i & 1 == 0 { b.min.x } else { b.max.x }),
            f64::from(if i & 2 == 0 { b.min.y } else { b.max.y }),
            f64::from(if i & 4 == 0 { b.min.z } else { b.max.z }),
        );
        let (s, _) = camera.project_world_to_screen(p, window)?;
        lo = lo.min(s);
        hi = hi.max(s);
    }
    Some((lo, hi))
}

/// Frames `bounds` in the current view direction so its projected box is centred in
/// `region.viewport` with a margin of [`FIT_MARGIN`] of the viewport size to the nearest pair
/// of viewport edges (the other pair gets an equal, larger margin), orthographic and
/// perspective. With no panels (viewport = window) this is exactly the renderer's fit
/// (`OrbitCamera::fit_bounds_in_view`); otherwise the same solve with the viewport
/// as an off-centre window of the camera's full-window projection. View direction, projection
/// and fov are unchanged. `None` (or an invalid box) resets like the renderer's fit.
pub fn fit_to_viewport(camera: &mut OrbitCamera, bounds: Option<Aabb3>, region: ViewportRegion) {
    let win = region.window;
    let (ww, wh) = (f64::from(win.width().max(1.0)), f64::from(win.height().max(1.0)));
    let valid = bounds.filter(|b| b.is_valid() && b.min.is_finite() && b.max.is_finite());
    let Some(mut b) = valid.filter(|_| region.viewport != win) else {
        camera.fit_bounds_in_view(bounds, (ww / wh) as f32);
        return;
    };
    // A point (or nearly) gets a small workspace around it (as the renderer's fit).
    if b.extents().length() < 1e-3 {
        b = Aabb3::from_points([b.center() - inventia_math::Vec3::splat(15.0), b.center() + inventia_math::Vec3::splat(15.0)]);
    }
    // The viewport in NDC of the full-window projection (y up): centre and fitted half sizes.
    let vp = region.viewport;
    let ndc_x = |px: f32| 2.0 * f64::from(px - win.left()) / ww - 1.0;
    let ndc_y = |py: f32| 1.0 - 2.0 * f64::from(py - win.top()) / wh;
    let fill = 1.0 - 2.0 * FIT_MARGIN;
    let (cx, hx) = (0.5 * (ndc_x(vp.left()) + ndc_x(vp.right())), 0.5 * (ndc_x(vp.right()) - ndc_x(vp.left())) * fill);
    let (cy, hy) = (0.5 * (ndc_y(vp.top()) + ndc_y(vp.bottom())), 0.5 * (ndc_y(vp.top()) - ndc_y(vp.bottom())) * fill);
    let aspect = ww / wh;
    let tan = (0.5 * f64::from(camera.fov_y_rad)).tan().max(1e-6);

    let (r, u, d) = camera.basis();
    let (r, u, d) = (r.as_dvec3(), u.as_dvec3(), d.as_dvec3());
    let corners: Vec<(f64, f64, f64)> = (0..8)
        .map(|i| {
            let p = DVec3::new(
                f64::from(if i & 1 == 0 { b.min.x } else { b.max.x }),
                f64::from(if i & 2 == 0 { b.min.y } else { b.max.y }),
                f64::from(if i & 4 == 0 { b.min.z } else { b.max.z }),
            );
            (p.dot(r), p.dot(u), p.dot(d))
        })
        .collect();
    let range = |f: fn(&(f64, f64, f64)) -> f64| {
        corners.iter().map(f).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)))
    };
    let ((x0, x1), (y0, y1), (z0, z1)) = (range(|c| c.0), range(|c| c.1), range(|c| c.2));
    let zc = 0.5 * (z0 + z1);

    let (tx, ty, dist) = if camera.orthographic {
        // NDC x = (x - tx) / (half_h * aspect), y = (y - ty) / half_h.
        let half_h = ((x1 - x0) / (2.0 * hx * aspect)).max((y1 - y0) / (2.0 * hy)).max(1e-3);
        (0.5 * (x0 + x1) - cx * half_h * aspect, 0.5 * (y0 + y1) - cy * half_h, half_h / tan)
    } else {
        // Corner `i` at view depth `D - z_i` (relative to `zc`) projects to
        // `(x_i - tx) / ((D - z_i) k)`; it lies in `[c - h, c + h]` for one `tx` iff for every
        // pair `(i, j)`: `D >= (x_i - x_j + k ((c + h) z_i - (c - h) z_j)) / (2 h k)`.
        let rel: Vec<(f64, f64, f64)> = corners.iter().map(|c| (c.0, c.1, c.2 - zc)).collect();
        let min_dist = |coord: fn(&(f64, f64, f64)) -> f64, k: f64, c: f64, h: f64| {
            let mut dmin = f64::NEG_INFINITY;
            for a in &rel {
                for e in &rel {
                    dmin = dmin.max((coord(a) - coord(e) + k * ((c + h) * a.2 - (c - h) * e.2)) / (2.0 * h * k));
                }
            }
            dmin
        };
        let z_front = rel.iter().map(|c| c.2).fold(f64::NEG_INFINITY, f64::max);
        let dist = min_dist(|c| c.0, tan * aspect, cx, hx).max(min_dist(|c| c.1, tan, cy, hy)).max(z_front + 1e-3);
        // Centre each axis on `c`: the offset where the projected extents are symmetric about it.
        let centre = |coord: fn(&(f64, f64, f64)) -> f64, k: f64, c: f64| {
            let proj = |t: f64| {
                let (mut hi, mut lo) = (f64::NEG_INFINITY, f64::INFINITY);
                for p in &rel {
                    let s = (coord(p) - t) / ((dist - p.2) * k);
                    hi = hi.max(s);
                    lo = lo.min(s);
                }
                hi + lo - 2.0 * c
            };
            // `proj` decreases in `t`; bisect its root over a range that brackets it.
            let span = rel.iter().map(|p| coord(p).abs()).fold(0.0, f64::max) + (dist + z_front.abs()) * k * (c.abs() + 1.0) + 1.0;
            let (mut a, mut z) = (-span * 4.0, span * 4.0);
            for _ in 0..200 {
                let m = 0.5 * (a + z);
                if proj(m) > 0.0 { a = m } else { z = m }
            }
            0.5 * (a + z)
        };
        (centre(|c| c.0, tan * aspect, cx), centre(|c| c.1, tan, cy), dist)
    };
    camera.target = (r * tx + u * ty + d * zc).as_vec3();
    camera.distance_mm = dist as f32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::{Vec2, Vec3};

    fn window() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))
    }

    /// Tree panel on the left, a wrapped top bar and the status bar.
    fn studio_region() -> ViewportRegion {
        ViewportRegion::new(window(), Some(egui::Rect::from_min_max(egui::pos2(245.0, 96.0), egui::pos2(1280.0, 776.0))))
    }

    fn aabb(min: [f32; 3], max: [f32; 3]) -> Aabb3 {
        Aabb3::from_points([Vec3::from_array(min), Vec3::from_array(max)])
    }

    /// The projected model is centred in the viewport, with equal margins on opposite sides and
    /// [`FIT_MARGIN`] on the tighter pair.
    pub(crate) fn assert_framed(camera: &OrbitCamera, b: &Aabb3, region: ViewportRegion, what: &str) {
        let win = Vec2::new(region.window.width(), region.window.height());
        let (lo, hi) = projected_box(camera, b, win).unwrap_or_else(|| panic!("{what}: model not in front of the camera {camera:?}"));
        let vp = region.viewport;
        let (l, r, t, btm) = (lo.x - vp.left(), vp.right() - hi.x, lo.y - vp.top(), vp.bottom() - hi.y);
        assert!((l - r).abs() < 1.0, "{what}: left {l} / right {r} margins differ");
        assert!((t - btm).abs() < 1.0, "{what}: top {t} / bottom {btm} margins differ");
        assert!(l > 0.0 && t > 0.0, "{what}: the model leaves the viewport ({l}, {t})");
        let tight = (l / vp.width()).min(t / vp.height());
        assert!((tight - FIT_MARGIN as f32).abs() < 0.01, "{what}: tightest margin {tight}");
    }

    #[test]
    fn fit_centres_the_model_in_the_visible_viewport_with_even_margins() {
        let boxes = [
            ("wide part", aabb([0.0, 0.0, 0.0], [200.0, 40.0, 10.0])),
            ("tall part", aabb([-5.0, -5.0, 0.0], [5.0, 5.0, 300.0])),
            ("assembly", aabb([120.0, -80.0, 30.0], [480.0, 160.0, 90.0])),
            ("small", aabb([1000.0, 1000.0, 1000.0], [1002.0, 1001.0, 1003.0])),
        ];
        for orthographic in [true, false] {
            for view in ["iso", "front", "top", "odd"] {
                for (name, b) in &boxes {
                    let mut cam = OrbitCamera { orthographic, ..Default::default() };
                    match view {
                        "iso" => cam.set_isometric(),
                        "front" => cam.view_datum(inventia_math::DatumPlane::Front),
                        "top" => cam.view_datum(inventia_math::DatumPlane::Top),
                        _ => cam.set_view_direction(Vec3::new(0.3, -0.8, 0.5)),
                    }
                    fit_to_viewport(&mut cam, Some(*b), studio_region());
                    assert_framed(&cam, b, studio_region(), &format!("{name}, {view}, ortho {orthographic}"));
                }
            }
        }
    }

    #[test]
    fn without_panels_the_whole_window_is_the_viewport() {
        let b = aabb([0.0, 0.0, 0.0], [50.0, 50.0, 50.0]);
        let mut cam = OrbitCamera::default();
        let region = ViewportRegion::new(window(), None);
        assert_eq!(region.viewport, window());
        fit_to_viewport(&mut cam, Some(b), region);
        assert_framed(&cam, &b, region, "no panels");
    }

    // --- Through the studio UI: every Fit caller frames the visible viewport ---

    use crate::launcher::LauncherState;
    use crate::profiler_window::ProfilerTelemetry;
    use crate::rpc_client::RpcClientHandle;
    use crate::test_ui::UiHarness;
    use crate::ui_panels::draw_ui;

    struct Studio {
        ui: ClientUiState,
        cam: OrbitCamera,
        launcher: LauncherState,
        telemetry: ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn studio(bounds: Aabb3, assembly: bool) -> Studio {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = assembly;
        ui.snapshot.scene.bounds = Some(bounds);
        Studio { ui, cam: OrbitCamera::default(), launcher, telemetry: ProfilerTelemetry::new(), rpc: RpcClientHandle::detached_for_test() }
    }

    fn studio_window_region(s: &Studio) -> ViewportRegion {
        let vp = s.ui.viewport_rect.expect("draw_ui records the viewport");
        assert!(vp.left() > 100.0 && vp.top() > 20.0, "panels take part of the window: {vp:?}");
        ViewportRegion::new(window(), Some(vp))
    }

    #[test]
    fn the_top_bar_fit_and_iso_buttons_frame_the_visible_viewport() {
        for (assembly, b) in [(false, aabb([0.0, 0.0, 0.0], [120.0, 60.0, 20.0])), (true, aabb([-300.0, 40.0, 0.0], [500.0, 260.0, 150.0]))] {
            for button in ["Fit", "3D view"] {
                let mut s = studio(b, assembly);
                s.cam.view_datum(inventia_math::DatumPlane::Front);
                let mut h = UiHarness::with_size(1280.0, 800.0);
                let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
                h.settle(&mut draw);
                if button == "3D view" {
                    h.click_exact_text("View ▼", &mut draw);
                }
                let at = h.find_exact(button).expect("view button drawn").center();
                h.click_at(at, &mut draw);
                drop(draw);
                let region = studio_window_region(&s);
                assert_framed(&s.cam, &b, region, &format!("{button}, assembly {assembly}"));
            }
        }
    }

    #[test]
    fn the_f_and_shift_7_shortcuts_frame_the_visible_viewport() {
        use winit::keyboard::{KeyCode, ModifiersState};
        let b = aabb([10.0, 10.0, 0.0], [90.0, 30.0, 45.0]);
        for (assembly, key, mods) in [
            (false, KeyCode::KeyF, ModifiersState::empty()),
            (true, KeyCode::KeyF, ModifiersState::empty()),
            (true, KeyCode::Digit7, ModifiersState::SHIFT),
        ] {
            let mut s = studio(b, assembly);
            let mut h = UiHarness::with_size(1280.0, 800.0);
            h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
            let region = studio_window_region(&s);
            crate::viewport_input::handle_shortcut(&mut s.ui, &mut s.cam, &s.rpc, mods, key, region, None);
            assert_framed(&s.cam, &b, region, &format!("{key:?}, assembly {assembly}"));
        }
    }

    /// Normal-to centres its target (the selected face's plane origin) in the visible
    /// viewport, as Fit centres the model: N key and the top bar button, both projections.
    #[test]
    fn normal_to_centres_the_target_in_the_visible_viewport() {
        use winit::keyboard::{KeyCode, ModifiersState};
        let origin = DVec3::new(40.0, 20.0, 5.0);
        for orthographic in [true, false] {
            for via_button in [false, true] {
                let mut s = studio(aabb([0.0, 0.0, 0.0], [80.0, 40.0, 5.0]), false);
                s.cam.orthographic = orthographic;
                s.cam.set_isometric();
                s.ui.snapshot.scene.faces = vec![inventia_protocol::FaceDescriptor {
                    face_id: 3,
                    kind: inventia_protocol::FaceSurfaceKind::Plane { origin, normal: DVec3::Y },
                    area_mm2: 100.0,
                }];
                s.ui.selected_faces = vec![crate::selection::FaceKey::part(1, 3)];
                let mut h = UiHarness::with_size(1280.0, 800.0);
                let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
                h.settle(&mut draw);
                if via_button {
                    h.click_exact_text("View ▼", &mut draw);
                    let at = h.find_exact("Straight at the selection").expect("view menu entry drawn").center();
                    h.click_at(at, &mut draw);
                }
                drop(draw);
                let region = studio_window_region(&s);
                if !via_button {
                    crate::viewport_input::handle_shortcut(&mut s.ui, &mut s.cam, &s.rpc, ModifiersState::empty(), KeyCode::KeyN, region, None);
                }
                let what = format!("ortho {orthographic}, button {via_button}");
                let (_, _, d) = s.cam.basis();
                assert!(d.as_dvec3().dot(DVec3::Y) > 0.999, "{what}: looks along the face normal");
                let win = inventia_math::Vec2::new(region.window.width(), region.window.height());
                let (at, _) = s.cam.project_world_to_screen(origin, win).expect("in front of the camera");
                let c = region.viewport.center();
                assert!((at.x - c.x).abs() < 1.0 && (at.y - c.y).abs() < 1.0, "{what}: target at {at:?}, viewport centre {c:?}");
            }
        }
    }

    #[test]
    fn fit_bounds_prefers_the_snapshot_then_the_renderer() {
        let mut ui = ClientUiState::default();
        assert_eq!(fit_bounds(&ui), None);
        let drawn = aabb([0.0; 3], [5.0; 3]);
        ui.renderer_scene_bounds = Some(drawn);
        assert_eq!(fit_bounds(&ui), Some(drawn), "renderer fallback");
        let snap = aabb([1.0; 3], [9.0; 3]);
        ui.snapshot.scene.bounds = Some(snap);
        assert_eq!(fit_bounds(&ui), Some(snap));
        ui.snapshot.is_assembly = true;
        assert_eq!(fit_bounds(&ui), Some(snap), "assembly snapshots carry bounds");
    }
}
