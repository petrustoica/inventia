#![forbid(unsafe_code)]

pub mod assembly_solver;
pub mod exact_wire;
pub mod expr_eval;
pub mod gpu_types;
pub mod mate_frame;
pub mod polygon2d;
pub mod polygon_tri;
pub mod profiler;
pub mod sketch_residuals;
pub mod sketch_solver;
pub mod sketch_types;

pub use assembly_solver::{
    AssemblyMateKind, AssemblyMateSpec, MateFrame, solve_assembly_mates, solve_assembly_mates_with_dragged,
};
pub use exact_wire::{ExactWireSeg2D, fit_exact_wire_loop};
pub use expr_eval::{StudioVariable, eval_cad_expression, evaluate_variable_table, evaluate_variables_strict};
pub use glam::{DMat4, DVec2, DVec3, Mat4, Vec2, Vec3, Vec4};
pub use gpu_types::{GpuCameraUniform, GpuLineVertex, GpuMeshVertex, GpuPointSprite};
pub use polygon2d::{
    ClassifiedLoops, SketchRegion, extract_planar_loops, extract_sketch_regions,
    extract_sketch_regions_filtered, extract_sketch_regions_full, pick_sketch_region, point_in_polygon,
    signed_polygon_area, triangulate_ccw_polygon, triangulate_region,
};
pub use profiler::{RebuildMetrics, StageMetric};
pub use sketch_solver::{
    DimensionKind, EntityConstraintStatus, SketchConstraint, SketchCurve, bezier_at, bezier_closest, bezier_part, spline_tangency, spline_through, are_pts_coincident,
    classify_sketch_status, compute_residuals, compute_single_constraint_residual, is_curve_fixed, is_point_fixed,
    measure_angle_between_lines_at, measure_dimension, solve_sketch_constraints, solve_sketch_with_drag,
    would_constraint_overconstrain,
};
use serde::{Deserialize, Serialize};

/// Canonical world up vector (+Z everywhere in CAD, CAE, CAM, and Viewport).
pub const WORLD_UP_F32: Vec3 = Vec3::Z;
pub const WORLD_UP_F64: DVec3 = DVec3::Z;

/// Standard datum planes in a right-handed +Z-up coordinate system.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DatumPlane {
    /// XY plane (normal = +Z, u = +X, v = +Y)
    Top,
    /// XZ plane (normal = -Y toward front viewer, u = +X, v = +Z)
    Front,
    /// YZ plane (normal = +X, u = +Y, v = +Z)
    Right,
}

/// Right-handed orthonormal 3D plane frame (`u_axis.cross(v_axis) == normal`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaneFrame3 {
    pub origin: DVec3,
    pub u_axis: DVec3,
    pub v_axis: DVec3,
    pub normal: DVec3,
}

impl Default for PlaneFrame3 {
    fn default() -> Self {
        Self::from_datum(DatumPlane::Top)
    }
}

impl PlaneFrame3 {
    pub fn from_datum(datum: DatumPlane) -> Self {
        match datum {
            DatumPlane::Top => Self {
                origin: DVec3::ZERO,
                u_axis: DVec3::X,
                v_axis: DVec3::Y,
                normal: DVec3::Z,
            },
            DatumPlane::Front => Self {
                origin: DVec3::ZERO,
                u_axis: DVec3::X,
                v_axis: DVec3::Z,
                normal: DVec3::NEG_Y,
            },
            DatumPlane::Right => Self {
                origin: DVec3::ZERO,
                u_axis: DVec3::Y,
                v_axis: DVec3::Z,
                normal: DVec3::X,
            },
        }
    }

    /// Builds a right-handed frame from an arbitrary planar B-Rep face origin & outward normal,
    /// keeping `v_axis` aligned with `+Z` whenever the plane is non-horizontal.
    pub fn from_origin_normal(origin: DVec3, normal: DVec3) -> Self {
        let n = normal.normalize_or_zero();
        let n = if n.length_squared() < 0.5 { DVec3::Z } else { n };

        let (u, v) = if n.z.abs() > 0.999 {
            let u = if n.z > 0.0 { DVec3::X } else { DVec3::NEG_X };
            let v = DVec3::Y;
            (u, v)
        } else {
            let u = WORLD_UP_F64.cross(n).normalize();
            let v = n.cross(u).normalize();
            (u, v)
        };

        Self {
            origin,
            u_axis: u,
            v_axis: v,
            normal: n,
        }
    }

    pub fn from_origin_and_axes(origin: DVec3, u: DVec3, v: DVec3) -> Self {
        let u_axis = u.normalize();
        let normal = u_axis.cross(v).normalize();
        let v_axis = normal.cross(u_axis).normalize();
        Self { origin, u_axis, v_axis, normal }
    }

    #[inline]
    pub fn to_world(&self, uv: DVec2) -> DVec3 {
        self.origin + self.u_axis * uv.x + self.v_axis * uv.y
    }

    #[inline]
    pub fn to_uv(&self, world: DVec3) -> DVec2 {
        let rel = world - self.origin;
        DVec2::new(rel.dot(self.u_axis), rel.dot(self.v_axis))
    }

