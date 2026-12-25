#![forbid(unsafe_code)]
//! Measure-tool geometry resolution with per-owner identity.
//!
//! Every face / edge measure entity carries a typed owner ([`GeomOwner`]: assembly instance or
//! Part Studio part), so two instances of the same part never alias. [`resolve_measure_entity`]
//! transforms the geometry of exactly that owner into world space.

use inventia_math::DVec3;
use inventia_protocol::{AssemblyInstance, EdgeRef, FaceSurfaceKind, PartBody};

use crate::selection::{EdgeKey, FaceKey, GeomOwner};
use crate::ui_state::{ClientUiState, MeasureEntity};

/// `(points, normal / direction, center)` of a measured entity, all in world space.
pub type MeasureGeometry = (Vec<DVec3>, Option<DVec3>, Option<DVec3>);

/// Part body shown by an assembly instance (its per-instance / catalog entry).
pub fn instance_part<'a>(ui_state: &'a ClientUiState, inst: &AssemblyInstance) -> Option<&'a PartBody> {
    crate::scene_sync::catalog_entry_for_instance(&ui_state.snapshot.part_catalog, inst).map(|c| &c.part)
}

/// Face geometry of `part` (mesh space) transformed by `xf`.
pub fn face_geometry(part: &PartBody, face_id: u32, xf: &glam::DMat4) -> Option<MeasureGeometry> {
    let mesh = &part.mesh;
    let fd = mesh.faces.iter().find(|f| f.face_id == face_id);
    let rot = |v: DVec3| xf.transform_vector3(v).normalize_or_zero();
    let (mut normal, mut center) = match fd.map(|f| f.kind) {
        Some(FaceSurfaceKind::Plane { origin, normal }) => (Some(rot(normal)), Some(xf.transform_point3(origin))),
        Some(FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. }) => {
            (Some(rot(axis_dir)), Some(xf.transform_point3(axis_origin)))
        }
        _ => (None, None),
    };
    let mut pts = Vec::new();
    for t in mesh.indices.as_chunks::<3>().0 {
        let (i0, i1, i2) = (t[0] as usize, t[1] as usize, t[2] as usize);
        if mesh.vertex_face_ids.get(i0) == Some(&face_id) {
            for i in [i0, i1, i2] {
                if let Some(p) = mesh.positions_mm.get(i) {
                    pts.push(xf.transform_point3(DVec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2]))));
                }
            }
        }
    }
    // The axis starts wherever the shape it came from did: the middle of the face counts.
    if let (Some(FaceSurfaceKind::Cylinder { .. }), Some(c), Some(d)) = (fd.map(|f| f.kind), center, normal) {
        let (lo, hi) = pts.iter().map(|p| (*p - c).dot(d)).fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), t| (l.min(t), h.max(t)));
        if lo <= hi {
            center = Some(c + d * (0.5 * (lo + hi)));
        }
    }
    if pts.is_empty() && fd.is_none() {
        return None;
    }
    if center.is_none() && !pts.is_empty() {
        center = Some(pts.iter().copied().sum::<DVec3>() / pts.len() as f64);
    }
    if normal.is_some_and(|n| n.length_squared() < 0.5) {
        normal = None;
    }
    Some((pts, normal, center))
}

/// Edge geometry of `part` (mesh space) transformed by `xf`.
pub fn edge_geometry(part: &PartBody, edge_id: u32, xf: &glam::DMat4) -> Option<MeasureGeometry> {
    let edge = part.mesh.edges.iter().find(|e| e.edge_id == edge_id)?;
    let pts: Vec<DVec3> = edge
        .points_mm
        .iter()
        .map(|p| xf.transform_point3(DVec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2]))))
        .collect();
    if pts.is_empty() {
        return None;
    }
    let dir = match (pts.first(), pts.last()) {
        (Some(a), Some(b)) if (*b - *a).length_squared() > 1e-12 => Some((*b - *a).normalize()),
        _ => None,
    };
    let center = match circle_of(&pts) {
        Some((c, _, true)) => c,
        _ => pts.iter().copied().sum::<DVec3>() / pts.len() as f64,
    };
    Some((pts, dir, Some(center)))
}

/// World-space geometry of a measure entity on its owner. `None` when the owner is gone.
pub fn resolve_measure_entity(ui_state: &ClientUiState, ent: &MeasureEntity) -> Option<MeasureGeometry> {
    match ent {
        MeasureEntity::Face(key) => {
            let part = ui_state.owner_part(key.owner)?;
            face_geometry(part, key.face_id, &ui_state.owner_matrix(key.owner)?)
        }
        MeasureEntity::Edge(key, _) => {
            let part = ui_state.owner_part(key.owner)?;
            edge_geometry(part, key.edge_id, &ui_state.owner_matrix(key.owner)?)
        }
        MeasureEntity::Point { pos_mm, .. } | MeasureEntity::Point3(pos_mm, ..) => {
            let p = DVec3::from_array(*pos_mm);
            Some((vec![p], None, Some(p)))
        }
    }
}

