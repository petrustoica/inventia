//! Where a mate takes hold of a part: a point with its axes, in the part's coordinates.

use glam::DVec3;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MateFrame {
    pub origin_local_mm: [f64; 3],
    pub z_axis_local: [f64; 3],
    pub x_axis_local: [f64; 3],
}

impl Default for MateFrame {
    fn default() -> Self {
        Self {
            origin_local_mm: [0.0, 0.0, 0.0],
            z_axis_local: [0.0, 0.0, 1.0],
            x_axis_local: [1.0, 0.0, 0.0],
        }
    }
}

impl MateFrame {
    pub fn new(origin: [f64; 3], z_axis: [f64; 3], x_axis: [f64; 3]) -> Self {
        Self {
            origin_local_mm: origin,
            z_axis_local: z_axis,
            x_axis_local: x_axis,
        }
    }

    /// True when every component is finite.
    pub fn is_finite(&self) -> bool {
        self.origin_local_mm
            .iter()
            .chain(self.z_axis_local.iter())
            .chain(self.x_axis_local.iter())
            .all(|v| v.is_finite())
    }

    /// Right-handed orthonormal basis `(x, y, z)`. Degenerate axes fall back to canonical
    /// directions (zero-length z -> +Z, x parallel to z -> X or Y).
    pub fn orthonormal_basis(&self) -> (DVec3, DVec3, DVec3) {
        let mut z = DVec3::from_array(self.z_axis_local);
        z = if z.is_finite() { z.normalize_or_zero() } else { DVec3::ZERO };
        if z.length_squared() < 1e-12 {
            z = DVec3::Z;
        }

        let mut x = DVec3::from_array(self.x_axis_local);
        x = if x.is_finite() { x.normalize_or_zero() } else { DVec3::ZERO };
        if x.length_squared() < 1e-12 || x.dot(z).abs() > 0.999 {
            x = if z.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
        }
        x = (x - z * z.dot(x)).normalize_or_zero();
        let y = z.cross(x).normalize_or_zero();
        (x, y, z)
    }

    /// Same frame with an orthonormalized basis (degenerate axes repaired).
    pub fn normalized(&self) -> Self {
        let (x, _y, z) = self.orthonormal_basis();
        Self {
            origin_local_mm: self.origin_local_mm,
            z_axis_local: z.to_array(),
            x_axis_local: x.to_array(),
        }
    }
}