    /// Intersects a 3D world ray `(ray_origin, ray_dir)` with this infinite plane, returning 2D `(u, v)`.
    pub fn intersect_ray_uv(&self, ray_origin: DVec3, ray_dir: DVec3) -> Option<(f64, DVec2)> {
        let denom = ray_dir.dot(self.normal);
        if denom.abs() < 1e-9 {
            return None;
        }
        let t = (self.origin - ray_origin).dot(self.normal) / denom;
        if t < 0.0 {
            return None;
        }
        let hit = ray_origin + ray_dir * t;
        Some((t, self.to_uv(hit)))
    }

    /// Offsets the plane along its normal and tilts it around its u and v axes, maintaining an orthonormal right-handed frame.
    pub fn offset_and_tilted(&self, offset_mm: f64, tilt_u_deg: f64, tilt_v_deg: f64) -> Self {
        let new_origin = self.origin + self.normal * offset_mm;
        let ang_u = tilt_u_deg.to_radians();
        let u1 = self.u_axis;
        let v1 = rotate_vec_axis(self.v_axis, u1, ang_u);
        let n1 = rotate_vec_axis(self.normal, u1, ang_u);

        let ang_v = tilt_v_deg.to_radians();
        let u2 = rotate_vec_axis(u1, v1, ang_v);
        let n2 = rotate_vec_axis(n1, v1, ang_v);

        let u_final = u2.normalize();
        let n_final = n2.normalize();
        let v_final = n_final.cross(u_final).normalize();
        let u_final = v_final.cross(n_final).normalize();

        Self {
            origin: new_origin,
            u_axis: u_final,
            v_axis: v_final,
            normal: n_final,
        }
    }
}

fn rotate_vec_axis(v: DVec3, axis: DVec3, angle_rad: f64) -> DVec3 {
    let k = axis.normalize();
    let (sin_a, cos_a) = angle_rad.sin_cos();
    v * cos_a + k.cross(v) * sin_a + k * (k.dot(v)) * (1.0 - cos_a)
}

/// 3D Axis-Aligned Bounding Box in millimeters (`mm`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Aabb3 {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb3 {
    pub const EMPTY: Self = Self {
        min: Vec3::splat(f32::INFINITY),
        max: Vec3::splat(f32::NEG_INFINITY),
    };

    pub fn from_points(points: impl IntoIterator<Item = Vec3>) -> Self {
        let mut aabb = Self::EMPTY;
        for p in points {
            aabb.include(p);
        }
        aabb
    }

    #[inline]
    pub fn include(&mut self, p: Vec3) {
        self.min = self.min.min(p);
        self.max = self.max.max(p);
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        self.min.x <= self.max.x && self.min.y <= self.max.y && self.min.z <= self.max.z
    }

    #[inline]
    pub fn center(&self) -> Vec3 {
        if self.is_valid() {
            0.5 * (self.min + self.max)
        } else {
            Vec3::ZERO
        }
    }

    #[inline]
    pub fn extents(&self) -> Vec3 {
        if self.is_valid() {
            self.max - self.min
        } else {
            Vec3::splat(100.0)
        }
    }
}

/// Nondimensional GPU `f32` conditioning transform (`mm-N-MPa` -> O(1)).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SolverScale {
    pub center_mm: Vec3,
    pub length_scale_mm: f32,
    pub modulus_ref_mpa: f32,
}

impl SolverScale {
    pub fn from_bounds_and_modulus(bounds: Aabb3, youngs_modulus_mpa: f32) -> Self {
        let l0 = bounds.extents().max_element().max(1e-3);
        let e0 = youngs_modulus_mpa.max(1e-3);
        Self {
            center_mm: bounds.center(),
            length_scale_mm: l0,
            modulus_ref_mpa: e0,
        }
    }

    #[inline]
    pub fn normalize_pos(&self, world_mm: Vec3) -> Vec3 {
        (world_mm - self.center_mm) / self.length_scale_mm
    }

    #[inline]
    pub fn denormalize_disp_mm(&self, u_tilde: Vec3) -> Vec3 {
        u_tilde * self.length_scale_mm
    }

    #[inline]
    pub fn denormalize_stress_mpa(&self, sigma_tilde: f32) -> f32 {
        sigma_tilde * self.modulus_ref_mpa
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_struct_16_byte_alignment() {
        assert_eq!(core::mem::size_of::<GpuMeshVertex>() % 16, 0);
        assert_eq!(core::mem::size_of::<GpuLineVertex>() % 16, 0);
        assert_eq!(core::mem::size_of::<GpuCameraUniform>() % 16, 0);
    }

    #[test]
    fn datum_planes_are_right_handed_orthonormal() {
        for datum in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
            let f = PlaneFrame3::from_datum(datum);
            assert!((f.u_axis.length() - 1.0).abs() < 1e-12);
            assert!((f.v_axis.length() - 1.0).abs() < 1e-12);
            assert!((f.u_axis.dot(f.v_axis)).abs() < 1e-12);
            assert!((f.u_axis.cross(f.v_axis) - f.normal).length() < 1e-12);
        }
    }

    #[test]
    fn custom_face_frame_is_right_handed() {
        let n = DVec3::new(1.0, 2.0, 3.0).normalize();
        let f = PlaneFrame3::from_origin_normal(DVec3::new(10.0, -5.0, 20.0), n);
        assert!((f.u_axis.cross(f.v_axis) - f.normal).length() < 1e-12);
        let p2 = DVec2::new(12.5, -7.25);
        let p3 = f.to_world(p2);
        assert!((f.to_uv(p3) - p2).length() < 1e-10);
    }
}
