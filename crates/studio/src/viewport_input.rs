#![forbid(unsafe_code)]

use inventia_math::{DMat4, DVec3, DatumPlane, PlaneFrame3, Vec2, Vec3};
use inventia_protocol::{
    AssemblyInstance, BooleanOp, ChamferData, ClientRequest, EdgeRef, ExtrudeData, FaceSurfaceKind,
    FeatureId, FeatureNode, FilletData, PartBody, PartId, PlaneCreationMode, PlaneData, RegionRef, RevolveAxis, RevolveData,
    SketchData, SketchPlaneRef,
};
use inventia_render::{
    OrbitCamera, pick_assembly_edge,
    pick_assembly_instance, pick_assembly_vertex, pick_brep_edge, pick_brep_face,
    pick_brep_vertex, pick_custom_plane, pick_datum_plane_ray_filtered,
    pick_mate_reference_with_candidates, pick_sketch_curve_3d, pick_sketch_region_3d,
};
use winit::keyboard::{KeyCode, ModifiersState};

use crate::inspector_panels::{assembly_instance_matrix, pick_gizmo_axis};
use crate::rpc_client::RpcClientHandle;
use crate::sketch_refs::ProjectedSketchRefs;
use crate::sketch_session::SketchTool;
use crate::ui_state::{ClientUiState, DirectInstanceDragState, GizmoDragState, MeasureEntity};

pub type TurntableCamera = OrbitCamera;
pub type UiState = ClientUiState;

pub fn get_instances_with_parts(ui_state: &ClientUiState) -> Vec<(AssemblyInstance, &PartBody)> {
    ui_state
        .snapshot
        .assembly_instances
        .iter()
        .filter_map(|inst| Some((inst.clone(), crate::measure::instance_part(ui_state, inst)?)))
        .collect()
}

/// Instances relevant to mate-reference picking at the cursor, instead of every instance:
/// the instance under the cursor (face or nearby edge, via the BVH pick scene), the
/// shift-locked one, and instances whose part carries explicit mate references. Falls back
/// to all instances when no accelerated scene is published.
fn mate_pick_instances<'a>(
    ui_state: &'a ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
    pixel_tol: f32,
) -> Vec<(AssemblyInstance, &'a PartBody)> {
    let all = get_instances_with_parts(ui_state);
    let Some(ps) = scene_for_instances(ui_state.snapshot.assembly_instances.iter()) else { return all };
    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    let mut keep: Vec<u64> = Vec::with_capacity(4);
    keep.extend(ps.pick_face(ro, rd).and_then(|h| h.instance_id()));
    keep.extend(ps.pick_edge(camera, cursor_px, vp_size, pixel_tol).and_then(|e| e.instance_id()));
    keep.extend(ui_state.locked_mate_face.map(|(owner, _)| owner));
    all.into_iter()
        .filter(|(inst, part)| keep.contains(&inst.instance_id) || !part.mate_references.is_empty())
        .collect()
}

/// Assembly mate reference under the cursor: `(hit, candidate points, active face)`. The world
/// origin is always a target (owner [`inventia_render::ASSEMBLY_ORIGIN_OWNER`], identity frame),
/// also when no instance is near the cursor: the renderer's picker treats an empty instance list
/// as Part Studio mode and would never offer the origin.
fn pick_assembly_mate_reference(
    ui_state: &ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
    pixel_tol: f32,
) -> inventia_render::picking::MateCandidatePickResult {
    let instances = mate_pick_instances(ui_state, camera, cursor_px, vp_size, pixel_tol);
    if !instances.is_empty() {
        let picked = pick_mate_reference_with_candidates(&[], &instances, camera, cursor_px, vp_size, pixel_tol, ui_state.locked_mate_face);
        // A part that already sits at the assembly origin has its own origin reference under the
        // same pixel: offer that one first, then (once that instance is picked) the origin.
        if picked.0.is_some_and(|(owner, _)| owner == inventia_render::ASSEMBLY_ORIGIN_OWNER)
            && let Some(hit) = reference_on_assembly_origin(ui_state, &instances)
        {
            return (Some(hit), Vec::new(), None);
        }
        return picked;
    }
    let origin = camera
        .project_world_to_screen(DVec3::ZERO, vp_size)
        .filter(|(s, _)| (cursor_px - *s).length() <= pixel_tol)
        .map(|_| (inventia_render::ASSEMBLY_ORIGIN_OWNER, inventia_math::MateFrame::default()));
    (origin, Vec::new(), None)
}

/// A shown mate reference lying on the assembly origin, of an instance the mate dialog has not
/// picked yet.
fn reference_on_assembly_origin(ui_state: &ClientUiState, instances: &[(AssemblyInstance, &PartBody)]) -> Option<(u64, inventia_math::MateFrame)> {
    let dlg = ui_state.assembly_mate_dialog.as_ref()?;
    let other = if dlg.picking_first { dlg.instance_b } else { dlg.instance_a };
    instances
        .iter()
        .filter(|(inst, _)| inst.visible && other != Some(inst.instance_id))
        .flat_map(|(inst, part)| part.mate_references.iter().filter(|mc| mc.visible).map(move |mc| (inst, mc.resolved_frame())))
        .find(|(inst, f)| {
            let o = f.origin_local_mm;
            let w = inventia_render::assembly_instance_matrix(inst).transform_point3(Vec3::new(o[0] as f32, o[1] as f32, o[2] as f32));
            w.length() < 1e-3
        })
        .map(|(inst, f)| (inst.instance_id, f))
}

/// The shown mate reference of a visible instance whose marker is under the cursor.
fn assembly_reference_at(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) -> Option<u64> {
    if !ui_state.show_mate_references {
        return None;
    }
    let mut best: Option<(f32, u64)> = None;
    for (inst, part) in get_instances_with_parts(ui_state).iter().filter(|(i, _)| i.visible) {
        let m = crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg);
        for mc in part.mate_references.iter().filter(|mc| mc.visible) {
            let at = m.transform_point3(DVec3::from_array(mc.resolved_frame().origin_local_mm));
            let Some((s, _)) = camera.project_world_to_screen(at, vp_size) else { continue };
            let d = (cursor_px - s).length();
            if d <= MARKER_RADIUS_PX && best.is_none_or(|b| d < b.0) {
                best = Some((d, mc.id));
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Click radius of a drawn mate reference.
const MARKER_RADIUS_PX: f32 = 8.0;

/// The visible mate reference of this Part Studio whose marker is under the cursor.
fn studio_reference_at(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) -> Option<u64> {
    let snap = &ui_state.snapshot;
    snap.mate_references
        .iter()
        .filter(|mc| mc.visible && snap.parts.iter().any(|p| p.part_id == mc.part_id && p.visible))
        .filter_map(|mc| {
            let (s, _) = camera.project_world_to_screen(DVec3::from_array(mc.resolved_frame().origin_local_mm), vp_size)?;
            let d = (cursor_px - s).length();
            (d <= MARKER_RADIUS_PX).then_some((d, mc.id))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, id)| id)
}

/// Part Studio mate reference pick: the origin (owner [`inventia_render::ASSEMBLY_ORIGIN_OWNER`])
/// when the cursor is on it, else part geometry. Planes are never offered.
fn pick_studio_mate_reference(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) -> inventia_render::picking::MateCandidatePickResult {
    const ORIGIN_RADIUS_PX: f32 = 9.0;
    let on_origin = ui_state.locked_mate_face.is_none()
        && ui_state.datum_shown(inventia_protocol::DatumKind::Origin)
        && camera.project_world_to_screen(DVec3::ZERO, vp_size).is_some_and(|(s, _)| (cursor_px - s).length() <= ORIGIN_RADIUS_PX);
    if on_origin {
        return (Some((inventia_render::ASSEMBLY_ORIGIN_OWNER, inventia_math::MateFrame::default())), Vec::new(), None);
    }
    pick_mate_reference_with_candidates(&ui_state.snapshot.parts, &[], camera, cursor_px, vp_size, 14.0, ui_state.locked_mate_face)
}

/// Accelerated Part Studio pick scene, if the published one matches `parts` (same bodies
/// with the same visibility). Otherwise callers fall back to the brute-force pickers.
pub(crate) fn scene_for_parts(parts: &[PartBody]) -> Option<std::sync::Arc<inventia_render::PickScene>> {
    let ps = crate::scene_sync::current_pick_scene()?;
    if parts.is_empty() || ps.is_assembly() || ps.instances().len() != parts.len() {
        return None;
    }
    parts
        .iter()
        .all(|p| ps.find_part(p.part_id).is_some_and(|i| i.visible == p.visible))
        .then_some(ps)
}

/// Accelerated assembly pick scene, if the published one matches `instances`.
pub(crate) fn scene_for_instances<'a>(
    instances: impl ExactSizeIterator<Item = &'a AssemblyInstance>,
) -> Option<std::sync::Arc<inventia_render::PickScene>> {
    let ps = crate::scene_sync::current_pick_scene()?;
    if !ps.is_assembly() || ps.instances().len() != instances.len() {
        return None;
    }
    let mut instances = instances;
    instances
        .all(|inst| ps.find_assembly_instance(inst.instance_id).is_some_and(|i| i.visible == inst.visible))
        .then_some(ps)
}

pub fn pick_brep_face_from_parts(
    parts: &[PartBody],
    ray_origin: DVec3,
    ray_dir: DVec3,
) -> Option<(PartId, inventia_render::FacePickHit)> {
    if let Some(ps) = scene_for_parts(parts) {
        return ps.pick_face(ray_origin, ray_dir.normalize_or_zero()).map(|h| {
            (
                h.part_id,
                inventia_render::FacePickHit { face_id: h.face_id, hit_world_mm: h.hit_world_mm, distance_mm: h.distance_mm },
            )
        });
    }
    let mut best: Option<(PartId, inventia_render::FacePickHit)> = None;
    for part in parts {
        if !part.visible {
            continue;
        }
        if let Some(hit) = pick_brep_face(&part.mesh, ray_origin, ray_dir)
            && best.as_ref().is_none_or(|(_, b)| hit.distance_mm < b.distance_mm) {
                best = Some((part.part_id, hit));
            }
    }
    best
}

/// Returns `(instance_id, part_id, hit)`; like the legacy picker, `hit.hit_world_mm` is in the
/// instance's local (part) space and `distance_mm` is the world ray distance.
pub fn pick_assembly_face(
    instances: &[(AssemblyInstance, &PartBody)],
    ray_origin: DVec3,
    ray_dir: DVec3,
) -> Option<(u64, PartId, inventia_render::FacePickHit)> {
    if let Some(ps) = scene_for_instances(instances.iter().map(|(i, _)| i)) {
        let h = ps.pick_face(ray_origin, ray_dir.normalize_or_zero())?;
        let local = ps.world_to_instance_local(h.instance_index, h.hit_world_mm).unwrap_or(h.hit_world_mm);
        return Some((
            h.instance_id()?,
            h.part_id,
            inventia_render::FacePickHit { face_id: h.face_id, hit_world_mm: local, distance_mm: h.distance_mm },
        ));
    }
    let mut best: Option<(u64, PartId, inventia_render::FacePickHit)> = None;
    for (inst, part) in instances {
        if !inst.visible {
            continue;
        }
        let mat = assembly_instance_matrix(inst);
        let inv_mat = mat.inverse();

        let ro_loc = inv_mat.transform_point3(ray_origin.as_vec3()).as_dvec3();
        let rd_loc = inv_mat.transform_vector3(ray_dir.as_vec3()).normalize().as_dvec3();

        if let Some(ref bounds) = part.mesh.bounds
            && !inventia_render::picking::ray_aabb_intersect(ro_loc, rd_loc, bounds)
        {
            continue;
        }

        if let Some(hit) = pick_brep_face(&part.mesh, ro_loc, rd_loc) {
            let t_world = hit.distance_mm;
            if best.as_ref().is_none_or(|(_, _, b)| t_world < b.distance_mm) {
                best = Some((inst.instance_id, part.part_id, hit));
            }
        }
    }
    best
}

pub fn handle_viewport_right_click(
    ui_state: &mut ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) {
    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    // The hover already decided what is in front here: a sketch, or a part.
    ui_state.context_menu_sketch =
        ui_state.hovered_sketch_curve_3d.map(|(id, _)| id).or(ui_state.hovered_region.map(|r| r.sketch_id));
    if ui_state.context_menu_sketch.is_some() {
        // The menu is about the sketch: the selection stays as it is.
    } else if ui_state.snapshot.is_assembly {
        let instances_with_parts = get_instances_with_parts(ui_state);
        // Right-click on something outside the selection selects it first; inside the
        // selection the menu acts on the whole selection.
        let target = pick_assembly_face(&instances_with_parts, ro, rd)
            .map(|(inst_id, _, hit)| crate::selection::ClickTarget::Face(crate::selection::FaceKey::instance(inst_id, hit.face_id)))
            .or_else(|| {
                pick_assembly_instance(&instances_with_parts, camera, cursor_px, vp_size)
                    .map(|(inst_id, _)| crate::selection::ClickTarget::Instance(inst_id))
            });
        if let Some(target) = target
            && !ui_state.click_target_selected(target)
        {
            ui_state.apply_assembly_click(target, crate::selection::ClickMode::Replace);
        }
    } else if let Some((part_id, hit)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd) {
        if !ui_state.selected_part_ids.contains(&part_id) {
            ui_state.clear_datum_selection();
            ui_state.selected_part_ids = vec![part_id];
            ui_state.selected_part_id = Some(part_id);
            ui_state.selected_faces = vec![crate::selection::FaceKey::part(part_id, hit.face_id)];
        }
    } else if let Some(d) = ui_state.hovered_datum
        && !ui_state.selected_datums.contains(&inventia_protocol::DatumKind::from_plane(d))
    {
        ui_state.click_datum(inventia_protocol::DatumKind::from_plane(d), crate::selection::ClickMode::Replace);
    }
    // Also in view only: hide / show / isolate / transparency are client-local there, the
    // menu disables its editing items. `cursor_px` is in physical pixels; egui places the
    // menu in logical points.
    let ppp = ui_state.pixels_per_point.max(0.01);
    ui_state.viewport_context_menu_pos = Some([cursor_px.x / ppp, cursor_px.y / ppp]);
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

pub fn update_hover_and_sketch_cursor(
    ui_state: &mut ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) {
    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    // Simulation results: the value under the cursor (hover probe).
    crate::simulation_tab::update_probe(ui_state, ro, rd, cursor_px);

    // Hover only runs with no mouse button held: a leftover box (release swallowed by a UI
    // panel) is stale and must not stay on screen.
    if ui_state.box_select.take().is_some() {
        ui_state.overlay_dirty = true;
    }

    // 3D Vertex Hover in Part Studio or Assembly
    let saved_sketches: Vec<&SketchData> = ui_state
        .snapshot
        .features
        .iter()
        .filter_map(|f| match f {
            FeatureNode::Sketch(s) => Some(s),
            _ => None,
        })
        .collect();
    ui_state.hovered_vertex_mm = if let Some(ps) = scene_for_parts(&ui_state.snapshot.parts) {
        // BVH cone query over B-rep vertices + visible sketch points as extra candidates.
        let sketch_points: Vec<DVec3> = saved_sketches
            .iter()
            .filter(|sk| sk.visible)
            .flat_map(|sk| {
                let frame = sk.plane.frame();
                sk.points.iter().map(move |&uv| frame.to_world(uv))
            })
            .collect();
        ps.pick_vertex(camera, cursor_px, vp_size, 8.0, &sketch_points).map(|v| v.point_mm.to_array())
    } else {
        pick_brep_vertex(&ui_state.snapshot.parts, &saved_sketches, camera, cursor_px, vp_size, 8.0)
    }
    .map(|v| [v[0] as f32, v[1] as f32, v[2] as f32]);

    // Mate Reference Hover (Assembly Mode or Part Studio Mate Reference Creation)
    let is_mate_mode = ui_state.assembly_mate_dialog.is_some()
        || ui_state.creating_mate_reference
        || ui_state.creating_mate_reference_part_studio;
    if is_mate_mode {
        if !ui_state.shift_held {
            ui_state.locked_mate_face = None;
        }
        let (hit, candidates, active_face) = if ui_state.snapshot.is_assembly {
            // Assembly: bodies come from the instances only (`snapshot.parts` may hold an
            // unrelated tab's parts with colliding ids).
            pick_assembly_mate_reference(ui_state, camera, cursor_px, vp_size, 14.0)
        } else {
            pick_studio_mate_reference(ui_state, camera, cursor_px, vp_size)
        };
        if ui_state.shift_held && ui_state.locked_mate_face.is_none() && active_face.is_some() {
            ui_state.locked_mate_face = active_face;
        }
        ui_state.hovered_mate_reference = hit;
        ui_state.candidate_mate_points = candidates;
        ui_state.overlay_dirty = true;
    } else {
        ui_state.overlay_dirty |= !ui_state.candidate_mate_points.is_empty() || ui_state.hovered_mate_reference.is_some();
        ui_state.hovered_mate_reference = None;
        ui_state.candidate_mate_points.clear();
        ui_state.locked_mate_face = None;
    }

    // Upstream geometry under the cursor, picked on the 3D model itself.
    let external_3d = ui_state
        .active_sketch
        .as_ref()
        .filter(|s| takes_3d_external_refs(s))
        .and_then(|s| pick_sketch_external_source_3d(ui_state, s.sketch.id, camera, cursor_px, vp_size));

    let plane_3d = pick_sketch_plane_3d(ui_state, camera, cursor_px, vp_size);

    if let Some(session) = &mut ui_state.active_sketch {
        session.set_shift_held(ui_state.shift_held);
        let frame = session.sketch.plane.frame();
        if let Some((t, raw_uv)) = frame.intersect_ray_uv(ro, rd) {
            // Pixel-exact snap / pick tolerances at the current zoom (no mm clamp: a fixed
            // 0.75 mm floor was dozens of pixels when zoomed in).
            let metrics = sketch_view_metrics(camera, vp_size, ro + rd * t);
            session.set_view_metrics(metrics);
            session.update_cursor(raw_uv, metrics.px(crate::sketch_session::LEGACY_SNAP_RADIUS_PX));
            ui_state.overlay_dirty = true;
        }
        // The entity the user points at in 3D wins over whatever projection lies under the
        // cursor in the sketch plane (local sketch geometry still has priority).
        if let Some(src) = &external_3d
            && session.hover_external_source(src)
        {
            ui_state.overlay_dirty = true;
        }
        if let Some((src, plane)) = plane_3d
            && session.hover_plane(src, &plane)
        {
            ui_state.overlay_dirty = true;
        }

        if ui_state.sketch_changing_plane {
            let custom_planes: Vec<&PlaneData> = ui_state
                .snapshot
                .features
                .iter()
                .filter_map(|f| match f {
                    FeatureNode::Plane(p) => Some(p),
                    _ => None,
                })
                .collect();
            let face_hit = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd);
            let plane_hit = pick_custom_plane(&custom_planes, ro, rd);
            let datum_hit = if ui_state.show_datums {
                pick_datum_plane_ray_filtered(ro, rd, &crate::plane_resize::effective_datum_display(ui_state))
            } else {
                None
            };

            ui_state.hovered_face_id = face_hit.map(|(_, h)| h.face_id);
            ui_state.hovered_custom_plane = plane_hit.map(|h| h.0);
            ui_state.hovered_datum = datum_hit.map(|h| h.0);
        } else {
            ui_state.hovered_edge = None;
            ui_state.hovered_edge_instance_id = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_datum = None;
            ui_state.hovered_custom_plane = None;
            ui_state.hovered_region = None;
        }
    } else if ui_state.snapshot.is_assembly {
        // Accelerated (BVH) scene if it matches the snapshot; brute force otherwise.
        let assy_scene = crate::scene_sync::current_pick_scene().filter(|ps| ps.is_assembly());

        let prev_hover_edge = ui_state.hovered_edge;
        let prev_hover_edge_inst = ui_state.hovered_edge_instance_id;
        let prev_hover_inst = ui_state.hovered_instance_id;
        let prev_hover_face = ui_state.hovered_face_id;
        let prev_hover_axis = ui_state.hovered_gizmo_axis;

        // Run edge picking and vertex picking in assembly
        let (assy_vertex, assy_edge) = if let Some(ps) = &assy_scene {
            let v = ps
                .pick_vertex(camera, cursor_px, vp_size, 8.0, &[])
                .and_then(|v| Some((v.kind?.instance_id()?, v.point_mm.to_array())));
            let e = ps
                .pick_edge(camera, cursor_px, vp_size, 7.0)
                .and_then(|e| Some((e.instance_id()?, e.edge_ref)));
            (v, e)
        } else {
            // No accelerated scene yet.
            let instances = get_instances_with_parts(ui_state);
            (
                pick_assembly_vertex(&instances, camera, cursor_px, vp_size, 8.0),
                pick_assembly_edge(&instances, camera, cursor_px, vp_size, 7.0),
            )
        };

        // Assembly mode hover logic
        let mut gizmo_axis = None;
        if let Some(inst_id) = ui_state.selected_instance_id
            && let Some(inst) = ui_state
                .snapshot
                .assembly_instances
                .iter()
                .find(|i| i.instance_id == inst_id)
        {
            let part_bounds = crate::measure::instance_part(ui_state, inst).and_then(|p| p.mesh.bounds);

            let local_center = if let Some((pid, p)) = ui_state.gizmo_pivot_override_local && pid == inst.instance_id {
                Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
            } else {
                part_bounds.as_ref().map(|b| b.center()).unwrap_or(Vec3::ZERO)
            };
            let mat = assembly_instance_matrix(inst);
            let world_center = mat.transform_point3(local_center);
            let arrow_len = (0.16 * camera.distance_mm).max(10.0);

            let orig = DVec3::new(world_center.x as f64, world_center.y as f64, world_center.z as f64);
            if let Some((s_orig, _)) = camera.project_world_to_screen(orig, vp_size)
                && (cursor_px - s_orig).length() <= 10.0
            {
                gizmo_axis = Some(6);
            } else {
                gizmo_axis = pick_gizmo_axis(
                    [world_center.x, world_center.y, world_center.z],
                    arrow_len,
                    camera,
                    cursor_px,
                    vp_size,
                    12.0,
                );
            }
        }
        ui_state.hovered_gizmo_axis = gizmo_axis;

        let (assy_face, assy_inst) = if let Some(ps) = &assy_scene {
            let hit = ps.pick_face(ro, rd);
            let face = hit.and_then(|h| {
                Some((
                    h.instance_id()?,
                    h.part_id,
                    inventia_render::FacePickHit { face_id: h.face_id, hit_world_mm: h.hit_world_mm, distance_mm: h.distance_mm },
                ))
            });
            (face, hit.and_then(|h| h.instance_id()))
        } else {
            let instances_with_parts = get_instances_with_parts(ui_state);
            let face = pick_assembly_face(&instances_with_parts, ro, rd);
            let inst = pick_assembly_instance(&instances_with_parts, camera, cursor_px, vp_size).map(|(id, _)| id);
            (face, inst)
        };

        let prev_hover_vertex = ui_state.hovered_vertex_mm;

        if ui_state.assembly_replicate_dialog.is_some() {
            // Replicate picking: only targets the node would accept light up. A circular rim edge
            // is an edge target (its hole face, if any, lights with it); else the face
            // under the cursor.
            let rim = assy_edge.filter(|(inst_id, e)| crate::replicate::hover_edge_allowed(ui_state, *inst_id, e));
            let face = match rim {
                Some((inst_id, e)) => crate::replicate::hole_face_for_edge(ui_state, inst_id, &e),
                None => assy_face
                    .map(|(inst_id, _, hit)| crate::selection::FaceKey::instance(inst_id, hit.face_id))
                    .filter(|&k| crate::replicate::hover_allowed(ui_state, k)),
            };
            ui_state.hovered_vertex_mm = None;
            ui_state.hovered_edge = rim.map(|(_, e)| e);
            ui_state.hovered_edge_instance_id = rim.map(|(inst_id, _)| inst_id);
            ui_state.hovered_instance_id = face.and_then(|k| k.owner.instance_id()).or(rim.map(|(inst_id, _)| inst_id));
            ui_state.hovered_face_id = face.map(|k| k.face_id);
        } else if gizmo_axis.is_some() {
            ui_state.hovered_vertex_mm = None;
            ui_state.hovered_edge = None;
            ui_state.hovered_edge_instance_id = None;
            ui_state.hovered_instance_id = None;
            ui_state.hovered_face_id = None;
        } else if let Some((inst_id, v)) = assy_vertex {
            ui_state.hovered_vertex_mm = Some([v[0] as f32, v[1] as f32, v[2] as f32]);
            ui_state.hovered_edge = None;
            ui_state.hovered_edge_instance_id = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_instance_id = Some(inst_id);
        } else if let Some((inst_id, e)) = assy_edge {
            ui_state.hovered_vertex_mm = None;
            ui_state.hovered_edge = Some(e);
            ui_state.hovered_edge_instance_id = Some(inst_id);
            ui_state.hovered_instance_id = Some(inst_id);
            ui_state.hovered_face_id = None;
        } else if let Some((inst_id, _pid, hit)) = assy_face {
            ui_state.hovered_vertex_mm = None;
            ui_state.hovered_edge = None;
            ui_state.hovered_edge_instance_id = None;
            ui_state.hovered_instance_id = Some(inst_id);
            ui_state.hovered_face_id = Some(hit.face_id);
        } else {
            ui_state.hovered_vertex_mm = None;
            ui_state.hovered_edge = None;
            ui_state.hovered_edge_instance_id = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_instance_id = assy_inst;
        }

        if prev_hover_edge != ui_state.hovered_edge
            || prev_hover_edge_inst != ui_state.hovered_edge_instance_id
            || prev_hover_inst != ui_state.hovered_instance_id
            || prev_hover_face != ui_state.hovered_face_id
            || prev_hover_axis != ui_state.hovered_gizmo_axis
            || prev_hover_vertex != ui_state.hovered_vertex_mm
        {
            ui_state.overlay_dirty = true;
        }
    } else {
        // Part Studio hover logic
        let edge_hit = match scene_for_parts(&ui_state.snapshot.parts) {
            Some(ps) => ps.pick_edge(camera, cursor_px, vp_size, 7.0).map(|h| inventia_render::EdgePickHit {
                edge_ref: h.edge_ref,
                distance_mm: h.distance_mm,
                screen_dist_px: h.screen_dist_px,
            }),
            None => pick_brep_edge(&ui_state.snapshot.parts, camera, cursor_px, vp_size, 7.0),
        };

        let visible_sketches: Vec<(PlaneFrame3, &SketchData)> = ui_state
            .snapshot
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Sketch(s) if s.visible => Some((s.plane.frame(), s)),
                _ => None,
            })
            .collect();
        let sketch_curve_hit = pick_sketch_curve_3d(
            &visible_sketches,
            camera,
            cursor_px,
            vp_size,
            7.0,
        );

        let saved_sketches: Vec<&SketchData> = ui_state
            .snapshot
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Sketch(s) => Some(s),
                _ => None,
            })
            .collect();
        let custom_planes: Vec<&PlaneData> = ui_state
            .snapshot
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Plane(p) => Some(p),
                _ => None,
            })
            .collect();

        let region_hit = pick_sketch_region_3d(&saved_sketches, ro, rd);
        let face_hit = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd);
        // The mate reference tool takes geometry and the origin, never planes.
        let plane_hit = if is_mate_mode { None } else { pick_custom_plane(&custom_planes, ro, rd) };
        let datum_hit = if ui_state.show_datums && !is_mate_mode {
            pick_datum_plane_ray_filtered(ro, rd, &crate::plane_resize::effective_datum_display(ui_state))
        } else {
            None
        };

        // A selection box of the open dialog lights up only what it takes; its lines and edges
        // come before the faces they lie on.
        let (mut edge_hit, mut region_hit, mut face_hit, mut plane_hit, mut datum_hit, mut sketch_curve_hit) =
            (edge_hit, region_hit, face_hit, plane_hit, datum_hit, sketch_curve_hit);
        if let Some(w) = ui_state.modelling_dialog.as_ref().map(|d| d.wants()) {
            edge_hit = edge_hit.filter(|_| w.edge);
            sketch_curve_hit = sketch_curve_hit.filter(|_| w.curve);
            let line = edge_hit.is_some() || sketch_curve_hit.is_some();
            region_hit = region_hit.filter(|_| w.region && !line);
            face_hit = face_hit.filter(|_| (w.face || w.part) && !line);
            plane_hit = plane_hit.filter(|_| w.plane);
            datum_hit = datum_hit.filter(|_| w.plane);
        }

        ui_state.hovered_edge_instance_id = None;

        let old_edge = ui_state.hovered_edge;
        let old_reg = ui_state.hovered_region;
        let old_face = ui_state.hovered_face_id;
        let old_plane = ui_state.hovered_custom_plane;
        let old_datum = ui_state.hovered_datum;
        let old_curve = ui_state.hovered_sketch_curve_3d;

        let edge_diag = ui_state.fillet_dialog.is_some() || ui_state.chamfer_dialog.is_some();
        let reg_diag = ui_state.extrude_dialog.is_some() || ui_state.revolve_dialog.is_some();

        if edge_diag && let Some(ehit) = edge_hit {
            ui_state.hovered_edge = Some(ehit.edge_ref);
            ui_state.hovered_region = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_custom_plane = None;
            ui_state.hovered_datum = None;
            ui_state.hovered_sketch_curve_3d = None;
        } else if reg_diag && let Some((rref, _)) = region_hit {
            ui_state.hovered_edge = None;
            ui_state.hovered_region = Some(rref);
            ui_state.hovered_face_id = None;
            ui_state.hovered_custom_plane = None;
            ui_state.hovered_datum = None;
            ui_state.hovered_sketch_curve_3d = None;
        } else {
            enum Cand {
                Edge(EdgeRef),
                Region(RegionRef),
                Face(PartId, u32),
                Plane(u64),
                Datum(DatumPlane),
                SketchCurve(FeatureId, u32),
            }
            let mut best: Option<(Cand, f64)> = None;

            if let Some(ehit) = edge_hit {
                best = Some((Cand::Edge(ehit.edge_ref), ehit.distance_mm));
            }
            if let Some((rref, t)) = region_hit && best.as_ref().is_none_or(|(_, bt)| t < *bt) {
                best = Some((Cand::Region(rref), t));
            }
            if let Some((pid, hit)) = face_hit && best.as_ref().is_none_or(|(_, bt)| hit.distance_mm < *bt) {
                best = Some((Cand::Face(pid, hit.face_id), hit.distance_mm));
            }
            if let Some((pid, t)) = plane_hit && best.as_ref().is_none_or(|(_, bt)| t < *bt) {
                best = Some((Cand::Plane(pid), t));
            }
            if let Some((sk_id, c_id, p0, _)) = sketch_curve_hit {
                let t = (p0 - ro).dot(rd);
                if best.as_ref().is_none_or(|(_, bt)| t < *bt) {
                    best = Some((Cand::SketchCurve(sk_id, c_id), t));
                }
            }

            // Solid Face, Edge, Region, or Sketch Curve ALWAYS takes priority over origin Datum planes
            let solid_hit = edge_hit.is_some() || face_hit.is_some() || region_hit.is_some() || sketch_curve_hit.is_some();
            if !solid_hit && let Some((datum, t)) = datum_hit && best.as_ref().is_none_or(|(_, bt)| t < *bt) {
                best = Some((Cand::Datum(datum), t));
            }

            ui_state.hovered_edge = None;
            ui_state.hovered_region = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_face_part_id = None;
            ui_state.hovered_custom_plane = None;
            ui_state.hovered_datum = None;
            ui_state.hovered_sketch_curve_3d = None;

            if let Some((cand, _)) = best {
                match cand {
                    Cand::Edge(e) => ui_state.hovered_edge = Some(e),
                    Cand::Region(r) => ui_state.hovered_region = Some(r),
                    Cand::Face(p, f) => {
                        ui_state.hovered_face_id = Some(f);
                        ui_state.hovered_face_part_id = Some(p);
                    }
                    Cand::Plane(p) => ui_state.hovered_custom_plane = Some(p),
                    Cand::Datum(d) => ui_state.hovered_datum = Some(d),
                    Cand::SketchCurve(sk_id, c_id) => ui_state.hovered_sketch_curve_3d = Some((sk_id, c_id)),
                }
            }
        }

        // Extrude and Revolve take shapes and faces: a point in the middle of a circle must not
        // get in the way.
        if reg_diag || ui_state.modelling_dialog.is_some() {
            ui_state.hovered_vertex_mm = None;
        }
        if ui_state.hovered_vertex_mm.is_some() {
            ui_state.hovered_edge = None;
            ui_state.hovered_face_id = None;
            ui_state.hovered_region = None;
        } else if ui_state.hovered_edge.is_some() {
            ui_state.hovered_face_id = None;
            ui_state.hovered_region = None;
        }

        if ui_state.hovered_edge != old_edge
            || ui_state.hovered_region != old_reg
            || ui_state.hovered_face_id != old_face
            || ui_state.hovered_custom_plane != old_plane
            || ui_state.hovered_datum != old_datum
            || ui_state.hovered_sketch_curve_3d != old_curve
        {
            ui_state.overlay_dirty = true;
        }
    }

    // Plane corner handles (after plane hover is known: hovered planes carry handles).
    crate::plane_resize::update_hover(ui_state, camera, cursor_px, vp_size);
}

