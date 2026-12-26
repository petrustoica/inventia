use std::collections::HashMap;

use inventia_math::PlaneFrame3;
use inventia_protocol::{
    BRepSceneMesh, BooleanOp, ExtrudeMode, FeatureId, FeatureNode, PartId, SketchData,
    SketchPlaneRef,
};

use crate::body_ops::ToolsOf;
use crate::occt_ffi::OcctShape;
use crate::solid_ops;
use crate::solid_ops::{
    apply_chamfer_feature, apply_fillet_feature, build_extrude_tool_shapes,
    build_multi_sketch_revolve_shapes, build_sweep_tool_shapes,
};

const PREVIEW_LINEAR_DEFLECTION: f64 = 0.30;
const PREVIEW_ANGULAR_DEFLECTION: f64 = 0.35;

pub fn evaluate_preview_feature(
    cached_bodies: &[(PartId, String, [f32; 4], OcctShape, inventia_protocol::SharedMesh)],
    cached_sketches: &HashMap<FeatureId, SketchData>,
    cached_planes: &HashMap<FeatureId, PlaneFrame3>,
    cached_tools: &ToolsOf,
    pf: Option<&FeatureNode>,
) -> (Option<BRepSceneMesh>, bool) {
    let Some(feature) = pf else {
        return (None, false);
    };

    match feature {
        FeatureNode::Extrude(ext) => {
            let is_cut = ext.mode == ExtrudeMode::Remove;
            if ext.depth_mm.abs() < 1e-6 {
                return (None, is_cut);
            }
            let temp_bodies: Vec<(PartId, String, [f32; 4], OcctShape)> = cached_bodies
                .iter()
                .map(|b| (b.0, b.1.clone(), b.2, b.3.clone()))
                .collect();
            let Ok(shapes) = build_extrude_tool_shapes(ext, cached_sketches, &temp_bodies) else {
                return (None, is_cut);
            };
            if shapes.is_empty() {
                return (None, is_cut);
            }
            let preview_shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let refs: Vec<&OcctShape> = shapes.iter().collect();
                let Ok(comp) = OcctShape::make_compound(&refs) else {
                    return (None, is_cut);
                };
                comp
            };
            let mesh = preview_shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, is_cut)
        }
        FeatureNode::Revolve(rev) => {
            let is_cut = rev.mode == ExtrudeMode::Remove;
            if rev.angle_deg.abs() < 1e-5 {
                return (None, is_cut);
            }
            let Ok(shapes) = build_multi_sketch_revolve_shapes(rev, cached_sketches) else {
                return (None, is_cut);
            };
            if shapes.is_empty() {
                return (None, is_cut);
            }
            let preview_shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let refs: Vec<&OcctShape> = shapes.iter().collect();
                let Ok(comp) = OcctShape::make_compound(&refs) else {
                    return (None, is_cut);
                };
                comp
            };
            let mesh = preview_shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, is_cut)
        }
        FeatureNode::Fillet(fillet) => {
            if fillet.edges.is_empty() || fillet.radius_mm <= 1e-4 {
                return (None, false);
            }
            let mut target_bodies: Vec<(PartId, String, [f32; 4], OcctShape)> = cached_bodies
                .iter()
                .filter(|b| fillet.edges.iter().any(|e| e.part_id == b.0))
                .map(|b| (b.0, b.1.clone(), b.2, b.3.clone()))
                .collect();
            if target_bodies.is_empty() {
                return (None, false);
            }
            if apply_fillet_feature(&mut target_bodies, fillet).is_err() {
                return (None, false);
            }
            let shapes: Vec<&OcctShape> = target_bodies.iter().map(|b| &b.3).collect();
            let shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let Ok(c) = OcctShape::make_compound(&shapes) else { return (None, false); };
                c
            };
            let mesh = shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, false)
        }
        FeatureNode::Chamfer(chamfer) => {
            if chamfer.edges.is_empty() || chamfer.dist1_mm <= 1e-4 {
                return (None, false);
            }
            let mut target_bodies: Vec<(PartId, String, [f32; 4], OcctShape)> = cached_bodies
                .iter()
                .filter(|b| chamfer.edges.iter().any(|e| e.part_id == b.0))
                .map(|b| (b.0, b.1.clone(), b.2, b.3.clone()))
                .collect();
            if target_bodies.is_empty() {
                return (None, false);
            }
            if apply_chamfer_feature(&mut target_bodies, chamfer).is_err() {
                return (None, false);
            }
            let shapes: Vec<&OcctShape> = target_bodies.iter().map(|b| &b.3).collect();
            let shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let Ok(c) = OcctShape::make_compound(&shapes) else { return (None, false); };
                c
            };
            let mesh = shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, false)
        }
        FeatureNode::Mirror(mirror) => {
            let frame = match &mirror.mirror_plane {
                SketchPlaneRef::Datum(d) => PlaneFrame3::from_datum(*d),
                SketchPlaneRef::CustomPlane { plane_id, frame } => {
                    cached_planes.get(plane_id).copied().unwrap_or(*frame)
                }
                SketchPlaneRef::PlanarFace { frame, .. } => *frame,
            };
            let target_ids: Vec<PartId> = if mirror.target_parts.is_empty() {
                cached_bodies.iter().map(|b| b.0).collect()
            } else {
                mirror.target_parts.clone()
            };
            let mut mirrored_shapes = Vec::new();
            for id in target_ids {
                if let Some(b) = cached_bodies.iter().find(|b| b.0 == id)
                    && let Ok(m) = b.3.mirror(frame)
                {
                    mirrored_shapes.push(m);
                }
            }
            if mirrored_shapes.is_empty() {
                return (None, false);
            }
            let preview_shape = if mirrored_shapes.len() == 1 {
                mirrored_shapes[0].clone()
            } else {
                let refs: Vec<&OcctShape> = mirrored_shapes.iter().collect();
                let Ok(comp) = OcctShape::make_compound(&refs) else { return (None, false); };
                comp
            };
            let mesh = preview_shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, false)
        }
        FeatureNode::Boolean(bool_data) => {
            let is_cut = bool_data.op == BooleanOp::Subtract;
            let target_shapes: Vec<&OcctShape> = cached_bodies
                .iter()
                .filter(|b| bool_data.targets.contains(&b.0))
                .map(|b| &b.3)
                .collect();
            let tool_shapes: Vec<&OcctShape> = cached_bodies
                .iter()
                .filter(|b| bool_data.tools.contains(&b.0))
                .map(|b| &b.3)
                .collect();
            if target_shapes.is_empty() || tool_shapes.is_empty() {
                return (None, is_cut);
            }
            let mut combined = target_shapes[0].clone();
            for t in &target_shapes[1..] {
                if let Ok(c) = combined.combine_op(t, BooleanOp::Union) {
                    combined = c;
                }
            }
            for tool in &tool_shapes {
                if let Ok(c) = combined.combine_op(tool, bool_data.op) {
                    combined = c;
                }
            }
            let mesh = combined
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, is_cut)
        }
        FeatureNode::Sweep(sweep) => {
            let is_cut = sweep.mode == ExtrudeMode::Remove;
            let temp_bodies: Vec<(PartId, String, [f32; 4], OcctShape)> = cached_bodies
                .iter()
                .map(|b| (b.0, b.1.clone(), b.2, b.3.clone()))
                .collect();
            let Ok(shapes) = build_sweep_tool_shapes(sweep, cached_sketches, &temp_bodies) else {
                return (None, is_cut);
            };
            if shapes.is_empty() {
                return (None, is_cut);
            }
            let preview_shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let refs: Vec<&OcctShape> = shapes.iter().collect();
                let Ok(comp) = OcctShape::make_compound(&refs) else {
                    return (None, is_cut);
                };
                comp
            };
            let mesh = preview_shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, is_cut)
        }
        FeatureNode::CustomScript(custom) => {
            let is_cut = custom.mode == ExtrudeMode::Remove;
            let Ok(shapes) = solid_ops::build_custom_script_tool_shapes(custom, cached_planes) else {
                return (None, is_cut);
            };
            if shapes.is_empty() {
                return (None, is_cut);
            }
            let preview_shape = if shapes.len() == 1 {
                shapes[0].clone()
            } else {
                let refs: Vec<&OcctShape> = shapes.iter().collect();
                let Ok(comp) = OcctShape::make_compound(&refs) else {
                    return (None, is_cut);
                };
                comp
            };
            let mesh = preview_shape
                .tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)
                .ok();
            (mesh, is_cut)
        }
        FeatureNode::Hole(_) | FeatureNode::Loft(_) | FeatureNode::Surface(_) | FeatureNode::SheetMetal(_) | FeatureNode::Frame(_) | FeatureNode::Body(_) => {
            let bodies: Vec<solid_ops::Body> = cached_bodies.iter().map(|b| (b.0, b.1.clone(), b.2, b.3.clone())).collect();
            match new_shapes(feature, bodies, cached_sketches, cached_planes, cached_tools) {
                Ok((shapes, is_cut)) if !shapes.is_empty() => {
                    let whole = OcctShape::make_compound(&shapes.iter().collect::<Vec<_>>());
                    (whole.and_then(|s| s.tessellate(PREVIEW_LINEAR_DEFLECTION, PREVIEW_ANGULAR_DEFLECTION)).ok(), is_cut)
                }
                _ => (None, false),
            }
        }
        _ => (None, false),
    }
}

