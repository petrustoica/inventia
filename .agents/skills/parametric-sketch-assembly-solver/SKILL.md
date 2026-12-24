---
name: parametric-sketch-assembly-solver
description: Documents the Levenberg-Marquardt 2D sketch constraint solver, arc center perpendicular-bisector invariant, smart expression unit inference, planar loop extraction, and 6-DOF assembly kinematic mate solver in inventia-math.
---

# Parametric Sketch & Assembly Solver

## Verified Invariants (`crates/math`)

1. **Pure Safe Rust (`#![forbid(unsafe_code)]`)**: All algebraic, expression, sketch, polygon, and assembly modules in `crates/math` forbid `unsafe` code and use right-handed `+Z`-up coordinates (`PlaneFrame3`, `WORLD_UP_F64 = DVec3::Z`).
2. **Guarded Levenberg-Marquardt 2D Sketch Solver (`sketch_solver.rs`, `sketch_residuals.rs`)**:
   - Solves $(\mathbf{J}^T \mathbf{J} + \lambda \operatorname{diag}(\mathbf{J}^T \mathbf{J}) + \mu \mathbf{I}) \boldsymbol{\delta} = -\mathbf{J}^T \mathbf{r}$ with `max_iters` clamped to `10..=300` and `SolverScale`-normalized residuals.
   - Restores prior geometry if coordinates become non-finite, exceed `1e7` mm, or regress initial residual beyond `(2.0 * r0).max(r0 + 1e-3)`.
   - Locks `FixPoint` and `FixCurve` entities during solving.
3. **Arc Radius & Post-LM Projection**:
   - Enforces equal start/end radii (`||Ps - C|| == ||Pe - C||`) in residuals and projects arc centers onto the chord perpendicular bisector after LM convergence (the exact post-projection pass inside `solve_sketch_core`, which runs 3 times and also snaps `Coincident` and `Midpoint`, respecting `is_point_fixed`).
4. **DOF & Constraint Status (`analyze_sketch_dof`, `classify_sketch_status`)**:
   - Gauss-Jordan rank analysis (up to `240` free vars and `960` residual rows, with heuristic fallback above that cap) classifies entities into `UnderConstrained`, `FullyConstrained`, and `OverConstrained`.
5. **Parametric Expression Evaluation (`expr_eval.rs`)**:
   - `eval_cad_expression` supports `#var` references, `+ - * / ^`, `pi`, `sin`/`cos`/`tan`, `sqrt`/`abs`/`min`/`max`, `/*...*/` comments, and contextual unit inheritance (`default_is_angle = false` -> `mm`; `default_is_angle = true` -> `deg`).
   - For dependency-ordered evaluation with cycle and unknown-variable diagnostics in UI tables, use `inventia_client::variables_logic::evaluate_table`.
6. **Planar Loop & Exact Wire Extraction (`polygon2d.rs`, `exact_wire.rs`)**:
   - Welds vertices within `WELD_TOL_MM = 0.05` mm, splits segment intersections and T-junctions (`0.15` mm projection snap), extracts minimal cycles and nested holes (`SketchRegion`, `MIN_FACE_AREA_MM2 = 1e-3` mm²), and fits analytic line/circle/arc segments (`fit_exact_wire_loop`, splitting arcs with sweep `> 2.8` rad).
7. **6-DOF Assembly Mate Solver (`assembly_solver.rs`)**:
   - `solve_assembly` (`max_iters >= 30`, `MATE_RESIDUAL_TOL = 1e-6`) solves `Fastened`, `Revolute`, `Slider`, `Cylindrical`, `Planar`, `Ball`, `Tangent`, `Parallel`, and gear/rack/screw/linear movement relations using a `> 45°` BFS orientation snap prepass and RCM-ordered envelope Cholesky LM per connected component.
   - Keeps grounded (`grounded: true`) and untouched instances bit-exact, and rolls back any non-converged component to its input poses.