/// Sketch tools whose click can project an upstream entity (see
/// `ActiveSketchSession::hover_external_source`).
fn takes_3d_external_refs(session: &crate::sketch_session::ActiveSketchSession) -> bool {
    matches!(session.tool, SketchTool::UseProject | SketchTool::Select | SketchTool::SmartDimension | SketchTool::Mirror)
        || session.pending_constraint.is_some()
        || session.active_constraint_tool.is_some()
}

/// The upstream entity under the cursor on the 3D geometry (Part Studio, active sketch
/// `active_sketch_id`): a part vertex or upstream sketch point, a part edge, an upstream sketch
/// curve, or a cylindrical face. Whether it may be referenced (upstream, projectable) is decided
/// by the session's `ProjectedSketchRefs`.
fn pick_sketch_external_source_3d(
    ui_state: &ClientUiState,
    active_sketch_id: FeatureId,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) -> Option<inventia_protocol::ExternalRefSource> {
    use inventia_protocol::ExternalRefSource;
    if ui_state.snapshot.is_assembly {
        return None;
    }
    let parts = &ui_state.snapshot.parts;
    let other_sketches = || {
        ui_state.snapshot.features.iter().filter_map(move |f| match f {
            FeatureNode::Sketch(s) if s.id != active_sketch_id && s.visible => Some(s),
            _ => None,
        })
    };

    // 1. Vertex (part edge end point, else upstream sketch point).
    if let Some(v) = ui_state.hovered_vertex_mm {
        let v = DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]));
        let tol = 1e-2_f64.max(v.length() * 1e-6);
        for part in parts.iter().filter(|p| p.visible) {
            for e in &part.mesh.edges {
                for (at_end, p) in [(false, e.points_mm.first()), (true, e.points_mm.last())] {
                    let Some(p) = p.map(|p| [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]) else { continue };
                    if (DVec3::from_array(p) - v).length() <= tol {
                        return Some(ExternalRefSource::PartVertex {
                            part_id: part.part_id,
                            local_pos_mm: p,
                            edge_id: Some(e.edge_id),
                            at_end,
                        });
                    }
                }
            }
        }
        for sk in other_sketches() {
            let frame = sk.plane.frame();
            if let Some(pt_idx) = sk.points.iter().position(|&uv| (frame.to_world(uv) - v).length() <= tol) {
                return Some(ExternalRefSource::SketchPoint { sketch_id: sk.id, pt_idx });
            }
        }
    }

    // 2. Part edge.
    let edge = match scene_for_parts(parts) {
        Some(ps) => ps.pick_edge(camera, cursor_px, vp_size, 7.0).map(|h| h.edge_ref),
        None => pick_brep_edge(parts, camera, cursor_px, vp_size, 7.0).map(|h| h.edge_ref),
    };
    if let Some(e) = edge {
        // Identified by (part, edge id); the midpoint selects the segment of a curved edge.
        return Some(ExternalRefSource::PartEdge { part_id: e.part_id, edge_id: e.edge_id, p0_mm: e.midpoint_mm, p1_mm: e.midpoint_mm });
    }

    // 3. Upstream sketch curve.
    let sketches: Vec<(PlaneFrame3, &SketchData)> = other_sketches().map(|s| (s.plane.frame(), s)).collect();
    if let Some((sketch_id, curve_id, _, _)) = pick_sketch_curve_3d(&sketches, camera, cursor_px, vp_size, 7.0) {
        return Some(ExternalRefSource::SketchCurve { sketch_id, curve_id });
    }

    // 4. Cylindrical face (projects as its circle).
    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    let (part_id, hit) = pick_brep_face_from_parts(parts, ro, rd)?;
    let part = parts.iter().find(|p| p.part_id == part_id)?;
    match part.mesh.faces.iter().find(|f| f.face_id == hit.face_id)?.kind {
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => Some(ExternalRefSource::CylinderFace {
            part_id,
            face_id: hit.face_id,
            axis_origin_mm: axis_origin.to_array(),
            axis_dir: axis_dir.to_array(),
            radius_mm,
        }),
        _ => None,
    }
}

/// The visible plane a click would take as a reference of the active sketch: by its border, or
/// anywhere on it while a constraint or Mirror waits for its next entity (otherwise a click on
/// empty space, which clears the selection, would nearly always hit a plane). Planes parallel to the
/// sketch have no line in it and planes behind a body are not offered.
fn pick_sketch_plane_3d(
    ui_state: &ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) -> Option<(inventia_protocol::ExternalRefSource, PlaneFrame3)> {
    use inventia_protocol::{DatumKind, ExternalRefSource, datum};
    let session = ui_state.active_sketch.as_ref().filter(|s| takes_3d_external_refs(s))?;
    if ui_state.sketch_changing_plane || ui_state.snapshot.is_assembly {
        return None;
    }
    let waiting = session.pending_constraint.is_some() || session.active_constraint_tool.is_some() || session.tool == SketchTool::Mirror;
    let sketch_normal = session.sketch.plane.frame().normal;
    let table = crate::plane_resize::effective_datum_display(ui_state);
    let origin_planes = DatumKind::PLANES.into_iter().filter(|&k| ui_state.show_datums && datum::datum_visible(&table, k)).filter_map(|k| {
        let plane = k.plane()?;
        Some((ExternalRefSource::DatumPlane { plane }, PlaneFrame3::from_datum(plane), datum::datum_plane_bounds(&table, k)))
    });
    let scope = crate::sketch_refs::UpstreamScope::new(session.sketch.id, &ui_state.snapshot);
    let user_planes = ui_state.snapshot.features.iter().enumerate().filter_map(|(pos, f)| match f {
        FeatureNode::Plane(p) if p.visible && scope.feature_is_upstream(pos) => {
            let mut p = p.clone();
            crate::plane_resize::apply_user_override(ui_state, &mut p);
            Some((ExternalRefSource::CustomPlane { plane_id: p.id }, p.frame, p.display_bounds()))
        }
        _ => None,
    });

    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    let body = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd).map_or(f64::INFINITY, |(_, h)| h.distance_mm);
    let near_border = |frame: &PlaneFrame3, b: [f64; 4]| {
        let corners = [(b[0], b[1]), (b[2], b[1]), (b[2], b[3]), (b[0], b[3])]
            .map(|(u, v)| camera.project_world_to_screen(frame.to_world(inventia_math::DVec2::new(u, v)), vp_size).map(|(px, _)| px));
        (0..4).any(|i| {
            let (Some(p), Some(q)) = (corners[i], corners[(i + 1) % 4]) else { return false };
            let along = ((cursor_px - p).dot(q - p) / (q - p).length_squared().max(1e-6)).clamp(0.0, 1.0);
            cursor_px.distance(p + (q - p) * along) <= 6.0
        })
    };
    let mut best: Option<(bool, f64, ExternalRefSource, PlaneFrame3)> = None;
    for (source, frame, b) in origin_planes.chain(user_planes) {
        if frame.normal.cross(sketch_normal).length() <= 1e-4 {
            continue;
        }
        let border = near_border(&frame, b);
        let on_card = frame
            .intersect_ray_uv(ro, rd)
            .filter(|&(t, uv)| t > 1e-5 && (b[0]..=b[2]).contains(&uv.x) && (b[1]..=b[3]).contains(&uv.y))
            .map(|(t, _)| t);
        if !border && !(waiting && on_card.is_some()) {
            continue;
        }
        let t = on_card.unwrap_or(0.0);
        // A border under the cursor beats a card that merely covers it.
        if t < body && best.as_ref().is_none_or(|x| (!border, t) < (!x.0, x.1)) {
            best = Some((border, t, source, frame));
        }
    }
    best.map(|(_, _, source, frame)| (source, frame))
}

/// Click on a plane row of the tree while sketching: the plane becomes a selected line of the
/// sketch. `false` when no sketch is open.
pub fn select_plane_in_sketch(ui_state: &mut ClientUiState, source: inventia_protocol::ExternalRefSource, plane: &PlaneFrame3, name: &str) -> bool {
    if let inventia_protocol::ExternalRefSource::CustomPlane { plane_id } = source
        && let Some(session) = &ui_state.active_sketch
        && let Some(pos) = ui_state.snapshot.features.iter().position(|f| f.id() == plane_id)
        && !crate::sketch_refs::UpstreamScope::new(session.sketch.id, &ui_state.snapshot).feature_is_upstream(pos)
    {
        ui_state.status_banner = format!("{name} comes after this sketch and cannot be used in it");
        return true;
    }
    let Some(session) = &mut ui_state.active_sketch else { return false };
    ui_state.status_banner = match session.select_plane(source, plane) {
        Ok(()) => format!("{name} picked in the sketch"),
        Err(e) => format!("{name}: {e}"),
    };
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
    true
}

/// Measure entity for the hovered vertex / face / edge. In assemblies faces and edges are
/// keyed by (instance, local id) so two instances of the same part never alias.
fn hovered_measure_entity(ui_state: &ClientUiState) -> Option<MeasureEntity> {
    if let Some(v) = ui_state.hovered_vertex_mm {
        return Some(MeasureEntity::Point {
            label: format!("Vertex ({:.1}, {:.1}, {:.1})", v[0], v[1], v[2]),
            pos_mm: [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])],
        });
    }
    use crate::selection::{EdgeKey, FaceKey};
    let assy = ui_state.snapshot.is_assembly;
    if let Some(fid) = ui_state.hovered_face_id {
        let key = if assy {
            FaceKey::instance(ui_state.hovered_instance_id?, fid)
        } else {
            FaceKey::part(ui_state.hovered_face_part_id?, fid)
        };
        return Some(crate::measure::face_entity(key));
    }
    if let Some(eref) = ui_state.hovered_edge {
        let key = if assy {
            EdgeKey::instance(ui_state.hovered_edge_instance_id?, eref.edge_id)
        } else {
            EdgeKey::part(eref.part_id, eref.edge_id)
        };
        return Some(crate::measure::edge_entity(key, eref));
    }
    None
}

fn push_hovered_measure_entity(ui_state: &mut ClientUiState) -> bool {
    match hovered_measure_entity(ui_state) {
        Some(ent) => {
            crate::measure::push_measure_item(ui_state, ent);
            true
        }
        None => false,
    }
}

/// Sketch-plane screen scale at world point `at` (orthographic: the view height; perspective:
/// the depth of `at` along the view direction).
pub fn sketch_view_metrics(camera: &OrbitCamera, vp_size: Vec2, at: DVec3) -> crate::sketch_session::SketchViewMetrics {
    let fov = f64::from(camera.fov_y_rad);
    let h = f64::from(vp_size.y.max(1.0));
    if camera.orthographic {
        return crate::sketch_session::SketchViewMetrics::from_camera(f64::from(camera.distance_mm), h, fov);
    }
    let (_, _, d) = camera.basis();
    let depth = (at - camera.eye_position().as_dvec3()).dot(-d.as_dvec3());
    let depth = if depth.is_finite() && depth > 1e-3 { depth } else { f64::from(camera.distance_mm) };
    let mut m = crate::sketch_session::SketchViewMetrics::from_camera(depth, h, fov);
    // Badge sizes must keep matching the renderer, which scales them by the camera distance.
    m.overlay_pt_scale = crate::sketch_session::SketchViewMetrics::from_camera(f64::from(camera.distance_mm), h, fov).overlay_pt_scale;
    m
}

fn ray_to_segment_distance(ro: DVec3, rd: DVec3, seg_a: DVec3, seg_b: DVec3) -> f64 {
    let u = rd;
    let v = seg_b - seg_a;
    let w0 = ro - seg_a;
    let a = u.dot(u);
    let b = u.dot(v);
    let c = v.dot(v);
    let d = u.dot(w0);
    let e = v.dot(w0);
    let denom = a * c - b * b;
    if denom < 1e-8 {
        let t = (ro - seg_a).dot(v) / c.max(1e-6);
        let pt_seg = seg_a + v * t.clamp(0.0, 1.0);
        return (ro - pt_seg).length();
    }
    let sc = ((b * e - c * d) / denom).max(0.0);
    let tc = ((a * e - b * d) / denom).clamp(0.0, 1.0);
    let pt_ray = ro + u * sc;
    let pt_seg = seg_a + v * tc;
    (pt_ray - pt_seg).length()
}

pub fn apply_selection_to_section_view(ui_state: &mut UiState, camera: &TurntableCamera) {
    if let Some(pid) = ui_state.selected_plane_id
        .or(ui_state.selected_datum.map(|d| match d {
            DatumPlane::Top => 1,
            DatumPlane::Front => 2,
            DatumPlane::Right => 3,
        }))
        .or(ui_state.selected_custom_plane)
    {
        match pid {
            1 => {
                ui_state.section_view.normal = Vec3::new(0.0, 0.0, 1.0);
                ui_state.section_view.offset_mm = 0.0;
                ui_state.section_ref_label = ui_state.datum_name(inventia_protocol::DatumKind::Top);
            }
            2 => {
                ui_state.section_view.normal = Vec3::new(0.0, -1.0, 0.0);
                ui_state.section_view.offset_mm = 0.0;
                ui_state.section_ref_label = ui_state.datum_name(inventia_protocol::DatumKind::Front);
            }
            3 => {
                ui_state.section_view.normal = Vec3::new(1.0, 0.0, 0.0);
                ui_state.section_view.offset_mm = 0.0;
                ui_state.section_ref_label = ui_state.datum_name(inventia_protocol::DatumKind::Right);
            }
            custom_id => {
                if let Some(pl) = ui_state.snapshot.features.iter().find_map(|f| match f {
                    FeatureNode::Plane(p) if p.id == custom_id => Some(p),
                    _ => None,
                }) {
                    let n = pl.frame.normal;
                    let o = pl.frame.origin;
                    ui_state.section_view.normal = Vec3::new(n.x as f32, n.y as f32, n.z as f32);
                    ui_state.section_view.offset_mm = o.dot(n) as f32;
                    ui_state.section_ref_label = format!("Plane #{}", custom_id);
                }
            }
        }
        ui_state.section_view.enabled = true;
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    } else if let Some(key) = ui_state.primary_face() {
        let eye = camera.eye_position().as_dvec3();
        if let Some((n, offset, label)) = section_plane_for_face(ui_state, key, eye) {
            ui_state.section_view.normal = Vec3::new(n.x as f32, n.y as f32, n.z as f32);
            ui_state.section_view.offset_mm = offset as f32;
            ui_state.section_view.enabled = true;
            ui_state.section_ref_label = label;
            ui_state.geometry_dirty = true;
            ui_state.overlay_dirty = true;
        } else {
            ui_state.status_banner = "Section: select a planar or cylindrical face".to_string();
        }
    }
}

