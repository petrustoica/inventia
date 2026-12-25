#![forbid(unsafe_code)]
//! Interactive assembly instance dragging (direct drag and triad gizmo), single or multi.
//!
//! * Every drag frame is computed as an ABSOLUTE target from the drag-start poses plus the
//!   cursor motion (never accumulated from server echoes), and the whole dragged group moves
//!   rigidly: `pose_i = D * start_i` with one world-space delta transform `D`.
//! * Frames are coalesced: cursor moves only queue the latest targets; [`flush_drag_frame`]
//!   runs once per rendered frame, solves the mates locally (same solver as the server, for
//!   an immediate optimistic preview) and sends `DragAssemblyInstances { commit: false }`.
//!   Release sends one `commit: true` request (one undo step on the server).
//! * Server frames (full snapshots or pose deltas) that arrive while dragging are stale by
//!   design (they answer an older frame), so [`reconcile_after_server_update`] re-applies the
//!   local optimistic poses on top of them; after release the local poses are kept until the
//!   server echoes poses that match the committed ones (or a short settle timeout), so a late
//!   frame can never snap a part backwards.

use std::collections::HashMap;
use web_time::{Duration, Instant};

use glam::{DMat4, DQuat, EulerRot};
use inventia_math::{DVec3, Vec2};
use inventia_math::assembly_solver::{AssemblySolveInstance, solve_assembly};
use inventia_protocol::{AssemblyInstance, ClientRequest, StudioTabId};
use inventia_render::OrbitCamera;

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;

/// Local solver iterations per preview frame (the server re-solves authoritatively).
const PREVIEW_SOLVE_ITERS: usize = 30;
/// How long local poses win over server echoes after release.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Pose tolerance for "the server caught up with the committed drag".
const SETTLE_TOL_MM: f64 = 0.05;
const SETTLE_TOL_DEG: f64 = 0.05;

/// Pose of one assembly instance (wire format: translation mm, XYZ Euler degrees).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct InstancePose {
    pub id: u64,
    pub translation_mm: [f64; 3],
    pub rotation_deg: [f64; 3],
}

impl InstancePose {
    pub fn of(inst: &AssemblyInstance) -> Self {
        Self { id: inst.instance_id, translation_mm: inst.translation_mm, rotation_deg: inst.rotation_deg }
    }

    /// World matrix, identical convention to `inventia_render::assembly_instance_matrix`
    /// (`T * R_xyz`, glam `EulerRot::XYZ`), in `f64`.
    pub fn matrix(&self) -> DMat4 {
        pose_matrix(self.translation_mm, self.rotation_deg)
    }
}

pub fn pose_matrix(translation_mm: [f64; 3], rotation_deg: [f64; 3]) -> DMat4 {
    let q = DQuat::from_euler(
        EulerRot::XYZ,
        rotation_deg[0].to_radians(),
        rotation_deg[1].to_radians(),
        rotation_deg[2].to_radians(),
    );
    DMat4::from_rotation_translation(q, DVec3::from_array(translation_mm))
}

/// Inverse of [`pose_matrix`] for rigid matrices.
pub fn matrix_to_pose(m: &DMat4) -> ([f64; 3], [f64; 3]) {
    let (_, q, t) = m.to_scale_rotation_translation();
    let (rx, ry, rz) = q.normalize().to_euler(EulerRot::XYZ);
    (t.to_array(), [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()])
}

/// Moves a group rigidly: `new_i = delta * start_i` for every member.
pub fn apply_rigid_delta(starts: &[InstancePose], delta: &DMat4) -> Vec<InstancePose> {
    starts
        .iter()
        .map(|s| {
            let (t, r) = matrix_to_pose(&(*delta * s.matrix()));
            InstancePose { id: s.id, translation_mm: t, rotation_deg: r }
        })
        .collect()
}

/// World translation that keeps the grabbed point `grab_world` under the cursor: both
/// cursor rays are intersected with the view-aligned plane through the grabbed point
/// (exact for perspective and orthographic cameras).
pub fn drag_translation_delta(camera: &OrbitCamera, vp: Vec2, start_cursor: Vec2, cursor: Vec2, grab_world: DVec3) -> DVec3 {
    let (_, _, d_eye) = camera.basis();
    let n = d_eye.as_dvec3().normalize_or_zero();
    let hit = |px: Vec2| -> Option<DVec3> {
        let (ro, rd) = camera.screen_ray(px, vp);
        let denom = rd.dot(n);
        (denom.abs() > 1e-9).then(|| ro + rd * ((grab_world - ro).dot(n) / denom))
    };
    match (hit(start_cursor), hit(cursor)) {
        (Some(a), Some(b)) => b - a,
        _ => DVec3::ZERO,
    }
}

