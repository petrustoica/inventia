#![forbid(unsafe_code)]
//! `ClientRequest::InspectBodies`: overlaps and distances between the bodies of a tab, from the
//! exact shapes.

use inventia_kernel::occt_ffi::OcctShape;
use inventia_math::DVec3;
use inventia_protocol::{BodyPair, BooleanOp, ServerResponse, StudioTabId};

use crate::ServerEngine;

/// A common volume below this (mm3) is contact, not an overlap.
const MIN_OVERLAP_MM3: f64 = 1e-3;

struct Body {
    id: u64,
    shape: OcctShape,
    min: DVec3,
    max: DVec3,
}

impl Body {
    fn new(id: u64, shape: OcctShape) -> Option<Self> {
        // Display meshes lie up to a tenth of a millimetre inside curved shapes.
        let b = shape.tessellate_adaptive(1).ok()?.bounds?;
        Some(Self { id, shape, min: b.min.as_dvec3() - 0.2, max: b.max.as_dvec3() + 0.2 })
    }

    /// Distance between the boxes: the bodies are at least this far apart.
    fn gap(&self, o: &Self) -> f64 {
        (o.min - self.max).max(self.min - o.max).max(DVec3::ZERO).length()
    }
}

impl ServerEngine {
    pub(crate) fn inspect_bodies(&self, tab_id: StudioTabId, ids: &[u64], clearance_mm: f64) -> ServerResponse {
        let tab = &self.tabs[self.tab_index(tab_id)];
        let wanted = |id: u64, visible: bool| if ids.is_empty() { visible } else { ids.contains(&id) };
        let (mut bodies, mut skipped) = (Vec::new(), Vec::new());
        let mut add = |id: u64, name: &str, shape: Option<OcctShape>| match shape.and_then(|s| Body::new(id, s)) {
            Some(b) => bodies.push(b),
            None => skipped.push(name.to_string()),
        };
        if tab.is_assembly {
            for i in tab.assembly_instances.iter().filter(|i| wanted(i.instance_id, i.visible)) {
                add(i.instance_id, &i.name, self.placed_shape(i));
            }
        } else {
            for p in tab.parts.iter().filter(|p| wanted(u64::from(p.part_id), p.visible)) {
                add(u64::from(p.part_id), &p.name, tab.kernel.cached_bodies.iter().find(|b| b.0 == p.part_id).map(|b| b.3.clone()));
            }
        }
        let mut pairs = Vec::new();
        for (i, a) in bodies.iter().enumerate() {
            for b in &bodies[i + 1..] {
                if a.gap(b) > clearance_mm.max(0.0) {
                    continue;
                }
                match pair(a, b, clearance_mm) {
                    Ok(p) => pairs.extend(p),
                    Err(e) => return ServerResponse::Error { message: format!("bodies {} and {} could not be compared: {e}", a.id, b.id) },
                }
            }
        }
        ServerResponse::BodiesInspected { pairs, skipped }
    }
}

fn pair(a: &Body, b: &Body, clearance_mm: f64) -> Result<Option<BodyPair>, inventia_kernel::KernelError> {
    if a.gap(b) == 0.0 {
        let common = a.shape.combine_op(&b.shape, BooleanOp::Intersect)?.compute_mass_props();
        if let Ok(m) = common
            && m.volume_mm3 > MIN_OVERLAP_MM3
        {
            let at = m.center_of_mass_mm;
            return Ok(Some(BodyPair { a: a.id, b: b.id, distance_mm: 0.0, at_mm: [at, at], overlap_mm3: m.volume_mm3 }));
        }
    }
    if clearance_mm < 0.0 {
        return Ok(None);
    }
    let (distance_mm, p, q) = a.shape.distance(&b.shape)?;
    Ok((distance_mm <= clearance_mm).then(|| BodyPair { a: a.id, b: b.id, distance_mm, at_mm: [p.to_array(), q.to_array()], overlap_mm3: 0.0 }))
}