/// Section plane `(normal, offset, label)` for a selected face, in WORLD space (through the
/// face owner's transform). Planar face: its plane. Cylindrical face: the tangent plane at the
/// cylinder line closest to the viewer at `eye`.
pub fn section_plane_for_face(
    ui_state: &ClientUiState,
    key: crate::selection::FaceKey,
    eye: DVec3,
) -> Option<(DVec3, f64, String)> {
    let part = ui_state.owner_part(key.owner)?;
    let m = ui_state.owner_matrix(key.owner)?;
    let fd = part.mesh.faces.iter().find(|f| f.face_id == key.face_id)?;
    match fd.kind {
        FaceSurfaceKind::Plane { origin, normal } => {
            let n = m.transform_vector3(normal).normalize_or_zero();
            if n.length_squared() < 0.5 {
                return None;
            }
            let o = m.transform_point3(origin);
            Some((n, o.dot(n), format!("Planar Face #{}", key.face_id)))
        }
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
            let c = m.transform_point3(axis_origin);
            let d = m.transform_vector3(axis_dir).normalize_or_zero();
            if d.length_squared() < 0.5 {
                return None;
            }
            let to_eye = eye - c;
            let mut n = to_eye - d * to_eye.dot(d);
            if n.length_squared() < 1e-12 {
                n = d.any_orthonormal_vector();
            }
            let n = n.normalize();
            Some((n, c.dot(n) + radius_mm, format!("Cylinder Face #{} (Tangent)", key.face_id)))
        }
        FaceSurfaceKind::Other => None,
    }
}

/// Part Studio viewport clicks: a click on a vertex, edge, face, sketch
/// curve, datum or plane ADDS it to the selection (clicking it again removes it), with or without
/// modifiers, and never clears the other kinds; a click on empty space clears everything.
const PART_STUDIO_CLICK: crate::selection::ClickMode = crate::selection::ClickMode::Toggle;

pub fn handle_viewport_left_down(
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    camera: &mut OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
    snap_radius: f64,
) {
    let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
    handle_viewport_left_down_ray(ui_state, rpc, camera, cursor_px, vp_size, snap_radius, ro, rd);
}

/// [`handle_viewport_left_down`] with an explicit pick ray (the hover list clicks an entity
/// hidden behind others with a ray that starts on it).
#[allow(clippy::too_many_arguments)]
pub fn handle_viewport_left_down_ray(
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    camera: &mut OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
    snap_radius: f64,
    ro: DVec3,
    rd: DVec3,
) {
    ui_state.viewport_left_pressed = true;
    // Simulation tab: a focused fixture / load Faces box takes the click.
    if crate::simulation_tab::handle_viewport_click(ui_state, ro, rd) {
        return;
    }

    // 3D Section Offset Arrow Dragging hit test
    if ui_state.section_view.enabled {
        let sec_n = DVec3::new(
            ui_state.section_view.normal.x as f64,
            ui_state.section_view.normal.y as f64,
            ui_state.section_view.normal.z as f64,
        ).normalize_or_zero();
        let sec_n = if sec_n.length_squared() < 0.5 { DVec3::Z } else { sec_n };
        let sec_origin = sec_n * (ui_state.section_view.offset_mm as f64);
        let seg_start = sec_origin - sec_n * 8.0;
        let seg_end = sec_origin + sec_n * 32.0;

        let dist = ray_to_segment_distance(ro, rd, seg_start, seg_end);
        let max_dist = ((camera.distance_mm as f64) * 0.045).max(4.0);
        if dist < max_dist {
            ui_state.dragging_section_arrow = Some((ui_state.section_view.offset_mm, sec_origin.to_array(), sec_n.to_array()));
            return;
        }
    }

    // Plane card corner handle: resize drag (display only).
    if crate::plane_resize::begin_drag(ui_state, camera, cursor_px, vp_size) {
        return;
    }

    // Part Studio mate reference creation: a click locks the picked (part, frame). It owns the
    // click (before the measure tool, which would otherwise swallow it).
    if ui_state.creating_mate_reference_part_studio && !ui_state.snapshot.is_assembly {
        // Parent-part box focused: the click picks the parent part only, no frame.
        if ui_state.new_mc_picking_parent {
            if let Some((part_id, _)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd) {
                crate::inspector_panels::select_new_mate_reference_parent(ui_state, part_id);
                ui_state.new_mc_picking_parent = false;
                ui_state.overlay_dirty = true;
            }
            return;
        }
        let (hit, _, _) = pick_studio_mate_reference(ui_state, camera, cursor_px, vp_size);
        if let Some((owner, frame)) = hit.or(ui_state.hovered_mate_reference) {
            if owner == inventia_render::ASSEMBLY_ORIGIN_OWNER {
                crate::inspector_panels::lock_new_mate_reference_on_origin(ui_state);
            } else {
                crate::inspector_panels::lock_new_mate_reference(ui_state, owner as inventia_protocol::PartId, frame);
            }
            ui_state.locked_mate_face = None;
        }
        return;
    }

    // Interactive Measure Tool Entity Picking (both Assembly and Part Studio!)
    if ui_state.measure_open && push_hovered_measure_entity(ui_state) {
        return;
    }

    // Selecting sketch plane mode
    if ui_state.selecting_sketch_plane {
        let mut picked = false;
        if let Some(datum) = ui_state.hovered_datum {
            ui_state.selected_datum = Some(datum);
            ui_state.selected_faces.clear();
            ui_state.selected_custom_plane = None;
            picked = true;
        } else if let Some(pid) = ui_state.hovered_custom_plane {
            ui_state.selected_custom_plane = Some(pid);
            ui_state.selected_faces.clear();
            ui_state.selected_datum = None;
            picked = true;
        } else if let Some((part_id, hit)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd) {
            let is_planar = ui_state.snapshot.parts.iter().any(|p| {
                p.part_id == part_id
                    && p.mesh
                        .faces
                        .iter()
                        .any(|f| f.face_id == hit.face_id && matches!(f.kind, FaceSurfaceKind::Plane { .. }))
            });
            if is_planar {
                ui_state.selected_faces = vec![crate::selection::FaceKey::part(part_id, hit.face_id)];
                ui_state.selected_custom_plane = None;
                ui_state.selected_datum = None;
                picked = true;
            }
        }
        if picked {
            ui_state.selecting_sketch_plane = false;
            ui_state.start_new_sketch_on_selection(camera);
        }
        return;
    }

    // 1. Assembly Mode
    if ui_state.snapshot.is_assembly {
        // Movement relation / replicate dialogs: a click on a shown mate's connector frame fills
        // the dialog's mate slot (mates are picked in the viewport, not from a list).
        if (ui_state.movement_relation_dialog.is_some() || ui_state.assembly_replicate_dialog.is_some())
            && let Some(mate_id) = pick_shown_mate(ui_state, camera, cursor_px, vp_size, 14.0)
            && crate::mate_tree::pick_mate_for_dialogs(ui_state, mate_id)
        {
            ui_state.selected_mate_ids = vec![mate_id];
            ui_state.overlay_dirty = true;
            return;
        }

        // Mate Reference Picking: the press only remembers the connector under the
        // cursor and arms the drag of the instance under it (the selection is untouched). A
        // release without motion fills the dialog (`handle_viewport_left_up`); a drag moves
        // the instance and picks nothing.
        if ui_state.assembly_mate_dialog.is_some() {
            let (hit, _, _) = pick_assembly_mate_reference(ui_state, camera, cursor_px, vp_size, 18.0);
            ui_state.pending_mate_pick = hit.or(ui_state.hovered_mate_reference);
            let (face_hit, inst_hit) = assembly_press_hit(ui_state, camera, ro, rd, cursor_px, vp_size);
            let grab = face_hit.map(|(id, _, w)| (id, w)).or_else(|| inst_hit.map(|id| (id, instance_origin(ui_state, id))));
            // View only too: the drag is solved locally and never sent.
            if let Some((inst_id, grab_world)) = grab {
                arm_instance_drag(ui_state, inst_id, cursor_px, grab_world, None);
            }
            return;
        }

        // Assembly Pattern Dialog
        if ui_state.assembly_pattern_dialog.is_some() {
            let is_picking_axis = ui_state.assembly_pattern_dialog.as_ref().is_some_and(|pat| pat.picking_axis);
            if is_picking_axis {
                if let Some(eref) = ui_state.hovered_edge {
                    if let Some(pat) = &mut ui_state.assembly_pattern_dialog {
                        pat.dir_mm = [1.0, 0.0, 0.0];
                        pat.axis_origin_mm = eref.midpoint_mm;
                        pat.picking_axis = false;
                    }
                } else if let Some(fid) = ui_state.hovered_face_id {
                    // The face of the HOVERED instance, in world space (the same part may be
                    // shown by several instances at different poses).
                    let mut found_axis: Option<([f64; 3], [f64; 3], [f64; 3])> = None;
                    if let Some(inst) = ui_state
                        .hovered_instance_id
                        .and_then(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == id))
                        && let Some(part) = crate::measure::instance_part(ui_state, inst)
                        && let Some(f) = part.mesh.faces.iter().find(|face| face.face_id == fid)
                    {
                        let m = crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg);
                        let (o, d) = match f.kind {
                            FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } => (Some(axis_origin), Some(axis_dir)),
                            FaceSurfaceKind::Plane { origin, normal } => (Some(origin), Some(normal)),
                            _ => (None, None),
                        };
                        if let (Some(o), Some(d)) = (o, d) {
                            let wo = m.transform_point3(o).to_array();
                            let wd = m.transform_vector3(d).normalize_or_zero().to_array();
                            found_axis = Some((wo, wd, wd));
                        }
                    }
                    if let Some((origin, dir, dir_mm)) = found_axis
                        && let Some(pat) = &mut ui_state.assembly_pattern_dialog {
                            pat.axis_origin_mm = origin;
                            pat.axis_dir = dir;
                            pat.dir_mm = dir_mm;
                            pat.picking_axis = false;
                        }
                }
            } else if let Some(inst_id) = ui_state.hovered_instance_id
                && let Some(pat) = &mut ui_state.assembly_pattern_dialog {
                    if let Some(pos) = pat.instance_ids.iter().position(|&id| id == inst_id) {
                        pat.instance_ids.remove(pos);
                    } else {
                        pat.instance_ids.push(inst_id);
                    }
                }
            ui_state.overlay_dirty = true;
            return;
        }

        // Assembly Replicate Dialog
        // Replicate dialog: clicks toggle targets (typed keys), nothing else is picked. A hovered
        // circular rim edge toggles an edge target.
        if ui_state.assembly_replicate_dialog.is_some() {
            if let Some((e, inst_id)) = ui_state.hovered_edge.zip(ui_state.hovered_edge_instance_id)
                && crate::replicate::click_edge_target(ui_state, inst_id, &e)
            {
                return;
            }
            let face = if let Some(ps) = scene_for_instances(ui_state.snapshot.assembly_instances.iter()) {
                ps.pick_face(ro, rd).and_then(|h| Some(crate::selection::FaceKey::instance(h.instance_id()?, h.face_id)))
            } else {
                pick_assembly_face(&get_instances_with_parts(ui_state), ro, rd)
                    .map(|(id, _, h)| crate::selection::FaceKey::instance(id, h.face_id))
            };
            if let Some(key) = face {
                crate::replicate::click_target(ui_state, key);
            }
            return;
        }

        // Triad Gizmo Drag
        if let Some(axis) = ui_state.hovered_gizmo_axis
            && let Some(inst_id) = ui_state.selected_instance_id
            && let Some(inst) = ui_state
                .snapshot
                .assembly_instances
                .iter()
                .find(|i| i.instance_id == inst_id)
        {
            let gizmo = GizmoDragState {
                instance_id: inst_id,
                axis,
                start_cursor_px: cursor_px,
                start_translation_mm: inst.translation_mm,
                start_rotation_deg: inst.rotation_deg,
                moved: false,
                group_start: drag_group_start(ui_state, inst_id),
            };
            // Axis 6 only moves the triad pivot (no instance motion).
            if axis != 6 {
                // View only drags locally (`assembly_drag::finish_drag`).
                ui_state.assembly_drag.begin(ui_state.snapshot.active_tab_id, &gizmo.group_start, &ui_state.snapshot.assembly_instances);
            }
            ui_state.gizmo_drag = Some(gizmo);
            return;
        }

        // A shown mate reference: selected like its tree row.
        if !ui_state.mass_props_open
            && !ui_state.measure_open
            && let Some(id) = assembly_reference_at(ui_state, camera, cursor_px, vp_size)
        {
            ui_state.click_connector(id, crate::selection::ClickMode::from_modifiers(ui_state.ctrl_held, ui_state.shift_held));
            return;
        }

        // Assembly vertex / edge / face / body press: ONE click rule for every pick kind,
        // and every pick on an instance arms the drag of that instance (grab = picked point).
        let (assy_face_hit, assy_inst_hit) = assembly_press_hit(ui_state, camera, ro, rd, cursor_px, vp_size);
        let target = if let (Some(v), Some(inst_id)) = (ui_state.hovered_vertex_mm, ui_state.hovered_instance_id) {
            let w = DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]));
            Some((crate::selection::ClickTarget::Vertex(inst_id, v), w))
        } else if let (Some(eref), Some(inst_id)) = (ui_state.hovered_edge, ui_state.hovered_edge_instance_id) {
            let key = crate::selection::EdgeKey::instance(inst_id, eref.edge_id);
            Some((crate::selection::ClickTarget::Edge(key), DVec3::from_array(eref.midpoint_mm)))
        } else if let Some((inst_id, face_id, w)) = assy_face_hit {
            Some((crate::selection::ClickTarget::Face(crate::selection::FaceKey::instance(inst_id, face_id)), w))
        } else {
            assy_inst_hit.map(|id| (crate::selection::ClickTarget::Instance(id), instance_origin(ui_state, id)))
        };
        if let Some((target, grab_world)) = target {
            click_assembly_target(ui_state, camera, target, cursor_px, grab_world);
            return;
        }

        // Empty whitespace press in Assembly mode: click clears the selection on release,
        // a drag becomes a box selection (see `box_select`).
        begin_box_or_clear(ui_state, camera, cursor_px, vp_size);
        return;
    }

    // 2. Active Sketch Mode
    if let Some(session) = &mut ui_state.active_sketch {
        if ui_state.sketch_changing_plane {
            let mut new_plane = None;
            if let Some(datum) = ui_state.hovered_datum {
                new_plane = Some(SketchPlaneRef::Datum(datum));
            } else if let Some(pid) = ui_state.hovered_custom_plane {
                if let Some(pl) = ui_state.snapshot.features.iter().find_map(|f| match f {
                    FeatureNode::Plane(p) if p.id == pid => Some(p),
                    _ => None,
                }) {
                    new_plane = Some(SketchPlaneRef::CustomPlane {
                        plane_id: pl.id,
                        frame: pl.frame,
                    });
                }
            } else if let Some(fid) = ui_state.hovered_face_id {
                for part in &ui_state.snapshot.parts {
                    if let Some(fd) = part.mesh.faces.iter().find(|f| f.face_id == fid)
                        && let FaceSurfaceKind::Plane { origin, normal } = fd.kind
                    {
                        new_plane = Some(SketchPlaneRef::PlanarFace {
                            source_face_id: fid,
                            frame: PlaneFrame3::from_origin_normal(origin, normal),
                            pin: Default::default(),
                        });
                        break;
                    }
                }
            }

            if let Some(plane) = new_plane {
                // (`session` borrows `active_sketch`: read the snapshot fields directly.)
                let label = match &plane {
                    SketchPlaneRef::Datum(d) => inventia_protocol::datum::datum_name(
                        &ui_state.snapshot.datum_display,
                        inventia_protocol::DatumKind::from_plane(*d),
                    ),
                    other => other.label(),
                };
                let refs = ProjectedSketchRefs::from_snapshot(
                    session.sketch.id,
                    plane.frame(),
                    &ui_state.snapshot,
                    ui_state.show_datums,
                );
                session.set_sketch_plane(plane, refs);
                ui_state.sketch_changing_plane = false;
                ui_state.status_banner = format!("Changed sketch plane to {label}");
                ui_state.geometry_dirty = true;
                ui_state.overlay_dirty = true;
                return;
            }
        }

        // When Select tool is active in sketch mode, allow selecting 3D planar faces
        if session.tool == SketchTool::Select
            && let Some((pid, hit)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd) {
                ui_state.selected_faces = vec![crate::selection::FaceKey::part(pid, hit.face_id)];
                ui_state.overlay_dirty = true;
            }

        if let Some((t, raw_uv)) = session.sketch.plane.frame().intersect_ray_uv(ro, rd) {
            let was_pattern_or_offset = matches!(
                session.tool,
                SketchTool::Offset | SketchTool::LinearPattern | SketchTool::CircularPattern
            );
            let had_selected_curves = !session.selected_curves.is_empty();

            // Pixel-derived tolerances (the mm `snap_radius` from the caller is only a
            // legacy fallback inside the session and is no longer used here).
            let metrics = sketch_view_metrics(camera, vp_size, ro + rd * t);
            session.set_view_metrics(metrics);
            let _ = snap_radius;
            session.ctrl_held = ui_state.ctrl_held;
            session.set_shift_held(ui_state.shift_held);
            session.on_left_press(raw_uv, metrics.px(crate::sketch_session::LEGACY_SNAP_RADIUS_PX));
            // Empty-space press in Select: the screen rectangle is tracked (and drawn by
            // `box_select::draw_overlay`) here, the session selects on release.
            if session.is_box_selecting() {
                let combine = crate::box_select::SelectCombine::from_modifiers(ui_state.shift_held, ui_state.ctrl_held);
                ui_state.box_select = Some(crate::box_select::BoxSelectState::new(cursor_px, combine, camera.clone(), vp_size));
            }

            if was_pattern_or_offset && had_selected_curves && session.selected_curves.is_empty() {
                rpc.send(ClientRequest::UpsertSketch {
                    sketch: session.sketch.clone(),
                });
                ui_state.geometry_dirty = true;
            }
            ui_state.overlay_dirty = true;
        }
        return;
    }

    // 2.9. Merge scope / target bodies selection box: a body click fills the focused box.
    if ui_state.picking_merge_scope_active()
        && ui_state.hovered_region.is_none()
        && let Some((part_id, _)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd)
    {
        if let Some(preview) = ui_state.toggle_merge_scope_part(part_id) {
            rpc.set_preview(Some(preview));
        }
        ui_state.overlay_dirty = true;
        return;
    }

    // 3. Revolve Picking Axis
    if let Some(rev) = &mut ui_state.revolve_dialog
        && ui_state.revolve_picking_axis
    {
        let saved_sketches: Vec<&SketchData> = ui_state
            .snapshot
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Sketch(s) => Some(s),
                _ => None,
            })
            .collect();
        for sk in &saved_sketches {
            let frame = sk.plane.frame();
            if let Some((_, uv)) = frame.intersect_ray_uv(ro, rd) {
                for c in &sk.curves {
                    if let inventia_math::SketchCurve::Line { id, start_idx, end_idx, .. } = *c
                        && start_idx < sk.points.len()
                        && end_idx < sk.points.len()
                    {
                        let p0 = sk.points[start_idx];
                        let p1 = sk.points[end_idx];
                        let v = p1 - p0;
                        let len_sq = v.length_squared();
                        if len_sq > 1e-6 {
                            let t = ((uv - p0).dot(v) / len_sq).clamp(0.0, 1.0);
                            let proj = p0 + v * t;
                            if (uv - proj).length() <= 4.0 {
                                rev.axis = RevolveAxis::SketchLine {
                                    sketch_id: sk.id,
                                    curve_id: id,
                                };
                                ui_state.revolve_picking_axis = false;
                                rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                                    id: rev.editing_feature_id.unwrap_or(0),
                                    name: "Preview Revolve".into(),
                                    sketch_id: rev.sketch_id,
                                    selected_regions: rev.selected_regions.clone(),
                                    axis: rev.axis,
                                    angle_deg: rev.angle_deg,
                                    symmetric: rev.symmetric,
                                    mode: rev.mode,
                                    target_parts: rev.target_parts.clone(),
                                    merge_all: rev.merge_all,
                                })));
                                ui_state.overlay_dirty = true;
                                return;
                            }
                        }
                    }
                }
            }
        }

        if let Some(datum) = ui_state.hovered_datum {
            rev.axis = match datum {
                DatumPlane::Top => RevolveAxis::WorldZ,
                DatumPlane::Front => RevolveAxis::WorldY,
                DatumPlane::Right => RevolveAxis::WorldX,
            };
            ui_state.revolve_picking_axis = false;
            rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                id: rev.editing_feature_id.unwrap_or(0),
                name: "Preview Revolve".into(),
                sketch_id: rev.sketch_id,
                selected_regions: rev.selected_regions.clone(),
                axis: rev.axis,
                angle_deg: rev.angle_deg,
                symmetric: rev.symmetric,
                mode: rev.mode,
                target_parts: rev.target_parts.clone(),
                merge_all: rev.merge_all,
            })));
            ui_state.overlay_dirty = true;
            return;
        }

        if let Some(fid) = ui_state.hovered_face_id {
            for part in &ui_state.snapshot.parts {
                if let Some(f) = part.mesh.faces.iter().find(|face| face.face_id == fid)
                    && let FaceSurfaceKind::Cylinder { axis_dir, .. } = f.kind
                {
                    let z = axis_dir.normalize_or_zero();
                    if z.x.abs() > 0.8 {
                        rev.axis = RevolveAxis::WorldX;
                    } else if z.y.abs() > 0.8 {
                        rev.axis = RevolveAxis::WorldY;
                    } else {
                        rev.axis = RevolveAxis::WorldZ;
                    }
                    ui_state.revolve_picking_axis = false;
                    rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                        id: rev.editing_feature_id.unwrap_or(0),
                        name: "Preview Revolve".into(),
                        sketch_id: rev.sketch_id,
                        selected_regions: rev.selected_regions.clone(),
                        axis: rev.axis,
                        angle_deg: rev.angle_deg,
                        symmetric: rev.symmetric,
                        mode: rev.mode,
                        target_parts: rev.target_parts.clone(),
                        merge_all: rev.merge_all,
                    })));
                    ui_state.overlay_dirty = true;
                    return;
                }
            }
        }
    }

    // 3.5. Selection boxes of the modelling dialog
    if let Some(wants) = ui_state.modelling_dialog.as_ref().map(|d| d.wants()) {
        let hit = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd);
        let plane = ui_state.hovered_datum.map(SketchPlaneRef::Datum).or_else(|| {
            let id = ui_state.hovered_custom_plane?;
            ui_state.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == id => Some(SketchPlaneRef::CustomPlane { plane_id: id, frame: p.frame }),
                _ => None,
            })
        });
        let on_line = ui_state.hovered_edge.is_some() || ui_state.hovered_sketch_curve_3d.is_some();
        let on_face = hit.as_ref().filter(|_| !on_line && ui_state.hovered_region.is_none() && plane.is_none());
        let pick = crate::modelling_dialog::Pick {
            region: ui_state.hovered_region,
            face: on_face.filter(|_| wants.face).and_then(|(_, h)| ui_state.any_face_ref(h.face_id)),
            at_mm: on_face.map(|(_, h)| h.hit_world_mm),
            edge: ui_state.hovered_edge,
            curve: ui_state.hovered_sketch_curve_3d,
            point: wants.point.then(|| sketch_point_at(&ui_state.snapshot, camera, cursor_px, vp_size)).flatten(),
            part: on_face.filter(|_| wants.part).map(|h| h.0),
            plane,
            axis: wants.axis.then(|| axis_under_cursor(ui_state, hit.as_ref().filter(|_| !on_line).map(|(_, h)| h.face_id))).flatten(),
            feature: None,
            whole: ui_state.shift_held,
        };
        if let Some(d) = &mut ui_state.modelling_dialog
            && !d.click(&pick, rpc)
            && hit.is_none()
        {
            begin_box_or_clear(ui_state, camera, cursor_px, vp_size);
        }
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        return;
    }

    // 4. Boolean Dialog Part Picking
    if let Some(b) = &mut ui_state.boolean_dialog
        && let Some((part_id, _)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd)
    {
        if b.op == BooleanOp::Union || ui_state.boolean_picking_slot == 0 {
            if let Some(pos) = b.targets.iter().position(|&p| p == part_id) {
                b.targets.remove(pos);
            } else {
                b.targets.push(part_id);
            }
        } else if ui_state.boolean_picking_slot == 1 {
            if let Some(pos) = b.tools.iter().position(|&p| p == part_id) {
                b.tools.remove(pos);
            } else {
                b.tools.push(part_id);
            }
        }
        rpc.set_preview(Some(FeatureNode::Boolean(inventia_protocol::BooleanData {
            id: b.editing_feature_id.unwrap_or(0),
            name: b.name.clone(),
            op: b.op,
            targets: b.targets.clone(),
            tools: b.tools.clone(),
            keep_tools: b.keep_tools,
        })));
        ui_state.overlay_dirty = true;
        return;
    }

    // 5. Sweep Dialog Picking
    if ui_state.editing_sweep.is_some() {
        let slot = ui_state.editing_sweep.as_ref().map(|sw| sw.picking_slot).unwrap_or(0);
        let fref_candidate = if slot == 0 {
            ui_state.hovered_face_id.and_then(|fid| ui_state.make_face_ref(fid))
        } else {
            None
        };

        if let Some(sw) = &mut ui_state.editing_sweep {
            if sw.picking_slot == 0 {
                if let Some(rref) = ui_state.hovered_region {
                    if let Some(pos) = sw.selected_regions.iter().position(|r| *r == rref) {
                        sw.selected_regions.remove(pos);
                    } else {
                        sw.selected_regions.push(rref);
                    }
                    sw.profile_sketch_id = sw.selected_regions.first().map(|r| r.sketch_id);
                } else if let Some(fref) = fref_candidate {
                    let fid = fref.face_id;
                    if let Some(pos) = sw.selected_faces.iter().position(|f| f.face_id == fid) {
                        sw.selected_faces.remove(pos);
                    } else {
                        sw.selected_faces.push(fref);
                    }
                }
            } else if sw.picking_slot == 1 {
                if let Some(eref) = ui_state.hovered_edge {
                    if let Some(pos) = sw.path_edges.iter().position(|e| e.edge_id == eref.edge_id) {
                        sw.path_edges.remove(pos);
                    } else {
                        sw.path_edges.push(eref);
                    }
                }
            }
        }
        ui_state.overlay_dirty = true;
        return;
    }

    // 6. Interactive Measure Tool Entity Picking
    if ui_state.measure_open && push_hovered_measure_entity(ui_state) {
        return;
    }

    // Plane Dialog Live Base Selection
    if let Some(dlg) = &mut ui_state.plane_dialog
        && (ui_state.plane_picking_base || dlg.mode_index == 0)
    {
        let picked_base: Option<SketchPlaneRef> = if let Some(datum) = ui_state.hovered_datum {
            Some(SketchPlaneRef::Datum(datum))
        } else if let Some(pid) = ui_state.hovered_custom_plane {
            ui_state.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == pid => Some(SketchPlaneRef::CustomPlane {
                    plane_id: p.id,
                    frame: p.frame,
                }),
                _ => None,
            })
        } else if let Some(fid) = ui_state.hovered_face_id {
            ui_state
                .snapshot
                .parts
                .iter()
                .flat_map(|p| p.mesh.faces.iter())
                .chain(ui_state.snapshot.scene.faces.iter())
                .find(|f| f.face_id == fid)
                .and_then(|fdesc| match fdesc.kind {
                    FaceSurfaceKind::Plane { origin, normal } => Some(SketchPlaneRef::PlanarFace {
                        source_face_id: fid,
                        frame: PlaneFrame3::from_origin_normal(origin, normal),
                        pin: Default::default(),
                    }),
                    _ => None,
                })
        } else {
            None
        };

        if let Some(new_base) = picked_base {
            dlg.base = new_base;
            ui_state.plane_picking_base = false;
            let frame = dlg.base.frame().offset_and_tilted(dlg.offset_mm, dlg.tilt_u_deg, dlg.tilt_v_deg);
            rpc.set_preview(Some(FeatureNode::Plane(PlaneData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: dlg.name.clone(),
                mode: PlaneCreationMode::default(),
                base: dlg.base.clone(),
                offset_mm: dlg.offset_mm,
                offset_expr: if dlg.offset_expr.is_empty() { None } else { Some(dlg.offset_expr.clone()) },
                tilt_u_deg: dlg.tilt_u_deg,
                tilt_v_deg: dlg.tilt_v_deg,
                frame,
                visible: true,
                display_size_mm: None,
            })));
            ui_state.overlay_dirty = true;
            return;
        }
    }

    // 7. 4-Mode Plane Vertex Picking
    if let Some(dlg) = &mut ui_state.plane_dialog
        && (dlg.mode_index == 1 || dlg.mode_index == 2)
        && let Some(v_pt) = ui_state.hovered_vertex_mm
    {
        let v_f64 = [v_pt[0] as f64, v_pt[1] as f64, v_pt[2] as f64];
        if dlg.mode_index == 1 {
            dlg.picked_points_mm = vec![v_f64];
        } else if dlg.mode_index == 2 {
            if dlg.picked_points_mm.len() >= 3 {
                dlg.picked_points_mm.clear();
            }
            dlg.picked_points_mm.push(v_f64);
        }
        ui_state.overlay_dirty = true;
        return;
    }

    // 8. Extrude Dialog Planar Face Picking
    if let Some(fid) = ui_state.hovered_face_id
        && let Some(fref) = ui_state.make_face_ref(fid)
        && let Some(dlg) = ui_state.extrude_dialog.as_mut()
    {
        if let Some(pos) = dlg.selected_faces.iter().position(|f| f.face_id == fid) {
            dlg.selected_faces.remove(pos);
        } else {
            dlg.selected_faces.push(fref);
        }
        rpc.set_preview(Some(FeatureNode::Extrude(ExtrudeData {
            id: dlg.editing_feature_id.unwrap_or(0),
            name: "Preview Extrude".into(),
            sketch_id: dlg.sketch_id,
            selected_regions: dlg.selected_regions.clone(),
            selected_faces: dlg.selected_faces.clone(),
            depth_mm: dlg.depth_mm,
            depth_expr: None,
            offset_mm: 0.0,
            offset_expr: None,
            symmetric: dlg.symmetric,
            mode: dlg.mode,
            target_parts: dlg.target_parts.clone(),
            merge_all: dlg.merge_all,
        })));
        ui_state.overlay_dirty = true;
        return;
    }

    // 8.4. A shown mate reference under the cursor (drawn over the parts, so picked first).
    if !ui_state.has_open_dialog()
        && !ui_state.measure_open
        && !ui_state.mass_props_open
        && let Some(id) = studio_reference_at(ui_state, camera, cursor_px, vp_size)
    {
        ui_state.click_connector(id, crate::selection::ClickMode::from_modifiers(ui_state.ctrl_held, ui_state.shift_held));
        return;
    }

    // 8.5. 3D Vertex Picking in Part Studio
    if let Some(v_mm) = ui_state.hovered_vertex_mm.filter(|_| !ui_state.mass_props_open) {
        if let Some(pos) = ui_state.selected_vertices_mm.iter().position(|v| {
            let dx = (v[0] - v_mm[0]).abs();
            let dy = (v[1] - v_mm[1]).abs();
            let dz = (v[2] - v_mm[2]).abs();
            dx < 1e-2 && dy < 1e-2 && dz < 1e-2
        }) {
            ui_state.selected_vertices_mm.remove(pos);
        } else {
            ui_state.selected_vertices_mm.push(v_mm);
        }
        if ui_state.measure_items.len() >= 2 {
            ui_state.measure_items.remove(0);
        }
        ui_state.measure_items.push(MeasureEntity::Point {
            label: format!("Vertex [{:.1}, {:.1}, {:.1}]", v_mm[0], v_mm[1], v_mm[2]),
            pos_mm: [v_mm[0] as f64, v_mm[1] as f64, v_mm[2] as f64],
        });
        ui_state.overlay_dirty = true;
        return;
    }

    // 9. Edge Picking for Fillet/Chamfer
    if let Some(eref) = ui_state.hovered_edge {
        if let Some(dlg) = &mut ui_state.fillet_dialog {
            if let Some(pos) = dlg.selected_edges.iter().position(|e| e.edge_id == eref.edge_id) {
                dlg.selected_edges.remove(pos);
            } else {
                dlg.selected_edges.push(eref);
            }
            rpc.set_preview(Some(FeatureNode::Fillet(FilletData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: dlg.name.clone(),
                edges: dlg.selected_edges.clone(),
                radius_mm: dlg.radius_mm,
            })));
            ui_state.overlay_dirty = true;
            return;
        }
        if let Some(dlg) = &mut ui_state.chamfer_dialog {
            if let Some(pos) = dlg.selected_edges.iter().position(|e| e.edge_id == eref.edge_id) {
                dlg.selected_edges.remove(pos);
            } else {
                dlg.selected_edges.push(eref);
            }
            rpc.set_preview(Some(FeatureNode::Chamfer(ChamferData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: dlg.name.clone(),
                edges: dlg.selected_edges.clone(),
                mode: dlg.mode,
                dist1_mm: dlg.dist1_mm,
                dist2_mm: dlg.dist2_mm,
                flip_direction: dlg.flip_direction,
            })));
            ui_state.overlay_dirty = true;
            return;
        }
        let key = crate::selection::EdgeKey::part(eref.part_id, eref.edge_id);
        crate::selection::click(&mut ui_state.selected_edges, key, PART_STUDIO_CLICK);
        crate::measure::push_measure_item(ui_state, crate::measure::edge_entity(key, eref));
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        if !ui_state.mass_props_open {
            return;
        }
    }

    // 10. Region Picking for Extrude/Revolve
    if let Some(rref) = ui_state.hovered_region {
        if let Some(dlg) = &mut ui_state.extrude_dialog {
            if let Some(pos) = dlg.selected_regions.iter().position(|r| *r == rref) {
                dlg.selected_regions.remove(pos);
            } else {
                dlg.selected_regions.push(rref);
            }
            let sk_id = dlg.selected_regions.first().map(|r| r.sketch_id).unwrap_or(dlg.sketch_id);
            dlg.sketch_id = sk_id;
            rpc.set_preview(Some(FeatureNode::Extrude(ExtrudeData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: "Preview Extrude".into(),
                sketch_id: dlg.sketch_id,
                selected_regions: dlg.selected_regions.clone(),
                selected_faces: dlg.selected_faces.clone(),
                depth_mm: dlg.depth_mm,
                depth_expr: None,
                offset_mm: 0.0,
                offset_expr: None,
                symmetric: dlg.symmetric,
                mode: dlg.mode,
                target_parts: dlg.target_parts.clone(),
                merge_all: dlg.merge_all,
            })));
            ui_state.overlay_dirty = true;
            return;
        }
        if let Some(dlg) = &mut ui_state.revolve_dialog {
            if let Some(pos) = dlg.selected_regions.iter().position(|r| *r == rref) {
                dlg.selected_regions.remove(pos);
            } else {
                dlg.selected_regions.push(rref);
            }
            let sk_id = dlg.selected_regions.first().map(|r| r.sketch_id).unwrap_or(dlg.sketch_id);
            dlg.sketch_id = sk_id;
            rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: "Preview Revolve".into(),
                sketch_id: dlg.sketch_id,
                selected_regions: dlg.selected_regions.clone(),
                axis: dlg.axis,
                angle_deg: dlg.angle_deg,
                symmetric: dlg.symmetric,
                mode: dlg.mode,
                target_parts: dlg.target_parts.clone(),
                merge_all: dlg.merge_all,
            })));
            ui_state.overlay_dirty = true;
            return;
        }
        if let Some(pos) = ui_state.selected_regions.iter().position(|r| *r == rref) {
            ui_state.selected_regions.remove(pos);
        } else {
            ui_state.selected_regions.push(rref);
        }
        ui_state.overlay_dirty = true;
        return;
    }

    // 11. Solid Face and Part Click with Ctrl / Shift Multi-Select
    if let Some((part_id, hit)) = pick_brep_face_from_parts(&ui_state.snapshot.parts, ro, rd) {
        let key = crate::selection::FaceKey::part(part_id, hit.face_id);
        // Mass Properties shows the clicked part; Ctrl / Shift adds one.
        if ui_state.mass_props_open && !ui_state.ctrl_held && !ui_state.shift_held {
            ui_state.clear_all_selection();
        }
        if crate::selection::click(&mut ui_state.selected_faces, key, PART_STUDIO_CLICK) {
            if !ui_state.selected_part_ids.contains(&part_id) {
                ui_state.selected_part_ids.push(part_id);
            }
        } else if !ui_state.selected_faces.iter().any(|k| k.owner.part_id() == Some(part_id)) {
            ui_state.selected_part_ids.retain(|&p| p != part_id);
        }
        ui_state.selected_part_id = ui_state.selected_part_ids.last().copied();
        ui_state.geometry_dirty = true;
        if ui_state.section_dialog_open {
            apply_selection_to_section_view(ui_state, camera);
        }
        crate::measure::push_measure_item(ui_state, crate::measure::face_entity(key));
        ui_state.overlay_dirty = true;
        return;
    }

    // 12. Custom Plane or Datum Plane Click
    if let Some(pid) = ui_state.hovered_custom_plane {
        if ui_state.selected_custom_plane == Some(pid) {
            ui_state.selected_custom_plane = None;
        } else {
            ui_state.selected_custom_plane = Some(pid);
        }
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        if ui_state.section_dialog_open {
            apply_selection_to_section_view(ui_state, camera);
        }
    } else if let Some(datum) = ui_state.hovered_datum {
        ui_state.click_datum(inventia_protocol::DatumKind::from_plane(datum), PART_STUDIO_CLICK);
        if ui_state.section_dialog_open {
            apply_selection_to_section_view(ui_state, camera);
        }
    } else if let Some((sk_id, c_id)) = ui_state.hovered_sketch_curve_3d {
        if let Some(rev) = &mut ui_state.revolve_dialog
            && ui_state.revolve_picking_axis
        {
            rev.axis = RevolveAxis::SketchLine {
                sketch_id: sk_id,
                curve_id: c_id,
            };
            ui_state.revolve_picking_axis = false;
            rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                id: rev.editing_feature_id.unwrap_or(0),
                name: "Preview Revolve".into(),
                sketch_id: rev.sketch_id,
                selected_regions: rev.selected_regions.clone(),
                axis: rev.axis,
                angle_deg: rev.angle_deg,
                symmetric: rev.symmetric,
                mode: rev.mode,
                target_parts: rev.target_parts.clone(),
                merge_all: rev.merge_all,
            })));
            ui_state.overlay_dirty = true;
            return;
        }

        if let Some(sw) = &mut ui_state.editing_sweep
            && sw.picking_slot == 1
        {
            sw.path_sketch_id = Some(sk_id);
            if let Some(pos) = sw.path_curve_ids.iter().position(|&id| id == c_id) {
                sw.path_curve_ids.remove(pos);
            } else {
                sw.path_curve_ids.push(c_id);
            }
            ui_state.overlay_dirty = true;
            return;
        }

        crate::selection::click(&mut ui_state.selected_sketch_curves_3d, (sk_id, c_id), PART_STUDIO_CLICK);
        ui_state.overlay_dirty = true;
    } else {
        // Empty whitespace press in Part Studio: click clears on release, drag box-selects.
        begin_box_or_clear(ui_state, camera, cursor_px, vp_size);
    }
}

