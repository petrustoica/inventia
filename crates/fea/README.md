# `inventia-fea`

Tetrahedral volume meshing, linear static finite element analysis and SIMP topology optimisation
for Simulation tabs (also topology optimisation for generative design). Pure Rust, `#![forbid(unsafe_code)]`, standalone: no other workspace crate.
The node (`apps/server/src/simulation.rs`) converts a `SimulationDef` into these plain types,
runs `mesh_body_cancellable` / `solve_static_cancellable` on a worker thread and maps results
back into `SimBodyResult`.

**Units** (no conversion inside): length mm, force N, stress / pressure / modulus MPa (N/mm^2),
density tonne/mm^3 (`g/cm^3 * 1e-9`; the protocol stores g/cm^3, use `PartMaterial::density_t_mm3`),
acceleration mm/s^2. Coordinates are the caller's (`+Z` up). Face ids are B-Rep `FaceId` values (`u64`).

**Pipeline**: `SurfaceMesh` -> `mesh_body` -> `TetMesh` -> `Body` -> `StaticModel` -> `solve_static`
-> `StaticResult`; `detect_contacts` runs on the input surfaces (before meshing).
`optimize_topology` repeats `solve_static` on a `StaticModel` with per-element densities.

## Public API (re-exported from `src/lib.rs`)

- `surface.rs`: `SurfaceMesh { positions, triangles, face_ids, face_surfaces }`; `new`,
  `push_triangle`, `append`, `volume`, `face_area`, `bounds`. Per-face duplicated vertices are fine
  (welded). `face_surfaces: BTreeMap<u64, FaceSurface>` gives faces their exact geometry:
  `FaceSurface::{Plane, Cylinder, Cone, Sphere, Torus}` with `project`, `distance`, `transformed`.
  The node fills it from the kernel's `FaceSurfaceKind` (plane and cylinder only today).
- `mesher.rs`: `MeshSettings { element_size_mm: Option<f64>, quadratic, refinements }`
  (`Default` = auto size, quadratic; `with_size`), `FaceRefinement { face_ids, element_size_mm }`,
  `auto_element_size` (about 2000 cells in the volume, clamped to 1/60..1/10 of the bbox
  diagonal), `mesh_body`, `mesh_body_cancellable(&SurfaceMesh, &MeshSettings, &AtomicBool)`.
- `mesh.rs`: `TetMesh { nodes, corner_node_count, order: ElementOrder, tets, mid_nodes, boundary,
  element_size_mm }` with `element_count`, `nodes_per_element`, `element_nodes`, `element_volume`,
  `element_quality`, `volume`, `face_ids`, `face_nodes`, `face_area`, `display_triangles`;
  `BoundaryFace { element, local_face, corners, mids, face_id }`, `DisplayTriangle { nodes, element,
  face_id }` (a 6-node face gives 4), local numbering `TET_FACES` / `TET_EDGES` (`mid_nodes` order).
- `solver.rs`: `Material { youngs_modulus_mpa, poisson_ratio, density_t_mm3, yield_strength_mpa }`
  (`Material::steel()`), `Body`, `FaceRef { body, face_id }` (`body` = index into `bodies`),
  `Fixture { kind: FixtureKind, faces }` (`Fixed`, `Pinned`, `Roller`,
  `PrescribedDisplacement { displacement_mm: [Option<f64>; 3] }`), `Load::{Force, Pressure, Gravity}`
  with `ForceDirection::{Vector, Normal}`, `StaticModel { bodies, fixtures, loads, contacts,
  contact_tolerance_mm }`, `solve_static`, `solve_static_cancellable`, `StaticResult`
  (per-body `BodyResult`, `fixture_reactions_n`, `total_reaction_n`, maxima, `min_safety_factor`,
  `dof_count`), `BodyResult` (nodal `displacements_mm` / `node_von_mises_mpa`, element
  `element_stress_mpa` `[xx, yy, zz, xy, yz, zx]` at the centroid / `element_von_mises_mpa`).
- `contact.rs`: `Contact { kind: ContactKind::{Bonded, NoSeparation, Frictionless}, faces_a, faces_b }`,
  `detect_contacts(&[SurfaceMesh], tolerance_mm) -> Vec<DetectedContact { body_a, face_a, body_b, face_b }>`.
