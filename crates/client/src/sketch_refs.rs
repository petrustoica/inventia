#![forbid(unsafe_code)]

use inventia_math::{DVec2, DVec3, DatumPlane, PlaneFrame3, SketchCurve};
use inventia_protocol::{
    DocumentSnapshot, EdgeId, ExternalRefSource, FaceId, FaceSurfaceKind, FeatureId, FeatureNode,
    SketchData, SketchPlaneRef,
};

#[derive(Clone, Debug, PartialEq)]
pub struct ExternalRefPoint {
    pub uv: DVec2,
    pub source: ExternalRefSource,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExternalRefCurveKind {
    Line { p0: DVec2, p1: DVec2, is_plane_axis: bool },
    Circle { center: DVec2, radius_mm: f64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExternalRefCurve {
    pub kind: ExternalRefCurveKind,
    pub source: ExternalRefSource,
}

impl ExternalRefCurve {
    pub fn p0(&self) -> Option<DVec2> {
        match self.kind {
            ExternalRefCurveKind::Line { p0, .. } => Some(p0),
            _ => None,
        }
    }

    pub fn p1(&self) -> Option<DVec2> {
        match self.kind {
            ExternalRefCurveKind::Line { p1, .. } => Some(p1),
            _ => None,
        }
    }

    pub fn is_plane_axis(&self) -> bool {
        match self.kind {
            ExternalRefCurveKind::Line { is_plane_axis, .. } => is_plane_axis,
            _ => false,
        }
    }

    pub fn center(&self) -> Option<DVec2> {
        match self.kind {
            ExternalRefCurveKind::Circle { center, .. } => Some(center),
            _ => None,
        }
    }

    pub fn radius_mm(&self) -> Option<f64> {
        match self.kind {
            ExternalRefCurveKind::Circle { radius_mm, .. } => Some(radius_mm),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExternalRefEntity {
    Point { uv: DVec2, source: ExternalRefSource },
    Line { p0: DVec2, p1: DVec2, is_plane_axis: bool, source: ExternalRefSource },
    Circle { center: DVec2, radius_mm: f64, source: ExternalRefSource },
}

impl ExternalRefEntity {
    pub fn source(&self) -> &ExternalRefSource {
        match self {
            Self::Point { source, .. } => source,
            Self::Line { source, .. } => source,
            Self::Circle { source, .. } => source,
        }
    }

    pub fn uv(&self) -> Option<DVec2> {
        match self {
            Self::Point { uv, .. } => Some(*uv),
            _ => None,
        }
    }

    pub fn is_plane_axis(&self) -> bool {
        match self {
            Self::Line { is_plane_axis, .. } => *is_plane_axis,
            _ => false,
        }
    }
}

pub type ExternalSketchRefs = ProjectedSketchRefs;

#[derive(Clone, Debug, Default)]
pub struct ProjectedSketchRefs {
    pub entities: Vec<ExternalRefEntity>,
    pub points: Vec<ExternalRefPoint>,
    pub curves: Vec<ExternalRefCurve>,
    pub host_face_edge_ids: Vec<EdgeId>,
    /// Sources whose projection coincided with an already listed entity (e.g. a hole's rim
    /// edge and its cylinder face): `(source, index into entities)`. Lets a 3D pick of
    /// either source find the shared entity.
    pub aliases: Vec<(ExternalRefSource, usize)>,
}

impl ProjectedSketchRefs {
    pub fn is_host_face_edge(&self, edge_id: EdgeId) -> bool {
        self.host_face_edge_ids.contains(&edge_id)
    }

    pub fn push_point(&mut self, uv: DVec2, source: ExternalRefSource) {
        if !self.points.iter().any(|p| (p.uv - uv).length() < 1e-3) {
            self.entities.push(ExternalRefEntity::Point { uv, source: source.clone() });
            self.points.push(ExternalRefPoint { uv, source });
        } else {
            self.alias_existing(source, |e| matches!(e, ExternalRefEntity::Point { uv: q, .. } if (*q - uv).length() < 1e-3));
        }
    }

    fn alias_existing(&mut self, source: ExternalRefSource, same: impl Fn(&ExternalRefEntity) -> bool) {
        if let Some(i) = self.entities.iter().position(same)
            && !self.entities[i].source().same_entity(&source)
        {
            self.aliases.push((source, i));
        }
    }

    /// The projected entity of an upstream entity identified by its source (as picked in 3D),
    /// wherever its projection lies relative to the 2D cursor. A `PartEdge` that projects as
    /// several segments resolves to the segment nearest the given edge points.
    pub fn entity_for_source(&self, source: &ExternalRefSource) -> Option<ExternalRefEntity> {
        // A circular edge lists its circle and its centre point under one source: the curve
        // is what was picked.
        let direct = self.entities.iter().filter(|e| e.source().same_entity(source));
        let aliased = self
            .aliases
            .iter()
            .filter(|(a, _)| a.same_entity(source))
            .filter_map(|(_, i)| self.entities.get(*i));
        let found: Vec<&ExternalRefEntity> = direct.chain(aliased).collect();
        if let Some(e) = found.iter().find(|e| !matches!(e, ExternalRefEntity::Point { .. })).or(found.first()) {
            return Some((*e).clone());
        }
        let ExternalRefSource::PartEdge { part_id, edge_id, p0_mm, p1_mm } = source else {
            return None;
        };
        let mid = |a: &[f64; 3], b: &[f64; 3]| (DVec3::from_array(*a) + DVec3::from_array(*b)) * 0.5;
        let want = mid(p0_mm, p1_mm);
        let on_edge = |src: &ExternalRefSource| match src {
            ExternalRefSource::PartEdge { part_id: p, edge_id: e, p0_mm: a, p1_mm: b } if p == part_id && e == edge_id => {
                Some((mid(a, b) - want).length())
            }
            _ => None,
        };
        self.entities
            .iter()
            .filter_map(|e| on_edge(e.source()).map(|d| (d, e)))
            .chain(
                self.aliases
                    .iter()
                    .filter_map(|(a, i)| Some((on_edge(a)?, self.entities.get(*i)?))),
            )
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, e)| e.clone())
    }

    pub fn push_line(&mut self, p0: DVec2, p1: DVec2, is_plane_axis: bool, source: ExternalRefSource) {
        if (p1 - p0).length() < 1e-3 {
            return;
        }
        let same = |a: DVec2, b: DVec2| {
            ((a - p0).length() < 1e-3 && (b - p1).length() < 1e-3) || ((a - p1).length() < 1e-3 && (b - p0).length() < 1e-3)
        };
        if !self.curves.iter().any(|c| match &c.kind {
            ExternalRefCurveKind::Line { p0: ep0, p1: ep1, .. } => same(*ep0, *ep1),
            _ => false,
        }) {
            self.entities.push(ExternalRefEntity::Line { p0, p1, is_plane_axis, source: source.clone() });
            self.curves.push(ExternalRefCurve {
                kind: ExternalRefCurveKind::Line { p0, p1, is_plane_axis },
                source,
            });
        } else {
            self.alias_existing(source, |e| matches!(e, ExternalRefEntity::Line { p0: a, p1: b, .. } if same(*a, *b)));
        }
    }

    pub fn push_circle(&mut self, center: DVec2, radius_mm: f64, source: ExternalRefSource) {
        if radius_mm < 1e-3 {
            return;
        }
        let same = |c: DVec2, r: f64| (c - center).length() < 1e-3 && (r - radius_mm).abs() < 1e-3;
        if !self.curves.iter().any(|c| match &c.kind {
            ExternalRefCurveKind::Circle { center: cc, radius_mm: cr } => same(*cc, *cr),
            _ => false,
        }) {
            self.entities.push(ExternalRefEntity::Circle { center, radius_mm, source: source.clone() });
            self.curves.push(ExternalRefCurve {
                kind: ExternalRefCurveKind::Circle { center, radius_mm },
                source,
            });
        } else {
            self.alias_existing(source, |e| matches!(e, ExternalRefEntity::Circle { center: c, radius_mm: r, .. } if same(*c, *r)));
        }
    }

    pub fn build_projected_sketch_refs(
        sketch: &SketchData,
        snapshot: &DocumentSnapshot,
        show_datums: bool,
    ) -> Self {
        let (active_sketch_id, sketch_frame, host_face_id) = match &sketch.plane {
            SketchPlaneRef::PlanarFace { source_face_id, frame, .. } if sketch.imprint_face() => {
                (sketch.id, *frame, Some(*source_face_id))
            }
            _ => (sketch.id, sketch.plane.frame(), None),
        };
        Self::build_internal(active_sketch_id, sketch_frame, host_face_id, snapshot, show_datums)
    }

    pub fn from_snapshot(
        active_sketch_id: FeatureId,
        sketch_frame: PlaneFrame3,
        snapshot: &DocumentSnapshot,
        show_datums: bool,
    ) -> Self {
        let host_face_id = snapshot.features.iter().find_map(|f| match f {
            FeatureNode::Sketch(s) if s.id == active_sketch_id && s.imprint_face() => match &s.plane {
                SketchPlaneRef::PlanarFace { source_face_id, .. } => Some(*source_face_id),
                _ => None,
            },
            _ => None,
        });
        Self::build_internal(active_sketch_id, sketch_frame, host_face_id, snapshot, show_datums)
    }

    fn build_internal(
        active_sketch_id: FeatureId,
        sketch_frame: PlaneFrame3,
        host_face_id: Option<FaceId>,
        snapshot: &DocumentSnapshot,
        show_datums: bool,
    ) -> Self {
        let mut refs = Self::default();
        let scope = UpstreamScope::new(active_sketch_id, snapshot);

        // The origin planes come before the sketch's own axes: where both are the same line,
        // the reference is the plane and follows it when the sketch plane moves.
        if show_datums {
            for plane in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
                if inventia_protocol::datum::datum_visible(&snapshot.datum_display, inventia_protocol::DatumKind::from_plane(plane))
                    && let Some((p0, p1)) = plane_trace_uv(&PlaneFrame3::from_datum(plane), &sketch_frame)
                {
                    refs.push_line(p0, p1, true, ExternalRefSource::DatumPlane { plane });
                }
            }
        }
        // The two axes and the origin of the sketch frame, even when `show_datums` is false.
        refs.push_point(DVec2::ZERO, ExternalRefSource::DatumAxis { is_vertical: false });
        for (is_vertical, end) in [(false, DVec2::X * 2000.0), (true, DVec2::Y * 2000.0)] {
            refs.push_line(-end, end, true, ExternalRefSource::DatumAxis { is_vertical });
        }
        for (pos, feat) in snapshot.features.iter().enumerate() {
            if let FeatureNode::Plane(p) = feat
                && p.visible
                && scope.feature_is_upstream(pos)
            {
                if let Some((p0, p1)) = plane_trace_uv(&p.frame, &sketch_frame) {
                    refs.push_line(p0, p1, true, ExternalRefSource::CustomPlane { plane_id: p.id });
                }
            }
        }

        for (pos, feat) in snapshot.features.iter().enumerate() {
            if let FeatureNode::Sketch(sk) = feat
                && sk.id != active_sketch_id
                && sk.visible
                && scope.feature_is_upstream(pos)
            {
                let other_frame = sk.plane.frame();
                for (pt_idx, &pt) in sk.points.iter().enumerate() {
                    refs.push_point(
                        sketch_frame.to_uv(other_frame.to_world(pt)),
                        ExternalRefSource::SketchPoint { sketch_id: sk.id, pt_idx },
                    );
                }
                let parallel = (other_frame.normal.dot(sketch_frame.normal)).abs() > 0.999;
                for c in &sk.curves {
                    match *c {
                        SketchCurve::Line { id, start_idx, end_idx } => {
                            if let (Some(&p0), Some(&p1)) = (sk.points.get(start_idx), sk.points.get(end_idx)) {
                                let uv0 = sketch_frame.to_uv(other_frame.to_world(p0));
                                let uv1 = sketch_frame.to_uv(other_frame.to_world(p1));
                                refs.push_line(
                                    uv0,
                                    uv1,
                                    false,
                                    ExternalRefSource::SketchCurve { sketch_id: sk.id, curve_id: id },
                                );
                            }
                        }
                        SketchCurve::Circle { id, center_idx, radius_mm, .. } if parallel => {
                            if let Some(&c) = sk.points.get(center_idx) {
                                let center = sketch_frame.to_uv(other_frame.to_world(c));
                                refs.push_circle(
                                    center,
                                    radius_mm,
                                    ExternalRefSource::SketchCurve { sketch_id: sk.id, curve_id: id },
                                );
                                refs.push_point(
                                    center,
                                    ExternalRefSource::SketchPoint { sketch_id: sk.id, pt_idx: center_idx },
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        for part in &snapshot.parts {
            // Parts are only referencable when the snapshot was evaluated up to this sketch;
            // otherwise they may contain geometry created by later features.
            if !part.visible || !scope.parts_are_upstream {
                continue;
            }
            for face in &part.mesh.faces {
                if let FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } = face.kind
                    && axis_dir.dot(sketch_frame.normal).abs() > 0.999
                {
                    let center = sketch_frame.to_uv(axis_origin);
                    let src = ExternalRefSource::CylinderFace {
                        part_id: part.part_id,
                        face_id: face.face_id,
                        axis_origin_mm: [axis_origin.x, axis_origin.y, axis_origin.z],
                        axis_dir: [axis_dir.x, axis_dir.y, axis_dir.z],
                        radius_mm,
                    };
                    refs.push_circle(center, radius_mm, src.clone());
                    refs.push_point(center, src);
                }
            }
            for edge in &part.mesh.edges {
                let is_host_face = if let Some(hfid) = host_face_id {
                    part.mesh.faces.iter().any(|f| f.face_id == hfid)
                        && !edge.points_mm.is_empty()
                        && edge.points_mm.iter().all(|pt| {
                            let p = DVec3::new(pt[0] as f64, pt[1] as f64, pt[2] as f64);
                            (p - sketch_frame.origin).dot(sketch_frame.normal).abs() < 1e-2
                        })
                } else {
                    false
                };
                if is_host_face && !refs.host_face_edge_ids.contains(&edge.edge_id) {
                    refs.host_face_edge_ids.push(edge.edge_id);
                }

                if edge.points_mm.len() == 2 {
                    let p0 = DVec3::new(edge.points_mm[0][0] as f64, edge.points_mm[0][1] as f64, edge.points_mm[0][2] as f64);
                    let p1 = DVec3::new(edge.points_mm[1][0] as f64, edge.points_mm[1][1] as f64, edge.points_mm[1][2] as f64);
                    let uv0 = sketch_frame.to_uv(p0);
                    let uv1 = sketch_frame.to_uv(p1);
                    if (uv1 - uv0).length() > 1e-3 {
                        refs.push_line(
                            uv0,
                            uv1,
                            false,
                            ExternalRefSource::PartEdge {
                                part_id: part.part_id,
                                edge_id: edge.edge_id,
                                p0_mm: [p0.x, p0.y, p0.z],
                                p1_mm: [p1.x, p1.y, p1.z],
                            },
                        );
                        refs.push_point(
                            uv0,
                            ExternalRefSource::PartVertex {
                                part_id: part.part_id,
                                local_pos_mm: [p0.x, p0.y, p0.z],
                                edge_id: Some(edge.edge_id),
                                at_end: false,
                            },
                        );
                        refs.push_point(
                            uv1,
                            ExternalRefSource::PartVertex {
                                part_id: part.part_id,
                                local_pos_mm: [p1.x, p1.y, p1.z],
                                edge_id: Some(edge.edge_id),
                                at_end: true,
                            },
                        );
                    }
                } else if edge.points_mm.len() >= 3 {
                    let n_pts = edge.points_mm.len();
                    let p_first = DVec3::new(edge.points_mm[0][0] as f64, edge.points_mm[0][1] as f64, edge.points_mm[0][2] as f64);
                    let p_mid = DVec3::new(edge.points_mm[n_pts / 2][0] as f64, edge.points_mm[n_pts / 2][1] as f64, edge.points_mm[n_pts / 2][2] as f64);
                    let p_last = DVec3::new(edge.points_mm[n_pts - 1][0] as f64, edge.points_mm[n_pts - 1][1] as f64, edge.points_mm[n_pts - 1][2] as f64);

                    let uv_first = sketch_frame.to_uv(p_first);
                    let uv_mid = sketch_frame.to_uv(p_mid);
                    let uv_last = sketch_frame.to_uv(p_last);

                    let (uv_a, uv_b, uv_c) = if (uv_first - uv_last).length() < 1e-3 && n_pts >= 4 {
                        (
                            uv_first,
                            sketch_frame.to_uv(DVec3::new(edge.points_mm[n_pts / 3][0] as f64, edge.points_mm[n_pts / 3][1] as f64, edge.points_mm[n_pts / 3][2] as f64)),
                            sketch_frame.to_uv(DVec3::new(edge.points_mm[(2 * n_pts) / 3][0] as f64, edge.points_mm[(2 * n_pts) / 3][1] as f64, edge.points_mm[(2 * n_pts) / 3][2] as f64)),
                        )
                    } else {
                        (uv_first, uv_mid, uv_last)
                    };

                    // An edge on a cylinder face (axis along the sketch normal) is that cylinder's
                    // exact circle: the tessellation only identifies the cylinder, it never
                    // supplies the geometry. Only edges on no such cylinder are fitted.
                    let (center, r) = exact_cylinder_circle(&part.mesh.faces, &edge.points_mm, &sketch_frame)
                        .unwrap_or_else(|| {
                            let (c, _) = compute_circumcenter_and_ccw_uv(uv_a, uv_b, uv_c);
                            (c, (uv_a - c).length())
                        });

                    let is_circle = r > 1e-3 && edge.points_mm.iter().all(|pt| {
                        let uv = sketch_frame.to_uv(DVec3::new(pt[0] as f64, pt[1] as f64, pt[2] as f64));
                        ((uv - center).length() - r).abs() < (0.05 * r).max(0.1)
                    });

                    if is_circle && axis_parallel(&edge.points_mm, &sketch_frame) {
                        let src = ExternalRefSource::PartEdge {
                            part_id: part.part_id,
                            edge_id: edge.edge_id,
                            p0_mm: [p_first.x, p_first.y, p_first.z],
                            p1_mm: [p_last.x, p_last.y, p_last.z],
                        };
                        refs.push_circle(center, r, src.clone());
                        // The center point is bound to the circular edge (kernel re-fits it).
                        refs.push_point(center, src);
                        refs.push_point(uv_first, ExternalRefSource::PartVertex {
                            part_id: part.part_id,
                            local_pos_mm: [p_first.x, p_first.y, p_first.z],
                            edge_id: Some(edge.edge_id),
                            at_end: false,
                        });
                        if (uv_last - uv_first).length() > 1e-3 {
                            refs.push_point(uv_last, ExternalRefSource::PartVertex {
                                part_id: part.part_id,
                                local_pos_mm: [p_last.x, p_last.y, p_last.z],
                                edge_id: Some(edge.edge_id),
                                at_end: true,
                            });
                        }
                    } else {
                        for window in edge.points_mm.windows(2) {
                            let w0 = DVec3::new(window[0][0] as f64, window[0][1] as f64, window[0][2] as f64);
                            let w1 = DVec3::new(window[1][0] as f64, window[1][1] as f64, window[1][2] as f64);
                            let uva = sketch_frame.to_uv(w0);
                            let uvb = sketch_frame.to_uv(w1);
                            if (uvb - uva).length() > 1e-3 {
                                refs.push_line(
                                    uva,
                                    uvb,
                                    false,
                                    ExternalRefSource::PartEdge {
                                        part_id: part.part_id,
                                        edge_id: edge.edge_id,
                                        p0_mm: [w0.x, w0.y, w0.z],
                                        p1_mm: [w1.x, w1.y, w1.z],
                                    },
                                );
                            }
                        }
                        // Only true topological vertices (edge ends) are referencable points.
                        refs.push_point(uv_first, ExternalRefSource::PartVertex {
                            part_id: part.part_id,
                            local_pos_mm: [p_first.x, p_first.y, p_first.z],
                            edge_id: Some(edge.edge_id),
                            at_end: false,
                        });
                        refs.push_point(uv_last, ExternalRefSource::PartVertex {
                            part_id: part.part_id,
                            local_pos_mm: [p_last.x, p_last.y, p_last.z],
                            edge_id: Some(edge.edge_id),
                            at_end: true,
                        });
                    }
                }
            }
        }

        refs
    }

    pub fn find_nearest_point(&self, uv: DVec2, snap_radius_mm: f64) -> Option<DVec2> {
        let r2 = snap_radius_mm * snap_radius_mm;
        self.points
            .iter()
            .filter_map(|p| {
                let d2 = (p.uv - uv).length_squared();
                (d2 <= r2).then_some((d2, p.uv))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, pt)| pt)
    }

    pub fn find_nearest_point_ref(&self, uv: DVec2, snap_radius_mm: f64) -> Option<(ExternalRefPoint, DVec2)> {
        let r2 = snap_radius_mm * snap_radius_mm;
        self.points
            .iter()
            .filter_map(|p| {
                let d2 = (p.uv - uv).length_squared();
                (d2 <= r2).then_some((d2, p.clone(), p.uv))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, p, pt)| (p, pt))
    }

    pub fn find_nearest_curve(&self, uv: DVec2, snap_radius_mm: f64) -> Option<(ExternalRefEntity, DVec2)> {
        let mut best: Option<(f64, ExternalRefEntity, DVec2)> = None;
        for e in &self.entities {
            match e {
                ExternalRefEntity::Line { p0, p1, is_plane_axis, .. } => {
                    let v = *p1 - *p0;
                    let l2 = v.length_squared();
                    let pt = if l2 > 1e-9 {
                        *p0 + v * ((uv - *p0).dot(v) / l2).clamp(0.0, 1.0)
                    } else {
                        *p0
                    };
                    let d = (uv - pt).length();
                    if d <= snap_radius_mm {
                        // Regular external curves have priority over infinite plane axes when overlapping
                        let eff_d = if *is_plane_axis { d + snap_radius_mm * 0.25 } else { d };
                        if best.as_ref().is_none_or(|b| eff_d < b.0) {
                            best = Some((eff_d, e.clone(), pt));
                        }
                    }
                }
                ExternalRefEntity::Circle { center, radius_mm, .. } => {
                    let v = uv - *center;
                    let len = v.length();
                    let pt = if len > 1e-9 {
                        *center + v / len * *radius_mm
                    } else {
                        *center + DVec2::X * *radius_mm
                    };
                    let d = (uv - pt).length();
                    if d <= snap_radius_mm && best.as_ref().is_none_or(|b| d < b.0) {
                        best = Some((d, e.clone(), pt));
                    }
                }
                ExternalRefEntity::Point { .. } => {}
            }
        }
        best.map(|(_, e, pt)| (e, pt))
    }

    pub fn hover_preview_lines(&self, entity: &ExternalRefEntity) -> Vec<(DVec2, DVec2)> {
        match entity {
            ExternalRefEntity::Point { uv, .. } => {
                let r = 1.5;
                vec![
                    (*uv - DVec2::X * r, *uv + DVec2::X * r),
                    (*uv - DVec2::Y * r, *uv + DVec2::Y * r),
                ]
            }
            ExternalRefEntity::Line { p0, p1, .. } => vec![(*p0, *p1)],
            ExternalRefEntity::Circle { center, radius_mm, .. } => {
                const SEGS: usize = 36;
                let mut lines = Vec::with_capacity(SEGS);
                for i in 0..SEGS {
                    let a0 = std::f64::consts::TAU * (i as f64) / (SEGS as f64);
                    let a1 = std::f64::consts::TAU * ((i + 1) as f64) / (SEGS as f64);
                    lines.push((
                        *center + DVec2::new(a0.cos(), a0.sin()) * *radius_mm,
                        *center + DVec2::new(a1.cos(), a1.sin()) * *radius_mm,
                    ));
                }
                lines
            }
        }
    }
}

/// Trace (intersection line, clipped to +-2000 mm) of `plane` in the sketch plane `dst`.
pub fn plane_trace_uv(plane: &PlaneFrame3, dst: &PlaneFrame3) -> Option<(DVec2, DVec2)> {
    let pn = plane.normal;
    if pn.cross(dst.normal).length() <= 1e-4 {
        return None;
    }
    let a = dst.u_axis.dot(pn);
    let b = dst.v_axis.dot(pn);
    let c = (plane.origin - dst.origin).dot(pn);
    let denom = a * a + b * b;
    if denom <= 1e-8 {
        return None;
    }
    let uv0 = DVec2::new(a, b) * (c / denom);
    let t2 = DVec2::new(-b, a).normalize();
    Some((uv0 - t2 * 2000.0, uv0 + t2 * 2000.0))
}

/// Which snapshot geometry lies upstream of the active sketch (only upstream geometry may be
/// referenced; downstream references would create a dependency cycle).
#[derive(Clone, Copy, Debug)]
pub struct UpstreamScope {
    /// Features at positions `< upstream_end` precede the sketch and were evaluated.
    pub upstream_end: usize,
    /// `true` when `snapshot.parts` contain no body produced by a feature after the sketch.
    pub parts_are_upstream: bool,
}

impl UpstreamScope {
    pub fn new(active_sketch_id: FeatureId, snapshot: &DocumentSnapshot) -> Self {
        let features = &snapshot.features;
        let eval_end = snapshot
            .rollback_before
            .and_then(|rb| features.iter().position(|f| f.id() == rb))
            .unwrap_or(features.len());
        match features.iter().position(|f| f.id() == active_sketch_id) {
            // A new sketch is appended after everything that is currently evaluated.
            None => Self { upstream_end: eval_end, parts_are_upstream: true },
            Some(pos) => {
                let downstream_bodies = pos < eval_end
                    && features[pos + 1..eval_end]
                        .iter()
                        .any(|f| !matches!(f, FeatureNode::Sketch(_) | FeatureNode::Plane(_)));
                Self { upstream_end: pos.min(eval_end), parts_are_upstream: !downstream_bodies }
            }
        }
    }

    pub fn feature_is_upstream(&self, position: usize) -> bool {
        position < self.upstream_end
    }
}

/// A circular edge can be projected as a circle only when its plane is parallel to the sketch.
fn axis_parallel(points: &[[f32; 3]], frame: &PlaneFrame3) -> bool {
    points.iter().all(|p| {
        let w = DVec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2]));
        let d0 = DVec3::new(f64::from(points[0][0]), f64::from(points[0][1]), f64::from(points[0][2]));
        (w - d0).dot(frame.normal).abs() < 1e-2
    })
}

/// Exact `(center_uv, radius)` of the cylinder face (axis parallel to the sketch normal) on
/// which every sample of `points` lies, within the same tolerance the circle test uses.
/// The best-matching cylinder wins when several qualify.
fn exact_cylinder_circle(
    faces: &[inventia_protocol::FaceDescriptor],
    points: &[[f32; 3]],
    frame: &PlaneFrame3,
) -> Option<(DVec2, f64)> {
    faces
        .iter()
        .filter_map(|f| match f.kind {
            FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm }
                if radius_mm > 1e-3 && axis_dir.normalize_or_zero().dot(frame.normal).abs() > 0.999 =>
            {
                let ax = axis_dir.normalize_or_zero();
                let worst = points
                    .iter()
                    .map(|p| {
                        let d = DVec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2])) - axis_origin;
                        ((d - ax * d.dot(ax)).length() - radius_mm).abs()
                    })
                    .fold(0.0_f64, f64::max);
                (worst < (0.05 * radius_mm).max(0.1)).then_some((worst, frame.to_uv(axis_origin), radius_mm))
            }
            _ => None,
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, c, r)| (c, r))
}

fn compute_circumcenter_and_ccw_uv(p1: DVec2, p2: DVec2, p3: DVec2) -> (DVec2, bool) {
    let m12 = (p1 + p2) * 0.5;
    let v12 = p2 - p1;
    let n12 = DVec2::new(-v12.y, v12.x);
    let m23 = (p2 + p3) * 0.5;
    let v23 = p3 - p2;
    let denom = n12.dot(v23);

    let c = if denom.abs() > 1e-6 {
        let t = (m23 - m12).dot(v23) / denom;
        m12 + n12 * t
    } else {
        m12
    };
    (c, denom > 0.0)
}