/// Measure entity for a face.
/// What a face is, in words: kind and size, one line each.
pub fn describe_face(ui_state: &ClientUiState, key: FaceKey) -> Vec<String> {
    let part = match key.owner {
        GeomOwner::Part(id) => ui_state.snapshot.parts.iter().find(|p| p.part_id == id),
        GeomOwner::Instance(id) => {
            ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == id).and_then(|i| instance_part(ui_state, i))
        }
    };
    let Some(face) = part.and_then(|p| p.mesh.faces.iter().find(|f| f.face_id == key.face_id)) else {
        return vec!["Face".into()];
    };
    let kind = match face.kind {
        FaceSurfaceKind::Plane { .. } => "Flat face".to_string(),
        FaceSurfaceKind::Cylinder { radius_mm, .. } => format!("Round face, Ø {:.2} mm (R {radius_mm:.2})", 2.0 * radius_mm),
        FaceSurfaceKind::Other => "Curved face".to_string(),
    };
    vec![kind, format!("Area: {:.2} mm²", face.area_mm2)]
}

/// What an edge is, in words: straight, a circle or an arc with its size.
pub fn describe_edge(pts: &[DVec3]) -> String {
    match circle_of(pts) {
        Some((_, r, true)) => format!("Circle, Ø {:.2} mm", 2.0 * r),
        Some((_, r, false)) => format!("Arc, R {r:.2} mm"),
        None => {
            let straight = pts.iter().map(|p| (*p - pts[0]).length()).fold(0.0, f64::max);
            if polyline_length(pts) - straight < 1e-4 * straight.max(1.0) { "Straight edge".into() } else { "Curved edge".into() }
        }
    }
}

fn polyline_length(pts: &[DVec3]) -> f64 {
    pts.windows(2).map(|w| (w[1] - w[0]).length()).sum()
}

/// Length of an edge: exact for circles and arcs, whose points are only samples.
pub fn edge_length(pts: &[DVec3]) -> f64 {
    match circle_of(pts) {
        Some((_, r, _)) => pts.windows(2).map(|w| 2.0 * r * ((w[1] - w[0]).length() / (2.0 * r)).min(1.0).asin()).sum(),
        None => polyline_length(pts),
    }
}

/// Centre, radius and "goes all the way round" of an edge that is a circle or an arc.
fn circle_of(pts: &[DVec3]) -> Option<(DVec3, f64, bool)> {
    let (&a, &b) = (pts.first()?, pts.last()?);
    if pts.len() < 3 {
        return None;
    }
    // Circle through three of its points; for a closed edge the ends are the same point.
    let closed = (a - b).length() < 1e-4;
    let (p, q, r) = if closed { (a, pts[pts.len() / 3], pts[2 * pts.len() / 3]) } else { (a, pts[pts.len() / 2], b) };
    let (u, v) = (q - p, r - p);
    let n = u.cross(v);
    if n.length() < 1e-6 * u.length() * v.length() {
        return None;
    }
    let c = p + (v.length_squared() * n.cross(u) + u.length_squared() * v.cross(n)) / (2.0 * n.length_squared());
    let radius = (p - c).length();
    if pts.iter().any(|x| ((*x - c).length() - radius).abs() > 1e-3 * radius.max(1.0)) {
        return None;
    }
    Some((c, radius, closed))
}

pub fn face_entity(key: FaceKey) -> MeasureEntity {
    MeasureEntity::Face(key)
}

/// Measure entity for an edge (`eref` holds the local id and the picked world midpoint).
pub fn edge_entity(key: EdgeKey, eref: EdgeRef) -> MeasureEntity {
    MeasureEntity::Edge(key, eref)
}

/// Minimum distance between two point sets (brute force; measure sets are small).
pub fn min_distance(a: &[DVec3], b: &[DVec3]) -> Option<(f64, DVec3, DVec3)> {
    let mut best: Option<(f64, DVec3, DVec3)> = None;
    for &pa in a {
        for &pb in b {
            let d = (pa - pb).length_squared();
            if best.is_none_or(|(bd, ..)| d < bd) {
                best = Some((d, pa, pb));
            }
        }
    }
    best.map(|(d, pa, pb)| (d.sqrt(), pa, pb))
}

