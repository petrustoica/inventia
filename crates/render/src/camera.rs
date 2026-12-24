use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};
use inventia_math::{Aabb3, DVec3, DatumPlane, Mat4, PlaneFrame3, Vec2, Vec3};

/// `+Z`-up CAD camera supporting Perspective & Orthographic projection.
#[derive(Clone, Debug)]
pub struct OrbitCamera {
    pub target: Vec3,
    /// Azimuth around `+Z` (`rad`). `-PI/2` places camera on `-Y` looking `+Y` (Front view).
    pub yaw_rad: f32,
    /// Elevation above `XY` plane (`rad`), in `[-PI/2, +PI/2]`.
    pub pitch_rad: f32,
    pub distance_mm: f32,
    pub fov_y_rad: f32,
    pub orthographic: bool,
    /// World bounds of everything drawn (instance transforms applied). Only the orthographic
    /// depth range depends on it (perspective uses an infinite reversed-Z projection). The
    /// renderer fills it from the scene for drawing; `None` = a generous fixed range.
    pub scene_bounds: Option<Aabb3>,
}

/// Relative depth bias applied to edges / lines (`z' = z * (1 + bias)`, reversed-Z).
pub const LINE_DEPTH_BIAS: f32 = 2.0e-5;
/// Orthographic depth half-range used when no scene bounds are known (mm).
const ORTHO_FALLBACK_HALF_RANGE_MM: f64 = 1.0e6;

impl Default for OrbitCamera {
    fn default() -> Self {
        let mut cam = Self {
            target: Vec3::ZERO,
            yaw_rad: -FRAC_PI_4 * 1.35,
            pitch_rad: 0.615_479_7, // True isometric elevation atan(1 / sqrt(2))
            distance_mm: 240.0,
            fov_y_rad: 38.0_f32.to_radians(),
            orthographic: true,
            scene_bounds: None,
        };
        cam.set_isometric();
        cam
    }
}

impl OrbitCamera {
    /// Orthonormal camera basis `(right, up, eye_offset_dir)` free of `+Z` pole gimbal lock.
    pub fn basis(&self) -> (Vec3, Vec3, Vec3) {
        let (sp, cp) = self.yaw_rad.sin_cos();
        let (st, ct) = self.pitch_rad.sin_cos();

        let d_eye = Vec3::new(ct * cp, ct * sp, st);
        let right = Vec3::new(-sp, cp, 0.0);
        let up = Vec3::new(-st * cp, -st * sp, ct);
        (right, up, d_eye)
    }

    pub fn eye_position(&self) -> Vec3 {
        let (_, _, d_eye) = self.basis();
        self.target + d_eye * self.distance_mm
    }

    pub fn view_matrix(&self) -> Mat4 {
        let (_, up, d_eye) = self.basis();
        let eye = self.target + d_eye * self.distance_mm;
        Mat4::look_to_rh(eye, -d_eye, up)
    }

    /// Reversed-Z projection (depth 1 at the near plane, 0 at the far plane / infinity; use
    /// `GreaterEqual` and clear depth to 0).
    ///
    /// * Perspective: infinite far plane, near = `distance * 1e-3` clamped to `[1e-3, 1]` mm.
    ///   With a float depth buffer and reversed Z the precision is ~uniform in relative terms,
    ///   so a tiny near plane costs nothing and nothing is ever cut by a far plane.
    /// * Orthographic: the depth slab is derived from [`Self::scene_bounds`] (see
    ///   [`Self::ortho_depth_range`]), so zooming / panning never slices the model.
    pub fn proj_matrix(&self, aspect: f32) -> Mat4 {
        let aspect = aspect.max(0.05);
        if self.orthographic {
            let half_h = self.ortho_half_height();
            let half_w = half_h * aspect;
            let (near, far) = self.ortho_depth_range();
            // Swapped near / far = reversed linear depth.
            Mat4::orthographic_rh(-half_w, half_w, -half_h, half_h, far as f32, near as f32)
        } else {
            Mat4::perspective_infinite_reverse_rh(self.fov_y_rad, aspect, self.perspective_near())
        }
    }

    /// Perspective near plane distance (mm).
    pub fn perspective_near(&self) -> f32 {
        (self.distance_mm * 1e-3).clamp(1e-3, 1.0)
    }