/// Rotation about `axis` through `pivot` that carries `from` to `to` (both projected onto
/// the plane normal to the axis). `None` if either point lies on the axis.
pub fn rotation_about_axis(pivot: DVec3, axis: DVec3, from: DVec3, to: DVec3) -> Option<DMat4> {
    let axis = axis.normalize_or_zero();
    if axis.length_squared() < 0.5 {
        return None;
    }
    let flat = |p: DVec3| {
        let d = p - pivot;
        d - axis * d.dot(axis)
    };
    let (v0, v1) = (flat(from), flat(to));
    if v0.length() < 1e-6 || v1.length() < 1e-6 {
        return None;
    }
    let (v0, v1) = (v0.normalize(), v1.normalize());
    let angle = axis.dot(v0.cross(v1)).atan2(v0.dot(v1).clamp(-1.0, 1.0));
    Some(rotation_about_point(pivot, DQuat::from_axis_angle(axis, angle)))
}

/// `T(pivot) * R * T(-pivot)`.
pub fn rotation_about_point(pivot: DVec3, q: DQuat) -> DMat4 {
    DMat4::from_translation(pivot) * DMat4::from_quat(q) * DMat4::from_translation(-pivot)
}

#[derive(Clone, Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Dragging,
    Settling { deadline: Instant, last_server: Option<Vec<AssemblyInstance>> },
}

/// Client side of one drag interaction (see the module docs).
#[derive(Clone, Debug, Default)]
pub struct AssemblyDragSync {
    phase: Phase,
    tab_id: StudioTabId,
    dragged_ids: Vec<u64>,
    /// Latest requested target poses not yet solved / sent (latest wins).
    pending: Option<Vec<InstancePose>>,
    /// Last requested target poses (re-sent with `commit = true` on release).
    last_targets: Vec<InstancePose>,
    /// Optimistic (locally solved) poses that override stale server frames.
    local_poses: HashMap<u64, InstancePose>,
    /// Drag-start poses: restored on cancel, and when the commit is never confirmed.
    start_poses: Vec<InstancePose>,
    pub frames_sent: u64,
}

impl AssemblyDragSync {
    pub fn is_dragging(&self) -> bool {
        matches!(self.phase, Phase::Dragging)
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    pub fn dragged_ids(&self) -> &[u64] {
        &self.dragged_ids
    }

    /// Starts a drag session for the group whose drag-start poses are `start_poses`.
    pub fn begin(&mut self, tab_id: StudioTabId, start_poses: Vec<InstancePose>) {
        let dragged_ids = start_poses.iter().map(|p| p.id).collect();
        *self = Self { phase: Phase::Dragging, tab_id, dragged_ids, start_poses, frames_sent: self.frames_sent, ..Default::default() };
    }

    fn reset(&mut self) {
        *self = Self { frames_sent: self.frames_sent, ..Default::default() };
    }

    /// Queues absolute target poses for the dragged group (cheap; solved in the flush).
    pub fn queue(&mut self, targets: Vec<InstancePose>) {
        if self.is_dragging() {
            self.pending = Some(targets);
        }
    }
}

/// Solves the mates around `targets` (dragged instances pinned) and writes every resulting
/// pose into `instances`. Returns the solved poses.
pub fn solve_preview(
    instances: &mut [AssemblyInstance],
    mates: &[inventia_math::AssemblyMateSpec],
    targets: &[InstancePose],
) -> Vec<InstancePose> {
    let target_of: HashMap<u64, &InstancePose> = targets.iter().map(|t| (t.id, t)).collect();
    let mut work: Vec<AssemblySolveInstance> = instances
        .iter()
        .map(|inst| {
            let (t, r) = match target_of.get(&inst.instance_id) {
                Some(p) => (p.translation_mm, p.rotation_deg),
                None => (inst.translation_mm, inst.rotation_deg),
            };
            AssemblySolveInstance {
                id: inst.instance_id,
                translation_mm: t,
                rotation_deg: r,
                grounded: inst.grounded,
                dragged: target_of.contains_key(&inst.instance_id),
            }
        })
        .collect();
    if !mates.is_empty() {
        let _ = solve_assembly(&mut work, mates, PREVIEW_SOLVE_ITERS);
    }
    let mut out = Vec::with_capacity(work.len());
    for (inst, w) in instances.iter_mut().zip(&work) {
        inst.translation_mm = w.translation_mm;
        inst.rotation_deg = w.rotation_deg;
        out.push(InstancePose { id: w.id, translation_mm: w.translation_mm, rotation_deg: w.rotation_deg });
    }
    out
}

fn dragged_instances(ui_state: &ClientUiState, targets: &[InstancePose]) -> Vec<AssemblyInstance> {
    targets
        .iter()
        .filter_map(|t| {
            let mut inst = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == t.id)?.clone();
            inst.translation_mm = t.translation_mm;
            inst.rotation_deg = t.rotation_deg;
            Some(inst)
        })
        .collect()
}