/// Pushes a measure entity (keeps the last two).
pub fn push_measure_item(ui_state: &mut ClientUiState, ent: MeasureEntity) {
    if ui_state.measure_items.len() >= 2 {
        ui_state.measure_items.remove(0);
    }
    ui_state.measure_items.push(ent);
    ui_state.overlay_dirty = true;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::assembly_drag::tests::inst;
    use inventia_protocol::{BRepSceneMesh, CatalogPartEntry, FaceDescriptor};

    /// Plate with one planar face (id 7) at z = 0 spanning [0,10]^2 and one edge (id 3).
    #[test]
    fn edges_are_described_by_their_shape() {
        let on = |deg: f64| DVec3::new(3.0 + 4.0 * deg.to_radians().cos(), 4.0 * deg.to_radians().sin(), 7.0);
        let circle: Vec<DVec3> = (0..=36).map(|i| on(f64::from(i) * 10.0)).collect();
        assert_eq!(describe_edge(&circle), "Circle, Ø 8.00 mm");
        assert!((edge_length(&circle) - 8.0 * std::f64::consts::PI).abs() < 1e-9, "not the sum of the chords");
        assert_eq!(describe_edge(&circle[..10]), "Arc, R 4.00 mm");
        assert_eq!(describe_edge(&[DVec3::ZERO, DVec3::X, DVec3::X * 2.0]), "Straight edge");
        assert_eq!(describe_edge(&[DVec3::ZERO, DVec3::new(1.0, 1.0, 0.0), DVec3::new(2.0, 1.5, 0.0), DVec3::new(9.0, 1.0, 0.0)]), "Curved edge");
    }

    pub(crate) fn plate_part() -> PartBody {
        let mesh = BRepSceneMesh {
            positions_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![7; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![FaceDescriptor {
                face_id: 7,
                kind: FaceSurfaceKind::Plane { origin: DVec3::new(5.0, 5.0, 0.0), normal: DVec3::Z },
                area_mm2: 100.0,
            }],
            edges: vec![inventia_protocol::EdgePolyline {
                edge_id: 3,
                part_id: 1,
                local_edge_index: 0,
                points_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0]],
            }],
            ..Default::default()
        };
        PartBody {
            part_id: 1,
            name: "Plate".into(),
            color_rgba: [0.5; 4],
            visible: true,
            mesh: mesh.into(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: Vec::new(),
            info: Default::default(),
        }
    }

    #[test]
    fn same_face_on_two_instances_measures_their_real_distance() {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part: plate_part(), instance_id: None }];
        // Instance 1 at the origin; instance 2 lifted 25 mm and turned upside down.
        ui.snapshot.assembly_instances = vec![inst(1, [0.0; 3], [0.0; 3]), inst(2, [0.0, 0.0, 25.0], [180.0, 0.0, 0.0])];

        let a = resolve_measure_entity(&ui, &face_entity(FaceKey::instance(1, 7))).expect("face on instance 1");
        let b = resolve_measure_entity(&ui, &face_entity(FaceKey::instance(2, 7))).expect("face on instance 2");
        let (d, ..) = min_distance(&a.0, &b.0).expect("points");
        assert!((d - 25.0).abs() < 1e-6, "distance {d}");
        let (na, nb) = (a.1.expect("normal"), b.1.expect("normal"));
        assert!((na - DVec3::Z).length() < 1e-9);
        assert!((nb + DVec3::Z).length() < 1e-9, "instance 2 normal is flipped: {nb:?}");
        // Centers are per instance (instance 2's plate is mirrored in y by the X flip).
        assert!((a.2.expect("c") - DVec3::new(5.0, 5.0, 0.0)).length() < 1e-9);
        assert!((b.2.expect("c") - DVec3::new(5.0, -5.0, 25.0)).length() < 1e-9);

        // Edges resolve per instance too.
        let eref = EdgeRef { part_id: 1, edge_id: 3, local_edge_index: 0, midpoint_mm: [0.0; 3], pin: Default::default() };
        let ea = resolve_measure_entity(&ui, &edge_entity(EdgeKey::instance(1, 3), eref)).expect("edge 1");
        let eb = resolve_measure_entity(&ui, &edge_entity(EdgeKey::instance(2, 3), eref)).expect("edge 2");
        assert!((ea.2.expect("c") - eb.2.expect("c")).length() > 24.0);
    }

    #[test]
    fn instances_with_equal_low_id_bits_measure_independently() {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part: plate_part(), instance_id: None }];
        let (a, b) = ((1u64 << 32) | 5, (2u64 << 32) | 5);
        ui.snapshot.assembly_instances = vec![inst(a, [0.0; 3], [0.0; 3]), inst(b, [0.0, 0.0, 40.0], [0.0; 3])];
        let ga = resolve_measure_entity(&ui, &face_entity(FaceKey::instance(a, 7))).expect("a");
        let gb = resolve_measure_entity(&ui, &face_entity(FaceKey::instance(b, 7))).expect("b");
        assert!((gb.2.expect("c").z - ga.2.expect("c").z - 40.0).abs() < 1e-9);
        // A deleted owner resolves to nothing (never to a look-alike instance).
        assert!(resolve_measure_entity(&ui, &face_entity(FaceKey::instance(3u64 << 32 | 5, 7))).is_none());
    }
}