    /// Signed eye-space depth slab `(near, far)` (mm along the view direction, measured from
    /// the eye; `near` may be negative = behind the eye) of the orthographic projection.
    ///
    /// Covers the scene bounds plus a sphere around the target, padded by 2% of the depth
    /// span. The far plane is pushed one extra span back so every drawn depth lies in
    /// `[~0.5, 1]`, where the relative edge bias stays effective.
    pub fn ortho_depth_range(&self) -> (f64, f64) {
        let (_, _, d) = self.basis();
        let fwd = (-d).as_dvec3();
        let eye = self.eye_position().as_dvec3();
        let target_r = (f64::from(self.ortho_half_height()) * 2.0).max(100.0);
        let td = f64::from(self.distance_mm);
        let (mut lo, mut hi) = (td - target_r, td + target_r);
        match self.scene_bounds.filter(|b| b.is_valid() && b.min.is_finite() && b.max.is_finite()) {
            Some(b) => {
                for i in 0..8 {
                    let p = DVec3::new(
                        f64::from(if i & 1 == 0 { b.min.x } else { b.max.x }),
                        f64::from(if i & 2 == 0 { b.min.y } else { b.max.y }),
                        f64::from(if i & 4 == 0 { b.min.z } else { b.max.z }),
                    );
                    let s = (p - eye).dot(fwd);
                    lo = lo.min(s);
                    hi = hi.max(s);
                }
            }
            None => {
                lo = lo.min(-ORTHO_FALLBACK_HALF_RANGE_MM);
                hi = hi.max(ORTHO_FALLBACK_HALF_RANGE_MM);
            }
        }
        let span = (hi - lo).max(1.0);
        let pad = span * 0.02 + 1.0;
        (lo - pad, hi + pad + span)
    }

    pub fn view_proj(&self, viewport_size: Vec2) -> Mat4 {
        let aspect = viewport_size.x / viewport_size.y.max(1.0);
        self.proj_matrix(aspect) * self.view_matrix()
    }

    #[inline]
    fn ortho_half_height(&self) -> f32 {
        self.distance_mm * (0.5 * self.fov_y_rad).tan()
    }

    /// Right-Mouse-Drag: `+Z`-up turntable orbit.
    pub fn orbit(&mut self, delta_px: Vec2) {
        let sensitivity = 0.0065;
        self.yaw_rad -= delta_px.x * sensitivity;
        self.pitch_rad = (self.pitch_rad + delta_px.y * sensitivity).clamp(-FRAC_PI_2, FRAC_PI_2);
    }

    /// Turntable orbit (same yaw / pitch response as [`Self::orbit`]) about a world-space
    /// `pivot`: the pivot keeps its screen position exactly (perspective and orthographic),
    /// so starting an orbit never makes the view jump.
    ///
    /// The yaw / pitch change is a rigid rotation `R = B' * B^T` of the camera basis
    /// (`B = [right, up, eye_dir]`). Rotating eye and target about the pivot by the same `R`
    /// keeps the pivot's camera-space coordinates, hence its screen position, unchanged.
    pub fn orbit_about(&mut self, delta_px: Vec2, pivot: DVec3) {
        let b0 = self.basis_d();
        self.orbit(delta_px);
        let b1 = self.basis_d();
        let r = b1 * b0.transpose();
        let t = self.target.as_dvec3();
        self.target = (pivot + r * (t - pivot)).as_vec3();
    }

    /// Camera basis as an `f64` rotation matrix with columns `(right, up, eye_dir)`.
    fn basis_d(&self) -> glam::DMat3 {
        let (r, u, d) = self.basis();
        glam::DMat3::from_cols(r.as_dvec3(), u.as_dvec3(), d.as_dvec3())
    }

    /// Middle-Mouse-Drag (or `Ctrl + Right-Drag`): 1:1 focal-plane pan.
    pub fn pan(&mut self, delta_px: Vec2, viewport_size: Vec2) {
        let h_px = viewport_size.y.max(1.0);
        let world_per_px = (2.0 * self.ortho_half_height()) / h_px;
        let (right, up, _) = self.basis();
        self.target += (-delta_px.x * world_per_px) * right + (delta_px.y * world_per_px) * up;
    }

    /// Scroll wheel: zoom toward/away from mouse cursor.
    pub fn zoom_at_cursor(&mut self, scroll_lines: f32, cursor_px: Vec2, viewport_size: Vec2) {
        self.zoom_at_cursor_about(scroll_lines, cursor_px, viewport_size, self.target.as_dvec3());
    }