pub fn handle_viewport_left_drag(
    ui_state: &mut ClientUiState,
    _rpc: &RpcClientHandle,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
    snap_radius: f64,
) {
    if let Some((start_off, orig_arr, norm_arr)) = ui_state.dragging_section_arrow {
        let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
        let orig = DVec3::from_array(orig_arr);
        let norm = DVec3::from_array(norm_arr);
        let u = rd;
        let v = norm;
        let w0 = ro - orig;
        let b = u.dot(v);
        let d = u.dot(w0);
        let e = v.dot(w0);
        let denom: f64 = 1.0 - b * b;
        let s = if denom.abs() > 1e-5 {
            (e - d * b) / denom
        } else {
            (ro - orig).dot(norm)
        };
        ui_state.section_view.offset_mm = (start_off + s as f32).clamp(-500.0, 500.0);
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        return;
    }

    if crate::plane_resize::update_drag(ui_state, camera, cursor_px, vp_size) {
        return;
    }

    // Rectangle selection in progress.
    if ui_state.box_select.is_some() {
        if ui_state.active_sketch.is_some() {
            update_sketch_box(ui_state, camera, cursor_px, vp_size);
        } else {
            crate::box_select::update(ui_state, camera, cursor_px, vp_size);
        }
        return;
    }

    // Direct drag of one instance or of the whole multi-selection (rigid group).
    if let Some(drag) = ui_state.active_direct_instance_drag.as_mut() {
        if (cursor_px - drag.start_cursor_px).length() > 1.0 {
            drag.moved = true;
        }
        if !drag.moved {
            return;
        }
        let drag = drag.clone();
        let grab = DVec3::from_array(drag.start_hit_world_mm);
        let delta = DMat4::from_translation(crate::assembly_drag::drag_translation_delta(camera, vp_size, drag.start_cursor_px, cursor_px, grab));
        let (_, away) = camera.screen_ray(cursor_px, vp_size);
        queue_group_pull(ui_state, &drag.group_start, &delta, grab, false, away);
        return;
    }

    if let Some(gizmo) = ui_state.gizmo_drag.as_mut() {
        if (cursor_px - gizmo.start_cursor_px).length() > 1.0 {
            gizmo.moved = true;
        }
        let gizmo = gizmo.clone();
        let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == gizmo.instance_id).cloned() else {
            return;
        };

        // Axis 6: Movable Triad Pivot Origin
        if gizmo.axis == 6 {
            let instances_with_parts = mate_pick_instances(ui_state, camera, cursor_px, vp_size, 14.0);
            let (hit_mc, _, _) =
                pick_mate_reference_with_candidates(&[], &instances_with_parts, camera, cursor_px, vp_size, 14.0, None);
            let new_local_pivot = if let Some((mc_owner, mc_frame)) = hit_mc && mc_owner == gizmo.instance_id {
                mc_frame.origin_local_mm
            } else {
                let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
                let (_, _, d_eye) = camera.basis();
                let norm = (-d_eye).as_dvec3();
                let local_center = gizmo_local_center(ui_state, &inst);
                let mat = crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg);
                let p_world = mat.transform_point3(local_center);
                let denom = rd.dot(norm);
                if denom.abs() > 1e-6 {
                    let hit_world = ro + rd * ((p_world - ro).dot(norm) / denom);
                    mat.inverse().transform_point3(hit_world).to_array()
                } else {
                    local_center.to_array()
                }
            };
            ui_state.gizmo_pivot_override_local = Some((gizmo.instance_id, new_local_pivot));
            ui_state.overlay_dirty = true;
            return;
        }
        if !gizmo.moved {
            return;
        }

        // Pivot from the drag-START pose so every frame is absolute (no feedback loop).
        let start_m = crate::assembly_drag::pose_matrix(gizmo.start_translation_mm, gizmo.start_rotation_deg);
        let pivot_world = start_m.transform_point3(gizmo_local_center(ui_state, &inst));
        let world_axis = match gizmo.axis % 3 {
            0 => DVec3::X,
            1 => DVec3::Y,
            _ => DVec3::Z,
        };

        let delta = if gizmo.axis >= 3 {
            // Axes 3..=5: rotation arcs around the pivot.
            let (s_pivot, _) = camera.project_world_to_screen(pivot_world, vp_size).unwrap_or((cursor_px, 0.0));
            let v0 = gizmo.start_cursor_px - s_pivot;
            let v1 = cursor_px - s_pivot;
            let mut delta_rad = f64::from(v1.y).atan2(f64::from(v1.x)) - f64::from(v0.y).atan2(f64::from(v0.x));
            if delta_rad > std::f64::consts::PI {
                delta_rad -= std::f64::consts::TAU;
            }
            if delta_rad < -std::f64::consts::PI {
                delta_rad += std::f64::consts::TAU;
            }
            let (_, _, d_eye) = camera.basis();
            if world_axis.dot((-d_eye).as_dvec3()) < 0.0 {
                delta_rad = -delta_rad;
            }
            crate::assembly_drag::rotation_about_point(pivot_world, glam::DQuat::from_axis_angle(world_axis, delta_rad))
        } else {
            // Axes 0..=2: translation shafts.
            let arrow_len = (0.16 * f64::from(camera.distance_mm)).max(10.0);
            let (Some((s_orig, _)), Some((s_tip, _))) = (
                camera.project_world_to_screen(pivot_world, vp_size),
                camera.project_world_to_screen(pivot_world + world_axis * arrow_len, vp_size),
            ) else {
                return;
            };
            let seg = s_tip - s_orig;
            let seg_len = seg.length();
            if seg_len <= 1e-3 {
                return;
            }
            let proj_px = (cursor_px - gizmo.start_cursor_px).dot(seg) / seg_len;
            let delta_mm = f64::from(proj_px / seg_len) * arrow_len;
            DMat4::from_translation(world_axis * delta_mm)
        };
        queue_group_pull(ui_state, &gizmo.group_start, &delta, pivot_world, gizmo.axis >= 3, DVec3::ZERO);
        return;
    }

    if let Some(session) = &mut ui_state.active_sketch {
        let (ro, rd) = camera.screen_ray(cursor_px, vp_size);
        let _ = snap_radius; // tolerances come from the pixel metrics set on hover / press
        if let Some((t, raw_uv)) = session.sketch.plane.frame().intersect_ray_uv(ro, rd)
            && {
                let metrics = sketch_view_metrics(camera, vp_size, ro + rd * t);
                session.set_view_metrics(metrics);
                session.on_left_drag(raw_uv, metrics.px(crate::sketch_session::LEGACY_SNAP_RADIUS_PX))
            }
        {
            ui_state.overlay_dirty = true;
        }
    }
}

