#![forbid(unsafe_code)]
#![allow(clippy::needless_range_loop)]
//! `inventia-fea`: tetrahedral volume meshing, linear static finite element analysis and SIMP
//! topology optimisation.
//!
//! Standalone (no other workspace crate): the node converts its simulation study
//! (`inventia_protocol::simulation`) into these plain types. Units: mm, N, MPa, tonne/mm^3,
//! mm/s^2. See `README.md` for the algorithms and their limits.

mod contact;
mod delaunay;
mod geom;
mod mesh;
mod delaunay2d;
mod element;
mod mesher;
mod remesh;
mod solver;
mod surface;
mod topology;

pub use contact::{Contact, ContactKind, DetectedContact, detect_contacts};
pub use mesh::{BoundaryFace, DisplayTriangle, ElementOrder, TET_EDGES, TET_FACES, TetMesh};
pub use mesher::{FaceRefinement, MeshSettings, auto_element_size, mesh_body, mesh_body_cancellable};
pub use solver::{Body, BodyResult, FaceRef, Fixture, FixtureKind, ForceDirection, Load, Material, StaticModel, StaticResult, solve_static, solve_static_cancellable};
pub use surface::{FaceSurface, SurfaceMesh};
pub use topology::{COMPLIANCE_WINDOW, MIN_STIFFNESS, TopologyIteration, TopologyResult, TopologySettings, optimize_topology, optimize_topology_cancellable};

/// Why meshing or solving failed.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum FeaError {
    /// The input surface is not a closed, consistently oriented triangulation.
    #[error("invalid surface: {0}")]
    InvalidSurface(String),
    /// A setting, material, fixture, load or contact is invalid.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The mesher could not produce a valid mesh.
    #[error("meshing failed: {0}")]
    Mesher(String),
    /// Rigid-body motion is not prevented by the fixtures and contacts.
    #[error("the model is under-constrained: {0}")]
    UnderConstrained(String),
    /// The linear solve failed.
    #[error("solver failed: {0}")]
    Solver(String),
    /// The caller set the cancel flag; the work was abandoned.
    #[error("cancelled")]
    Cancelled,
}