    /// Zoom that keeps the world point `anchor` (e.g. the model point under the cursor) under
    /// the cursor: the anchor is tracked on the view-aligned plane through it.
    pub fn zoom_at_cursor_about(&mut self, scroll_lines: f32, cursor_px: Vec2, viewport_size: Vec2, anchor: DVec3) {
        if scroll_lines.abs() < 1e-4 {
            return;
        }
        let (_, _, d_eye) = self.basis();
        let pivot_plane = PlaneFrame3::from_origin_normal(anchor, d_eye.as_dvec3());
        let (ro, rd) = self.screen_ray(cursor_px, viewport_size);
        let before_uv = pivot_plane.intersect_ray_uv(ro, rd).map(|(_, uv)| uv);

        let factor = 0.87_f32.powf(scroll_lines);
        self.distance_mm = (self.distance_mm * factor).clamp(5.0, 50_000.0);

        if let Some(uv0) = before_uv {
            let world_anchor = pivot_plane.to_world(uv0);
            let (ro2, rd2) = self.screen_ray(cursor_px, viewport_size);
            if let Some((_, uv1)) = pivot_plane.intersect_ray_uv(ro2, rd2) {
                let world_after = pivot_plane.to_world(uv1);
                self.target += (world_anchor - world_after).as_vec3();
            }
        }
    }

    /// Unprojects a screen pixel `(x, y)` (top-left origin) into an exact `f64` world-space ray `(origin, unit_dir)`.
    pub fn screen_ray(&self, cursor_px: Vec2, viewport_size: Vec2) -> (DVec3, DVec3) {
        let w = f64::from(viewport_size.x.max(1.0));
        let h = f64::from(viewport_size.y.max(1.0));
        let aspect = (w / h).max(0.05);
        let ndc_x = (f64::from(cursor_px.x) / w) * 2.0 - 1.0;
        let ndc_y = 1.0 - (f64::from(cursor_px.y) / h) * 2.0;

        let (r32, u32v, d32) = self.basis();
        let right = r32.as_dvec3();
        let up = u32v.as_dvec3();
        let forward = (-d32).as_dvec3().normalize();
        let eye = self.eye_position().as_dvec3();
        let tan_half_fov = (0.5 * f64::from(self.fov_y_rad)).tan();

        if self.orthographic {
            let half_h = f64::from(self.distance_mm) * tan_half_fov;
            // Start on the near plane of the depth slab so picks see exactly what is drawn.
            let (near, _) = self.ortho_depth_range();
            let origin = eye + forward * near + right * (ndc_x * aspect * half_h) + up * (ndc_y * half_h);
            (origin, forward)
        } else {
            let dir = (forward
                + right * (ndc_x * aspect * tan_half_fov)
                + up * (ndc_y * tan_half_fov))
                .normalize();
                (eye, dir)
        }
    }

    /// Aligns camera view direction so `d_eye = eye_offset_dir.normalize_or_zero()`.
    /// Handles `+Z` and `-Z` poles cleanly without gimbal lock.
    pub fn set_view_direction(&mut self, eye_offset_dir: Vec3) {
        let dir = eye_offset_dir.normalize_or_zero();
        if dir.z > 0.9999 {
            self.pitch_rad = FRAC_PI_2;
            self.yaw_rad = -FRAC_PI_2;
        } else if dir.z < -0.9999 {
            self.pitch_rad = -FRAC_PI_2;
            self.yaw_rad = FRAC_PI_2;
        } else {
            self.pitch_rad = dir.z.clamp(-1.0, 1.0).asin();
            self.yaw_rad = dir.y.atan2(dir.x);
        }
    }