- `topology.rs`: `TopologySettings { design_body, keep_faces, volume_fraction, penalty,
  filter_radius_mm, move_limit, max_iterations, tolerance, compliance_tolerance }` (`new(body, vf)`:
  p = 3, filter = element size, move 0.2, 100 iterations, 0.01, 0.001), `optimize_topology`,
  `optimize_topology_cancellable(&StaticModel, &TopologySettings, &AtomicBool, &mut dyn FnMut(&TopologyIteration))`,
  `TopologyResult { element_density, node_density, kept_elements, history, converged, analysis }`,
  `TopologyIteration { iteration, compliance_nmm, volume_fraction, change }`, `MIN_STIFFNESS`, `COMPLIANCE_WINDOW`.
- `lib.rs`: `FeaError::{InvalidSurface, InvalidInput, Mesher, UnderConstrained, Solver, Cancelled}`.

Internal: `remesh.rs` (planar-region surface remesh), `delaunay.rs` (3D Bowyer-Watson, Morton
order, exact `robust` predicates), `delaunay2d.rs`, `element.rs` (TET4/TET10 stiffness, stress),
`geom.rs`.

## Meshing (`mesher.rs`)

1. `SurfaceMesh::cleaned`: weld within `1e-9 x` bbox diagonal, drop collapsed triangles, require
   every edge used twice in opposite directions, flip an inward surface.
2. `remesh.rs`: coplanar same-face regions; crease chains resampled at the target size with a
   seeded jitter; narrow regions (curved-face facets) sampled at their width. Per region: a
   jittered hex lattice where the local size reaches the target, then 2D Delaunay refinement of
   the graded zone (local size = nearest boundary piece length + `GRADATION` x distance), never
   inside a piece's diametral circle, so a fine boundary blends into a coarse interior.
3. Gabriel surface by conforming bisection (no boundary recovery), body-centred cubic interior
   lattice, 3D Delaunay, outside flood fill.
4. Delaunay refinement (radius-edge ratio > 2, at most 10 rounds), sliver removal by vertex
   moves (surface vertices stay in their plane / crease; a move may not shorten an incident edge
   below `0.6 x` the mean or push an incident surface triangle's aspect ratio above 2 or its old
   value), then shared mid-edge nodes for TET10.
5. Curving (`curve_boundary`): boundary corner and mid-edge nodes of faces with a
   `FaceSurface` are projected onto it (alternating projections where such faces meet, so rim
   nodes land on the exact edge curve); interior mid-edge nodes follow the moved corners. A node
   farther than `h / 4` from its surface is not moved; an element whose `det J` would drop below
   5 % of its straight value keeps its original nodes (neighbours re-checked).

## Solver (`solver.rs`, `element.rs`, `contact.rs`)

- Small strain, isotropic TET4 / isoparametric (curved) TET10: stiffness (4-point rule), stress,
  volume (exact degree-3 rule), gravity and surface tractions (6-point triangle rule) all use the
  10-node geometry. Fixed and prescribed components are
  eliminated; `Roller`, `Pinned` (axis fitted from the faces) and contact ties are penalty rows,
  `alpha = 1e6 x` mean stiffness diagonal.
- Constraint rows are checked against each body's six rigid-body modes first: a free model fails
  with `FeaError::UnderConstrained` naming the motion, never NaN.
- `faer` sparse Cholesky (`sp_cholesky`, lower CSC) + two iterative-refinement steps.
- Threads: element matrices, stresses and `K u` run on the calling rayon pool in chunks of
  `ELEMENT_CHUNK` (1024) elements and are added in element order, so assembly is bit-identical
  for any thread count; faer's supernodal factorization also uses the pool (its sums depend on
  the thread count: about 1e-11 relative between 1 and 4 threads, identical for equal counts).
  To pin the thread count, call the solver inside a rayon thread pool's `install`.
- Contacts: nodes of the side with more nodes are tied to the closest point of the other side's
  faces (3 rows bonded, 1 normal row no-separation) if within `max(contact_tolerance_mm, 2 % of the
  master element size)`; a contact with no tied node is `InvalidInput`. `Frictionless` uses the
  no-separation normal row as a one-sided constraint: active-set loop (start all active, release
  a row in tension, re-activate a released row that penetrates, re-check rigid modes, refactor)
  until the set settles, at most 50 solves, else `FeaError::Solver`. Each iteration is a full
  factorization, so separating contacts cost a few solves.
- `Force` total is spread by area; `Normal` and positive `Pressure` push into the body.
  `safety_factor = yield / max von Mises` (`None` if the stress is zero); maxima include nodal values.

## Topology optimisation (`topology.rs`)

- Minimum compliance (`f . u`) of one design body for a volume fraction of its designable
  elements. Modified SIMP: element stiffness and stress scaled by `Emin + x^p (1 - Emin)`,
  `Emin = MIN_STIFFNESS` (1e-6). The solver runs through the crate-internal `solve_scaled`, which
  also returns element strain energies and the compliance; `solve_static` is the same function
  without scales (results unchanged).
