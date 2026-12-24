//! The tetrahedral volume mesh produced by [`crate::mesh_body`].

use std::collections::BTreeSet;

use crate::geom::{tet_volume6, V3};

/// Local corner indices of each tetrahedron face, outward oriented: `TET_FACES[i]` is the
/// face opposite corner `i`.
pub const TET_FACES: [[usize; 3]; 4] = [[1, 2, 3], [0, 3, 2], [0, 1, 3], [0, 2, 1]];

/// Local corner pairs of the six mid-edge nodes of a quadratic tetrahedron, in the order of
/// [`TetMesh::mid_nodes`].
pub const TET_EDGES: [[usize; 2]; 6] = [[0, 1], [1, 2], [2, 0], [0, 3], [1, 3], [2, 3]];

/// Mesh order of the volume elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementOrder {
    /// 4-node tetrahedra (constant strain).
    Linear,
    /// 10-node isoparametric tetrahedra: mid-edge nodes at the edge midpoints, except on faces
    /// with an exact surface, where they lie on that surface (curved edges).
    Quadratic,
}

/// One boundary triangle of the volume mesh, lying on the B-Rep face `face_id`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoundaryFace {
    /// The tetrahedron it bounds (index into [`TetMesh::tets`]).
    pub element: u32,
    /// Which face of that tetrahedron ([`TET_FACES`] index).
    pub local_face: u8,
    /// Corner nodes, counter-clockwise seen from outside the body.
    pub corners: [u32; 3],
    /// Mid-edge nodes of the edges `corners[0..1]`, `corners[1..2]`, `corners[2..0]`
    /// (quadratic meshes only).
    pub mids: Option<[u32; 3]>,
    pub face_id: u64,
}

impl BoundaryFace {
    /// All nodes: corners, then mid-edge nodes when quadratic.
    pub fn nodes(&self) -> Vec<u32> {
        let mut v = self.corners.to_vec();
        if let Some(m) = self.mids {
            v.extend_from_slice(&m);
        }
        v
    }
}

/// A linear display triangle of the boundary (quadratic faces split in four).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayTriangle {
    /// Node indices, counter-clockwise seen from outside.
    pub nodes: [u32; 3],
    /// The tetrahedron it bounds.
    pub element: u32,
    pub face_id: u64,
}

/// A conforming tetrahedral mesh of one body (mm).
///
/// Node numbering: the first [`TetMesh::corner_node_count`] nodes are tetrahedron corners, the
/// rest are mid-edge nodes of quadratic meshes. Every tetrahedron is right-handed (positive
/// volume).
#[derive(Clone, Debug, PartialEq)]
pub struct TetMesh {
    pub nodes: Vec<[f64; 3]>,
    pub corner_node_count: usize,
    pub order: ElementOrder,
    /// Corner nodes of each tetrahedron.
    pub tets: Vec<[u32; 4]>,
    /// Mid-edge nodes per tetrahedron in [`TET_EDGES`] order (empty for linear meshes).
    pub mid_nodes: Vec<[u32; 6]>,
    /// Every boundary triangle, tagged with its source face id.
    pub boundary: Vec<BoundaryFace>,
    /// The global target edge length used, mm.
    pub element_size_mm: f64,
}

impl TetMesh {
    pub fn element_count(&self) -> usize {
        self.tets.len()
    }

    pub fn nodes_per_element(&self) -> usize {
        match self.order {
            ElementOrder::Linear => 4,
            ElementOrder::Quadratic => 10,
        }
    }

    /// Nodes of element `e`: 4 corners, then the 6 mid-edge nodes when quadratic.
    pub fn element_nodes(&self, e: usize) -> Vec<u32> {
        let mut v = self.tets[e].to_vec();
        if self.order == ElementOrder::Quadratic {
            v.extend_from_slice(&self.mid_nodes[e]);
        }
        v
    }

    /// Signed volume of element `e`, mm^3 (of the curved geometry for quadratic elements).
    pub fn element_volume(&self, e: usize) -> f64 {
        crate::element::element_volume(&self.element_positions(e), self.order == ElementOrder::Quadratic)
    }

    /// Node positions of element `e` in [`TetMesh::element_nodes`] order.
    pub(crate) fn element_positions(&self, e: usize) -> Vec<V3> {
        self.element_nodes(e).iter().map(|&n| self.nodes[n as usize]).collect()
    }

    /// Total volume, mm^3.
    pub fn volume(&self) -> f64 {
        (0..self.tets.len()).map(|e| self.element_volume(e)).sum()
    }

    /// Shape quality of element `e` in `(0, 1]` (1 = regular tetrahedron, -> 0 for slivers):
    /// `6 sqrt(2) V / l_rms^3`.
    pub fn element_quality(&self, e: usize) -> f64 {
        let p = self.tets[e].map(|i| self.nodes[i as usize]);
        tet_quality(p)
    }

    /// The distinct face ids found on the boundary, sorted.
    pub fn face_ids(&self) -> Vec<u64> {
        self.boundary.iter().map(|b| b.face_id).collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// Every node (corner and mid-edge) on the boundary faces tagged `face_id`, sorted.
    pub fn face_nodes(&self, face_id: u64) -> Vec<u32> {
        self.boundary.iter().filter(|b| b.face_id == face_id).flat_map(|b| b.nodes()).collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// Area of the boundary faces tagged `face_id`, mm^2.
    pub fn face_area(&self, face_id: u64) -> f64 {
        self.boundary.iter().filter(|b| b.face_id == face_id).map(|b| self.boundary_face_area(b)).sum()
    }

    /// Area of one boundary face (of the curved geometry when quadratic).
    pub(crate) fn boundary_face_area(&self, b: &BoundaryFace) -> f64 {
        let x: Vec<V3> = b.nodes().iter().map(|&n| self.nodes[n as usize]).collect();
        crate::element::face_points(&x, b.mids.is_some()).iter().map(|(_, n)| crate::geom::norm(*n)).sum()
    }

    /// Boundary as linear triangles for display (a quadratic face becomes four triangles).
    pub fn display_triangles(&self) -> Vec<DisplayTriangle> {
        let mut out = Vec::with_capacity(self.boundary.len() * 4);
        for b in &self.boundary {
            let [a, c, e] = b.corners;
            match b.mids {
                None => out.push(DisplayTriangle { nodes: [a, c, e], element: b.element, face_id: b.face_id }),
                Some([ab, ce, ea]) => {
                    for nodes in [[a, ab, ea], [ab, c, ce], [ea, ce, e], [ab, ce, ea]] {
                        out.push(DisplayTriangle { nodes, element: b.element, face_id: b.face_id });
                    }
                }
            }
        }
        out
    }
}

pub(crate) fn tet_quality(p: [V3; 4]) -> f64 {
    let v = tet_volume6(p[0], p[1], p[2], p[3]) / 6.0;
    let mut l2 = 0.0;
    for [i, j] in TET_EDGES {
        l2 += crate::geom::dist2(p[i], p[j]);
    }
    let lrms = (l2 / 6.0).sqrt();
    if lrms <= 0.0 { 0.0 } else { 6.0 * std::f64::consts::SQRT_2 * v / (lrms * lrms * lrms) }
}