    /// Projects a 3D world point (in `mm`) using `self.view_proj(viewport_size)` to
    /// `(screen_px, ray_distance_mm)` where `screen_px` has top-left `(0, 0)` origin.
    /// Returns `None` if `clip.w <= 1e-5` (when perspective) or in front of the near plane
    /// (reversed-Z: `ndc.z > 1`).
    pub fn project_world_to_screen(
        &self,
        world_pos: DVec3,
        viewport_size: Vec2,
    ) -> Option<(Vec2, f64)> {
        let vp = self.view_proj(viewport_size);
        let clip = vp * world_pos.as_vec3().extend(1.0);
        if !self.orthographic && clip.w <= 1e-5 {
            return None;
        }
        let ndc = if self.orthographic {
            clip.truncate()
        } else {
            clip.truncate() / clip.w
        };
        if ndc.z > 1.0 {
            return None;
        }

        let w = viewport_size.x.max(1.0);
        let h = viewport_size.y.max(1.0);
        let screen_px = Vec2::new(
            (ndc.x + 1.0) * 0.5 * w,
            (1.0 - ndc.y) * 0.5 * h,
        );

        let eye = self.eye_position().as_dvec3();
        let ray_distance_mm = if self.orthographic {
            let (_, _, d32) = self.basis();
            let forward = (-d32).as_dvec3().normalize();
            (world_pos - eye).dot(forward)
        } else {
            (world_pos - eye).length()
        };

        Some((screen_px, ray_distance_mm))
    }

    /// Convenience wrapper projecting a 3D point (`[f32; 3]` in mm) to screen pixel coordinates `Vec2`.
    pub fn world_to_screen(&self, pt: [f32; 3], viewport_size: Vec2) -> Option<Vec2> {
        let dpt = DVec3::new(pt[0] as f64, pt[1] as f64, pt[2] as f64);
        self.project_world_to_screen(dpt, viewport_size).map(|(px, _)| px)
    }

    pub fn set_isometric(&mut self) {
        self.yaw_rad = -FRAC_PI_4 * 1.25;
        self.pitch_rad = 0.615_479_7;
    }

    pub fn view_datum(&mut self, datum: DatumPlane) {
        self.view_normal_to(PlaneFrame3::from_datum(datum));
    }

    /// `N` shortcut: aligns view normal to `frame` with `+u_axis` right and `+v_axis` up.
    pub fn view_normal_to(&mut self, frame: PlaneFrame3) {
        self.target = frame.origin.as_vec3();
        self.set_view_direction(frame.normal.as_vec3());
    }

    /// `F` shortcut: fits the camera to `bounds` in the current view direction.
    ///
    /// The 8 AABB corners are projected into the current view basis; target and distance are
    /// chosen (orthographic and perspective) so the projected box is centred on screen and
    /// keeps a margin of [`FIT_MARGIN`] of the viewport size to the nearest pair of viewport
    /// edges (the other pair gets an equal, larger margin). `viewport_aspect` is width /
    /// height. The view direction, projection and fov are unchanged. `None` (or an invalid
    /// box) resets to the default datum workspace around the origin.
    pub fn fit_bounds_in_view(&mut self, bounds: Option<Aabb3>, viewport_aspect: f32) {
        let Some(mut b) = bounds.filter(|b| b.is_valid() && b.min.is_finite() && b.max.is_finite()) else {
            self.target = Vec3::ZERO;
            self.distance_mm = 240.0;
            return;
        };
        // A point (or nearly) gets a small workspace around it.
        if b.extents().length() < 1e-3 {
            b = Aabb3::from_points([b.center() - Vec3::splat(FIT_MIN_HALF_SIZE_MM), b.center() + Vec3::splat(FIT_MIN_HALF_SIZE_MM)]);
        }
        let aspect = f64::from(viewport_aspect).max(0.05);
        let (r, u, d) = self.basis();
        let (r, u, d) = (r.as_dvec3(), u.as_dvec3(), d.as_dvec3());
        let corners: [(f64, f64, f64); 8] = std::array::from_fn(|i| {
            let p = DVec3::new(
                f64::from(if i & 1 == 0 { b.min.x } else { b.max.x }),
                f64::from(if i & 2 == 0 { b.min.y } else { b.max.y }),
                f64::from(if i & 4 == 0 { b.min.z } else { b.max.z }),
            );
            (p.dot(r), p.dot(u), p.dot(d))
        });
        let range = |f: fn(&(f64, f64, f64)) -> f64| {
            corners.iter().map(f).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)))
        };
        let ((x0, x1), (y0, y1), (z0, z1)) = (range(|c| c.0), range(|c| c.1), range(|c| c.2));
        let zc = 0.5 * (z0 + z1);
        // Fraction of the half viewport the projected box may fill.
        let fill = 1.0 - 2.0 * FIT_MARGIN;
        let tan = (0.5 * f64::from(self.fov_y_rad)).tan().max(1e-6);

        let (tx, ty, dist) = if self.orthographic {
            let half_h = (0.5 * (y1 - y0) / fill).max(0.5 * (x1 - x0) / (fill * aspect)).max(1e-3);
            (0.5 * (x0 + x1), 0.5 * (y0 + y1), half_h / tan)
        } else {
            // Corner `i` relative to the target depth `zc`; at eye distance `D` its view depth
            // is `D - z_i`, and it projects to `(x_i - tx) / ((D - z_i) * k)` (`k = tan *
            // aspect` horizontally, `tan` vertically). It lies within `+-fill` for some `tx`
            // iff for every pair `(i, j)`: `D >= (x_i - x_j) / (2 fill k) + (z_i + z_j) / 2`.
            let rel: Vec<(f64, f64, f64)> = corners.iter().map(|c| (c.0, c.1, c.2 - zc)).collect();
            let min_dist = |coord: fn(&(f64, f64, f64)) -> f64, k: f64| {
                let mut dmin = f64::NEG_INFINITY;
                for a in &rel {
                    for c in &rel {
                        dmin = dmin.max((coord(a) - coord(c)) / (2.0 * fill * k) + 0.5 * (a.2 + c.2));
                    }
                }
                dmin
            };
            let z_front = rel.iter().map(|c| c.2).fold(f64::NEG_INFINITY, f64::max);
            let dist = min_dist(|c| c.0, tan * aspect).max(min_dist(|c| c.1, tan)).max(z_front + 1e-3);
            // Centre each axis: the offset where the projected extents on both sides match.
            let centre = |coord: fn(&(f64, f64, f64)) -> f64, k: f64| {
                let proj = |t: f64| {
                    let (mut hi, mut lo) = (f64::NEG_INFINITY, f64::INFINITY);
                    for c in &rel {
                        let s = (coord(c) - t) / ((dist - c.2) * k);
                        hi = hi.max(s);
                        lo = lo.min(s);
                    }
                    hi + lo
                };
                // `proj` decreases in `t`; bisect its root between the coordinate extremes.
                let (mut a, mut z) = rel.iter().map(coord).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
                for _ in 0..100 {
                    let m = 0.5 * (a + z);
                    if proj(m) > 0.0 { a = m } else { z = m }
                }
                0.5 * (a + z)
            };
            (centre(|c| c.0, tan * aspect), centre(|c| c.1, tan), dist)
        };
        self.target = (r * tx + u * ty + d * zc).as_vec3();
        self.distance_mm = dist as f32;
    }
}