pub fn handle_viewport_left_up(ui_state: &mut ClientUiState, rpc: &RpcClientHandle, snap_radius: f64) {
    // Only the release of a viewport press finishes anything: the release of a press egui took
    // (a hover list row, a panel) would otherwise click at the stale sketch cursor.
    if !std::mem::take(&mut ui_state.viewport_left_pressed) {
        return;
    }
    ui_state.dragging_section_arrow = None;
    if crate::plane_resize::finish_drag(ui_state, rpc) {
        return;
    }

    if let Some(st) = ui_state.box_select.take() {
        if ui_state.active_sketch.is_some() {
            // Sketch box: the session applies (or clears on a plain click) in `on_left_release`.
        } else if st.active {
            crate::box_select::apply(ui_state, &st);
        } else {
            // A press on empty space without dragging is the classic "clear selection" click.
            clear_selection_click(ui_state);
        }
        ui_state.overlay_dirty = true;
    }

    let mut dragged = false;
    if let Some(drag) = ui_state.active_direct_instance_drag.take() {
        dragged = drag.moved;
        crate::assembly_drag::finish_drag(ui_state, rpc, drag.moved);
        if !drag.moved && let Some(target) = drag.collapse_to {
            ui_state.apply_assembly_click(target, crate::selection::ClickMode::Replace);
        }
    }

    // Mate dialog: a click without motion picks the connector seen at the press.
    if let Some(pick) = ui_state.pending_mate_pick.take()
        && !dragged
    {
        apply_mate_pick(ui_state, pick);
    }

    if let Some(gizmo) = ui_state.gizmo_drag.take()
        && gizmo.axis != 6
    {
        crate::assembly_drag::finish_drag(ui_state, rpc, gizmo.moved);
    }

    if let Some(session) = &mut ui_state.active_sketch
        && session.on_left_release(snap_radius)
    {
        ui_state.overlay_dirty = true;
    }
}

/// Drag-start poses of the group moved together with `primary`: every instance of the
/// current selection (instances, face / edge owners) if `primary` belongs to it, else
/// `primary` alone. Grounded instances never move. `primary` comes first.
pub fn drag_group_start(ui_state: &ClientUiState, primary: u64) -> Vec<crate::assembly_drag::InstancePose> {
    let set = ui_state.selected_instance_set();
    let mut ids = vec![primary];
    if set.contains(&primary) {
        ids.extend(set.into_iter().filter(|&id| id != primary));
    }
    ids.iter()
        .filter_map(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id))
        .filter(|i| !i.grounded)
        .map(crate::assembly_drag::InstancePose::of)
        .collect()
}

/// Press on an assembly entity. Ctrl / Shift toggle it (no drag). A plain press on something
/// already in a multi-selection keeps the selection (so the whole group drags) and collapses
/// to the clicked target on a release without motion; otherwise the selection becomes the
/// target. Then the drag of the selection's instances (or the grabbed one) is armed.
fn click_assembly_target(
    ui_state: &mut ClientUiState,
    camera: &OrbitCamera,
    target: crate::selection::ClickTarget,
    cursor_px: Vec2,
    grab_world: DVec3,
) {
    use crate::selection::{ClickMode, ClickTarget};
    let inst_id = target.instance_id();
    let mode = ClickMode::from_modifiers(ui_state.ctrl_held, ui_state.shift_held);
    let measure = match target {
        ClickTarget::Face(k) => Some(crate::measure::face_entity(k)),
        ClickTarget::Edge(k) => ui_state.hovered_edge.map(|e| crate::measure::edge_entity(k, e)),
        ClickTarget::Vertex(_, v) => Some(MeasureEntity::Point {
            label: format!("Vertex [{:.1}, {:.1}, {:.1}]", v[0], v[1], v[2]),
            pos_mm: [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])],
        }),
        ClickTarget::Instance(_) => None,
    };
    if let Some(m) = measure {
        crate::measure::push_measure_item(ui_state, m);
    }
    if mode == ClickMode::Toggle {
        ui_state.apply_assembly_click(target, mode);
        return;
    }
    let keep_group = ui_state.click_target_selected(target) && ui_state.selected_instance_set().len() > 1;
    if !keep_group {
        ui_state.apply_assembly_click(target, ClickMode::Replace);
    }
    if let ClickTarget::Face(k) = target {
        if let Some(m) = ui_state.owner_matrix(k.owner) {
            let local = m.inverse().transform_point3(grab_world);
            ui_state.gizmo_pivot_override_local = Some((inst_id, local.to_array()));
        }
        if ui_state.section_dialog_open {
            apply_selection_to_section_view(ui_state, camera);
        }
    }
    // View only arms the drag too: it moves parts on this machine only.
    arm_instance_drag(ui_state, inst_id, cursor_px, grab_world, if keep_group { Some(target) } else { None });
}

/// World position of a mate reference origin on `instance_id` (instance 0 / unknown: the world).
pub fn mate_reference_world_origin(ui_state: &ClientUiState, instance_id: u64, frame: &inventia_math::MateFrame) -> DVec3 {
    let local = DVec3::from_array(frame.origin_local_mm);
    match ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == instance_id) {
        Some(inst) => crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg).transform_point3(local),
        None => local,
    }
}

/// Shown mate (tree Show / Hide, `shown_mate_ids`) whose connector frame origin on either side
/// is within `pixel_tol` of the cursor; the closest wins. Movement relations are not mates.
pub fn pick_shown_mate(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2, pixel_tol: f32) -> Option<u64> {
    let mut best: Option<(u64, f32)> = None;
    for mate in ui_state
        .snapshot
        .assembly_mates
        .iter()
        .filter(|m| ui_state.shown_mate_ids.contains(&m.id) && !m.is_movement_relation())
    {
        for (inst, frame) in [(mate.instance_a, &mate.connector_a), (mate.instance_b, &mate.connector_b)] {
            let w = mate_reference_world_origin(ui_state, inst, frame);
            let Some((s, _)) = camera.project_world_to_screen(w, vp_size) else { continue };
            let d = (cursor_px - s).length();
            if d <= pixel_tol && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((mate.id, d));
            }
        }
    }
    best.map(|(id, _)| id)
}

/// Arms the direct drag of `inst_id` (with the selection group it belongs to), grabbed at
/// `grab_world`. Nothing moves until the cursor does.
fn arm_instance_drag(
    ui_state: &mut ClientUiState,
    inst_id: u64,
    cursor_px: Vec2,
    grab_world: DVec3,
    collapse_to: Option<crate::selection::ClickTarget>,
) {
    let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id) else { return };
    let (start_translation_mm, start_rotation_deg) = (inst.translation_mm, inst.rotation_deg);
    let group_start = drag_group_start(ui_state, inst_id);
    if group_start.is_empty() {
        return;
    }
    ui_state.active_direct_instance_drag = Some(DirectInstanceDragState {
        instance_id: inst_id,
        start_cursor_px: cursor_px,
        start_translation_mm,
        start_rotation_deg,
        start_hit_world_mm: grab_world.to_array(),
        moved: false,
        collapse_to,
        group_start: group_start.clone(),
    });
    ui_state.assembly_drag.begin(ui_state.snapshot.active_tab_id, &group_start, &ui_state.snapshot.assembly_instances);
}

/// Assembly press under the cursor: `(face hit (instance, face, WORLD point), instance hit)`.
fn assembly_press_hit(
    ui_state: &ClientUiState,
    camera: &OrbitCamera,
    ro: DVec3,
    rd: DVec3,
    cursor_px: Vec2,
    vp_size: Vec2,
) -> (Option<(u64, u32, DVec3)>, Option<u64>) {
    if let Some(ps) = scene_for_instances(ui_state.snapshot.assembly_instances.iter()) {
        let face = ps.pick_face(ro, rd).and_then(|h| Some((h.instance_id()?, h.face_id, h.hit_world_mm)));
        return (face, face.map(|(id, _, _)| id).or(ui_state.hovered_instance_id));
    }
    let instances_with_parts = get_instances_with_parts(ui_state);
    let face = pick_assembly_face(&instances_with_parts, ro, rd)
        .map(|(id, _, h)| (id, h.face_id, ro + rd.normalize_or_zero() * h.distance_mm));
    let inst = face
        .map(|(id, _, _)| id)
        .or(ui_state.hovered_instance_id)
        .or_else(|| pick_assembly_instance(&instances_with_parts, camera, cursor_px, vp_size).map(|(id, _)| id));
    (face, inst)
}

/// World position of instance `id` (its translation), the grab point of a body-only pick.
fn instance_origin(ui_state: &ClientUiState, id: u64) -> DVec3 {
    ui_state
        .snapshot
        .assembly_instances
        .iter()
        .find(|i| i.instance_id == id)
        .map(|i| DVec3::from_array(i.translation_mm))
        .unwrap_or(DVec3::ZERO)
}

/// Fills the focused slot of the mate dialog with `(instance, frame)`.
pub fn apply_mate_pick(ui_state: &mut ClientUiState, (inst_id, frame): (u64, inventia_math::MateFrame)) {
    if let Some(dlg) = &mut ui_state.assembly_mate_dialog {
        if dlg.picking_first {
            dlg.instance_a = Some(inst_id);
            dlg.connector_a = Some(frame);
            dlg.picking_first = false;
        } else {
            dlg.instance_b = Some(inst_id);
            dlg.connector_b = Some(frame);
        }
    }
    ui_state.locked_mate_face = None;
    ui_state.overlay_dirty = true;
}

/// Pulls the dragged group by `delta` (from where it stood at the start), for the per-frame solve
/// ([`crate::assembly_drag::flush_drag_frame`]). The first one is held at `grab` (world, at the
/// start), the others in their middle. `away`: direction of view, when the cursor does not say
/// how far away (zero otherwise).
fn queue_group_pull(ui_state: &mut ClientUiState, group_start: &[crate::assembly_drag::InstancePose], delta: &DMat4, grab: DVec3, turning: bool, away: DVec3) {
    let moved = crate::assembly_drag::apply_rigid_delta(group_start, delta);
    let pulls = group_start
        .iter()
        .zip(&moved)
        .enumerate()
        .map(|(k, (start, to))| {
            let middle = || {
                let inst = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == start.id)?;
                Some(crate::measure::instance_part(ui_state, inst)?.mesh.bounds?.center().as_dvec3())
            };
            let local = if k == 0 { start.matrix().inverse().transform_point3(grab) } else { middle().unwrap_or(DVec3::ZERO) };
            inventia_math::assembly_solver::DragPull {
                id: start.id,
                grab_local_mm: local.to_array(),
                to_mm: to.matrix().transform_point3(local).to_array(),
                rotation_deg: to.rotation_deg,
                turning,
                along: away.to_array(),
            }
        })
        .collect();
    ui_state.assembly_drag.queue(pulls);
    ui_state.overlay_dirty = true;
}

/// Triad pivot in instance-local coordinates (user override, else part bounds center).
fn gizmo_local_center(ui_state: &ClientUiState, inst: &AssemblyInstance) -> DVec3 {
    if let Some((pid, p)) = ui_state.gizmo_pivot_override_local
        && pid == inst.instance_id
    {
        return DVec3::from_array(p);
    }
    crate::measure::instance_part(ui_state, inst)
        .and_then(|p| p.mesh.bounds)
        .map(|b| b.center().as_dvec3())
        .unwrap_or(DVec3::ZERO)
}

/// Sketch rectangle selection: feeds the session the cursor and the screen rectangle's corners
/// on the sketch plane (window / crossing from the screen direction), keeps the overlay state.
fn update_sketch_box(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) {
    let Some(mut st) = ui_state.box_select.take() else { return };
    st.current_px = cursor_px;
    st.camera = camera.clone();
    st.viewport = vp_size;
    if let Some(session) = &mut ui_state.active_sketch {
        let frame = session.sketch.plane.frame();
        let on_plane = |px: Vec2| {
            let (ro, rd) = camera.screen_ray(px, vp_size);
            frame.intersect_ray_uv(ro, rd).map(|(t, uv)| (ro + rd * t, uv))
        };
        if let Some((at, raw_uv)) = on_plane(cursor_px) {
            let metrics = sketch_view_metrics(camera, vp_size, at);
            session.set_view_metrics(metrics);
            session.on_left_drag(raw_uv, metrics.px(crate::sketch_session::LEGACY_SNAP_RADIUS_PX));
        }
        let (a, b) = (st.start_px, cursor_px);
        let corners = [a, Vec2::new(b.x, a.y), b, Vec2::new(a.x, b.y)].map(|c| on_plane(c).map(|(_, uv)| uv));
        if let [Some(c0), Some(c1), Some(c2), Some(c3)] = corners {
            let crossing = st.mode() == inventia_render::scene_pick::BoxSelectMode::Crossing;
            session.set_box_region([c0, c1, c2, c3], crossing);
        }
        st.active = session.box_moved();
        st.preview_count = session.box_region().filter(|_| st.active).map(|(q, crossing)| {
            let (p, c) = session.region_hits(&q, crossing);
            p.len() + c.len()
        });
    }
    ui_state.box_select = Some(st);
    ui_state.overlay_dirty = true;
}

/// Empty-space press: starts a pending box selection (a click without drag clears the
/// selection on release, as before). Not used in sketch mode or dialog picking modes.
fn begin_box_or_clear(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) {
    let combine = crate::box_select::SelectCombine::from_modifiers(ui_state.shift_held, ui_state.ctrl_held);
    ui_state.box_select = Some(crate::box_select::BoxSelectState::new(cursor_px, combine, camera.clone(), vp_size));
}

/// The legacy empty-space click: clears every selection.
fn clear_selection_click(ui_state: &mut ClientUiState) {
    if ui_state.shift_held || ui_state.ctrl_held {
        return;
    }
    ui_state.clear_datum_selection();
    ui_state.selected_custom_plane = None;
    ui_state.selected_instance_id = None;
    ui_state.selected_instance_ids.clear();
    ui_state.selected_part_id = None;
    ui_state.selected_part_ids.clear();
    ui_state.selected_faces.clear();
    ui_state.selected_faces.clear();
    ui_state.selected_edges.clear();
    ui_state.selected_vertices_mm.clear();
    ui_state.selected_regions.clear();
    ui_state.selected_sketch_curves_3d.clear();
    ui_state.selected_feature_ids.clear();
    ui_state.selected_mate_ids.clear();
    ui_state.selected_connector_ids.clear();
    ui_state.selected_folder_ids.clear();
    ui_state.measure_items.clear();
    ui_state.measure_line_mm = None;
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

/// The cursor over the 3D viewport (physical px, with the viewport size in px), for shortcuts
/// that act at the cursor. `None` when the cursor is over a panel or outside the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportCursor {
    pub cursor_px: Vec2,
    pub vp_size: Vec2,
}

/// Offset of a paste with no cursor point (cursor outside the viewport): visible, not on top
/// of the originals.
pub const PASTE_OFFSET_MM: f64 = 25.0;

/// Where Ctrl+V puts the pasted group: the surface point under the cursor,
/// else the point under the cursor on the plane through the view centre facing the camera.
pub fn paste_anchor(ui_state: &ClientUiState, camera: &OrbitCamera, cursor: ViewportCursor) -> DVec3 {
    let (ro, rd) = camera.screen_ray(cursor.cursor_px, cursor.vp_size);
    if let Some((_, _, hit)) = pick_assembly_face(&get_instances_with_parts(ui_state), ro, rd) {
        return ro + rd * hit.distance_mm;
    }
    let (_, _, d_eye) = camera.basis();
    let view_plane = PlaneFrame3::from_origin_normal(camera.target.as_dvec3(), d_eye.as_dvec3());
    view_plane.intersect_ray_uv(ro, rd).map_or(camera.target.as_dvec3(), |(_, uv)| view_plane.to_world(uv))
}

/// New instances (id 0) for `copied`: with an `anchor` the group centroid (mean instance
/// origin) moves onto it and the offsets inside the group are kept; without one the copies
/// are offset by [`PASTE_OFFSET_MM`] in X and Y.
pub fn pasted_instances(copied: &[AssemblyInstance], anchor: Option<DVec3>) -> Vec<AssemblyInstance> {
    if copied.is_empty() {
        return Vec::new();
    }
    let centroid = copied.iter().map(|i| DVec3::from_array(i.translation_mm)).sum::<DVec3>() / copied.len() as f64;
    let shift = anchor.map_or(DVec3::new(PASTE_OFFSET_MM, PASTE_OFFSET_MM, 0.0), |a| a - centroid);
    copied
        .iter()
        .map(|inst| {
            let mut inst = inst.clone();
            inst.instance_id = 0;
            inst.translation_mm = (DVec3::from_array(inst.translation_mm) + shift).to_array();
            inst
        })
        .collect()
}

pub fn handle_shortcut(
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
    modifiers: ModifiersState,
    code: KeyCode,
    view: crate::view_fit::ViewportRegion,
    cursor: Option<ViewportCursor>,
) {
    // 0. View only: view / selection keys only. M then E still toggles Measure (M
    // only records the time); every edit key is refused before anything is built.
    if ui_state.is_read_only() {
        let m_recent = ui_state.last_m_press_instant.is_some_and(|t| t.elapsed().as_millis() < 900);
        match code {
            KeyCode::KeyM if !modifiers.control_key() => {
                ui_state.last_m_press_instant = Some(web_time::Instant::now());
                return;
            }
            KeyCode::KeyE if m_recent => {
                ui_state.measure_open = !ui_state.measure_open;
                ui_state.last_m_press_instant = None;
                return;
            }
            KeyCode::KeyF | KeyCode::KeyN | KeyCode::Escape | KeyCode::Space | KeyCode::Backquote => {}
            KeyCode::Digit7 if modifiers.shift_key() => {}
            KeyCode::KeyC if modifiers.control_key() => {}
            _ => {
                ui_state.status_banner = "View only: editing is disabled".to_string();
                return;
            }
        }
    }

    // 1. Inside Active Sketch
    if ui_state.active_sketch.is_some() {
        match code {
            KeyCode::KeyZ if modifiers.control_key() && modifiers.shift_key() => {
                if let Some(session) = &mut ui_state.active_sketch && session.redo() {
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyY if modifiers.control_key() => {
                if let Some(session) = &mut ui_state.active_sketch && session.redo() {
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyZ if modifiers.control_key() => {
                if let Some(session) = &mut ui_state.active_sketch && session.undo() {
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::Enter | KeyCode::NumpadEnter => {
                ui_state.commit_active_sketch(rpc);
            }
            KeyCode::Escape => {
                cancel_or_escape(ui_state, rpc);
            }
            // Clears the selection (sketch entities, planes, faces) and keeps the tool.
            KeyCode::Space => {
                ui_state.clear_all_selection();
                ui_state.sketch_selected_constraints.clear();
                if let Some(session) = &mut ui_state.active_sketch {
                    session.selected_curves.clear();
                    session.selected_points.clear();
                    session.selected_constraints.clear();
                }
            }
            KeyCode::Delete | KeyCode::Backspace => {
                if let Some(session) = &mut ui_state.active_sketch {
                    for &idx in &ui_state.sketch_selected_constraints {
                        if !session.selected_constraints.contains(&idx) {
                            session.selected_constraints.push(idx);
                        }
                    }
                    ui_state.sketch_selected_constraints.clear();
                    if session.delete_selected_or_hovered() {
                        session.refresh_loops();
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                }
            }
            KeyCode::KeyQ => {
                if let Some(session) = &mut ui_state.active_sketch {
                    session.toggle_construction_key();
                    ui_state.sketch_construction_mode = session.construction_mode;
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyP => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Point); }
            }
            KeyCode::KeyO => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Offset); }
            }
            KeyCode::KeyB => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Spline); }
            }
            KeyCode::KeyL => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Line); }
            }
            KeyCode::KeyR => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Rectangle); }
            }
            KeyCode::KeyC => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::Circle); }
            }
            KeyCode::KeyA => {
                // A again: the next kind of arc.
                if let Some(sk) = &mut ui_state.active_sketch {
                    sk.set_tool(match sk.tool {
                        SketchTool::Arc => SketchTool::CenterPointArc,
                        SketchTool::CenterPointArc => SketchTool::TangentArc,
                        _ => SketchTool::Arc,
                    });
                }
            }
            KeyCode::KeyD => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::SmartDimension); }
            }
            KeyCode::KeyU => {
                if let Some(sk) = &mut ui_state.active_sketch { sk.set_tool(SketchTool::UseProject); }
            }
            KeyCode::KeyM => {
                ui_state.last_m_press_instant = Some(web_time::Instant::now());
                if let Some(sk) = &mut ui_state.active_sketch {
                    match sk.apply_mirror() {
                        Ok(msg) => ui_state.status_banner = msg.into(),
                        Err(e) => ui_state.status_banner = format!("Mirror: {e}"),
                    }
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyS => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    match sk.apply_symmetric_cmd() {
                        Ok(msg) => ui_state.status_banner = msg,
                        Err(e) => ui_state.status_banner = format!("Symmetric: {e}"),
                    }
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyI => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_coincident();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyT => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_tangent();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyE => {
                if ui_state.last_m_press_instant.is_some_and(|t| t.elapsed().as_millis() < 900) {
                    ui_state.measure_open = !ui_state.measure_open;
                    ui_state.last_m_press_instant = None;
                } else if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_equal();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyH => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_horizontal();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyV => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_vertical();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyF if modifiers.shift_key() => {
                if let Some(sk) = &mut ui_state.active_sketch {
                    let _ = sk.apply_fix();
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
            }
            KeyCode::KeyF => {
                crate::view_fit::fit_view(ui_state, camera, view);
            }
            KeyCode::KeyN => {
                ui_state.view_normal_to_active_or_selected(camera, view);
            }
            // List of everything under the cursor.
            KeyCode::Backquote => {
                if let Some(c) = cursor {
                    crate::hover_list::open(ui_state, camera, c);
                }
            }
            _ => {}
        }
        return;
    }

    // 2. Outside Active Sketch
    match code {
        KeyCode::KeyZ if modifiers.control_key() && modifiers.shift_key() => {
            crate::assembly_drag::abandon_settle(ui_state);
            rpc.send(ClientRequest::Redo);
        }
        KeyCode::KeyY if modifiers.control_key() => {
            crate::assembly_drag::abandon_settle(ui_state);
            rpc.send(ClientRequest::Redo);
        }
        KeyCode::KeyZ if modifiers.control_key() => {
            crate::assembly_drag::abandon_settle(ui_state);
            rpc.send(ClientRequest::Undo);
            ui_state.status_banner = "Undone".into();
        }
        // Copy/paste duplicates assembly instances only; Part Studios have no part duplication.
        KeyCode::KeyC if modifiers.control_key() => {
            if ui_state.snapshot.is_assembly {
                let mut copied = Vec::new();
                for &id in &ui_state.selected_instance_ids {
                    if let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == id) {
                        copied.push(inst.clone());
                    }
                }
                if copied.is_empty() && let Some(id) = ui_state.selected_instance_id
                    && let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == id) {
                        copied.push(inst.clone());
                    }
                ui_state.copied_instances = copied;
            }
        }
        KeyCode::KeyV | KeyCode::KeyD if modifiers.control_key() => {
            if ui_state.snapshot.is_assembly {
                // The pasted group lands on the point under the cursor.
                let anchor = cursor.map(|c| paste_anchor(ui_state, camera, c));
                let new_instances = pasted_instances(&ui_state.copied_instances, anchor);
                if !new_instances.is_empty() {
                    rpc.send(ClientRequest::UpsertAssemblyInstances {
                        instances: new_instances,
                        fixed_instance_id: None,
                    });
                }
            }
        }
        KeyCode::KeyS if !modifiers.control_key() && !ui_state.snapshot.is_assembly => {
            ui_state.start_new_sketch_on_selection(camera);
        }
        KeyCode::KeyE => {
            let m_recent = ui_state.last_m_press_instant.is_some_and(|t| t.elapsed().as_millis() < 900);
            if m_recent {
                ui_state.mirror_dialog = None;
                ui_state.assembly_mate_dialog = None;
                ui_state.measure_open = !ui_state.measure_open;
                ui_state.last_m_press_instant = None;
            } else if !ui_state.snapshot.is_assembly {
                ui_state.open_extrude_dialog(rpc);
            }
        }
        KeyCode::KeyM if !modifiers.control_key() => {
            ui_state.last_m_press_instant = Some(web_time::Instant::now());
            if ui_state.snapshot.is_assembly {
                ui_state.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
            } else if ui_state.active_sketch.is_none() {
                ui_state.open_mirror_dialog();
            }
        }
        KeyCode::KeyP if !ui_state.snapshot.is_assembly => {
            ui_state.open_plane_dialog();
        }
        KeyCode::KeyV if !ui_state.snapshot.is_assembly => {
            ui_state.open_revolve_dialog(rpc);
        }
        KeyCode::KeyN => {
            ui_state.view_normal_to_active_or_selected(camera, view);
        }
        KeyCode::KeyF => {
            crate::view_fit::fit_view(ui_state, camera, view);
        }
        KeyCode::Digit7 if modifiers.shift_key() => {
            camera.set_isometric();
            crate::view_fit::fit_view(ui_state, camera, view);
        }
        KeyCode::Escape => {
            cancel_or_escape(ui_state, rpc);
        }
        KeyCode::Space if ui_state.active_sketch.is_none() => {
            cancel_or_escape(ui_state, rpc);
        }
        KeyCode::Delete | KeyCode::Backspace => {
            delete_selection(ui_state, rpc);
        }
        // List of everything under the cursor.
        KeyCode::Backquote => {
            if let Some(c) = cursor {
                crate::hover_list::open(ui_state, camera, c);
            }
        }
        _ => {}
    }
}