/// What a feature adds (or cuts away, `true`), for showing before it is applied.
fn new_shapes(
    feature: &FeatureNode,
    mut bodies: Vec<solid_ops::Body>,
    sketches: &HashMap<FeatureId, SketchData>,
    planes: &HashMap<FeatureId, PlaneFrame3>,
    tools: &ToolsOf,
) -> Result<(Vec<OcctShape>, bool), crate::KernelError> {
    let before: HashMap<PartId, u64> = bodies.iter().map(|b| (b.0, b.3.tag())).collect();
    let ids = &mut crate::memo::PartIds::after(bodies.iter().map(|b| b.0).max().unwrap_or(0));
    let none = |_: PartId| false;
    match feature {
        FeatureNode::Hole(h) => return Ok((solid_ops::hole_tools(h, sketches, planes, &bodies)?, true)),
        FeatureNode::Loft(l) => return Ok((vec![crate::surfacing::loft(l, sketches, &bodies)?], !l.surface && l.mode == ExtrudeMode::Remove)),
        FeatureNode::Frame(f) => return Ok((crate::frame::build(f, sketches, &bodies, &HashMap::new())?.into_iter().map(|m| m.0.0).collect(), false)),
        // Repeated features are shown as they are, cuts too.
        FeatureNode::Body(b) if b.op.parts().is_empty() => {
            let all = crate::body_ops::repeated(&b.op, b.id, sketches, tools)?;
            let cut = !all.is_empty() && all.iter().all(|t| t.mode == ExtrudeMode::Remove);
            return Ok((all.into_iter().flat_map(|t| t.shapes).collect(), cut));
        }
        FeatureNode::Body(b) => {
            let notes = crate::body_ops::Notes { info: &mut HashMap::new(), copies: &mut HashMap::new(), part_ids: ids };
            crate::body_ops::apply(&mut bodies, b, sketches, tools, &none, notes)?;
        }
        FeatureNode::Surface(s) => solid_ops::apply_surface(&mut bodies, s, sketches, planes, &none, ids, &mut HashMap::new())?,
        FeatureNode::SheetMetal(s) => solid_ops::apply_sheet_metal(&mut bodies, s, sketches, &mut HashMap::new(), ids)?,
        _ => {}
    }
    Ok((bodies.into_iter().filter(|b| before.get(&b.0) != Some(&b.3.tag())).map(|b| b.3).collect(), false))
}