/// Margin [`OrbitCamera::fit_bounds_in_view`] keeps between the fitted box and the nearest
/// pair of viewport edges, as a fraction of the viewport size (per side).
pub const FIT_MARGIN: f64 = 0.1;
/// Half size (mm) of the box fitted around a degenerate (point) bounds.
const FIT_MIN_HALF_SIZE_MM: f32 = 15.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_normal_to_datums_matches_sketch_axes() {
        let mut cam = OrbitCamera::default();
        for datum in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
            let frame = PlaneFrame3::from_datum(datum);
            cam.view_normal_to(frame);
            let (right, up, d_eye) = cam.basis();
            assert!((right - frame.u_axis.as_vec3()).length() < 1e-5);
            assert!((up - frame.v_axis.as_vec3()).length() < 1e-5);
            assert!((d_eye - frame.normal.as_vec3()).length() < 1e-5);
        }
    }

    #[test]
    fn default_camera_is_orthographic() {
        let cam = OrbitCamera::default();
        assert!(cam.orthographic);
    }

    #[test]
    fn test_set_view_direction_poles() {
        let mut cam = OrbitCamera::default();
        cam.set_view_direction(Vec3::Z);
        assert!((cam.pitch_rad - FRAC_PI_2).abs() < 1e-5);
        assert!((cam.yaw_rad - (-FRAC_PI_2)).abs() < 1e-5);

        cam.set_view_direction(Vec3::NEG_Z);
        assert!((cam.pitch_rad - (-FRAC_PI_2)).abs() < 1e-5);
        assert!((cam.yaw_rad - FRAC_PI_2).abs() < 1e-5);
    }

    #[test]
    fn test_project_world_to_screen_roundtrip() {
        let mut cam = OrbitCamera {
            target: Vec3::new(10.0, 20.0, 30.0),
            ..Default::default()
        };
        let vp = Vec2::new(800.0, 600.0);
        let (screen_px, dist) = cam
            .project_world_to_screen(cam.target.as_dvec3(), vp)
            .expect("target should project to screen");
        assert!((screen_px.x - 400.0).abs() < 1e-2);
        assert!((screen_px.y - 300.0).abs() < 1e-2);
        assert!((dist - cam.distance_mm as f64).abs() < 1e-2);

        // Also test perspective
        cam.orthographic = false;
        let (screen_px_p, dist_p) = cam
            .project_world_to_screen(cam.target.as_dvec3(), vp)
            .expect("target should project in perspective");
        assert!((screen_px_p.x - 400.0).abs() < 1e-2);
        assert!((screen_px_p.y - 300.0).abs() < 1e-2);
        assert!((dist_p - cam.distance_mm as f64).abs() < 1e-2);
    }

    fn pivot_cams() -> Vec<OrbitCamera> {
        let mut out = Vec::new();
        for ortho in [true, false] {
            out.push(OrbitCamera {
                target: Vec3::new(10.0, -5.0, 3.0),
                distance_mm: 300.0,
                orthographic: ortho,
                ..Default::default()
            });
        }
        out
    }

    #[test]
    fn orbit_about_keeps_pivot_fixed_on_screen() {
        let vp = Vec2::new(1280.0, 720.0);
        for mut cam in pivot_cams() {
            // A model point off-center and off the target depth.
            let pivot = DVec3::new(40.0, 25.0, -12.0);
            let (s0, d0) = cam.project_world_to_screen(pivot, vp).expect("visible");
            let dist0 = cam.distance_mm;
            for step in [Vec2::new(12.0, 0.0), Vec2::new(0.0, -9.0), Vec2::new(-30.0, 17.0), Vec2::new(5.0, 40.0)] {
                cam.orbit_about(step, pivot);
                let (s, d) = cam.project_world_to_screen(pivot, vp).expect("visible");
                assert!((s - s0).length() < 0.05, "ortho={} pivot moved {s0:?} -> {s:?}", cam.orthographic);
                assert!((d - d0).abs() < 1e-2, "depth changed");
                assert!((cam.distance_mm - dist0).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn orbit_about_zero_delta_is_identity_and_matches_plain_orbit_at_target() {
        let vp = Vec2::new(800.0, 600.0);
        for cam0 in pivot_cams() {
            // No jump at orbit start: a zero step changes nothing.
            let mut cam = cam0.clone();
            cam.orbit_about(Vec2::ZERO, DVec3::new(100.0, 50.0, 7.0));
            assert!((cam.target - cam0.target).length() < 1e-4);
            // Pivot == target reproduces the classic turntable orbit.
            let mut a = cam0.clone();
            let mut b = cam0.clone();
            a.orbit(Vec2::new(20.0, 10.0));
            b.orbit_about(Vec2::new(20.0, 10.0), cam0.target.as_dvec3());
            assert!((a.target - b.target).length() < 1e-3);
            assert!((a.eye_position() - b.eye_position()).length() < 1e-2);
            let _ = vp;
        }
    }

    #[test]
    fn orbit_about_survives_pitch_clamp() {
        let vp = Vec2::new(1000.0, 800.0);
        for mut cam in pivot_cams() {
            let pivot = DVec3::new(-20.0, 30.0, 15.0);
            let (s0, _) = cam.project_world_to_screen(pivot, vp).expect("visible");
            // Large pitch steps hit the +-90 deg clamp.
            for _ in 0..6 {
                cam.orbit_about(Vec2::new(3.0, 200.0), pivot);
            }
            let (s, _) = cam.project_world_to_screen(pivot, vp).expect("visible");
            assert!((s - s0).length() < 0.1, "{s0:?} -> {s:?}");
        }
    }

    #[test]
    fn zoom_about_anchor_keeps_anchor_under_cursor() {
        let vp = Vec2::new(1280.0, 720.0);
        for mut cam in pivot_cams() {
            let anchor = DVec3::new(30.0, 10.0, -20.0);
            let (s0, _) = cam.project_world_to_screen(anchor, vp).expect("visible");
            cam.zoom_at_cursor_about(2.0, s0, vp, anchor);
            let (s1, _) = cam.project_world_to_screen(anchor, vp).expect("visible");
            assert!((s1 - s0).length() < 0.05, "{s0:?} -> {s1:?}");
            cam.zoom_at_cursor_about(-3.0, s0, vp, anchor);
            let (s2, _) = cam.project_world_to_screen(anchor, vp).expect("visible");
            assert!((s2 - s0).length() < 0.05);
        }
    }

    /// Screen-space bounds `(left, top, right, bottom)` margins (px) of the projected corners.
    fn projected_margins(cam: &OrbitCamera, b: Aabb3, vp: Vec2) -> [f32; 4] {
        let (mut lo, mut hi) = (Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY));
        for i in 0..8 {
            let p = DVec3::new(
                f64::from(if i & 1 == 0 { b.min.x } else { b.max.x }),
                f64::from(if i & 2 == 0 { b.min.y } else { b.max.y }),
                f64::from(if i & 4 == 0 { b.min.z } else { b.max.z }),
            );
            let (s, _) = cam.project_world_to_screen(p, vp).expect("corner in front of the camera");
            lo = lo.min(s);
            hi = hi.max(s);
        }
        [lo.x, lo.y, vp.x - hi.x, vp.y - hi.y]
    }

    #[test]
    fn fit_bounds_in_view_centres_the_box_with_a_ten_percent_margin() {
        let boxes = [
            Aabb3::from_points([Vec3::new(-10.0, -20.0, 0.0), Vec3::new(90.0, 40.0, 15.0)]),
            Aabb3::from_points([Vec3::new(500.0, 480.0, -3.0), Vec3::new(520.0, 900.0, 3.0)]),
            Aabb3::from_points([Vec3::new(-1.0, -1.0, -60.0), Vec3::new(1.0, 1.0, 60.0)]),
        ];
        let dirs = [Vec3::Z, Vec3::new(1.0, -1.0, 1.0), Vec3::new(-0.3, 1.0, 0.2), Vec3::NEG_Y, Vec3::new(0.2, 0.1, -1.0)];
        let viewports = [Vec2::new(1280.0, 720.0), Vec2::new(600.0, 900.0), Vec2::new(800.0, 800.0)];
        for ortho in [true, false] {
            for b in boxes {
                for dir in dirs {
                    for vp in viewports {
                        let mut cam = OrbitCamera { orthographic: ortho, target: Vec3::new(1e3, -2e3, 7.0), distance_mm: 3.0, ..Default::default() };
                        cam.set_view_direction(dir);
                        cam.fit_bounds_in_view(Some(b), vp.x / vp.y);
                        let [l, t, r, btm] = projected_margins(&cam, b, vp);
                        let ctx = format!("ortho={ortho} box={b:?} dir={dir:?} vp={vp:?}: margins l{l} t{t} r{r} b{btm}");
                        // Centred on both axes.
                        assert!((l - r).abs() < 0.01 * vp.x, "{ctx}");
                        assert!((t - btm).abs() < 0.01 * vp.y, "{ctx}");
                        // 10 % margin to the nearest pair of edges, at least 10 % to the other.
                        let (mx, my) = (l / vp.x, t / vp.y);
                        assert!((mx.min(my) - FIT_MARGIN as f32).abs() < 2e-3, "{ctx}");
                        assert!(mx.max(my) >= FIT_MARGIN as f32 - 2e-3, "{ctx}");
                    }
                }
            }
        }
    }

    #[test]
    fn fit_bounds_in_view_keeps_direction_and_handles_degenerate_bounds() {
        let mut cam = OrbitCamera::default();
        let (yaw, pitch) = (cam.yaw_rad, cam.pitch_rad);
        cam.fit_bounds_in_view(Some(Aabb3::from_points([Vec3::new(5.0, 5.0, 5.0)])), 1.5);
        assert_eq!((cam.yaw_rad, cam.pitch_rad), (yaw, pitch));
        assert!((cam.target - Vec3::splat(5.0)).length() < 1e-3);
        assert!(cam.distance_mm.is_finite() && cam.distance_mm > 0.0);
        cam.fit_bounds_in_view(None, 1.5);
        assert_eq!((cam.target, cam.distance_mm), (Vec3::ZERO, 240.0));
    }

    #[test]
    fn center_screen_ray_hits_target() {
        let cam = OrbitCamera::default();
        let vp = Vec2::new(1280.0, 720.0);
        let (ro, rd) = cam.screen_ray(vp * 0.5, vp);
        let to_target = (cam.target.as_dvec3() - ro).normalize();
        assert!((rd - to_target).length() < 1e-5);
    }
}