/// The ONE request that deletes the whole current selection (one server undo step):
/// selected instances (directly or through selected faces / edges), mates, features (incl. a
/// selected custom plane), folders and mate references of the active tab. Unknown ids are
/// dropped. `None` if nothing deletable is selected. Part Studio parts are not deletable
/// (they are produced by features).
pub fn delete_selection_request(ui_state: &ClientUiState) -> Option<ClientRequest> {
    let snap = &ui_state.snapshot;
    let mut instance_ids = Vec::new();
    let mut mate_ids = Vec::new();
    let mut feature_ids = Vec::new();
    if snap.is_assembly {
        instance_ids = ui_state.selected_instance_set();
        instance_ids.retain(|id| snap.assembly_instances.iter().any(|i| i.instance_id == *id));
        mate_ids = ui_state.selected_mate_ids.clone();
        mate_ids.retain(|id| snap.assembly_mates.iter().any(|m| m.id == *id));
    } else {
        feature_ids = ui_state.selected_feature_ids.iter().copied().chain(ui_state.selected_custom_plane).collect();
        feature_ids.retain(|id| snap.features.iter().any(|f| f.id() == *id));
    }
    let mut folder_ids = ui_state.selected_folder_ids.clone();
    folder_ids.retain(|id| snap.folders.iter().any(|f| f.id == *id));
    let mut connector_ids = ui_state.selected_connector_ids.clone();
    connector_ids.retain(|id| snap.mate_references.iter().any(|c| c.id == *id));
    for v in [&mut instance_ids, &mut mate_ids, &mut feature_ids, &mut folder_ids, &mut connector_ids] {
        crate::selection::dedup_in_order(v);
    }
    let n = instance_ids.len() + mate_ids.len() + feature_ids.len() + folder_ids.len() + connector_ids.len();
    (n > 0).then_some(ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, folder_ids, connector_ids })
}

/// The line along the hovered straight edge, or through the middle of round face `face_id`.
fn axis_under_cursor(ui_state: &ClientUiState, face_id: Option<u32>) -> Option<RevolveAxis> {
    let line = |o: DVec3, d: DVec3| Some(RevolveAxis::Custom { origin_mm: o.to_array(), dir: d.try_normalize()?.to_array() });
    if let Some(e) = ui_state.hovered_edge {
        let mesh = &ui_state.snapshot.parts.iter().find(|p| p.part_id == e.part_id)?.mesh;
        let pts = &mesh.edges.iter().find(|x| x.edge_id == e.edge_id)?.points_mm;
        let at = |p: &[f32; 3]| DVec3::from_array(p.map(f64::from));
        let (a, b) = (at(pts.first()?), at(pts.last()?));
        let straight = pts.iter().all(|p| (at(p) - a).cross((b - a).normalize_or_zero()).length() < 1e-3);
        return if straight { line(a, b - a) } else { None };
    }
    let faces = ui_state.snapshot.parts.iter().flat_map(|p| &p.mesh.faces);
    match faces.filter(|f| Some(f.face_id) == face_id).map(|f| f.kind).next()? {
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } => line(axis_origin, axis_dir),
        FaceSurfaceKind::Plane { origin, normal } => line(origin, normal),
        _ => None,
    }
}

/// The point of a visible sketch under the cursor.
fn sketch_point_at(snap: &inventia_protocol::DocumentSnapshot, camera: &OrbitCamera, cursor_px: Vec2, vp_size: Vec2) -> Option<(FeatureId, usize)> {
    let mut best: Option<(f32, FeatureId, usize)> = None;
    for f in &snap.features {
        let FeatureNode::Sketch(s) = f else { continue };
        if !s.visible {
            continue;
        }
        let frame = s.plane.frame();
        for (i, p) in s.points.iter().enumerate() {
            let w = frame.to_world(*p);
            let Some(px) = camera.world_to_screen([w.x as f32, w.y as f32, w.z as f32], vp_size) else { continue };
            let d = px.distance(cursor_px);
            if d < 9.0 && best.is_none_or(|b| d < b.0) {
                best = Some((d, s.id, i));
            }
        }
    }
    best.map(|b| (b.1, b.2))
}

/// Delete key / menu (viewport or tree): deletes EVERY selected item as one undo step. No
/// confirmation (CAD convention: undo exists).
pub fn delete_selection(ui_state: &mut ClientUiState, rpc: &RpcClientHandle) -> usize {
    if ui_state.is_read_only() {
        ui_state.status_banner = "Read-only document: nothing deleted".to_string();
        return 0;
    }
    if ui_state.assembly_drag.is_dragging() {
        return 0;
    }
    let Some(req) = delete_selection_request(ui_state) else {
        if !ui_state.snapshot.is_assembly && (!ui_state.selected_part_ids.is_empty() || ui_state.selected_part_id.is_some()) {
            ui_state.status_banner =
                "Parts are produced by features - delete or edit the feature that creates it".to_string();
        } else if !ui_state.selected_datums.is_empty() {
            ui_state.status_banner = "Default planes, axes and origin cannot be deleted - use Hide".to_string();
        }
        return 0;
    };
    let n = match &req {
        ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, folder_ids, connector_ids } => {
            instance_ids.len() + mate_ids.len() + feature_ids.len() + folder_ids.len() + connector_ids.len()
        }
        _ => 0,
    };
    // The node deletes what was built on a deleted sketch: say so.
    let also: Vec<String> = match &req {
        ClientRequest::DeleteItems { feature_ids, .. } => ui_state
            .snapshot
            .features
            .iter()
            .filter(|f| !feature_ids.contains(&f.id()) && f.used_sketches().iter().any(|s| feature_ids.contains(s)))
            .map(|f| f.name().to_string())
            .collect(),
        _ => Vec::new(),
    };
    rpc.send(req);
    ui_state.selected_instance_id = None;
    ui_state.selected_instance_ids.clear();
    ui_state.selected_mate_ids.clear();
    ui_state.selected_feature_ids.clear();
    ui_state.selected_folder_ids.clear();
    ui_state.selected_connector_ids.clear();
    ui_state.selected_custom_plane = None;
    ui_state.selected_faces.clear();
    ui_state.selected_edges.clear();
    ui_state.selected_vertices_mm.clear();
    ui_state.selected_regions.clear();
    ui_state.selected_sketch_curves_3d.clear();
    ui_state.hovered_region = None;
    ui_state.hovered_vertex_mm = None;
    ui_state.hovered_sketch_curve_3d = None;
    ui_state.measure_items.clear();
    ui_state.measure_line_mm = None;
    ui_state.status_banner = match (n, also.len()) {
        (1, 0) => "Deleted 1 item".to_string(),
        (_, 0) => format!("Deleted {n} items"),
        _ => {
            let text = format!("Also deleted, because it was built on that sketch: {}, and what only worked on its parts. Ctrl+Z brings everything back.", also.join(", "));
            ui_state.cloud.toast(crate::collab::state::ToastKind::Info, text.clone());
            text
        }
    };
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
    n
}