- Density filter: linear hat over element centroids, weights `(r - d) v_j`, radius
  `filter_radius_mm` (default the mesh element size); neighbours by a grid, compressed rows
  (memory about 12 bytes x elements x neighbours; a few dozen neighbours at the default radius).
- Optimality-criteria update, move limit, bisection of the volume multiplier on the filtered
  design. One static solve (full factorization) per iteration.
- Kept solid: elements with a boundary face in `keep_faces` or on a fixture / load face of the
  design body. Other bodies are not designed (their contacts still count).
- Converged when the largest design change is below `tolerance`, or the compliance changed by
  less than `compliance_tolerance` over the last `COMPLIANCE_WINDOW` (5) designs (the OC tail
  creeps for many iterations). The last history entry is the analysed final design.
- Phase 1 refuses gravity loads and non-zero prescribed displacements (design-dependent) as
  `InvalidInput`. No projection (Heaviside), so transitions stay grey over about one filter
  radius; no stress / displacement constraints, symmetry, manufacturing constraints or
  smoothed iso-surface export yet.

## Gotchas & limits

- **Deterministic: never iterate a `HashMap` where order matters.** Every `std` `HashMap` has its
  own random seed, even within one process, so any loop whose order feeds geometry, jitter,
  numbering or float sums must go over sorted keys (`BTreeMap` or a sorted `Vec`); hash maps are
  for lookups only. `tests/determinism.rs` meshes bodies 20 times and compares bit-for-bit.
- Input must be one closed, oriented, manifold shell per body; thin wedges can fail with
  `FeaError::Mesher`. A curved face without a `FaceSurface` stays faceted (volume about 1 % low
  at the kernel's 0.25 rad tessellation); with one, the volume is within 0.001 % (`curved.rs`).
- The input facets still drive the surface mesh (curving only moves nodes), so a curved face's
  facet width bounds its element size: with the kernel's 0.25 rad tessellation a 20 mm
  cylinder has 1.23 mm facets, and element sizes above about 3x that give short edges there.
- `TetMesh::element_volume` / `volume` / `face_area` measure the curved geometry; with no
  `face_surfaces` they equal the straight values, so exact-volume checks on faceted input hold.
- A `Fixed` face clamps the Poisson expansion, so its rim is a stress singularity: within about
  one element of a clamped edge von Mises depends on the local mesh (not axisymmetric on a
  cylinder, rising with refinement). Judge results from one element away, or refine that face.
- Sizes producing more than `MAX_POINTS` (3 million) estimated nodes are refused as `InvalidInput`.
- Cancellation: checked between stages, every refinement round, every element chunk (1024)
  while assembling and recovering stresses, and around each factorization; one running
  factorization is not interrupted.
  An unset flag gives results identical to the non-cancellable call.
- Contacts: no friction, small sliding only; only `Frictionless` lifts off (the app's
  `SimContactKind` does not offer it yet). Detection needs
  opposed normals (`FACING = -0.95`) and samples at 1/40 of the other body's bbox diagonal.

## Tests (`tests/`, public API only)

`meshing.rs` (validity, conformity, volume, size control, refinement, welding), `determinism.rs`
(20 runs bit-identical), `cylinder.rs` (quality and compression symmetry on the kernel
tessellation in `tests/data/`), `curved.rs` (exact-surface volume, nodes on the cylinder, F/A),
`parallel.rs` (1 vs 4 threads, repeatability), `static_solver.rs`
(cantilever, uniaxial bar, reactions, fixtures, pinned hole, under-constrained, 100k DOF speed),
`contacts.rs` (bonded non-matching meshes, no-separation, separating press / pull, detection,
invalid input),
`cancel.rs`, `topology.rs` (cantilever converges with compliance decreasing at every update,
volume fraction met, keep-out / fixture / load elements solid, invalid input, cancel); shared
geometry in `tests/common/mod.rs`.

## Dependencies and dependents

`faer` 0.24 (`sparse-linalg`, `rayon`; pulls `spindle`, MIT), `rayon` 1.12, `robust` (exact
`orient2d` / `orient3d` / `incircle` / `insphere`), `thiserror`; all MIT / Apache-2.0
(`cargo deny check` clean). Used only by `inventia-server` (`apps/server/src/simulation.rs`,
`apps/server/tests/simulation_run.rs`, `apps/server/tests/simulation_topology.rs`).