/// Per-frame: solves + sends the latest queued drag frame (at most once per frame), and
/// finishes a settle phase that timed out.
pub fn flush_drag_frame(ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    if let Phase::Settling { deadline, last_server } = &mut ui_state.assembly_drag.phase
        && Instant::now() >= *deadline
    {
        match last_server.take() {
            Some(server) => ui_state.snapshot.assembly_instances = server,
            // No server frame at all (commit rejected / lost): show the pre-drag poses rather
            // than an optimistic pose the server never accepted. The next snapshot is truth.
            None => restore_start_poses(ui_state),
        }
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        ui_state.assembly_drag.reset();
        return;
    }
    let Some(targets) = ui_state.assembly_drag.pending.take() else { return };
    if !ui_state.assembly_drag.is_dragging() {
        return;
    }
    let mates = std::mem::take(&mut ui_state.snapshot.assembly_mates);
    let solved = solve_preview(&mut ui_state.snapshot.assembly_instances, &mates, &targets);
    ui_state.snapshot.assembly_mates = mates;
    let sync = &mut ui_state.assembly_drag;
    sync.local_poses = solved.into_iter().map(|p| (p.id, p)).collect();
    sync.last_targets = targets.clone();
    // View only: the local mate solve moves the parts on this machine; nothing is sent.
    if ui_state.is_read_only() {
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        return;
    }
    let sync = &mut ui_state.assembly_drag;
    sync.frames_sent += 1;
    let dragged_ids = sync.dragged_ids.clone();
    let instances = dragged_instances(ui_state, &targets);
    rpc.send(ClientRequest::DragAssemblyInstances { instances, dragged_ids, commit: false });
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

/// Mouse release: sends the final frame with `commit = true` (one undo step) if the group
/// actually moved, and keeps the local poses until the server catches up.
pub fn finish_drag(ui_state: &mut ClientUiState, rpc: &RpcClientHandle, moved: bool) {
    if !ui_state.assembly_drag.is_dragging() {
        return;
    }
    if !moved {
        ui_state.assembly_drag.reset();
        return;
    }
    if ui_state.is_read_only() {
        // View only: keep the locally solved poses as client-local overrides (they
        // survive server updates, reset when the document is reopened); no request is sent.
        flush_local_only(ui_state);
        let tab_id = ui_state.assembly_drag.tab_id;
        let poses: Vec<_> = ui_state.assembly_drag.local_poses.values().map(|p| (p.id, p.translation_mm, p.rotation_deg)).collect();
        ui_state.local_view.record_poses(tab_id, poses);
        ui_state.assembly_drag.reset();
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        return;
    }
    // Apply the very last queued frame locally so the committed pose is what the user saw.
    flush_local_only(ui_state);
    let sync = &mut ui_state.assembly_drag;
    let targets = sync.last_targets.clone();
    let dragged_ids = sync.dragged_ids.clone();
    sync.phase = Phase::Settling { deadline: Instant::now() + SETTLE_TIMEOUT, last_server: None };
    sync.frames_sent += 1;
    let instances = dragged_instances(ui_state, &targets);
    if !instances.is_empty() {
        rpc.send(ClientRequest::DragAssemblyInstances { instances, dragged_ids, commit: true });
    }
}

fn restore_start_poses(ui_state: &mut ClientUiState) {
    let starts = std::mem::take(&mut ui_state.assembly_drag.start_poses);
    for p in &starts {
        if let Some(inst) = ui_state.snapshot.assembly_instances.iter_mut().find(|i| i.instance_id == p.id) {
            inst.translation_mm = p.translation_mm;
            inst.rotation_deg = p.rotation_deg;
        }
    }
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

/// Aborts any drag interaction (Esc, focus loss, tab / document switch, read-only switch):
/// a live drag snaps back to its start poses without committing; a settle phase is dropped
/// (the server's poses stay authoritative).
pub fn cancel_drag(ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let was_dragging = ui_state.assembly_drag.is_dragging();
    let sent_frames = ui_state.assembly_drag.frames_sent > 0 && !ui_state.assembly_drag.last_targets.is_empty();
    ui_state.active_direct_instance_drag = None;
    ui_state.gizmo_drag = None;
    if was_dragging {
        let starts = ui_state.assembly_drag.start_poses.clone();
        let dragged_ids = ui_state.assembly_drag.dragged_ids.clone();
        restore_start_poses(ui_state);
        // Live (non-commit) frames already reached the server / peers: move them back.
        if sent_frames && !ui_state.is_read_only() && ui_state.snapshot.active_tab_id == ui_state.assembly_drag.tab_id {
            let instances = dragged_instances(ui_state, &starts);
            if !instances.is_empty() {
                rpc.send(ClientRequest::DragAssemblyInstances { instances, dragged_ids, commit: false });
            }
        }
    }
    ui_state.assembly_drag.reset();
}

/// The server rejected a request while a drag was settling: drop the optimistic poses.
pub fn on_server_error(ui_state: &mut ClientUiState) {
    if matches!(ui_state.assembly_drag.phase, Phase::Settling { .. }) {
        if let Phase::Settling { last_server: Some(server), .. } = &mut ui_state.assembly_drag.phase {
            ui_state.snapshot.assembly_instances = std::mem::take(server);
        } else {
            restore_start_poses(ui_state);
        }
        ui_state.assembly_drag.reset();
    }
}

/// Undo / redo issued right after a drag: the next snapshot must win over local poses.
pub fn abandon_settle(ui_state: &mut ClientUiState) {
    if matches!(ui_state.assembly_drag.phase, Phase::Settling { .. }) {
        ui_state.assembly_drag.reset();
    }
}

fn flush_local_only(ui_state: &mut ClientUiState) {
    let Some(targets) = ui_state.assembly_drag.pending.take() else { return };
    let mates = std::mem::take(&mut ui_state.snapshot.assembly_mates);
    let solved = solve_preview(&mut ui_state.snapshot.assembly_instances, &mates, &targets);
    ui_state.snapshot.assembly_mates = mates;
    ui_state.assembly_drag.local_poses = solved.into_iter().map(|p| (p.id, p)).collect();
    ui_state.assembly_drag.last_targets = targets;
    ui_state.geometry_dirty = true;
}

fn poses_close(a: &AssemblyInstance, b: &InstancePose) -> bool {
    let dt = (0..3).map(|i| (a.translation_mm[i] - b.translation_mm[i]).abs()).fold(0.0, f64::max);
    // Compare rotations as matrices (Euler triples are not unique).
    let ma = pose_matrix([0.0; 3], a.rotation_deg);
    let mb = pose_matrix([0.0; 3], b.rotation_deg);
    let dr = (0..3)
        .map(|c| (ma.col(c).truncate() - mb.col(c).truncate()).length())
        .fold(0.0, f64::max)
        .asin()
        .to_degrees();
    dt <= SETTLE_TOL_MM && dr <= SETTLE_TOL_DEG
}

/// Call right after the server replaced `snapshot.assembly_instances` (full snapshot or a
/// pose-delta response). Keeps the optimistic drag poses on top of stale server frames.
pub fn reconcile_after_server_update(ui_state: &mut ClientUiState) {
    let sync = &mut ui_state.assembly_drag;
    if !sync.is_active() {
        return;
    }
    if ui_state.snapshot.active_tab_id != sync.tab_id || !ui_state.snapshot.is_assembly {
        sync.reset();
        ui_state.active_direct_instance_drag = None;
        ui_state.gizmo_drag = None;
        return;
    }
    if let Phase::Settling { last_server, deadline } = &mut sync.phase {
        let caught_up = Instant::now() >= *deadline || sync.dragged_ids.iter().all(|id| {
            match (ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id), sync.local_poses.get(id)) {
                (Some(server), Some(local)) => poses_close(server, local),
                _ => true,
            }
        });
        if caught_up {
            sync.reset();
            return;
        }
        *last_server = Some(ui_state.snapshot.assembly_instances.clone());
    }
    for inst in &mut ui_state.snapshot.assembly_instances {
        if let Some(p) = sync.local_poses.get(&inst.instance_id) {
            inst.translation_mm = p.translation_mm;
            inst.rotation_deg = p.rotation_deg;
        }
    }
    ui_state.geometry_dirty = true;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn close(a: [f64; 3], b: [f64; 3], tol: f64) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() < tol)
    }

    pub(crate) fn inst(id: u64, translation_mm: [f64; 3], rotation_deg: [f64; 3]) -> AssemblyInstance {
        AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm,
            rotation_deg,
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
            sub: None,
        }
    }

    #[test]
    fn pose_matrix_matches_render_convention() {
        let inst = inst(1, [10.0, -4.0, 7.5], [30.0, -20.0, 75.0]);
        let m32 = inventia_render::assembly_instance_matrix(&inst).as_dmat4();
        let m64 = InstancePose::of(&inst).matrix();
        for c in 0..4 {
            assert!((m32.col(c) - m64.col(c)).length() < 1e-5);
        }
        let (t, r) = matrix_to_pose(&m64);
        assert!(close(t, inst.translation_mm, 1e-9));
        assert!(close(r, inst.rotation_deg, 1e-9));
    }

    #[test]
    fn rigid_group_delta_preserves_relative_poses() {
        let a = InstancePose { id: 1, translation_mm: [0.0, 0.0, 0.0], rotation_deg: [0.0, 0.0, 0.0] };
        let b = InstancePose { id: 2, translation_mm: [50.0, 10.0, 0.0], rotation_deg: [0.0, 0.0, 90.0] };
        let delta = rotation_about_point(DVec3::new(5.0, 5.0, 0.0), DQuat::from_rotation_z(0.7))
            * DMat4::from_translation(DVec3::new(3.0, -2.0, 1.0));
        let moved = apply_rigid_delta(&[a, b], &delta);
        let rel0 = a.matrix().inverse() * b.matrix();
        let rel1 = moved[0].matrix().inverse() * moved[1].matrix();
        for c in 0..4 {
            assert!((rel0.col(c) - rel1.col(c)).length() < 1e-9, "relative pose changed");
        }
        // Pure translation moves every member by the same vector.
        let tr = apply_rigid_delta(&[a, b], &DMat4::from_translation(DVec3::new(1.0, 2.0, 3.0)));
        assert!(close(tr[1].translation_mm, [51.0, 12.0, 3.0], 1e-9));
        assert!(close(tr[1].rotation_deg, b.rotation_deg, 1e-9));
    }

    #[test]
    fn drag_delta_keeps_grabbed_point_under_cursor() {
        let vp = Vec2::new(1280.0, 720.0);
        for ortho in [true, false] {
            let cam = OrbitCamera { orthographic: ortho, distance_mm: 400.0, ..Default::default() };
            let grab = DVec3::new(40.0, -30.0, 25.0);
            let (s0, _) = cam.project_world_to_screen(grab, vp).expect("visible");
            let s1 = s0 + Vec2::new(80.0, -35.0);
            let delta = drag_translation_delta(&cam, vp, s0, s1, grab);
            let (s_after, _) = cam.project_world_to_screen(grab + delta, vp).expect("visible");
            assert!((s_after - s1).length() < 0.05, "ortho={ortho}: {s_after:?} vs {s1:?}");
            // The motion stays in the view plane (no depth change).
            let (_, _, d) = cam.basis();
            assert!(delta.dot(d.as_dvec3()).abs() < 1e-6);
            // Absolute: the same cursor gives the same delta regardless of history.
            let again = drag_translation_delta(&cam, vp, s0, s1, grab);
            assert!((again - delta).length() < 1e-12);
        }
    }

    #[test]
    fn axis_rotation_carries_start_to_cursor_direction() {
        let pivot = DVec3::new(10.0, 0.0, 0.0);
        let m = rotation_about_axis(pivot, DVec3::Z, DVec3::new(20.0, 0.0, 3.0), DVec3::new(10.0, 25.0, -1.0)).expect("rotation");
        let p = m.transform_point3(DVec3::new(20.0, 0.0, 0.0));
        assert!((p - DVec3::new(10.0, 10.0, 0.0)).length() < 1e-9, "{p:?}");
        assert!(rotation_about_axis(pivot, DVec3::Z, pivot, DVec3::X).is_none());
    }

    #[test]
    fn preview_solve_moves_targets_and_keeps_free_instances() {
        let mut instances = vec![inst(1, [0.0; 3], [0.0; 3]), inst(2, [5.0, 0.0, 0.0], [0.0; 3])];
        let targets = [InstancePose { id: 1, translation_mm: [3.0, 4.0, 0.0], rotation_deg: [0.0; 3] }];
        let solved = solve_preview(&mut instances, &[], &targets);
        assert!(close(instances[0].translation_mm, [3.0, 4.0, 0.0], 1e-12));
        assert!(close(instances[1].translation_mm, [5.0, 0.0, 0.0], 1e-12));
        assert_eq!(solved.len(), 2);
    }
}