pub fn cancel_or_escape(ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    if let Some(session) = &mut ui_state.active_sketch {
        if session.editing_dimension_id.is_some() {
            session.editing_dimension_id = None;
            session.editing_dim_buffers.clear();
        } else {
            session.cancel_or_escape();
        }
        ui_state.sketch_changing_plane = false;
        session.changing_plane = false;
        ui_state.sketch_selected_constraints.clear();
        ui_state.clear_all_selection();
        ui_state.status_banner = "Sketch mode active".to_string();
        ui_state.exit_isolate_mode(rpc);
        ui_state.overlay_dirty = true;
    } else {
        // Esc during an assembly drag snaps the group back (nothing is committed).
        crate::assembly_drag::cancel_drag(ui_state, rpc);
        ui_state.exit_isolate_mode(rpc);
        ui_state.close_all_dialogs(rpc);
        ui_state.clear_datum_selection();
        ui_state.selected_custom_plane = None;
        ui_state.selected_faces.clear();
        ui_state.selected_faces.clear();
        ui_state.selected_edges.clear();
        ui_state.selected_vertices_mm.clear();
        ui_state.selected_regions.clear();
        ui_state.selected_part_id = None;
        ui_state.selected_part_ids.clear();
        ui_state.selected_instance_id = None;
        ui_state.selected_instance_ids.clear();
        ui_state.selected_sketch_curves_3d.clear();
        ui_state.selected_feature_ids.clear();
        ui_state.selected_mate_ids.clear();
        ui_state.selected_connector_ids.clear();
        ui_state.selected_folder_ids.clear();
        ui_state.box_select = None;
        // The first Esc drops the picks, the next one closes the tool.
        ui_state.measure_open &= !ui_state.measure_items.is_empty();
        ui_state.measure_items.clear();
        ui_state.measure_line_mm = None;
        ui_state.hovered_mate_reference = None;
        ui_state.pending_mate_pick = None;
        ui_state.candidate_mate_points.clear();
        ui_state.locked_mate_face = None;
        ui_state.dragging_section_arrow = None;
        ui_state.selecting_sketch_plane = false;
        ui_state.status_banner = "Ready".to_string();
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembly_drag::tests::inst;

    fn mate(id: u64, a: u64, b: u64) -> inventia_math::AssemblyMateSpec {
        let f = inventia_math::MateFrame::new([0.0; 3], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        inventia_math::AssemblyMateSpec {
            id,
            name: format!("M{id}"),
            kind: inventia_math::AssemblyMateKind::Fastened,
            instance_a: a,
            connector_a: f,
            instance_b: b,
            connector_b: f,
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        }
    }

    #[test]
    fn delete_is_one_request_for_the_whole_selection() {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        let (a, b) = ((1u64 << 32) | 5, (2u64 << 32) | 5);
        ui.snapshot.assembly_instances = vec![inst(a, [0.0; 3], [0.0; 3]), inst(b, [0.0; 3], [0.0; 3]), inst(3, [0.0; 3], [0.0; 3])];
        ui.snapshot.assembly_mates = vec![mate(10, a, b)];
        // Instance 3 directly, instance `a` through a selected face; mate 99 is unknown.
        ui.selected_instance_ids = vec![3];
        ui.selected_faces = vec![crate::selection::FaceKey::instance(a, 7)];
        ui.selected_mate_ids = vec![10, 99];
        let Some(ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, .. }) = delete_selection_request(&ui) else {
            panic!("expected DeleteItems")
        };
        assert_eq!(instance_ids, vec![3, a], "b shares a's low bits but is not selected");
        assert_eq!(mate_ids, vec![10]);
        assert!(feature_ids.is_empty());
        ui.selected_instance_ids.clear();
        ui.selected_faces.clear();
        ui.selected_mate_ids.clear();
        assert!(delete_selection_request(&ui).is_none());
    }

    fn two_plates() -> (ClientUiState, u64, u64) {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry {
            tab_id: 1,
            tab_name: "P".into(),
            part: crate::measure::tests::plate_part(),
            instance_id: None,
        }];
        let (a, b) = ((1u64 << 32) | 5, (2u64 << 32) | 5);
        ui.snapshot.assembly_instances = vec![inst(a, [0.0; 3], [0.0; 3]), inst(b, [0.0, 0.0, 25.0], [180.0, 0.0, 0.0])];
        (ui, a, b)
    }

    /// Bug B: plain clicks replace (highlight == drag set); Ctrl clicks add (both drag).
    #[test]
    fn click_semantics_match_highlight_and_drag_set() {
        use crate::selection::{ClickMode, ClickTarget, FaceKey};
        let (mut ui, a, b) = two_plates();
        ui.apply_assembly_click(ClickTarget::Instance(a), ClickMode::Replace);
        ui.apply_assembly_click(ClickTarget::Face(FaceKey::instance(a, 7)), ClickMode::Replace);
        ui.apply_assembly_click(ClickTarget::Face(FaceKey::instance(b, 7)), ClickMode::Replace);
        assert_eq!(ui.selected_faces, vec![FaceKey::instance(b, 7)], "plain click replaces");
        assert_eq!(ui.selected_instance_set(), vec![b]);
        let g: Vec<u64> = drag_group_start(&ui, b).iter().map(|p| p.id).collect();
        assert_eq!(g, vec![b], "drag set == highlighted set");

        ui.apply_assembly_click(ClickTarget::Face(FaceKey::instance(a, 7)), ClickMode::Toggle);
        let g: Vec<u64> = drag_group_start(&ui, b).iter().map(|p| p.id).collect();
        assert_eq!(g, vec![b, a], "Ctrl adds: both faces highlight and both instances drag");
        assert!(ui.click_target_selected(ClickTarget::Instance(a)));
        // Dragging something outside the selection moves only it.
        ui.snapshot.assembly_instances.push(inst(9, [0.0; 3], [0.0; 3]));
        let g: Vec<u64> = drag_group_start(&ui, 9).iter().map(|p| p.id).collect();
        assert_eq!(g, vec![9]);
    }

    /// Bug I: the section plane of an assembly face uses the instance transform.
    #[test]
    fn section_plane_uses_the_face_owner_transform() {
        let (ui, a, b) = two_plates();
        let eye = DVec3::new(0.0, 0.0, 100.0);
        let (na, oa, _) = section_plane_for_face(&ui, crate::selection::FaceKey::instance(a, 7), eye).expect("a");
        let (nb, ob, _) = section_plane_for_face(&ui, crate::selection::FaceKey::instance(b, 7), eye).expect("b");
        assert!((na - DVec3::Z).length() < 1e-9 && oa.abs() < 1e-9);
        assert!((nb + DVec3::Z).length() < 1e-9, "flipped instance: {nb:?}");
        assert!((ob + 25.0).abs() < 1e-9, "plane z = 25 along -Z: {ob}");
    }

    #[test]
    fn stale_selection_is_pruned_after_a_snapshot() {
        use crate::selection::{ClickMode, ClickTarget, FaceKey};
        let (mut ui, a, b) = two_plates();
        ui.apply_assembly_click(ClickTarget::Face(FaceKey::instance(a, 7)), ClickMode::Replace);
        ui.apply_assembly_click(ClickTarget::Instance(b), ClickMode::Toggle);
        ui.hovered_instance_id = Some(a);
        ui.hovered_face_id = Some(7);
        crate::measure::push_measure_item(&mut ui, crate::measure::face_entity(FaceKey::instance(a, 7)));
        ui.snapshot.assembly_instances.retain(|i| i.instance_id != a);
        ui.prune_stale_selection();
        assert!(ui.selected_faces.is_empty() && ui.measure_items.is_empty());
        assert_eq!(ui.selected_instance_set(), vec![b]);
        assert_eq!(ui.hovered_instance_id, None);
        assert_eq!(ui.hovered_face_id, None);
        assert_ne!(ui.selected_instance_id, Some(a));
    }

    #[test]
    fn drag_group_contains_selection_and_skips_grounded() {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        let mut grounded = inst(3, [0.0; 3], [0.0; 3]);
        grounded.grounded = true;
        ui.snapshot.assembly_instances = vec![inst(1, [1.0, 0.0, 0.0], [0.0; 3]), inst(2, [2.0, 0.0, 0.0], [0.0; 3]), grounded];
        ui.selected_instance_ids = vec![1, 2, 3];
        let g: Vec<u64> = drag_group_start(&ui, 2).iter().map(|p| p.id).collect();
        assert_eq!(g, vec![2, 1], "primary first, grounded excluded");
        // Dragging an instance outside the selection moves only that instance.
        ui.selected_instance_ids = vec![1];
        let g: Vec<u64> = drag_group_start(&ui, 2).iter().map(|p| p.id).collect();
        assert_eq!(g, vec![2]);
    }

    #[test]
    fn sketch_metrics_are_pixel_exact_when_zoomed_in() {
        let vp = Vec2::new(1000.0, 800.0);
        let cam = OrbitCamera { distance_mm: 20.0, ..Default::default() };
        let m = sketch_view_metrics(&cam, vp, cam.target.as_dvec3());
        // 20 mm away: 18 px is well under the old 0.75 mm floor.
        assert!(m.px(18.0) < 0.75, "{}", m.px(18.0));
        let mut persp = cam.clone();
        persp.orthographic = false;
        let near = sketch_view_metrics(&persp, vp, persp.target.as_dvec3());
        assert!((near.mm_per_px - m.mm_per_px).abs() / m.mm_per_px < 1e-3, "perspective at target depth == ortho scale");
    }

    // ------------------------------------------------------------------------------------
    // Part Studio viewport clicks
    // ------------------------------------------------------------------------------------

    const VP: Vec2 = Vec2::new(1000.0, 800.0);

    /// Part Studio with the 10 x 10 plate (part 1, face 7 at z = 0, edge 3) and a camera looking
    /// at its centre.
    fn plate_studio() -> (ClientUiState, OrbitCamera) {
        let mut ui = ClientUiState::default();
        ui.snapshot.parts = vec![crate::measure::tests::plate_part()];
        let cam = OrbitCamera { target: Vec3::new(5.0, 5.0, 0.0), distance_mm: 60.0, ..Default::default() };
        (ui, cam)
    }

    fn screen_of(cam: &OrbitCamera, p: [f32; 3]) -> Vec2 {
        cam.world_to_screen(p, VP).expect("point in front of the camera")
    }

    fn no_hover(ui: &mut ClientUiState) {
        ui.hovered_vertex_mm = None;
        ui.hovered_edge = None;
        ui.hovered_face_id = None;
        ui.hovered_face_part_id = None;
        ui.hovered_region = None;
        ui.hovered_datum = None;
        ui.hovered_custom_plane = None;
        ui.hovered_sketch_curve_3d = None;
    }

    fn click(ui: &mut ClientUiState, cam: &mut OrbitCamera, rpc: &RpcClientHandle, px: Vec2) {
        handle_viewport_left_down(ui, rpc, cam, px, VP, 1.0);
        handle_viewport_left_up(ui, rpc, 1.0);
    }

    fn click_world(ui: &mut ClientUiState, cam: &mut OrbitCamera, rpc: &RpcClientHandle, p: [f32; 3]) {
        let px = screen_of(cam, p);
        click(ui, cam, rpc, px);
    }

    /// Plain clicks on a point, an edge, another point and a face all stay selected;
    /// an empty-space click clears them all.
    #[test]
    fn part_studio_plain_clicks_accumulate_points_edges_and_faces() {
        use crate::selection::{EdgeKey, FaceKey};
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        let far = Vec2::new(5.0, 5.0);

        no_hover(&mut ui);
        ui.hovered_vertex_mm = Some([0.0, 0.0, 0.0]);
        click_world(&mut ui, &mut cam, &rpc, [0.0, 0.0, 0.0]);
        no_hover(&mut ui);
        ui.hovered_edge = Some(EdgeRef { part_id: 1, edge_id: 3, local_edge_index: 0, midpoint_mm: [5.0, 0.0, 0.0], pin: Default::default() });
        click_world(&mut ui, &mut cam, &rpc, [5.0, 0.0, 0.0]);
        no_hover(&mut ui);
        ui.hovered_vertex_mm = Some([10.0, 0.0, 0.0]);
        click_world(&mut ui, &mut cam, &rpc, [10.0, 0.0, 0.0]);
        no_hover(&mut ui);
        ui.hovered_face_id = Some(7);
        ui.hovered_face_part_id = Some(1);
        click_world(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);

        assert_eq!(ui.selected_vertices_mm, vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0]]);
        assert_eq!(ui.selected_edges, vec![EdgeKey::part(1, 3)]);
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 7)]);
        assert_eq!(ui.selected_part_ids, vec![1]);

        no_hover(&mut ui);
        click(&mut ui, &mut cam, &rpc, far);
        assert!(ui.selected_vertices_mm.is_empty() && ui.selected_edges.is_empty() && ui.selected_faces.is_empty());
        assert!(ui.selected_part_ids.is_empty());
    }

    /// While creating a Part Studio mate reference, a face click locks `(part, frame)` and
    /// is not a normal face selection, even with the measure tool open.
    #[test]
    fn mate_reference_creation_click_locks_the_picked_frame() {
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        ui.creating_mate_reference_part_studio = true;
        ui.measure_open = true;
        no_hover(&mut ui);
        ui.hovered_face_id = Some(7);
        ui.hovered_face_part_id = Some(1);
        click_world(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        let Some((part_id, frame)) = ui.new_mc_locked else { panic!("frame not locked") };
        assert_eq!(part_id, 1);
        assert_eq!(ui.new_mc_part_id, Some(1));
        assert!((DVec3::from_array(frame.origin_local_mm).z).abs() < 1e-6, "on the plate face: {frame:?}");
        assert!(ui.selected_faces.is_empty() && ui.selected_edges.is_empty() && ui.measure_items.is_empty());
    }

    /// The origin is a pick target of the mate reference tool, planes are not: they are neither
    /// hovered nor taken by a click, and the picked reference is fixed in the part's coordinates.
    #[test]
    fn mate_reference_tool_takes_the_origin_and_ignores_planes() {
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        let on_plane = (0..40)
            .flat_map(|x| (0..40).map(move |y| Vec2::new(x as f32 * VP.x / 40.0, y as f32 * VP.y / 40.0)))
            .find(|&p| {
                update_hover_and_sketch_cursor(&mut ui, &cam, p, VP);
                ui.hovered_datum.is_some()
            })
            .expect("a plane is hovered without the tool");
        ui.creating_mate_reference_part_studio = true;
        update_hover_and_sketch_cursor(&mut ui, &cam, on_plane, VP);
        assert_eq!((ui.hovered_datum, ui.hovered_custom_plane), (None, None));

        let origin = screen_of(&cam, [0.0; 3]);
        update_hover_and_sketch_cursor(&mut ui, &cam, origin, VP);
        assert_eq!(ui.hovered_mate_reference, Some((0, inventia_math::MateFrame::default())));
        click(&mut ui, &mut cam, &rpc, origin);
        assert!(ui.new_mc_on_origin);
        let Some(ClientRequest::UpsertMateReference { connector }) = crate::inspector_panels::new_mate_reference_request(&ui) else {
            panic!("a request")
        };
        assert_eq!((connector.id, connector.part_id, connector.frame), (0, 1, inventia_math::MateFrame::default()));
        assert_eq!(connector.anchor.expect("anchored").kind, inventia_math::assembly_solver::MateAnchorKind::PartFrame);
    }

    /// A reference is selected by a click on its marker and edited in place: same id, and only
    /// the edited values change.
    #[test]
    fn a_mate_reference_is_selected_in_the_viewport_and_edited_in_place() {
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        let mut mc = inventia_protocol::MateReferenceDef::new(77, "Pin".into(), 1, inventia_math::MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]));
        mc.offset_mm = [0.0, 0.0, 2.0];
        ui.snapshot.mate_references = vec![mc.clone()];
        let at = screen_of(&cam, [5.0, 5.0, 2.0]);
        click(&mut ui, &mut cam, &rpc, at);
        assert_eq!(ui.selected_connector_ids, vec![77]);

        ui.open_edit_mate_reference(&mc);
        ui.new_mc_offset_mm[2] = 3.5;
        ui.new_mc_name = "Dowel".into();
        let mut h = crate::test_ui::UiHarness::new();
        let mut draw = |ctx: &egui::Context| crate::inspector_panels::draw_part_studio_mate_reference_dialog(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        assert!(h.has_text("Edit Mate Reference"));
        h.click_text("Save", &mut draw);
        let (sent, _) = rpc.take_queued();
        let want = inventia_protocol::MateReferenceDef { name: "Dowel".into(), offset_mm: [0.0, 0.0, 3.5], ..mc };
        assert!(sent.iter().any(|r| matches!(r, ClientRequest::UpsertMateReference { connector } if *connector == want)), "{sent:?}");
        assert!(!ui.creating_mate_reference_part_studio && ui.new_mc_editing.is_none(), "dialog closed");
    }

    /// With the dialog's parent-part box focused, a click on a part sets the parent and
    /// locks no frame; the next click (box no longer focused) locks the frame as usual.
    #[test]
    fn focused_parent_box_takes_the_clicked_part_without_locking_a_frame() {
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        ui.creating_mate_reference_part_studio = true;
        let mut h = crate::test_ui::UiHarness::new();
        h.settle(|ctx| crate::inspector_panels::draw_part_studio_mate_reference_dialog(ctx, &mut ui, &rpc));
        h.click_text("Parent part", |ctx| crate::inspector_panels::draw_part_studio_mate_reference_dialog(ctx, &mut ui, &rpc));
        assert!(ui.new_mc_picking_parent, "clicking the box focuses it");
        ui.new_mc_part_id = None;
        no_hover(&mut ui);
        ui.hovered_face_id = Some(7);
        ui.hovered_face_part_id = Some(1);
        click_world(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert_eq!(ui.new_mc_part_id, Some(1), "the clicked part is the parent");
        assert!(ui.new_mc_locked.is_none(), "no frame is locked by the parent pick");
        assert!(!ui.new_mc_picking_parent, "focus leaves the box after the pick");
        click_world(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert!(ui.new_mc_locked.is_some_and(|(p, _)| p == 1), "the next click locks the frame");
    }

    /// With a Merge Scope box focused (extrude, revolve, sweep), a click on a body in the
    /// viewport toggles that part in the dialog's `target_parts` and refreshes the live preview.
    #[test]
    fn merge_scope_box_takes_body_clicks_from_the_viewport() {
        let (mut ui, mut cam) = plate_studio();
        let rpc = RpcClientHandle::detached_for_test();
        let on_body = [5.0, 5.0, 0.0];

        ui.open_extrude_dialog(&rpc);
        ui.extrude_dialog.as_mut().unwrap().picking_merge_scope = true;
        let _ = rpc.take_queued();
        no_hover(&mut ui);
        click_world(&mut ui, &mut cam, &rpc, on_body);
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().target_parts, vec![1]);
        let (_, preview) = rpc.take_queued();
        assert!(matches!(preview, Some(Some(FeatureNode::Extrude(ref e))) if e.target_parts == vec![1] && !e.merge_all), "{preview:?}");
        assert!(ui.selected_faces.is_empty(), "the body pick is not a face selection");
        click_world(&mut ui, &mut cam, &rpc, on_body);
        assert!(ui.extrude_dialog.as_ref().unwrap().target_parts.is_empty(), "second click removes it");
        assert!(matches!(rpc.take_queued().1, Some(Some(FeatureNode::Extrude(ref e))) if e.target_parts.is_empty()));
        ui.close_all_dialogs(&rpc);

        ui.open_revolve_dialog(&rpc);
        ui.revolve_dialog.as_mut().unwrap().picking_merge_scope = true;
        let _ = rpc.take_queued();
        click_world(&mut ui, &mut cam, &rpc, on_body);
        assert_eq!(ui.revolve_dialog.as_ref().unwrap().target_parts, vec![1]);
        assert!(matches!(rpc.take_queued().1, Some(Some(FeatureNode::Revolve(ref r))) if r.target_parts == vec![1]));
        ui.close_all_dialogs(&rpc);

        ui.editing_sweep = Some(crate::ui_state::SweepDialogState { picking_slot: 2, ..Default::default() });
        let _ = rpc.take_queued();
        click_world(&mut ui, &mut cam, &rpc, on_body);
        assert_eq!(ui.editing_sweep.as_ref().unwrap().target_parts, vec![1]);
        assert!(matches!(rpc.take_queued().1, Some(Some(FeatureNode::Sweep(ref sw))) if sw.target_parts == vec![1]));
    }

    /// With Use/Project, clicking ON a 3D part edge (z = 20 mm, seen through a tilted
    /// perspective camera) projects that edge at its true (u, v) on the Top sketch, although the
    /// cursor ray meets the sketch plane far away from the projection.
    #[test]
    fn use_project_projects_the_3d_edge_under_the_cursor() {
        use crate::sketch_session::ActiveSketchSession;
        use inventia_math::DVec2;
        use inventia_protocol::ExternalRefSource;
        let mut ui = ClientUiState::default();
        let mesh = inventia_protocol::BRepSceneMesh {
            edges: vec![inventia_protocol::EdgePolyline {
                edge_id: 41,
                part_id: 1,
                local_edge_index: 0,
                points_mm: vec![[0.0, 40.0, 20.0], [40.0, 40.0, 20.0]],
            }],
            ..Default::default()
        };
        let mut part = crate::measure::tests::plate_part();
        part.mesh = mesh.into();
        ui.snapshot.parts = vec![part];

        let top = PlaneFrame3::from_datum(DatumPlane::Top);
        let mut session = ActiveSketchSession::new(SketchData::new(9, "S".into(), SketchPlaneRef::Datum(DatumPlane::Top)));
        session.set_refs(ProjectedSketchRefs::from_snapshot(9, top, &ui.snapshot, false));
        session.set_tool(SketchTool::UseProject);
        ui.active_sketch = Some(session);

        let mut cam = OrbitCamera {
            target: Vec3::new(20.0, 40.0, 10.0),
            yaw_rad: -std::f32::consts::FRAC_PI_2,
            pitch_rad: 0.6,
            distance_mm: 150.0,
            orthographic: false,
            ..Default::default()
        };
        let px = screen_of(&cam, [20.0, 40.0, 20.0]);
        let (ro, rd) = cam.screen_ray(px, VP);
        let (_, uv_under_cursor) = top.intersect_ray_uv(ro, rd).expect("ray meets Top");
        assert!((uv_under_cursor.y - 40.0).abs() > 15.0, "projection is far from the cursor: {uv_under_cursor:?}");

        let rpc = RpcClientHandle::detached_for_test();
        update_hover_and_sketch_cursor(&mut ui, &cam, px, VP);
        handle_viewport_left_down(&mut ui, &rpc, &mut cam, px, VP, 1.0);
        handle_viewport_left_up(&mut ui, &rpc, 1.0);

        let sk = &ui.active_sketch.as_ref().unwrap().sketch;
        let binding = sk
            .external_bindings
            .iter()
            .find(|b| matches!(b.source, ExternalRefSource::PartEdge { part_id: 1, edge_id: 41, .. }))
            .expect("edge 41 projected");
        let [a, b] = binding.local_pt_indices[..] else { panic!("line reference: {binding:?}") };
        let (pa, pb) = (sk.points[a], sk.points[b]);
        let near = |p: DVec2, q: DVec2| (p - q).length() < 1e-6;
        assert!(
            (near(pa, DVec2::new(0.0, 40.0)) && near(pb, DVec2::new(40.0, 40.0)))
                || (near(pa, DVec2::new(40.0, 40.0)) && near(pb, DVec2::new(0.0, 40.0))),
            "true (u, v): {pa:?} {pb:?}"
        );
    }

    /// While sketching, a plane is picked by its border at any time and anywhere on it when a
    /// constraint waits for it; Shift and A reach the session.
    #[test]
    fn sketch_picks_planes_in_3d_for_constraints() {
        use crate::sketch_session::ActiveSketchSession;
        use inventia_math::DVec2;
        let start = || {
            let mut ui = ClientUiState::default();
            ui.show_datums = true;
            let mut session = ActiveSketchSession::new(SketchData::new(9, "S".into(), SketchPlaneRef::Datum(DatumPlane::Top)));
            session.sketch.points = vec![DVec2::new(12.0, 6.0)];
            session.sketch.user_points = vec![0];
            session.set_refs(ProjectedSketchRefs::from_snapshot(9, PlaneFrame3::from_datum(DatumPlane::Top), &ui.snapshot, true));
            ui.active_sketch = Some(session);
            ui
        };
        let mut cam = OrbitCamera { target: Vec3::ZERO, yaw_rad: 0.3, pitch_rad: 0.5, distance_mm: 400.0, ..Default::default() };
        let rpc = RpcClientHandle::detached_for_test();
        let b = inventia_protocol::datum::DEFAULT_PLANE_BOUNDS_MM;
        let right = PlaneFrame3::from_datum(DatumPlane::Right);
        let on = |u: f64, v: f64| right.to_world(DVec2::new(u, v)).to_array().map(|c| c as f32);
        let click_at = |ui: &mut ClientUiState, cam: &mut OrbitCamera, p: [f32; 3]| {
            let px = screen_of(cam, p);
            update_hover_and_sketch_cursor(ui, cam, px, VP);
            handle_viewport_left_down(ui, &rpc, cam, px, VP, 1.0);
            handle_viewport_left_up(ui, &rpc, 1.0);
        };
        let sources = |ui: &ClientUiState| -> Vec<_> {
            ui.active_sketch.as_ref().unwrap().sketch.external_bindings.iter().map(|b| b.source.clone()).collect()
        };
        let right_source = inventia_protocol::ExternalRefSource::DatumPlane { plane: DatumPlane::Right };
        let middle = on(b[2] * 0.6, b[3] * 0.7);
        let border = on(b[2] * 0.6, b[3]);

        // Nothing waits: the middle of the plane is empty space, its border picks it.
        let mut ui = start();
        click_at(&mut ui, &mut cam, middle);
        assert!(sources(&ui).is_empty(), "{:?}", sources(&ui));
        click_at(&mut ui, &mut cam, border);
        assert_eq!(sources(&ui), vec![right_source.clone()]);
        assert_eq!(ui.active_sketch.as_ref().unwrap().selected_curves.len(), 1);

        // Coincident waits: a click anywhere on the plane puts the point on it.
        let mut ui = start();
        let sk = ui.active_sketch.as_mut().unwrap();
        sk.selected_points = vec![0];
        let _ = sk.apply_coincident();
        click_at(&mut ui, &mut cam, middle);
        assert_eq!(sources(&ui), vec![right_source]);
        assert!(ui.active_sketch.as_ref().unwrap().sketch.points[0].x.abs() < 1e-6);

        // Hidden planes are not picked.
        let mut ui = start();
        ui.show_datums = false;
        click_at(&mut ui, &mut cam, border);
        assert!(sources(&ui).is_empty());
    }

    // ------------------------------------------------------------------------------------
    // Assembly viewport input
    // ------------------------------------------------------------------------------------

    /// Assembly of plates (part 1 of tab 1) at `poses` and a camera looking at `target`.
    fn plate_assembly(poses: &[(u64, [f64; 3])], target: Vec3) -> (ClientUiState, OrbitCamera) {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.active_tab_id = 2;
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry {
            tab_id: 1,
            tab_name: "P".into(),
            part: crate::measure::tests::plate_part(),
            instance_id: None,
        }];
        ui.snapshot.assembly_instances = poses.iter().map(|&(id, t)| inst(id, t, [0.0; 3])).collect();
        let cam = OrbitCamera { target, distance_mm: 120.0, ..Default::default() };
        (ui, cam)
    }

    /// A connector hidden in the assembly cannot be picked; a shown one can.
    #[test]
    fn hidden_assembly_connectors_are_not_picked() {
        let mut ui = crate::connector_tree::tests::assembly_with_connectors();
        let cam = OrbitCamera { target: Vec3::new(0.0, 0.0, 50.0), distance_mm: 200.0, ..Default::default() };
        let at = screen_of(&cam, [0.0, 0.0, 50.0]);
        let picked_at_mc = |ui: &ClientUiState| {
            let (hit, _, _) = pick_assembly_mate_reference(ui, &cam, at, VP, 14.0);
            hit.filter(|(owner, f)| *owner == 1 && (f.origin_local_mm[2] - 50.0).abs() < 1e-3)
        };
        assert!(picked_at_mc(&ui).is_some(), "shown connectors of instance 1 are picked");
        crate::connector_tree::tests::hide_in_assembly(&mut ui, 11);
        crate::connector_tree::tests::hide_in_assembly(&mut ui, 12);
        assert!(picked_at_mc(&ui).is_none(), "hidden connectors are not picked");
    }

    /// In a read-only assembly, dragging an instance moves it (and the instance mated to
    /// it) with the client-local mate solve and sends no drag / pose request; the local poses
    /// survive a server snapshot, and reopening the document shows the stored poses again.
    #[test]
    fn view_only_drag_moves_locally_and_resets_on_reopen() {
        let (mut ui, mut cam) = plate_assembly(&[(5, [0.0; 3]), (6, [30.0, 0.0, 0.0])], Vec3::new(15.0, 5.0, 0.0));
        ui.snapshot.assembly_mates = vec![inventia_math::AssemblyMateSpec {
            id: 9,
            name: "F".into(),
            kind: inventia_math::AssemblyMateKind::Fastened,
            instance_a: 5,
            connector_a: inventia_math::MateFrame::new([30.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 6,
            connector_b: inventia_math::MateFrame::default(),
            ..Default::default()
        }];
        ui.snapshot.read_only = true;
        let stored = ui.snapshot.assembly_instances.clone();
        let rpc = RpcClientHandle::detached_for_test();
        ui.sync_view_only(&rpc);

        let on_plate = screen_of(&cam, [5.0, 5.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, on_plate, VP);
        handle_viewport_left_down(&mut ui, &rpc, &mut cam, on_plate, VP, 1.0);
        assert!(ui.assembly_drag.is_dragging(), "view only can drag");
        handle_viewport_left_drag(&mut ui, &rpc, &cam, on_plate + Vec2::new(40.0, 0.0), VP, 1.0);
        crate::assembly_drag::flush_drag_frame(&mut ui, &rpc);
        handle_viewport_left_up(&mut ui, &rpc, 1.0);
        ui.sync_view_only(&rpc);

        let pose = |ui: &ClientUiState, id: u64| ui.snapshot.assembly_instances.iter().find(|i| i.instance_id == id).unwrap().translation_mm;
        let moved = pose(&ui, 5);
        assert!(moved[0] > 1.0, "dragged along +X: {moved:?}");
        assert!((pose(&ui, 6)[0] - (moved[0] + 30.0)).abs() < 1e-3, "the fastened instance follows (local mate solve)");
        let (sent, preview) = rpc.take_queued();
        assert!(sent.iter().all(|r| !crate::rpc_client::is_mutating_request(r)), "nothing mutating sent: {sent:?}");
        assert!(preview.is_none());
        assert!(rpc.take_diverted().is_empty(), "no drag request was even attempted");

        // A server snapshot with the stored poses: the local drag stays on top.
        ui.snapshot.assembly_instances = stored.clone();
        ui.reapply_local_view();
        assert_eq!(pose(&ui, 5), moved);
        // Reopen: local changes are thrown away.
        ui.on_document_switched();
        ui.snapshot.assembly_instances = stored.clone();
        ui.reapply_local_view();
        assert_eq!(pose(&ui, 5), [0.0; 3]);
        assert_eq!(pose(&ui, 6), [30.0, 0.0, 0.0]);
    }

    /// The skin of a flap is fastened to its hinged frame. Dragged by the skin the flap turns, with
    /// the mates holding in every frame, however the cursor moves; what was shown is what is sent.
    #[test]
    fn dragging_a_part_fastened_to_a_hinged_one_turns_both() {
        use inventia_math::assembly_solver::{AssemblySolveInstance, unsatisfied_mates};
        use inventia_math::{AssemblyMateKind, AssemblyMateSpec, MateFrame};
        let (mut ui, mut cam) = plate_assembly(&[(5, [0.0; 3]), (6, [0.0; 3])], Vec3::new(5.0, 5.0, 0.0));
        let mate = |id, kind, a, b| AssemblyMateSpec { id, name: format!("M{id}"), kind, instance_a: a, connector_a: MateFrame::default(), instance_b: b, ..Default::default() };
        ui.snapshot.assembly_mates = vec![mate(1, AssemblyMateKind::Revolute, 0, 5), mate(2, AssemblyMateKind::Fastened, 5, 6)];
        let rpc = RpcClientHandle::detached_for_test();
        let on_plate = screen_of(&cam, [8.0, 8.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, on_plate, VP);
        handle_viewport_left_down(&mut ui, &rpc, &mut cam, on_plate, VP, 1.0);
        ui.active_direct_instance_drag.as_mut().expect("armed").group_start[0].id = 6;
        for step in [Vec2::new(-30.0, 10.0), Vec2::new(-70.0, 40.0), Vec2::new(-900.0, -300.0), Vec2::new(-60.0, 60.0)] {
            handle_viewport_left_drag(&mut ui, &rpc, &cam, on_plate + step, VP, 1.0);
            for _ in 0..12 {
                crate::assembly_drag::flush_drag_frame(&mut ui, &rpc);
                let at: Vec<_> = ui.snapshot.assembly_instances.iter().map(|i| AssemblySolveInstance::new(i.instance_id, i.translation_mm, i.rotation_deg)).collect();
                assert!(unsatisfied_mates(&at, &ui.snapshot.assembly_mates).is_empty(), "{at:?}");
            }
        }
        handle_viewport_left_up(&mut ui, &rpc, 1.0);
        let shown = ui.snapshot.assembly_instances.clone();
        assert!(shown.iter().all(|i| i.rotation_deg[2].abs() > 5.0 && i.translation_mm.iter().all(|t| t.abs() < 1e-3)), "both turned: {shown:?}");
        let (sent, _) = rpc.take_queued();
        let Some(ClientRequest::DragAssemblyInstances { instances, commit: true, .. }) = sent.last() else { panic!("{sent:?}") };
        assert_eq!(*instances, shown);
    }

    /// A scripted read-only session (hide, show, transparency, measure, context
    /// menu, an attempted edit) sends zero mutating requests; display changes are local.
    #[test]
    fn view_only_session_sends_no_mutating_request() {
        let (mut ui, mut cam) = plate_studio();
        ui.snapshot.read_only = true;
        let rpc = RpcClientHandle::detached_for_test();
        ui.sync_view_only(&rpc);

        // Hide, show and make transparent: the requests the tree / viewport menus build.
        for r in crate::selection_actions::part_visibility_requests(&[1], false) {
            rpc.send(r);
        }
        ui.sync_view_only(&rpc);
        assert!(!ui.snapshot.parts[0].visible, "hidden locally");
        for r in crate::selection_actions::part_visibility_requests(&[1], true) {
            rpc.send(r);
        }
        for r in crate::selection_actions::part_transparency_requests(&[1], true) {
            rpc.send(r);
        }
        ui.sync_view_only(&rpc);
        assert!(ui.snapshot.parts[0].visible && ui.snapshot.parts[0].transparent, "shown again, transparent");

        // Measure works.
        ui.measure_open = true;
        no_hover(&mut ui);
        ui.hovered_face_id = Some(7);
        ui.hovered_face_part_id = Some(1);
        click_world(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert!(!ui.measure_items.is_empty(), "measure picks in view only");

        // The viewport context menu opens (its edit items are disabled).
        handle_viewport_right_click(&mut ui, &cam, screen_of(&cam, [5.0, 5.0, 0.0]), VP);
        assert!(ui.viewport_context_menu_pos.is_some());

        // An edit that slipped through is held back and dropped.
        rpc.send(ClientRequest::RenamePart { part_id: 1, name: "X".into() });
        ui.sync_view_only(&rpc);
        assert_eq!(ui.snapshot.parts[0].name, "Plate");

        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().all(|r| !crate::rpc_client::is_mutating_request(r)), "{sent:?}");
        // A server update keeps the viewer's display state.
        ui.snapshot.parts = vec![crate::measure::tests::plate_part()];
        ui.reapply_local_view();
        assert!(ui.snapshot.parts[0].transparent);
    }

    /// The cursor arrives in physical pixels; the context menu opens at the cursor in egui
    /// logical points (physical / pixels_per_point) on a scaled display.
    #[test]
    fn context_menu_position_is_in_logical_points() {
        let (mut ui, cam) = plate_assembly(&[(1, [0.0; 3])], Vec3::ZERO);
        ui.pixels_per_point = 1.5;
        let cursor_px = Vec2::new(900.0, 600.0);
        handle_viewport_right_click(&mut ui, &cam, cursor_px, VP);
        assert_eq!(ui.viewport_context_menu_pos, Some([600.0, 400.0]), "physical px / 1.5");
        ui.pixels_per_point = 1.0;
        handle_viewport_right_click(&mut ui, &cam, cursor_px, VP);
        assert_eq!(ui.viewport_context_menu_pos, Some([900.0, 600.0]), "no scaling at 100 %");
    }

    /// Hover at `px` (as the app does on every cursor move), then press + release there.
    fn hover_click(ui: &mut ClientUiState, cam: &mut OrbitCamera, rpc: &RpcClientHandle, px: Vec2) {
        update_hover_and_sketch_cursor(ui, cam, px, VP);
        click(ui, cam, rpc, px);
    }

    /// With the mate dialog open, hovering and clicking the world origin (no instance
    /// near it) fills the first slot with the assembly origin: instance 0, identity frame.
    #[test]
    fn mate_dialog_click_on_the_world_origin_picks_instance_zero() {
        let (mut ui, mut cam) = plate_assembly(&[(5, [30.0, 0.0, 0.0])], Vec3::ZERO);
        let rpc = RpcClientHandle::detached_for_test();
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
        let px = screen_of(&cam, [0.0, 0.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, px, VP);
        assert_eq!(ui.hovered_mate_reference, Some((0, inventia_math::MateFrame::default())), "origin is hovered");
        click(&mut ui, &mut cam, &rpc, px);
        let dlg = ui.assembly_mate_dialog.as_ref().expect("dialog stays open");
        assert_eq!(dlg.instance_a, Some(0));
        assert_eq!(dlg.connector_a, Some(inventia_math::MateFrame::default()));
        assert!(!dlg.picking_first, "focus moves to the second slot");
    }

    #[test]
    fn a_sketch_plane_is_not_left_selected_and_space_clears_planes() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let region = crate::view_fit::ViewportRegion::new(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0)), None);
        let top = inventia_protocol::DatumKind::from_plane(inventia_math::DatumPlane::Top);
        let select = |ui: &mut ClientUiState| ui.click_datum(top, crate::selection::ClickMode::Replace);
        select(&mut ui);
        handle_shortcut(&mut ui, &mut cam, &rpc, ModifiersState::empty(), KeyCode::Space, region, None);
        assert!(ui.selected_datums.is_empty() && ui.selected_datum.is_none(), "Space clears a plane");
        select(&mut ui);
        ui.start_new_sketch_on_selection(&mut cam);
        assert!(ui.active_sketch.is_some());
        assert!(ui.selected_datums.is_empty() && ui.selected_datum.is_none(), "the sketch plane is not left selected");
        for key in [KeyCode::Space, KeyCode::Escape] {
            select(&mut ui);
            handle_shortcut(&mut ui, &mut cam, &rpc, ModifiersState::empty(), key, region, None);
            assert!(ui.selected_datum.is_none() && ui.active_sketch.is_some(), "{key:?} inside the sketch");
        }
    }

    /// Shift-click two instances (one on a corner vertex, one on a face), then right-click
    /// one of them with or without Shift: both stay selected and the menu acts on both.
    #[test]
    fn right_click_keeps_a_shift_multi_selection() {
        for shift_on_right_click in [true, false] {
            let (mut ui, mut cam) = plate_assembly(&[(1, [0.0; 3]), (2, [30.0, 0.0, 0.0])], Vec3::new(20.0, 5.0, 0.0));
            let rpc = RpcClientHandle::detached_for_test();
            ui.shift_held = true;
            let corner = screen_of(&cam, [10.0, 0.0, 0.0]);
            update_hover_and_sketch_cursor(&mut ui, &cam, corner, VP);
            assert!(ui.hovered_vertex_mm.is_some() && ui.hovered_instance_id == Some(1), "corner vertex of instance 1");
            click(&mut ui, &mut cam, &rpc, corner);
            let on_b_face = screen_of(&cam, [35.0, 5.0, 0.0]);
            hover_click(&mut ui, &mut cam, &rpc, on_b_face);
            let sorted = |mut v: Vec<u64>| {
                v.sort_unstable();
                v
            };
            assert_eq!(sorted(ui.selected_instance_set()), vec![1, 2], "both Shift-clicked instances are selected");

            ui.shift_held = shift_on_right_click;
            let on_b = screen_of(&cam, [37.0, 6.0, 0.0]);
            update_hover_and_sketch_cursor(&mut ui, &cam, on_b, VP);
            handle_viewport_right_click(&mut ui, &cam, on_b, VP);
            assert!(ui.viewport_context_menu_pos.is_some(), "menu opens");
            assert_eq!(sorted(ui.selected_instance_set()), vec![1, 2], "shift on right click: {shift_on_right_click}");
            assert_eq!(sorted(crate::selection_actions::instance_targets(&ui, None)), vec![1, 2], "Hide acts on both");
        }
    }

    /// With the mate dialog open, (1) press on an instance, drag 20 px and release moves it
    /// through `AssemblyDragSync` and picks no connector; (2) press + release without motion picks
    /// the hovered mate reference into the dialog.
    #[test]
    fn mate_dialog_drags_instances_and_picks_only_on_a_still_click() {
        let (mut ui, mut cam) = plate_assembly(&[(5, [0.0; 3])], Vec3::new(5.0, 5.0, 0.0));
        let rpc = RpcClientHandle::detached_for_test();
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
        let on_plate = screen_of(&cam, [5.0, 5.0, 0.0]);

        // (1) Drag.
        update_hover_and_sketch_cursor(&mut ui, &cam, on_plate, VP);
        assert!(ui.hovered_mate_reference.is_some(), "a connector is under the cursor");
        handle_viewport_left_down(&mut ui, &rpc, &mut cam, on_plate, VP, 1.0);
        assert!(ui.assembly_drag.is_dragging(), "the press arms the instance drag");
        handle_viewport_left_drag(&mut ui, &rpc, &cam, on_plate + Vec2::new(20.0, 0.0), VP, 1.0);
        crate::assembly_drag::flush_drag_frame(&mut ui, &rpc);
        handle_viewport_left_up(&mut ui, &rpc, 1.0);
        let moved_to = ui.snapshot.assembly_instances[0].translation_mm;
        assert!(moved_to[0] > 1.0, "dragged along +X: {moved_to:?}");
        let (sent, _) = rpc.take_queued();
        assert!(
            sent.iter().any(|r| matches!(r, ClientRequest::DragAssemblyInstances { commit: true, dragged_ids, .. } if *dragged_ids == vec![5])),
            "{sent:?}"
        );
        let dlg = ui.assembly_mate_dialog.as_ref().expect("dialog open");
        assert!(dlg.instance_a.is_none() && dlg.connector_a.is_none() && dlg.picking_first, "a drag picks nothing");
        assert!(ui.selected_instance_set().is_empty(), "mate picking does not select");

        // (2) Still click on the (moved) plate.
        let on_plate = screen_of(&cam, [moved_to[0] as f32 + 5.0, 5.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, on_plate, VP);
        let hovered = ui.hovered_mate_reference.expect("connector hovered");
        click(&mut ui, &mut cam, &rpc, on_plate);
        let dlg = ui.assembly_mate_dialog.as_ref().expect("dialog open");
        assert_eq!((dlg.instance_a, dlg.connector_a), (Some(5), Some(hovered.1)));
        assert_eq!(hovered.0, 5);
        assert_eq!(ui.snapshot.assembly_instances[0].translation_mm, moved_to, "a click does not move");
        assert!(!rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::DragAssemblyInstances { .. })));
    }

    /// Hiding a part in its Part Studio does not hide its instances: they are drawn, so their
    /// mate references are offered too, the automatic ones and the shown manual one.
    #[test]
    fn references_of_a_part_hidden_in_its_studio_are_picked_in_the_assembly() {
        let (mut ui, mut cam) = plate_assembly(&[(5, [0.0; 3])], Vec3::new(5.0, 5.0, 0.0));
        let rpc = RpcClientHandle::detached_for_test();
        let manual = inventia_math::MateFrame::new([8.0, 3.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let part = &mut ui.snapshot.part_catalog[0].part;
        part.visible = false;
        part.mate_references = vec![inventia_protocol::MateReferenceDef::new(41, "MR".into(), 1, manual)];
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);

        let centre = screen_of(&cam, [5.0, 5.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, centre, VP);
        assert_eq!(ui.hovered_mate_reference.map(|h| h.0), Some(5), "face centre");
        assert!(!ui.candidate_mate_points.is_empty(), "automatic references appear");
        let marker = screen_of(&cam, [8.0, 3.0, 0.0]);
        click(&mut ui, &mut cam, &rpc, marker);
        let dlg = ui.assembly_mate_dialog.as_ref().unwrap();
        assert_eq!((dlg.instance_a, dlg.connector_a), (Some(5), Some(manual)));

        // A hidden instance is not offered.
        ui.snapshot.assembly_instances[0].visible = false;
        update_hover_and_sketch_cursor(&mut ui, &cam, centre, VP);
        assert!(ui.hovered_mate_reference.is_none());
    }

    /// Part ids repeat between Part Studios: each instance is picked on its own geometry.
    #[test]
    fn same_numbered_parts_of_two_studios_are_picked_on_their_own_geometry() {
        let (mut ui, cam) = plate_assembly(&[(5, [0.0; 3]), (6, [0.0, 20.0, 0.0])], Vec3::new(5.0, 15.0, 0.0));
        // Part 1 of tab 3: no face, one edge along Y.
        let mut other = ui.snapshot.part_catalog[0].clone();
        other.tab_id = 3;
        other.part.mesh = inventia_protocol::BRepSceneMesh {
            edges: vec![inventia_protocol::EdgePolyline { edge_id: 9, part_id: 1, local_edge_index: 0, points_mm: vec![[4.0, 0.0, 0.0], [4.0, 10.0, 0.0]] }],
            ..Default::default()
        }
        .into();
        ui.snapshot.part_catalog.push(other);
        ui.snapshot.assembly_instances[1].source_tab_id = 3;
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
        let end = screen_of(&cam, [4.0, 30.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, end, VP);
        assert_eq!(ui.hovered_mate_reference.map(|(id, f)| (id, f.origin_local_mm)), Some((6, [4.0, 10.0, 0.0])), "end of its edge");
        update_hover_and_sketch_cursor(&mut ui, &cam, screen_of(&cam, [4.0, 25.0, 0.0]), VP);
        assert_eq!((ui.hovered_edge_instance_id, ui.hovered_edge.map(|e| e.edge_id)), (Some(6), Some(9)));
    }

    /// A shown reference is selected by a click in the assembly; Esc, a click on empty space and
    /// a second click on its row unselect it.
    #[test]
    fn a_mate_reference_is_selected_and_unselected_in_the_assembly() {
        let (mut ui, mut cam) = plate_assembly(&[(5, [0.0; 3])], Vec3::new(5.0, 5.0, 0.0));
        let rpc = RpcClientHandle::detached_for_test();
        let at = inventia_math::MateFrame::new([8.0, 3.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        ui.snapshot.part_catalog[0].part.mate_references = vec![inventia_protocol::MateReferenceDef::new(41, "MR".into(), 1, at)];
        let marker = screen_of(&cam, [8.0, 3.0, 0.0]);
        let select = |ui: &mut ClientUiState, cam: &mut OrbitCamera| {
            click(ui, cam, &rpc, marker);
            assert_eq!(ui.selected_connector_ids, vec![41]);
            assert!(ui.selected_instance_set().is_empty());
        };
        select(&mut ui, &mut cam);
        cancel_or_escape(&mut ui, &rpc);
        assert!(ui.selected_connector_ids.is_empty(), "Esc");
        select(&mut ui, &mut cam);
        click(&mut ui, &mut cam, &rpc, Vec2::new(5.0, 5.0));
        assert!(ui.selected_connector_ids.is_empty(), "empty space");
        select(&mut ui, &mut cam);
        crate::connector_tree::click_connector_row(&mut ui, 41, false);
        assert!(ui.selected_connector_ids.is_empty(), "second click on the row");
        crate::connector_tree::click_connector_row(&mut ui, 41, false);
        assert_eq!(ui.selected_connector_ids, vec![41]);
    }

    /// With the movement relation or replicate dialog open, clicking a SHOWN mate's
    /// connector frame in the viewport picks that mate into the dialog; hidden mates are not
    /// pickable.
    #[test]
    fn clicking_a_shown_mate_reference_fills_the_mate_dialogs() {
        let (mut ui, mut cam) = plate_assembly(&[(1, [0.0; 3]), (2, [30.0, 0.0, 0.0])], Vec3::new(20.0, 5.0, 0.0));
        let rpc = RpcClientHandle::detached_for_test();
        let at = |x: f64, y: f64| inventia_math::MateFrame::new([x, y, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mut m10 = mate(10, 1, 2);
        (m10.connector_a, m10.connector_b) = (at(5.0, 5.0), at(5.0, 5.0));
        let mut m11 = mate(11, 1, 0);
        (m11.connector_a, m11.connector_b) = (at(10.0, 10.0), inventia_math::MateFrame::default());
        ui.snapshot.assembly_mates = vec![m10, m11];
        ui.shown_mate_ids = vec![10, 11];
        let on_m10_b = screen_of(&cam, [35.0, 5.0, 0.0]);
        let origin = screen_of(&cam, [0.0, 0.0, 0.0]);

        ui.movement_relation_dialog = Some((1, 0, 0, 2.0, false));
        ui.movement_relation_slot = 0;
        hover_click(&mut ui, &mut cam, &rpc, on_m10_b);
        hover_click(&mut ui, &mut cam, &rpc, origin);
        assert_eq!(ui.movement_relation_dialog.map(|d| (d.1, d.2)), Some((10, 11)), "mate 10 then the origin side of mate 11");
        ui.movement_relation_dialog = None;

        ui.assembly_replicate_dialog = Some(crate::replicate::ReplicateDialogState::default());
        hover_click(&mut ui, &mut cam, &rpc, on_m10_b);
        let dlg = ui.assembly_replicate_dialog.as_ref().expect("replicate open");
        assert_eq!((dlg.seed_mate_id, dlg.source_instance_id), (Some(10), Some(1)));

        // Hidden mates are not pickable in the viewport.
        ui.shown_mate_ids = vec![10];
        ui.assembly_replicate_dialog = Some(crate::replicate::ReplicateDialogState::default());
        hover_click(&mut ui, &mut cam, &rpc, origin);
        assert_eq!(ui.assembly_replicate_dialog.as_ref().unwrap().seed_mate_id, None);
    }

    /// 10 x 10 plate (face 7, edge 3) with a hole of radius 2 at (5, 5): cylinder face 8 and its
    /// rim circle, edge 4, at z = 0.
    fn holed_plate() -> inventia_protocol::PartBody {
        use inventia_protocol::{EdgePolyline, FaceDescriptor};
        let mut part = crate::measure::tests::plate_part();
        let mut mesh = inventia_protocol::BRepSceneMesh::clone(&part.mesh);
        mesh.faces.push(FaceDescriptor {
            face_id: 8,
            kind: FaceSurfaceKind::Cylinder { axis_origin: DVec3::new(5.0, 5.0, 0.0), axis_dir: DVec3::Z, radius_mm: 2.0 },
            area_mm2: 12.6,
        });
        let rim: Vec<[f32; 3]> = (0..=32)
            .map(|i| {
                let a = i as f32 / 32.0 * std::f32::consts::TAU;
                [5.0 + 2.0 * a.cos(), 5.0 + 2.0 * a.sin(), 0.0]
            })
            .collect();
        mesh.edges.push(EdgePolyline { edge_id: 4, part_id: 1, local_edge_index: 1, points_mm: rim });
        part.mesh = mesh.into();
        part
    }

    /// With Replicate open (seed: a screw mated into the hole of instance 1),
    /// hovering the circular rim EDGE of the hole of instance 3 lights it (and its hole face);
    /// clicking toggles the rim as an EDGE target, sent in `target_edges`.
    #[test]
    fn replicate_click_on_a_hole_edge_toggles_the_hole() {
        let (mut ui, mut cam) = plate_assembly(&[(1, [0.0; 3]), (2, [0.0, 0.0, 10.0]), (3, [30.0, 0.0, 0.0])], Vec3::new(20.0, 5.0, 0.0));
        ui.snapshot.part_catalog[0].part = holed_plate();
        let rpc = RpcClientHandle::detached_for_test();
        let mut seed = mate(10, 2, 1);
        let hole_axis = inventia_math::MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        seed.connector_b = hole_axis;
        seed.anchor_b = Some(inventia_math::assembly_solver::MateAnchor {
            part_id: 1,
            kind: inventia_math::assembly_solver::MateAnchorKind::CircularEdgeCenter,
            face_id: 0,
            edge_id: 4,
            local_edge_index: 1,
            param: [0.0; 2],
            fallback: hole_axis,
            signature: Default::default(),
        });
        ui.snapshot.assembly_mates = vec![seed];
        ui.selected_instance_ids = vec![2];
        ui.assembly_replicate_dialog = Some(crate::replicate::ReplicateDialogState::from_selection(&ui));
        let seed = ui.assembly_replicate_dialog.as_mut().unwrap().clone().seed(&ui).expect("seed resolves");
        assert_eq!((seed.target_instance, seed.seed_face), (1, 8), "the seed is the hole of instance 1");

        let on_rim = screen_of(&cam, [35.0, 7.0, 0.0]);
        update_hover_and_sketch_cursor(&mut ui, &cam, on_rim, VP);
        assert_eq!(ui.hovered_edge.map(|e| e.edge_id), Some(4), "the rim edge is hovered");
        assert_eq!((ui.hovered_edge_instance_id, ui.hovered_face_id), (Some(3), Some(8)), "its hole lights up");
        click(&mut ui, &mut cam, &rpc, on_rim);
        let rim_target = crate::replicate::EdgeTarget { instance_id: 3, edge_id: 4, local_edge_index: 1 };
        assert_eq!(ui.assembly_replicate_dialog.as_ref().unwrap().edge_targets, vec![rim_target]);
        assert!(ui.assembly_replicate_dialog.as_ref().unwrap().targets.is_empty(), "not resolved to the hole face");
        let req = ui.assembly_replicate_dialog.as_mut().unwrap().clone().request(&ui);
        assert!(
            matches!(req, Some(ClientRequest::ReplicateInstance { ref target_faces, ref target_edges, .. }) if target_faces.is_empty() && *target_edges == vec![(3, 4, 1)]),
            "{req:?}"
        );

        hover_click(&mut ui, &mut cam, &rpc, on_rim);
        assert!(ui.assembly_replicate_dialog.as_ref().unwrap().edge_targets.is_empty(), "second click removes it");
    }

    // --- Paste under the cursor ---

    fn paste_assembly() -> (ClientUiState, OrbitCamera) {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry {
            tab_id: 1,
            tab_name: "P".into(),
            part: crate::measure::tests::plate_part(),
            instance_id: None,
        }];
        // The 10 x 10 plate (instance 1) lies 7 mm below the view centre; 2 and 3 are copied.
        ui.snapshot.assembly_instances = vec![inst(1, [0.0, 0.0, -7.0], [0.0; 3]), inst(2, [100.0, 0.0, 0.0], [0.0; 3]), inst(3, [120.0, 20.0, 10.0], [0.0; 3])];
        ui.copied_instances = ui.snapshot.assembly_instances[1..].to_vec();
        let mut cam = OrbitCamera::default();
        cam.view_datum(DatumPlane::Top);
        cam.target = Vec3::new(5.0, 5.0, 0.0);
        cam.distance_mm = 60.0;
        (ui, cam)
    }

    fn paste(ui: &mut ClientUiState, cam: &mut OrbitCamera, cursor: Option<ViewportCursor>) -> Vec<AssemblyInstance> {
        let rpc = RpcClientHandle::detached_for_test();
        let region = crate::view_fit::ViewportRegion::new(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0)), None);
        handle_shortcut(ui, cam, &rpc, ModifiersState::CONTROL, KeyCode::KeyV, region, cursor);
        let (sent, _) = rpc.take_queued();
        match sent.as_slice() {
            [ClientRequest::UpsertAssemblyInstances { instances, fixed_instance_id: None }] => instances.clone(),
            other => panic!("expected one UpsertAssemblyInstances, got {other:?}"),
        }
    }

    fn centroid(insts: &[AssemblyInstance]) -> DVec3 {
        insts.iter().map(|i| DVec3::from_array(i.translation_mm)).sum::<DVec3>() / insts.len() as f64
    }

    fn close(a: DVec3, b: DVec3) -> bool {
        (a - b).length() < 1e-3
    }

    #[test]
    fn ctrl_v_pastes_the_group_onto_the_surface_under_the_cursor() {
        let (mut ui, mut cam) = paste_assembly();
        let vp = Vec2::new(1280.0, 800.0);
        // The window centre looks straight down at the plate point (5, 5, -7), not at the view
        // plane (z = 0).
        let pasted = paste(&mut ui, &mut cam, Some(ViewportCursor { cursor_px: vp * 0.5, vp_size: vp }));
        assert_eq!(pasted.len(), 2);
        assert!(pasted.iter().all(|i| i.instance_id == 0), "new instances");
        assert!(close(centroid(&pasted), DVec3::new(5.0, 5.0, -7.0)), "centroid {:?}", centroid(&pasted));
        let rel = DVec3::from_array(pasted[1].translation_mm) - DVec3::from_array(pasted[0].translation_mm);
        assert!(close(rel, DVec3::new(20.0, 20.0, 10.0)), "offsets inside the group kept: {rel:?}");
    }

    #[test]
    fn ctrl_v_off_the_model_uses_the_view_plane_through_the_view_centre() {
        for orthographic in [true, false] {
            let (mut ui, mut cam) = paste_assembly();
            cam.orthographic = orthographic;
            cam.set_view_direction(Vec3::new(0.3, -0.5, 0.8));
            let vp = Vec2::new(1280.0, 800.0);
            let cursor_px = Vec2::new(150.0, 120.0);
            let pasted = paste(&mut ui, &mut cam, Some(ViewportCursor { cursor_px, vp_size: vp }));
            let c = centroid(&pasted);
            // On the plane through the target facing the camera, and under the cursor.
            let (_, _, d) = cam.basis();
            assert!((c - cam.target.as_dvec3()).dot(d.as_dvec3()).abs() < 1e-3, "ortho {orthographic}: {c:?} off the view plane");
            let (screen, _) = cam.project_world_to_screen(c, vp).expect("in front of the camera");
            assert!((screen - cursor_px).length() < 0.05, "ortho {orthographic}: lands at {screen:?}, cursor {cursor_px:?}");
        }
    }

    #[test]
    fn ctrl_v_with_the_cursor_outside_the_viewport_keeps_a_visible_offset() {
        let (mut ui, mut cam) = paste_assembly();
        let pasted = paste(&mut ui, &mut cam, None);
        assert_eq!(pasted[0].translation_mm, [125.0, 25.0, 0.0]);
        assert_eq!(pasted[1].translation_mm, [145.0, 45.0, 10.0]);
    }

    fn press_escape(ui: &mut ClientUiState, rpc: &RpcClientHandle) {
        let mut cam = OrbitCamera::default();
        let region = crate::view_fit::ViewportRegion::new(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0)), None);
        handle_shortcut(ui, &mut cam, rpc, ModifiersState::empty(), KeyCode::Escape, region, None);
    }

    fn rollback_requests(rpc: &RpcClientHandle) -> Vec<Option<FeatureId>> {
        rpc.take_queued()
            .0
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::SetRollback { before_feature_id } => Some(before_feature_id),
                _ => None,
            })
            .collect()
    }

    /// Esc with no dialog open leaves a rollback bar the user placed where it is.
    #[test]
    fn escape_without_a_dialog_keeps_the_rollback_bar() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.rollback_before = Some(7);
        press_escape(&mut ui, &rpc);
        assert_eq!(rollback_requests(&rpc), Vec::<Option<FeatureId>>::new(), "no SetRollback sent");
        assert_eq!(ui.snapshot.rollback_before, Some(7));
        // A dialog creating a new feature does not own the bar either.
        ui.open_plane_dialog();
        let _ = rpc.take_queued();
        press_escape(&mut ui, &rpc);
        assert!(ui.plane_dialog.is_none(), "Esc closes the dialog");
        assert_eq!(rollback_requests(&rpc), Vec::<Option<FeatureId>>::new());
    }

    /// Esc out of a dialog that edits an existing feature (which moved the bar before that
    /// feature) still returns the bar to the end.
    #[test]
    fn escape_out_of_an_edit_dialog_restores_the_rollback_bar() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.rollback_before = Some(7);
        ui.fillet_dialog = Some(crate::ui_state::FilletDialogState { editing_feature_id: Some(7), name: "Fillet 1".into(), selected_edges: Vec::new(), radius_mm: 1.0 });
        press_escape(&mut ui, &rpc);
        assert!(ui.fillet_dialog.is_none());
        assert_eq!(rollback_requests(&rpc), vec![None]);
    }
}
