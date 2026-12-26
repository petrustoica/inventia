//! The application: window events, network events and the frame loop, the same on the desktop
//! and in the browser.

use crate::{
    assembly_drag, box_select, collab, connector_tree, drawing_tab, frame3d, frame_pacing, hover_list, inspector_panels, launcher, plane_resize, replicate, scene_sync, simulation_tab, view_fit, view_nav, viewport_input, widgets,
};
use inventia_client_core::mesh_store;

use crate::gpu_host::{EguiSecondaryWindow, GpuWindowContext};
use crate::collab::CloudEffect;
use crate::launcher::{AppTheme, ControlSchema, LauncherAction, LauncherState};
use inventia_math::{PlaneFrame3, Vec2, Vec3};
use inventia_protocol::{
    ClientRequest, FeatureNode, PlaneCreationMode, PlaneData, RegionRef, ServerResponse,
    SketchData, StudioTabId,
};
use inventia_render::{OrbitCamera, SketchOverlayInput, build_dynamic_overlay};
use crate::profiler_window::ProfilerTelemetry;
use crate::rpc_client::{NetEvent, RpcClientHandle};
#[cfg(not(target_arch = "wasm32"))]
use crate::tcp_link::TcpConnect;
use crate::sketch_session::SketchTool;
use crate::ui_panels::{ClientUiState, draw_ui};
use crate::viewport_input::{
    handle_shortcut, handle_viewport_left_down, handle_viewport_left_drag, handle_viewport_left_up,
};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::WindowId;

const HOME_TITLE: &str = concat!("Inventia v", env!("CARGO_PKG_VERSION"), " alpha - Home");

/// A viewport of somebody else.
struct RemoteView {
    tab_id: StudioTabId,
    eye_mm: [f64; 3],
    target_mm: [f64; 3],
    ortho_scale: f64,
    is_ortho: bool,
    cursor_world_mm: Option<[f64; 3]>,
}

struct StudioApp {
    #[cfg(not(target_arch = "wasm32"))]
    tour: Option<crate::tour::Tour>,
    gpu: Option<GpuWindowContext>,
    rpc: RpcClientHandle,
    ui_state: ClientUiState,
    camera: OrbitCamera,
    launcher: LauncherState,
    telemetry: ProfilerTelemetry,
    profiler_win: Option<EguiSecondaryWindow>,
    watch: crate::platform::Watch,
    cursor_px: Vec2,
    lmb_down: bool,
    rmb_down: bool,
    mmb_down: bool,
    modifiers: ModifiersState,
    needs_redraw: bool,
    last_interaction_time: web_time::Instant,
    last_spectate_broadcast: web_time::Instant,
    last_broadcast_camera: Option<(StudioTabId, OrbitCamera)>,
    /// What the person followed looks at, until it is shown here.
    remote_view: Option<RemoteView>,
    /// Theme currently applied to egui (re-applied only when the setting changes).
    applied_theme: Option<AppTheme>,
    window_title: String,
    /// Retained instanced scene + BVH picking (see `scene_sync`).
    viewport_scene: scene_sync::ViewportScene,
    /// A cursor move whose hover pick has not run yet (coalesced to once per frame).
    hover_pending: bool,
    /// Whether that cursor is over the 3D viewport (else the hover is cleared, no pick).
    hover_over_viewport: bool,
    /// Frames that ran the 3D passes / only composited the cached 3D frame.
    frames_3d: u64,
    frames_composite: u64,
    /// Settings "Max Framerate": when the next frame may be drawn.
    pacer: frame_pacing::FramePacer,
    /// A still left press over the viewport that opens the hover list when held,
    /// with the selection from before the press (restored when it fires).
    long_press: Option<(hover_list::LongPress, hover_list::SelectionSnapshot)>,
    /// The left release that ends a fired long press is not a click.
    swallow_left_release: bool,
    /// Browser: the connection has no thread of its own and works when this is called.
    pump: Option<Box<dyn FnMut()>>,
    #[cfg(target_arch = "wasm32")]
    web: WebStart,
}

/// Browser only: the page's canvas and the graphics that are still starting (the browser
/// answers later; a program in a page cannot wait).
#[cfg(target_arch = "wasm32")]
struct WebStart {
    canvas: web_sys::HtmlCanvasElement,
    gpu: std::rc::Rc<std::cell::RefCell<Option<GpuWindowContext>>>,
    wake: std::rc::Rc<dyn Fn()>,
}

/// Mesh bytes uploaded to the GPU per frame at most (big imports stream over several frames).
const MESH_UPLOAD_BUDGET_BYTES: u64 = 48 << 20;

fn transform_mate_frame(mat: glam::Mat4, mf: &inventia_math::MateFrame) -> inventia_math::MateFrame {
    let o = Vec3::new(mf.origin_local_mm[0] as f32, mf.origin_local_mm[1] as f32, mf.origin_local_mm[2] as f32);
    let z = Vec3::new(mf.z_axis_local[0] as f32, mf.z_axis_local[1] as f32, mf.z_axis_local[2] as f32);
    let x = Vec3::new(mf.x_axis_local[0] as f32, mf.x_axis_local[1] as f32, mf.x_axis_local[2] as f32);
    let o_w = mat.transform_point3(o);
    let z_w = mat.transform_vector3(z).normalize_or_zero();
    let x_w = mat.transform_vector3(x).normalize_or_zero();
    inventia_math::MateFrame {
        origin_local_mm: [o_w.x as f64, o_w.y as f64, o_w.z as f64],
        z_axis_local: [z_w.x as f64, z_w.y as f64, z_w.z as f64],
        x_axis_local: [x_w.x as f64, x_w.y as f64, x_w.z as f64],
    }
}

impl StudioApp {
    fn new(
        rpc: RpcClientHandle,
        server_addr: &str,
        pump: Option<Box<dyn FnMut()>>,
        #[cfg(target_arch = "wasm32")] web: WebStart,
    ) -> Self {
        let launcher = LauncherState::load();
        let mut ui_state = ClientUiState::new(server_addr);
        ui_state.cloud.in_browser = crate::platform::IS_WEB;
        let camera = OrbitCamera {
            orthographic: launcher.settings.default_orthographic,
            ..Default::default()
        };
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            tour: None,
            gpu: None,
            rpc,
            ui_state,
            camera,
            launcher,
            telemetry: ProfilerTelemetry::new(),
            profiler_win: None,
            watch: crate::platform::watch_interface(),
            cursor_px: Vec2::ZERO,
            lmb_down: false,
            rmb_down: false,
            mmb_down: false,
            modifiers: ModifiersState::default(),
            needs_redraw: true,
            last_interaction_time: web_time::Instant::now(),
            last_spectate_broadcast: web_time::Instant::now(),
            last_broadcast_camera: None,
            remote_view: None,
            applied_theme: None,
            window_title: String::new(),
            viewport_scene: scene_sync::ViewportScene::new(),
            hover_pending: false,
            hover_over_viewport: false,
            frames_3d: 0,
            frames_composite: 0,
            pacer: frame_pacing::FramePacer::default(),
            long_press: None,
            swallow_left_release: false,
            pump,
            #[cfg(target_arch = "wasm32")]
            web,
        }
    }

    /// Lets a connection without a thread send and receive (browser).
    fn pump_link(&mut self) {
        if let Some(pump) = &mut self.pump {
            pump();
        }
    }

    /// The graphics are ready: show what is in use and draw the first frame.
    fn attach_gpu(&mut self, gpu: GpuWindowContext) {
        self.telemetry.adapter_label = format!("{} ({})", gpu.adapter_name, gpu.backend_name);
        // Settings shows the GPU in use, the list and any fallback (never silent).
        self.launcher.gpu = launcher::GpuStatus {
            active: gpu.adapter_name.clone(),
            backend: gpu.backend_name.clone(),
            available: gpu.adapter_names.clone(),
            started_with: self.launcher.settings.gpu_adapter.clone(),
            note: gpu.adapter_note.clone(),
        };
        if let Some(note) = &gpu.adapter_note {
            self.ui_state.status_banner = note.clone();
        }
        gpu.window.request_redraw();
        self.gpu = Some(gpu);
        self.ui_state.geometry_dirty = true;
        self.ui_state.overlay_dirty = true;
        self.needs_redraw = true;
    }

    fn drain_network(&mut self) {
        self.pump_link();
        let t0 = web_time::Instant::now();
        let mut had_event = false;
        while let Some(evt) = self.rpc.try_recv() {
            self.needs_redraw = true;
            had_event = true;
            match evt {
                NetEvent::Connected { addr } => {
                    self.ui_state.connected = true;
                    self.ui_state.status_banner = format!("Connected to {addr}");
                    // The node's vault is authoritative: never re-upload a local copy here.
                    self.ui_state.cloud.on_connected(&self.rpc);
                    let lost = self.rpc.take_lost_changes();
                    if lost > 0 {
                        let text = format!("The connection was lost before {lost} of your changes got through; check them");
                        self.ui_state.cloud.toast(crate::collab::state::ToastKind::Error, text);
                    }
                }
                NetEvent::SignInRequired { addr, error } => {
                    self.ui_state.connected = false;
                    self.ui_state.status_banner = format!("Sign in to the node at {addr}");
                    self.ui_state.cloud.on_node_sign_in_required(&addr, error);
                }
                NetEvent::NodeSignedIn { addr, user } => {
                    self.ui_state.cloud.on_node_signed_in(&addr, &user);
                }
                NetEvent::Disconnected { reason } => {
                    self.ui_state.connected = false;
                    self.ui_state.work = None;
                    self.ui_state.cloud.node_link_error = Some(reason.clone());
                    self.ui_state.status_banner = reason;
                    self.ui_state.cloud.on_disconnected();
                }
                NetEvent::Response(resp) => {
                    self.ui_state.connected = true;
                    match resp {
                        ServerResponse::Pong { kernel_version, protocol_version } => {
                            if protocol_version != inventia_protocol::WIRE_PROTOCOL_VERSION {
                                self.ui_state.status_banner = inventia_protocol::other_version(protocol_version, inventia_protocol::WIRE_PROTOCOL_VERSION);
                                self.launcher.updates.check(&self.launcher.settings.update_manifest_url, true);
                                self.ui_state.connected = false;
                            }
                            self.ui_state.snapshot.kernel_version = kernel_version;
                        }
                        ServerResponse::Snapshot(snap) => {
                            self.telemetry.record_counts(
                                snap.scene.positions_mm.len() / 3,
                                snap.scene.edges.len(),
                                snap.parts.len(),
                            );
                            self.telemetry.update_server_metrics(snap.epoch, &snap.metrics);
                            self.telemetry.log_event(format!("Snapshot epoch {} ({:.1} ms)", snap.epoch, snap.metrics.total_ms));
                            if snap.active_tab_id != self.ui_state.snapshot.active_tab_id {
                                if self.ui_state.snapshot.active_tab_id != 0 {
                                    self.ui_state.tab_cameras.insert(self.ui_state.snapshot.active_tab_id, self.camera.clone());
                                }
                                if let Some(saved_cam) = self.ui_state.tab_cameras.get(&snap.active_tab_id) {
                                    self.camera = saved_cam.clone();
                                }
                                self.ui_state.exit_isolate_mode(&self.rpc);
                                // Ids of another tab mean nothing here: drop selection, hover,
                                // measure, drags and the tab-local section view.
                                assembly_drag::cancel_drag(&mut self.ui_state, &self.rpc);
                                self.ui_state.clear_all_selection();
                                self.ui_state.on_tab_switched(snap.active_tab_id);
                            }
                            self.ui_state.cloud.on_snapshot(&snap, &self.rpc);
                            // An error that is gone takes its message along.
                            if let Some(old) = self.ui_state.snapshot.last_error.as_ref().filter(|_| snap.last_error != self.ui_state.snapshot.last_error) {
                                self.ui_state.cloud.toasts.retain(|t| t.text != *old);
                            }
                            if snap.active_tab_id == self.ui_state.snapshot.active_tab_id
                                && snap.last_error != self.ui_state.snapshot.last_error
                                && let Some(e) = &snap.last_error
                            {
                                self.ui_state.cloud.toast(crate::collab::state::ToastKind::Error, e.clone());
                            }
                            self.ui_state.plane_resize.on_snapshot(snap.epoch);
                            self.ui_state.snapshot = *snap;
                            self.ui_state.prune_stale_selection();
                            // [viewport] keep optimistic drag poses over stale server frames.
                            assembly_drag::reconcile_after_server_update(&mut self.ui_state);
                            self.viewport_scene.on_snapshot_replaced();
                            self.ui_state.update_cached_tab_from_snapshot();
                            // View only: the viewer's local display changes stay on top.
                            self.ui_state.reapply_local_view();
                            self.ui_state.refresh_sketch_refs();
                            self.launcher.live_clients = self.ui_state.snapshot.connected_clients;
                            self.launcher.live_feature_count = self.ui_state.snapshot.features.len();
                            self.launcher.live_tab_count = self.ui_state.snapshot.tabs.len();
                            self.ui_state.geometry_dirty = true;
                            self.ui_state.overlay_dirty = true;
                        }
                        ServerResponse::PreviewUpdated { preview_mesh, preview_is_cut, eval_ms, .. } => {
                            self.ui_state.snapshot.preview_mesh = preview_mesh;
                            self.ui_state.snapshot.preview_is_cut = preview_is_cut;
                            self.ui_state.overlay_dirty = true;
                            self.telemetry.record_preview_eval(eval_ms);
                        }
                        ServerResponse::StepExported { path, bytes_written } => {
                            self.ui_state.status_banner = format!("Exported {path} ({bytes_written} B)");
                        }
                        // A server elsewhere sends the file back (browser): save it here.
                        ServerResponse::FileExported { name, bytes } => {
                            self.ui_state.status_banner = match crate::platform::save_file(&name, &bytes) {
                                Ok(()) => format!("Exported {name} ({} B)", bytes.len()),
                                Err(e) => format!("Export failed: {e}"),
                            };
                        }
                        ServerResponse::Error { message } => {
                            self.ui_state.status_banner = format!("Server error: {message}");
                            assembly_drag::on_server_error(&mut self.ui_state);
                            // A rejected resize must not keep its optimistic size.
                            self.ui_state.plane_resize.pending = None;
                            self.ui_state.cloud.on_server_error(&message);
                        }
                        ServerResponse::Cloud(resp) => {
                            self.ui_state.cloud.apply_cloud_response(resp, &self.rpc);
                        }
                        // Node <-> hub traffic; never addressed to a desktop client.
                        ServerResponse::Sync(_) => {}
                        // Web gateway only (the desktop talks to a node directly).
                        ServerResponse::GatewaySignedIn { .. } => {}
                        ServerResponse::Progress(p) => self.ui_state.work = p,
                        // Asked for by agent tools only.
                        ServerResponse::BodiesInspected { .. } => {}
                        ServerResponse::ReplicateReport { created_instance_ids, skipped, skipped_edges } => {
                            replicate::on_report(&mut self.ui_state, created_instance_ids, skipped, skipped_edges);
                        }
                        // [wire] Meshes this client lacked (already stored by the reader thread):
                        // swap them into the stubbed parts, the scene picks them up on sync.
                        ServerResponse::Meshes { meshes } => {
                            if mesh_store::patch_stubs(&mut self.ui_state.snapshot, &meshes) {
                                if let Some(dlg) = &mut self.ui_state.assembly_replicate_dialog {
                                    dlg.invalidate_caches();
                                }
                                self.viewport_scene.on_snapshot_replaced();
                                self.ui_state.refresh_sketch_refs();
                                self.ui_state.geometry_dirty = true;
                                self.ui_state.overlay_dirty = true;
                            }
                        }
                        // [wire] Assembly drag frame: poses only (no geometry, no snapshot).
                        ServerResponse::InstancePosesUpdated { tab_id, poses, .. } => {
                            if mesh_store::apply_instance_poses(&mut self.ui_state.snapshot, tab_id, &poses) {
                                // [viewport] keep optimistic drag poses over stale server frames.
                                assembly_drag::reconcile_after_server_update(&mut self.ui_state);
                                self.ui_state.reapply_local_view();
                                self.ui_state.geometry_dirty = true;
                                self.ui_state.overlay_dirty = true;
                            }
                        }
                        ServerResponse::PartAppearanceUpdated { parts, .. } => {
                            for a in parts {
                                if let Some(part) = self.ui_state.snapshot.parts.iter_mut().find(|p| p.part_id == a.part_id) {
                                    part.color_rgba = a.color_rgba;
                                    part.transparent = a.transparent;
                                    part.visible = a.visible;
                                    part.name = a.name;
                                }
                            }
                            self.ui_state.reapply_local_view();
                            self.ui_state.geometry_dirty = true;
                        }
                        ServerResponse::Materials(list) => self.ui_state.own_materials = list,
                        ServerResponse::PeersListUpdated {
                            peers,
                            your_client_id,
                            spectator_count_for_you,
                        } => {
                            if let Some(id) = self.ui_state.spectating_client_id
                                && !peers.iter().any(|p| p.client_id == id)
                            {
                                self.ui_state.spectating_client_id = None;
                                self.remote_view = None;
                                self.ui_state.status_message = "Who you were following left the document".into();
                            }
                            if spectator_count_for_you > self.ui_state.spectator_count_for_you {
                                // Somebody new watches: tell them where we are now.
                                self.last_broadcast_camera = None;
                            }
                            self.ui_state.my_client_id = your_client_id;
                            self.ui_state.connected_peers = peers;
                            self.ui_state.spectator_count_for_you = spectator_count_for_you;
                        }
                        ServerResponse::SpectateFrame {
                            source_client_id,
                            tab_id,
                            eye_mm,
                            target_mm,
                            ortho_scale,
                            is_ortho,
                            cursor_world_mm,
                            ..
                        } => {
                            if self.ui_state.spectating_client_id == Some(source_client_id) {
                                self.follow(RemoteView { tab_id, eye_mm, target_mm, ortho_scale, is_ortho, cursor_world_mm });
                            }
                        }
                    }
                }
            }
        }
        self.process_cloud_effects();
        self.show_remote_view();
        if had_event {
            self.last_interaction_time = web_time::Instant::now();
        }
        self.broadcast_viewport_if_needed();
        // Answers may have led to new requests: send them now, not with the next event.
        self.pump_link();
        self.telemetry.record_span("network_drain", t0.elapsed().as_secs_f64() * 1000.0);
    }

    /// Takes over a remote viewport (spectating a peer / following a collaborator): asks for its
    /// tab once; the camera follows when the tab is here.
    fn follow(&mut self, view: RemoteView) {
        let asked = self.remote_view.as_ref().is_some_and(|v| v.tab_id == view.tab_id);
        if !asked && self.ui_state.snapshot.active_tab_id != view.tab_id {
            self.rpc.send(ClientRequest::SelectTab { tab_id: view.tab_id });
        }
        self.remote_view = Some(view);
    }

    fn show_remote_view(&mut self) {
        let here = self.ui_state.snapshot.active_tab_id;
        let Some(RemoteView { eye_mm, target_mm, ortho_scale, is_ortho, cursor_world_mm, .. }) = self.remote_view.take_if(|v| v.tab_id == here) else { return };
        let eye = Vec3::new(eye_mm[0] as f32, eye_mm[1] as f32, eye_mm[2] as f32);
        let target = Vec3::new(target_mm[0] as f32, target_mm[1] as f32, target_mm[2] as f32);
        let dist = (eye - target).length();
        self.camera.target = target;
        if dist > 0.01 {
            self.camera.distance_mm = dist;
            self.camera.set_view_direction(eye - target);
        } else if ortho_scale > 0.01 {
            self.camera.distance_mm = ortho_scale as f32;
        }
        self.camera.orthographic = is_ortho;
        self.ui_state.spectated_cursor_world_mm = cursor_world_mm;
        self.ui_state.overlay_dirty = true;
    }

    /// Applies effects queued by `CloudState::apply_cloud_response`.
    fn process_cloud_effects(&mut self) {
        if self.ui_state.cloud.effects.is_empty() {
            return;
        }
        for effect in std::mem::take(&mut self.ui_state.cloud.effects) {
            match effect {
                CloudEffect::EnterWorkspace { name, doc_changed } => {
                    if doc_changed {
                        assembly_drag::cancel_drag(&mut self.ui_state, &self.rpc);
                        self.ui_state.work = None;
                        self.ui_state.clear_all_selection();
                        self.ui_state.on_document_switched();
                        self.viewport_scene.on_snapshot_replaced();
                        self.ui_state.close_all_dialogs(&self.rpc);
                        self.ui_state.active_sketch = None;
                        self.ui_state.tab_cameras.clear();
                        self.ui_state.history_cameras.clear();
                        self.ui_state.geometry_dirty = true;
                        self.ui_state.overlay_dirty = true;
                    }
                    self.launcher.project_name = name;
                    self.launcher.current_project_path = None;
                    self.launcher.in_launcher = false;
                }
                CloudEffect::DocumentClosed => {
                    self.ui_state.work = None;
                    // View-only local changes end with the document.
                    self.ui_state.local_view.clear();
                    self.rpc.set_view_only(false);
                    self.launcher.in_launcher = true;
                }
                CloudEffect::FollowCamera(p) => {
                    self.follow(RemoteView {
                        tab_id: p.tab_id,
                        eye_mm: p.eye_mm,
                        target_mm: p.target_mm,
                        ortho_scale: p.ortho_scale,
                        is_ortho: p.is_ortho,
                        cursor_world_mm: p.cursor_world_mm,
                    });
                }
            }
        }
        self.needs_redraw = true;
    }

    fn broadcast_viewport_if_needed(&mut self) {
        // Viewport is shared at 25 Hz while someone spectates us, and at 4 Hz while a hub
        // document is open (the node turns it into presence for remote collaborators).
        let shared_doc = !self.launcher.in_launcher
            && self
                .ui_state
                .cloud
                .open_doc
                .as_ref()
                .is_some_and(|d| d.remote_id != inventia_protocol::cloud::LOCAL_REMOTE_ID);
        let interval_ms = if self.ui_state.spectator_count_for_you > 0 { 40 } else { 250 };
        if (self.ui_state.spectator_count_for_you > 0 || shared_doc)
            && self.last_spectate_broadcast.elapsed() >= std::time::Duration::from_millis(interval_ms)
        {
            let cam_changed = self.last_broadcast_camera.as_ref().is_none_or(|(tab, c)| {
                *tab != self.ui_state.snapshot.active_tab_id
                    || (c.target - self.camera.target).length() > 0.01
                    || (c.distance_mm - self.camera.distance_mm).abs() > 0.01
                    || (c.yaw_rad - self.camera.yaw_rad).abs() > 0.005
                    || (c.pitch_rad - self.camera.pitch_rad).abs() > 0.005
                    || c.orthographic != self.camera.orthographic
            });
            if cam_changed {
                let eye = self.camera.eye_position();
                let (_, up, _) = self.camera.basis();
                self.rpc.send(ClientRequest::SendViewportState {
                    tab_id: self.ui_state.snapshot.active_tab_id,
                    eye_mm: [eye.x as f64, eye.y as f64, eye.z as f64],
                    target_mm: [self.camera.target.x as f64, self.camera.target.y as f64, self.camera.target.z as f64],
                    up: [up.x as f64, up.y as f64, up.z as f64],
                    ortho_scale: self.camera.distance_mm as f64,
                    is_ortho: self.camera.orthographic,
                    cursor_world_mm: None,
                });
                self.last_broadcast_camera = Some((self.ui_state.snapshot.active_tab_id, self.camera.clone()));
                self.last_spectate_broadcast = web_time::Instant::now();
            }
        }
    }

    /// Runs the coalesced hover pick for the latest cursor position (at most once per frame,
    /// and before any click so selection sees fresh hover state).
    fn flush_hover(&mut self) {
        if !self.hover_pending {
            return;
        }
        self.hover_pending = false;
        if self.lmb_down || self.rmb_down || self.mmb_down || self.launcher.in_launcher {
            return;
        }
        // A new snapshot dropped the fast pick scene: make the new one first. Without it every
        // triangle of the assembly is tested.
        if scene_sync::current_pick_scene().is_none() && self.sync_retained_scene() {
            self.ui_state.overlay_dirty = true;
        }
        let vp_size = self.viewport_size();
        let t0 = web_time::Instant::now();
        frame3d::update_viewport_hover(&mut self.ui_state, self.hover_over_viewport, &self.camera, self.cursor_px, vp_size);
        self.telemetry.record_span("picking", t0.elapsed().as_secs_f64() * 1000.0);
    }

    /// A left press held still over the viewport opens the hover list at the press
    /// point (what the press did is undone, its release is not a click).
    fn fire_long_press(&mut self) {
        let due = self.long_press.as_ref().is_some_and(|(lp, _)| lp.due(web_time::Instant::now()));
        if !due || !self.lmb_down {
            return;
        }
        let Some((_, before)) = self.long_press.take() else { return };
        if let Some(g) = &self.gpu {
            self.ui_state.pixels_per_point = g.egui_ctx.pixels_per_point();
        }
        let cursor = viewport_input::ViewportCursor { cursor_px: self.cursor_px, vp_size: self.viewport_size() };
        hover_list::open_from_long_press(&mut self.viewport_scene, &mut self.ui_state, &self.rpc, &self.camera, before, cursor);
        self.swallow_left_release = true;
        self.needs_redraw = true;
    }

    /// The cursor is over the 3D viewport (not over a panel, window or the view cube).
    fn pointer_over_viewport(&self) -> bool {
        let Some(gpu) = &self.gpu else { return false };
        let ppp = gpu.egui_ctx.pixels_per_point().max(0.01);
        let pos = egui::pos2(self.cursor_px.x / ppp, self.cursor_px.y / ppp);
        frame3d::pointer_over_viewport(&gpu.egui_ctx, self.ui_state.viewport_rect, pos)
    }

    fn viewport_size(&self) -> Vec2 {
        self.gpu
            .as_ref()
            .map(|g| Vec2::new(g.surface_config.width as f32, g.surface_config.height as f32))
            .unwrap_or(Vec2::new(1280.0, 720.0))
    }

    /// Retained scene maintenance: collects finished mesh jobs, re-resolves drawables when
    /// the scene is dirty (`O(drawables)`, instance-record writes only), streams ready meshes
    /// to the GPU under a byte budget, and publishes the pick scene. Returns `true` if the
    /// drawables were re-synced.
    fn sync_retained_scene(&mut self) -> bool {
        let dragging = self.lmb_down
            || self.ui_state.gizmo_drag.is_some()
            || self.ui_state.active_direct_instance_drag.is_some();
        let Some(gpu) = &mut self.gpu else { return false };
        let t0 = web_time::Instant::now();
        let vs = &mut self.viewport_scene;
        vs.scene.set_chunk_limits(gpu.cad_renderer.chunk_limits());
        vs.scene.poll_workers();
        let synced = self.ui_state.geometry_dirty || vs.scene.needs_resync();
        if synced {
            vs.sync(&self.ui_state);
        }
        gpu.cad_renderer.sync_retained_scene(&gpu.device, &gpu.queue, &mut vs.scene, MESH_UPLOAD_BUDGET_BYTES);
        gpu.cad_renderer.set_instance_highlight(scene_sync::instance_highlight(&vs.scene, &self.ui_state));
        vs.publish_pick_scene(!dragging, &self.ui_state.section_view);
        if synced {
            self.telemetry.record_span("scene_sync", t0.elapsed().as_secs_f64() * 1000.0);
        }
        self.telemetry.record_scene_stats(vs.scene.stats(), gpu.cad_renderer.scene_frame_stats());
        synced
    }

    fn rebuild_gpu_scene_if_dirty(&mut self) {
        let scene_synced = self.sync_retained_scene();
        // Section caps depend on the scene, so a scene change also refreshes the overlay
        // while the section view is on.
        let caps_stale = scene_synced && self.ui_state.section_view.enabled;
        if !self.ui_state.geometry_dirty && !self.ui_state.overlay_dirty && !caps_stale {
            return;
        }
        let Some(gpu) = &mut self.gpu else { return; };
        let t0 = web_time::Instant::now();

        let saved_sketches: Vec<&SketchData> = self.ui_state.snapshot.features.iter().filter_map(|f| match f {
            FeatureNode::Sketch(s) => Some(s),
            _ => None,
        }).collect();

        let mut custom_planes_storage: Vec<PlaneData> = self.ui_state.snapshot.features.iter().filter_map(|f| match f {
            FeatureNode::Plane(p) => Some(p.clone()),
            _ => None,
        }).collect();
        for p in &mut custom_planes_storage {
            plane_resize::apply_user_override(&self.ui_state, p);
        }
        let datum_display = plane_resize::effective_datum_display(&self.ui_state);

        if let Some(dlg) = &self.ui_state.plane_dialog {
            let frame = dlg.base.frame().offset_and_tilted(dlg.offset_mm, dlg.tilt_u_deg, dlg.tilt_v_deg);
            let ephemeral_id = dlg.editing_feature_id.unwrap_or(0);
            if let Some(existing) = custom_planes_storage.iter_mut().find(|p| p.id == ephemeral_id && ephemeral_id != 0) {
                existing.frame = frame; existing.offset_mm = dlg.offset_mm;
                existing.tilt_u_deg = dlg.tilt_u_deg; existing.tilt_v_deg = dlg.tilt_v_deg;
            } else {
                custom_planes_storage.push(PlaneData {
                    id: ephemeral_id, name: dlg.name.clone(), mode: PlaneCreationMode::default(), base: dlg.base.clone(), offset_mm: dlg.offset_mm,
                    offset_expr: None, tilt_u_deg: dlg.tilt_u_deg, tilt_v_deg: dlg.tilt_v_deg, frame, visible: true,
                    display_size_mm: None,
                });
            }
        }

        let custom_planes: Vec<&PlaneData> = custom_planes_storage.iter().collect();
        let picked_regions = self.ui_state.modelling_dialog.as_ref().map(|d| d.regions());
        let selected_regions: &[RegionRef] = if let Some(r) = &picked_regions {
            r
        } else if let Some(dlg) = &self.ui_state.extrude_dialog {
            &dlg.selected_regions
        } else if let Some(dlg) = &self.ui_state.revolve_dialog {
            &dlg.selected_regions
        } else {
            &self.ui_state.selected_regions
        };

        let preview = self.ui_state.active_sketch.as_ref().map(|s| s.preview_segments()).unwrap_or_default();
        let empty_curves = Vec::new();
        let empty_points = Vec::new();
        let empty_inf = Vec::new();
        let (sel_c, sel_p, inf_l) = if let Some(s) = &self.ui_state.active_sketch {
            (&s.selected_curves[..], &s.selected_points[..], &s.inference_lines[..])
        } else {
            (&empty_curves[..], &empty_points[..], &empty_inf[..])
        };

        let gizmo_state = if self.ui_state.snapshot.is_assembly {
            self.ui_state.selected_instance_id.and_then(|inst_id| {
                let inst = self.ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id)?;
                let part_bounds = scene_sync::catalog_entry_for_instance(&self.ui_state.snapshot.part_catalog, inst)
                    .and_then(|c| c.part.mesh.bounds)
                    .or_else(|| self.ui_state.snapshot.parts.iter().find(|p| p.part_id == inst.source_part_id).and_then(|p| p.mesh.bounds));
                let local_center = if let Some((pid, p)) = self.ui_state.gizmo_pivot_override_local && pid == inst.instance_id {
                    Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
                } else {
                    part_bounds.map(|b| b.center()).unwrap_or(Vec3::ZERO)
                };
                let mat = inspector_panels::assembly_instance_matrix(inst);
                let world_center = mat.transform_point3(local_center);
                let arrow_len = (0.16 * self.camera.distance_mm).max(10.0);
                Some(([world_center.x, world_center.y, world_center.z], arrow_len, self.ui_state.hovered_gizmo_axis))
            })
        } else {
            None
        };

        let mut selected_constraints_merged: Vec<usize> = self.ui_state.sketch_selected_constraints.clone();
        if let Some(s) = &self.ui_state.active_sketch {
            for &idx in &s.selected_constraints {
                if !selected_constraints_merged.contains(&idx) {
                    selected_constraints_merged.push(idx);
                }
            }
        }

        let (_, _, hovered_edge_key) = frame3d::overlay_highlight_keys(&self.ui_state);
        let hovered_edge_encoded = (hovered_edge_key != 0).then_some(hovered_edge_key);
        // Overlay-only ids (Part Studio); instanced geometry highlights via the scene.
        let part_only = !self.ui_state.snapshot.is_assembly;
        let selected_face_keys: Vec<u32> =
            if part_only { self.ui_state.selected_faces.iter().map(|k| k.face_id).collect() } else { Vec::new() };
        let selected_edge_keys: Vec<u32> =
            if part_only { self.ui_state.selected_edges.iter().map(|k| k.edge_id).collect() } else { Vec::new() };

        let active_mate_references_3d = overlay_mate_references_3d(&self.ui_state);

        let selected_mate_references = selected_mate_references_3d(&self.ui_state);

        let world_hovered_mate_reference = self.ui_state.hovered_mate_reference.map(|(inst_or_part_id, local_frame)| {
            if self.ui_state.snapshot.is_assembly && inst_or_part_id != 0 {
                if let Some(inst) = self.ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_or_part_id) {
                    let mat = inventia_render::assembly_instance_matrix(inst);
                    transform_mate_frame(mat, &local_frame)
                } else {
                    local_frame
                }
            } else {
                local_frame
            }
        });

        let overlay = SketchOverlayInput {
            active_sketch: self.ui_state.active_sketch.as_ref().map(|s| &s.sketch),
            preview_segments: &preview,
            cursor_uv: self.ui_state.active_sketch.as_ref().and_then(|s| s.cursor_uv),
            show_datums: self.ui_state.show_datums,
            datum_display: &datum_display,
            hovered_datum: self.ui_state.hovered_datum,
            selected_datum: self.ui_state.selected_datum,
            parts: &self.ui_state.snapshot.parts,
            selected_part_id: self.ui_state.selected_part_id,
            preview_mesh: overlay_preview_mesh(&self.ui_state),
            preview_is_cut: self.ui_state.snapshot.preview_is_cut,
            custom_planes: &custom_planes,
            hovered_custom_plane: self.ui_state.hovered_custom_plane,
            selected_custom_plane: self.ui_state.selected_custom_plane,
            selected_face_ids: &selected_face_keys,
            hovered_region: self.ui_state.hovered_region,
            selected_regions,
            selected_curves: sel_c,
            selected_points: sel_p,
            inference_lines: inf_l,
            hovered_constraint_idx: self.ui_state.active_sketch.as_ref().and_then(|s| s.hovered_constraint).or(self.ui_state.sketch_hovered_constraint),
            selected_constraint_indices: &selected_constraints_merged,
            hovered_edge_id: hovered_edge_encoded,
            selected_edge_ids: &selected_edge_keys,
            hovered_sketch_curve: self.ui_state.active_sketch.as_ref().and_then(|s| s.hovered_curve),
            hovered_sketch_point: self.ui_state.active_sketch.as_ref().and_then(|s| s.hovered_point),
            external_preview_lines: self.ui_state.active_sketch.as_ref().map(|s| &s.external_hover_lines[..]).unwrap_or(&[]),
            section_plane_card: if self.ui_state.section_view.enabled {
                let norm = inventia_math::DVec3::new(
                    self.ui_state.section_view.normal.x as f64,
                    self.ui_state.section_view.normal.y as f64,
                    self.ui_state.section_view.normal.z as f64,
                );
                Some(PlaneFrame3::from_origin_normal(norm * self.ui_state.section_view.offset_mm as f64, norm))
            } else {
                None
            },
            measure_line_mm: self.ui_state.measure_line_mm,
            // Part meshes and assembly instances are drawn by the retained instanced scene.
            assembly_instances: &[],
            selected_instance_id: self.ui_state.selected_instance_id,
            gizmo_state,
            hovered_vertex_mm: self.ui_state.hovered_vertex_mm,
            selected_vertices_mm: &self.ui_state.selected_vertices_mm,
            mate_references_3d: &active_mate_references_3d,
            hovered_mate_reference: world_hovered_mate_reference,
            selected_mate_references: &selected_mate_references,
            candidate_mate_points: self.ui_state.candidate_mate_points.clone(),
            candidate_mate_squares: Vec::new(),
            camera_distance_mm: self.camera.distance_mm,
            show_all_sketch_constraints: self.ui_state.show_all_sketch_constraints,
            hovered_sketch_curve_id: self.ui_state.active_sketch.as_ref().and_then(|s| s.hovered_curve),
            hovered_sketch_point_idx: self.ui_state.active_sketch.as_ref().and_then(|s| s.hovered_point),
            preview_is_construction: self.ui_state.active_sketch.as_ref().is_some_and(|s| {
                matches!(s.tool, SketchTool::Offset | SketchTool::LinearPattern | SketchTool::CircularPattern)
            }),
        };

        let caps = overlay.section_plane_card.map(|frame| self.viewport_scene.section_caps(&frame));
        let mut built = build_dynamic_overlay(&saved_sketches, &overlay, caps);
        // Colour-mapped simulation results and fixture / load glyphs (cached).
        if let Some(sim) = simulation_tab::overlay_geometry(&mut self.ui_state) {
            built.append(sim);
        }
        gpu.cad_renderer.upload_dynamic_overlay(&gpu.device, &built);
        self.ui_state.geometry_dirty = false;
        self.ui_state.overlay_dirty = false;
        self.telemetry.record_span("scene_build_upload", t0.elapsed().as_secs_f64() * 1000.0);
    }

    fn snap_radius_mm(&self) -> f64 {
        (f64::from(self.camera.distance_mm) * 0.012).clamp(1e-4, 500.0)
    }
}

impl ApplicationHandler<()> for StudioApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        if self.gpu.is_none() {
            let (slot, wake) = (self.web.gpu.clone(), self.web.wake.clone());
            GpuWindowContext::start_on_canvas(event_loop, self.web.canvas.clone(), self.launcher.settings.vsync, move |gpu| {
                *slot.borrow_mut() = Some(gpu);
                wake();
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.gpu.is_none() {
            let (w, h, title) = if self.launcher.in_launcher {
                (1360, 840, HOME_TITLE)
            } else {
                (1360, 840, "Inventia")
            };
            let gpu = GpuWindowContext::init_with_options(
                event_loop,
                title,
                w,
                h,
                self.launcher.settings.vsync,
                self.launcher.settings.gpu_adapter.as_deref(),
            );
            self.attach_gpu(gpu);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        #[cfg(target_arch = "wasm32")]
        {
            let started = self.web.gpu.borrow_mut().take();
            if let Some(gpu) = started {
                self.attach_gpu(gpu);
            }
            let events = crate::platform::take_clipboard_events();
            if let Some(gpu) = self.gpu.as_mut().filter(|_| !events.is_empty()) {
                gpu.egui_state.egui_input_mut().events.extend(events);
                self.needs_redraw = true;
            }
        }
        // Network wake-up: drain only; `about_to_wait` (next) paces the redraw.
        self.drain_network();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let watch = self.watch.clone();
        let _busy = watch.busy("answers of the server");
        self.drain_network();
        let LauncherState { updates, settings, .. } = &mut self.launcher;
        self.needs_redraw |= updates.poll(&settings.update_manifest_url);
        self.fire_long_press();
        let active_drag = self.lmb_down || self.rmb_down || self.mmb_down || self.ui_state.gizmo_drag.is_some() || self.ui_state.active_direct_instance_drag.is_some();
        let egui_delay = self.gpu.as_ref().map(|g| g.last_egui_repaint_delay).unwrap_or(std::time::Duration::from_secs(5));
        let animating = egui_delay < std::time::Duration::from_millis(100)
            || self.last_interaction_time.elapsed() < std::time::Duration::from_millis(350);

        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(mut tour), Some(gpu)) = (self.tour.take(), &self.gpu) {
            let (id, c) = (gpu.window.id(), &gpu.surface_config);
            let size = (f64::from(c.width), f64::from(c.height));
            for e in tour.next(web_time::Instant::now(), crate::tour::View { ui: &mut self.ui_state, rpc: &self.rpc, size }) {
                self.window_event(event_loop, id, e);
            }
            self.needs_redraw = true;
            self.tour = Some(tour);
        }

        // Keep frames coming while meshes stream in from the ingestion workers.
        let streaming = self.viewport_scene.scene.is_busy();
        let wants_frame = self.needs_redraw
            || self.hover_pending
            || self.ui_state.geometry_dirty
            || self.ui_state.overlay_dirty
            || active_drag
            || animating
            || streaming;
        // The Max Framerate setting caps every frame (drags too); read each time so a
        // change applies at once.
        let pacing = self.pacer.plan(
            self.launcher.settings.max_fps,
            web_time::Instant::now(),
            wants_frame,
            active_drag,
            egui_delay,
        );
        if pacing.redraw_now {
            if let Some(gpu) = &self.gpu {
                gpu.window.request_redraw();
            }
            self.needs_redraw = false;
        }
        event_loop.set_control_flow(match pacing.flow {
            frame_pacing::Flow::Poll => ControlFlow::Poll,
            frame_pacing::Flow::WaitUntil(t) => ControlFlow::WaitUntil(t),
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        let watch = self.watch.clone();
        let _busy = watch.busy(if matches!(event, WindowEvent::RedrawRequested) { "drawing" } else { "input or a file window" });
        if let Some(pwin) = &mut self.profiler_win
            && window_id == pwin.window_id()
        {
            match event {
                WindowEvent::CloseRequested => {
                    self.profiler_win = None;
                    self.telemetry.open_separate_window = false;
                }
                WindowEvent::RedrawRequested => {
                    if let Some(gpu) = &self.gpu {
                        pwin.render(gpu, |ctx| self.telemetry.draw_profiler_ui(ctx));
                    }
                }
                _ => {
                    if let Some(gpu) = &self.gpu {
                        let _ = pwin.on_window_event(gpu, &event);
                        pwin.request_redraw();
                    }
                }
            }
            return;
        }

        self.drain_network();
        // egui pastes text only.
        #[cfg(not(target_arch = "wasm32"))]
        if let (WindowEvent::KeyboardInput { event: key, .. }, Some(gpu)) = (&event, &self.gpu)
            && key.state == ElementState::Pressed
            && !key.repeat
            && key.physical_key == PhysicalKey::Code(KeyCode::KeyV)
            && (if cfg!(target_os = "macos") { self.modifiers.super_key() } else { self.modifiers.control_key() })
        {
            self.ui_state.assistant.paste_picture(&gpu.egui_ctx);
        }
        let egui_consumed = if let Some(gpu) = &mut self.gpu {
            #[cfg(target_arch = "wasm32")]
            let before = gpu.egui_state.egui_input().events.len();
            let consumed = gpu.egui_state.on_window_event(&gpu.window, &event).consumed;
            // The page's own clipboard events do this in a browser (`platform::listen`); egui's
            // key handling would copy and paste a second time, from a private clipboard.
            #[cfg(target_arch = "wasm32")]
            {
                let events = &mut gpu.egui_state.egui_input_mut().events;
                let added = events.split_off(before.min(events.len()));
                events.extend(added.into_iter().filter(|e| !matches!(e, egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_))));
            }
            consumed
        } else {
            false
        };
        // A Drawing tab is all egui (the sheet covers the viewport): no 3D picking,
        // navigation or modelling shortcuts.
        let egui_consumed = egui_consumed || drawing_tab::is_drawing_tab(&self.ui_state.snapshot);
        // egui answers from where the pointer was in the last frame. In a slow frame a click can
        // follow its move at once: over a panel or window it must not reach the model behind.
        let press = matches!(event, WindowEvent::MouseInput { state: ElementState::Pressed, .. } | WindowEvent::MouseWheel { .. });
        let egui_consumed = egui_consumed || press && !self.pointer_over_viewport();

        if egui_consumed {
            self.last_interaction_time = web_time::Instant::now();
            self.needs_redraw = true;
        }

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Focused(true) => {
                self.needs_redraw = true;
            }
            WindowEvent::Focused(false) => {
                // A release outside the window never arrives: drop every button / drag state.
                self.lmb_down = false;
                self.rmb_down = false;
                self.mmb_down = false;
                self.ui_state.orbit_nav.end_gesture();
                self.ui_state.right_mouse_down_pos = None;
                self.ui_state.box_select = None;
                self.ui_state.viewport_left_pressed = false;
                self.ui_state.dragging_section_arrow = None;
                self.ui_state.plane_resize.drag = None;
                self.ui_state.ctrl_held = false;
                self.ui_state.shift_held = false;
                self.modifiers = ModifiersState::default();
                assembly_drag::cancel_drag(&mut self.ui_state, &self.rpc);
                self.needs_redraw = true;
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                self.ui_state.ctrl_held = self.modifiers.control_key() || self.modifiers.super_key();
                self.ui_state.shift_held = self.modifiers.shift_key();
                self.last_interaction_time = web_time::Instant::now();
                self.needs_redraw = true;
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu { gpu.resize(size.width, size.height); }
                self.needs_redraw = true;
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.needs_redraw = true;
                self.last_interaction_time = web_time::Instant::now();
                let next_px = Vec2::new(position.x as f32, position.y as f32);
                let delta = next_px - self.cursor_px;
                self.cursor_px = next_px;
                let vp_size = self.gpu.as_ref().map(|g| Vec2::new(g.surface_config.width as f32, g.surface_config.height as f32)).unwrap_or(Vec2::new(1280.0, 720.0));

                if self.rmb_down {
                    if delta.length() > 1.2 {
                        self.ui_state.right_mouse_dragged = true;
                    }
                    if let Some(down_pos) = self.ui_state.right_mouse_down_pos {
                        let d = (next_px - Vec2::new(down_pos[0], down_pos[1])).length();
                        if d > 3.0 {
                            self.ui_state.right_mouse_dragged = true;
                        }
                    }
                }

                if !egui_consumed && !self.launcher.in_launcher {
                    let is_pan = match self.launcher.settings.control_schema {
                        ControlSchema::Onshape => self.mmb_down || (self.rmb_down && self.modifiers.control_key()),
                        ControlSchema::SolidWorks => self.mmb_down && self.modifiers.control_key(),
                        ControlSchema::Fusion360 => self.mmb_down && !self.modifiers.shift_key(),
                    };
                    let is_orbit = match self.launcher.settings.control_schema {
                        ControlSchema::Onshape => self.rmb_down && !self.modifiers.control_key(),
                        ControlSchema::SolidWorks => self.mmb_down && !self.modifiers.control_key(),
                        ControlSchema::Fusion360 => self.mmb_down && self.modifiers.shift_key(),
                    };

                    if is_pan {
                        self.camera.pan(delta, vp_size);
                    } else if is_orbit {
                        // [viewport] orbit about the model point under the cursor (setting).
                        let about = self.launcher.settings.orbit_about_cursor;
                        view_nav::orbit_camera(&mut self.ui_state, &mut self.camera, self.cursor_px, delta, vp_size, about);
                    } else if self.lmb_down {
                        if self.long_press.as_ref().is_some_and(|(lp, _)| lp.moved(self.cursor_px)) {
                            self.long_press = None;
                        }
                        let rad = self.snap_radius_mm();
                        handle_viewport_left_drag(&mut self.ui_state, &self.rpc, &self.camera, self.cursor_px, vp_size, rad);
                    } else if !self.rmb_down && !self.mmb_down {
                        // Coalesced: the pick runs once per frame for the latest cursor, and
                        // only over the 3D viewport itself (over the tree or a window
                        // the hover is dropped, nothing behind the panel is picked).
                        self.hover_over_viewport = self.pointer_over_viewport();
                        self.hover_pending = true;
                    }
                } else if egui_consumed && !self.launcher.in_launcher && !self.lmb_down && !self.rmb_down && !self.mmb_down {
                    self.hover_over_viewport = false;
                    self.hover_pending = true;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // A press in the viewport closes the hover list and picks afresh.
                if state == ElementState::Pressed
                    && !egui_consumed
                    && self.ui_state.hover_list.take().is_some()
                {
                    frame3d::clear_viewport_hover(&mut self.ui_state);
                    self.hover_over_viewport = self.pointer_over_viewport();
                    self.hover_pending = true;
                }
                self.flush_hover();
                self.needs_redraw = true;
                self.last_interaction_time = web_time::Instant::now();
                let down = state == ElementState::Pressed;
                if button != MouseButton::Left {
                    self.ui_state.orbit_nav.end_gesture();
                }
                match button {
                    MouseButton::Right => {
                        self.rmb_down = down;
                        let egui_wants = self.gpu.as_ref().map(|g| g.egui_ctx.wants_pointer_input()).unwrap_or(false);
                        if down {
                            if !egui_consumed && !egui_wants && !self.launcher.in_launcher {
                                self.ui_state.right_mouse_down_pos = Some([self.cursor_px.x, self.cursor_px.y]);
                                self.ui_state.right_mouse_dragged = false;
                                self.ui_state.viewport_context_menu_pos = None;
                            } else {
                                self.ui_state.right_mouse_down_pos = None;
                                self.ui_state.right_mouse_dragged = true;
                            }
                        } else {
                            if self.ui_state.right_mouse_down_pos.is_some()
                                && !self.ui_state.right_mouse_dragged
                                && !egui_consumed
                                && !egui_wants
                                && !self.launcher.in_launcher
                            {
                                let vp_size = self.gpu.as_ref().map(|g| Vec2::new(g.surface_config.width as f32, g.surface_config.height as f32)).unwrap_or(Vec2::new(1280.0, 720.0));
                                if let Some(g) = &self.gpu {
                                    self.ui_state.pixels_per_point = g.egui_ctx.pixels_per_point();
                                }
                                viewport_input::handle_viewport_right_click(&mut self.ui_state, &self.camera, self.cursor_px, vp_size);
                                self.needs_redraw = true;
                            }
                            self.ui_state.right_mouse_down_pos = None;
                            self.ui_state.right_mouse_dragged = false;
                        }
                    }
                    MouseButton::Middle => self.mmb_down = down,
                    MouseButton::Left => {
                        let was_down = self.lmb_down;
                        self.lmb_down = down;
                        let rad = self.snap_radius_mm();
                        let vp_size = self.viewport_size();
                        if down {
                            self.swallow_left_release = false;
                            self.long_press = None;
                            if !egui_consumed && !self.launcher.in_launcher {
                                if self.pointer_over_viewport() {
                                    self.long_press = Some((
                                        hover_list::LongPress::new(web_time::Instant::now(), self.cursor_px),
                                        hover_list::SelectionSnapshot::capture(&self.ui_state),
                                    ));
                                }
                                handle_viewport_left_down(&mut self.ui_state, &self.rpc, &mut self.camera, self.cursor_px, vp_size, rad);
                            }
                        } else if std::mem::take(&mut self.swallow_left_release) {
                            // The release of a long press that opened the hover list.
                            self.long_press = None;
                        } else if was_down && !self.launcher.in_launcher {
                            self.long_press = None;
                            // Always finish a viewport interaction, even when the release lands
                            // on a UI panel (otherwise drags / box selections get stuck).
                            handle_viewport_left_up(&mut self.ui_state, &self.rpc, rad);
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::MouseWheel { delta, .. } if !egui_consumed && !self.launcher.in_launcher => {
                self.needs_redraw = true;
                self.last_interaction_time = web_time::Instant::now();
                let lines = match delta { MouseScrollDelta::LineDelta(_, y) => y, MouseScrollDelta::PixelDelta(p) => (p.y as f32) / 40.0 };
                if let Some(gpu) = &self.gpu {
                    let vp = Vec2::new(gpu.surface_config.width as f32, gpu.surface_config.height as f32);
                    // [viewport] zoom toward the model point under the cursor (setting).
                    view_nav::zoom_camera(&mut self.camera, lines, self.cursor_px, vp, self.launcher.settings.orbit_about_cursor);
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !egui_consumed && !self.launcher.in_launcher && event.state == ElementState::Pressed && !event.repeat => {
                self.needs_redraw = true;
                self.last_interaction_time = web_time::Instant::now();
                if let PhysicalKey::Code(code) = event.physical_key {
                    // Escape closes the hover list first.
                    if code == KeyCode::Escape && self.ui_state.hover_list.take().is_some() {
                        frame3d::clear_viewport_hover(&mut self.ui_state);
                        return;
                    }
                    // Read-only workspaces only get view / selection shortcuts (`handle_shortcut`).
                    {
                        // Fit (`F`, `Shift+7`) frames the visible viewport, not the window.
                        let screen = self.gpu.as_ref().map_or(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0)), |g| g.egui_ctx.screen_rect());
                        let region = view_fit::ViewportRegion::new(screen, self.ui_state.viewport_rect);
                        if let Some(g) = &self.gpu {
                            self.ui_state.pixels_per_point = g.egui_ctx.pixels_per_point();
                        }
                        // Paste (Ctrl+V) and the hover list (`) act at the cursor when it is over
                        // the viewport.
                        let cursor = self.pointer_over_viewport().then(|| viewport_input::ViewportCursor {
                            cursor_px: self.cursor_px,
                            vp_size: self.viewport_size(),
                        });
                        handle_shortcut(&mut self.ui_state, &mut self.camera, &self.rpc, self.modifiers, code, region, cursor);
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.pacer.frame_drawn(web_time::Instant::now());
                self.telemetry.begin_frame();
                self.telemetry.open_separate_window |= std::mem::take(&mut self.launcher.open_profiler);
                if !self.telemetry.open_separate_window {
                    self.profiler_win = None;
                } else if !self.launcher.in_launcher
                    && self.profiler_win.is_none()
                    && let Some(gpu) = &self.gpu
                {
                    self.profiler_win = Some(EguiSecondaryWindow::new(event_loop, gpu, "inventia -— Profiler Telemetry", 800, 600));
                }
                if let Some(pwin) = &self.profiler_win {
                    pwin.request_redraw();
                }

                self.ui_state.split_viewport_enabled = false;
                self.ui_state.current_camera = self.camera.clone();
                if let Some(cam) = self.ui_state.camera_override_pending.take() {
                    self.camera = cam;
                }

                // [viewport] at most one assembly drag solve + DragAssemblyInstances per frame.
                assembly_drag::flush_drag_frame(&mut self.ui_state, &self.rpc);
                self.flush_hover();
                self.rebuild_gpu_scene_if_dirty();
                self.ui_state.renderer_scene_bounds = self.gpu.as_ref().and_then(|g| g.cad_renderer.scene_bounds());
                let (hov, sel, hov_edge) = frame3d::overlay_highlight_keys(&self.ui_state);
                let Some(mut gpu) = self.gpu.take() else { return; };

                let cam_snap = self.camera.clone();
                let overlay_vp = Vec2::new(gpu.surface_config.width as f32, gpu.surface_config.height as f32);
                let mut next_vsync: Option<bool> = None;
                let mut egui_ms = 0.0;

                gpu.set_background_color(self.launcher.settings.viewport_bg_rgb);
                let t0 = web_time::Instant::now();
                let section_view = self.ui_state.section_view;
                let mut run_ui = |ctx: &egui::Context| {
                    if self.applied_theme != Some(self.launcher.settings.theme) {
                        launcher::apply_theme(ctx, &self.launcher.settings);
                        self.applied_theme = Some(self.launcher.settings.theme);
                    }
                    let t_ui = web_time::Instant::now();
                    if self.launcher.in_launcher {
                        match self.launcher.draw_launcher_screen(ctx, &mut self.ui_state.cloud, &self.rpc) {
                            LauncherAction::None => {}
                            LauncherAction::ReturnToDocument => self.launcher.in_launcher = false,
                        }
                    } else {
                        draw_ui(ctx, &mut self.ui_state, &mut self.camera, &self.rpc, &mut self.launcher, &mut self.telemetry);
                        // [viewport] box-select rectangle + orbit pivot marker.
                        box_select::draw_overlay(ctx, &self.ui_state, &self.camera, overlay_vp);
                        // [viewport] plane corner resize handles + resize cursor.
                        plane_resize::draw_overlay(ctx, &self.ui_state, &self.camera, overlay_vp);

                        // Render 3D XYZ Triad Gizmo in Assembly mode
                        if self.ui_state.snapshot.is_assembly
                            && let Some(inst_id) = self.ui_state.selected_instance_id
                            && let Some(inst) = self.ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id)
                        {
                            let part_bounds = scene_sync::catalog_entry_for_instance(&self.ui_state.snapshot.part_catalog, inst)
                                .and_then(|c| c.part.mesh.bounds)
                                .or_else(|| self.ui_state.snapshot.parts.iter().find(|p| p.part_id == inst.source_part_id).and_then(|p| p.mesh.bounds));

                            let local_center = if let Some((pid, p)) = self.ui_state.gizmo_pivot_override_local && pid == inst.instance_id {
                                Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
                            } else {
                                part_bounds.map(|b| b.center()).unwrap_or(Vec3::ZERO)
                            };
                            let mat = inspector_panels::assembly_instance_matrix(inst);
                            let world_center = mat.transform_point3(local_center);
                            let arrow_len = (0.16 * self.camera.distance_mm).max(10.0);
                            let vp_size = Vec2::new(ctx.screen_rect().width(), ctx.screen_rect().height());
                            let painter = widgets::viewport_painter(ctx, self.ui_state.viewport_rect, "assembly_gizmo");
                            let active_axis = self.ui_state.gizmo_drag.as_ref().map(|g| g.axis);
                            inspector_panels::draw_gizmo_overlay(
                                &painter,
                                &self.camera,
                                [world_center.x, world_center.y, world_center.z],
                                arrow_len,
                                self.ui_state.hovered_gizmo_axis,
                                active_axis,
                                vp_size,
                            );
                        }
                    }
                    collab::draw_global(ctx, &mut self.ui_state.cloud, &self.ui_state.snapshot, &self.rpc);
                    self.launcher.updates.draw_window(ctx);
                    if let Some(s) = self.launcher.draw_settings_modal(ctx) {
                        self.camera.orthographic = s.default_orthographic;
                        next_vsync = Some(s.vsync);
                    }
                    egui_ms = t_ui.elapsed().as_secs_f64() * 1000.0;
                };

                let path = gpu.render_frame_ex(
                    &cam_snap,
                    hov,
                    sel,
                    hov_edge,
                    section_view,
                    &mut run_ui,
                );
                // UI-only frames composite the cached 3D frame (see `frame3d`).
                match path {
                    Some(inventia_render::FramePath::Full) => self.frames_3d += 1,
                    Some(inventia_render::FramePath::Composite) => self.frames_composite += 1,
                    None => {}
                }
                self.telemetry.log_frame_path(self.frames_3d, self.frames_composite);
                let total_render_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.telemetry.record_span("egui_render", egui_ms);
                self.telemetry.record_span("gpu_submit_present", (total_render_ms - egui_ms).max(0.0));
                self.telemetry.end_frame();

                let doc_name = self.ui_state.cloud.open_doc.as_ref().map(|d| d.name.as_str()).unwrap_or(&self.launcher.project_name);
                let title = if self.launcher.in_launcher {
                    HOME_TITLE.to_string()
                } else if self.ui_state.is_read_only() {
                    format!("Inventia - {doc_name} (read only)")
                } else {
                    format!("Inventia - {doc_name}")
                };
                if title != self.window_title {
                    gpu.set_window_mode(&title, 1440, 860);
                    self.window_title = title;
                }
                if let Some(vsync) = next_vsync {
                    gpu.set_vsync(vsync);
                }
                // Drag frames are requested by `about_to_wait` through the frame pacer.
                self.gpu = Some(gpu);
            }
            _ => {}
        }
    }
}

/// Mate reference pucks drawn in the overlay (world frames). Part Studio: the manually added
/// connectors of the tab (`snapshot.mate_references`) that are not hidden; the per-part copies
/// in `part.mate_references` are the same connectors and are not drawn twice.
fn overlay_mate_references_3d(ui: &ClientUiState) -> Vec<inventia_math::MateFrame> {
    let mut active_mate_references_3d: Vec<inventia_math::MateFrame> = Vec::new();
    if let Some(dlg) = &ui.assembly_mate_dialog {
        if let (Some(inst_id), Some(conn_a)) = (dlg.instance_a, dlg.connector_a) {
            if let Some(inst) = ui.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id) {
                let mat = inventia_render::assembly_instance_matrix(inst);
                active_mate_references_3d.push(transform_mate_frame(mat, &conn_a));
            } else {
                active_mate_references_3d.push(conn_a);
            }
        }
        if let (Some(inst_id), Some(conn_b)) = (dlg.instance_b, dlg.connector_b) {
            if let Some(inst) = ui.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id) {
                let mat = inventia_render::assembly_instance_matrix(inst);
                active_mate_references_3d.push(transform_mate_frame(mat, &conn_b));
            } else {
                active_mate_references_3d.push(conn_b);
            }
        }
    }
    // Mates shown from the tree: both connector frames in world space.
    if ui.snapshot.is_assembly {
        for mate in ui.snapshot.assembly_mates.iter().filter(|m| ui.shown_mate_ids.contains(&m.id)) {
            for (inst_id, frame) in [(mate.instance_a, &mate.connector_a), (mate.instance_b, &mate.connector_b)] {
                match ui.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id) {
                    Some(inst) => active_mate_references_3d
                        .push(transform_mate_frame(inventia_render::assembly_instance_matrix(inst), frame)),
                    None => active_mate_references_3d.push(*frame),
                }
            }
        }
    }
    if ui.show_mate_references {
        if ui.snapshot.is_assembly {
            for inst in &ui.snapshot.assembly_instances {
                if !inst.visible {
                    continue;
                }
                let part = scene_sync::catalog_entry_for_instance(&ui.snapshot.part_catalog, inst)
                    .map(|c| &c.part)
                    .or_else(|| ui.snapshot.parts.iter().find(|p| p.part_id == inst.source_part_id));
                if let Some(part) = part {
                    let mat = inventia_render::assembly_instance_matrix(inst);
                    for mc in part.mate_references.iter().filter(|mc| mc.visible) {
                        active_mate_references_3d.push(transform_mate_frame(mat, &mc.resolved_frame()));
                    }
                }
            }
        }
        // Part Studio: a connector of a hidden part is hidden with it.
        let parent_shown = |part_id| ui.snapshot.is_assembly || ui.snapshot.parts.iter().find(|p| p.part_id == part_id).is_none_or(|p| p.visible);
        for mc in ui.snapshot.mate_references.iter().filter(|mc| mc.visible && parent_shown(mc.part_id)) {
            active_mate_references_3d.push(mc.resolved_frame());
        }
    }
    active_mate_references_3d
}

/// World frames of the selected mate references and of the one locked in the open dialog.
fn selected_mate_references_3d(ui: &ClientUiState) -> Vec<inventia_math::MateFrame> {
    let snap = &ui.snapshot;
    let mut out = Vec::new();
    let is_sel = |mc: &&inventia_protocol::MateReferenceDef| ui.selected_connector_ids.contains(&mc.id);
    if snap.is_assembly {
        for inst in snap.assembly_instances.iter().filter(|i| i.visible) {
            let mat = inventia_render::assembly_instance_matrix(inst);
            out.extend(connector_tree::instance_connectors(ui, inst).iter().filter(is_sel).map(|mc| transform_mate_frame(mat, &mc.resolved_frame())));
        }
    } else {
        out.extend(snap.mate_references.iter().filter(is_sel).map(|mc| mc.resolved_frame()));
    }
    if ui.creating_mate_reference_part_studio
        && let Some((part_id, frame)) = ui.new_mc_locked
    {
        let pending = inventia_protocol::MateReferenceDef {
            offset_mm: ui.new_mc_offset_mm,
            rotation_deg: ui.new_mc_rotation_deg,
            flip_z: ui.new_mc_flip_z,
            ..inventia_protocol::MateReferenceDef::new(0, String::new(), part_id, frame)
        };
        out.push(pending.resolved_frame());
    }
    out
}

/// Feature preview mesh for the overlay: only while a feature dialog that owns a preview is
/// open, so a preview can never outlive its `[Preview]` tree row.
fn overlay_preview_mesh(ui: &ClientUiState) -> Option<&inventia_protocol::BRepSceneMesh> {
    if ui.has_active_feature_preview_dialog() { ui.snapshot.preview_mesh.as_ref() } else { None }
}

/// Runs the app in a desktop window until it is closed. `addr`: the node to use; `autospawn`:
/// start one there when none answers; `tour`: a document to go round ([`crate::tour`]).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_desktop(addr: String, autospawn: bool, tour: Option<String>) {
    let event_loop = EventLoop::<()>::with_user_event().build().expect("create event loop");
    let proxy = event_loop.create_proxy();
    let rpc = RpcClientHandle::connect_or_spawn(addr.clone(), autospawn);
    let mut app = StudioApp::new(rpc, &addr, None);
    app.tour = tour.map(crate::tour::Tour::new);
    app.rpc.set_waker(std::sync::Arc::new(move || {
        let _ = proxy.send_event(());
    }));
    event_loop.run_app(&mut app).expect("run inventia-client");
}

/// Runs the app on a page's `canvas` for as long as the page is open. `addr`: name of the
/// server for messages. `connect` gets a function that wakes the app (call it when the socket has
/// something) and answers with the connection: the handle the interface talks to, and a function
/// that moves its messages, called on every event.
#[cfg(target_arch = "wasm32")]
pub fn run_web(
    canvas: web_sys::HtmlCanvasElement,
    addr: String,
    connect: impl FnOnce(std::rc::Rc<dyn Fn()>) -> (RpcClientHandle, Box<dyn FnMut()>),
) -> Result<(), String> {
    use winit::platform::web::EventLoopExtWebSys;

    let event_loop = EventLoop::<()>::with_user_event().build().map_err(|e| e.to_string())?;
    let proxy = event_loop.create_proxy();
    let wake: std::rc::Rc<dyn Fn()> = std::rc::Rc::new(move || {
        let _ = proxy.send_event(());
    });
    crate::platform::listen(wake.clone());
    crate::platform::keep_events(&canvas);
    let (rpc, pump) = connect(wake.clone());
    let app = StudioApp::new(rpc, &addr, Some(pump), WebStart { canvas, gpu: Default::default(), wake });
    let proxy = event_loop.create_proxy();
    app.rpc.set_waker(std::sync::Arc::new(move || {
        let _ = proxy.send_event(());
    }));
    event_loop.spawn_app(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No open feature dialog -> no preview mesh in the overlay, whatever the snapshot holds.
    #[test]
    fn preview_mesh_is_drawn_only_while_a_feature_dialog_is_open() {
        let mut ui = ClientUiState::default();
        ui.snapshot.preview_mesh = Some(inventia_protocol::BRepSceneMesh::default());
        assert!(!ui.has_active_feature_preview_dialog());
        assert!(overlay_preview_mesh(&ui).is_none(), "orphan preview must not be drawn");
        ui.open_extrude_dialog(&RpcClientHandle::detached_for_test());
        assert!(ui.has_active_feature_preview_dialog());
        assert!(overlay_preview_mesh(&ui).is_some());
        ui.extrude_dialog = None;
        assert!(overlay_preview_mesh(&ui).is_none());
    }

    /// Part Studio draws the visible manual connectors once; hidden ones and the per-part
    /// copies (`part.mate_references`) are not drawn.
    #[test]
    fn part_studio_overlay_draws_visible_manual_mate_references() {
        use inventia_math::MateFrame;
        use inventia_protocol::MateReferenceDef;
        let mut ui = ClientUiState::default();
        assert!(!ui.snapshot.is_assembly);
        let frame = |x: f64| MateFrame::new([x, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let shown = MateReferenceDef::new(1, "Shown".into(), 1, frame(1.0));
        let mut hidden = MateReferenceDef::new(2, "Hidden".into(), 1, frame(2.0));
        hidden.visible = false;
        let mut part = crate::measure::tests::plate_part();
        part.mate_references = vec![MateReferenceDef::new(3, "Part copy".into(), 1, frame(3.0)), shown.clone()];
        ui.snapshot.parts = vec![part];
        ui.snapshot.mate_references = vec![shown.clone(), hidden];
        let drawn = overlay_mate_references_3d(&ui);
        assert_eq!(drawn, vec![shown.resolved_frame()], "only the visible manual connector, once");
        ui.snapshot.parts[0].visible = false;
        assert!(overlay_mate_references_3d(&ui).is_empty(), "hidden part hides its connectors");
    }

    /// A mate shown from the tree draws both connector frames in WORLD space (through the
    /// instance pose; instance 0 is the world origin); hidden mates draw nothing.
    #[test]
    fn shown_assembly_mates_emit_their_world_connector_frames() {
        use inventia_math::{AssemblyMateSpec, MateFrame};
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![crate::assembly_drag::tests::inst(1, [10.0, 0.0, 5.0], [0.0, 0.0, 90.0])];
        let local = MateFrame::new([2.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        ui.snapshot.assembly_mates = vec![AssemblyMateSpec {
            id: 10,
            name: "M".into(),
            instance_a: 1,
            connector_a: local,
            instance_b: 0,
            connector_b: MateFrame::default(),
            ..Default::default()
        }];
        assert!(overlay_mate_references_3d(&ui).is_empty(), "not shown: nothing drawn");
        ui.shown_mate_ids = vec![10];
        let drawn = overlay_mate_references_3d(&ui);
        assert_eq!(drawn.len(), 2);
        let close = |a: [f64; 3], b: [f64; 3]| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4);
        // Rotated 90 deg about +Z: local +X becomes world +Y.
        assert!(close(drawn[0].origin_local_mm, [10.0, 2.0, 5.0]), "{:?}", drawn[0]);
        assert!(close(drawn[0].x_axis_local, [0.0, 1.0, 0.0]), "{:?}", drawn[0]);
        assert_eq!(drawn[1], MateFrame::default(), "origin side stays at the world origin");
    }

    /// A connector the assembly reports hidden (catalog `visible == false`, listed in
    /// `hidden_connector_ids`) is not drawn; the others still are.
    #[test]
    fn assembly_overlay_skips_hidden_connectors() {
        let mut ui = crate::connector_tree::tests::assembly_with_connectors();
        ui.show_mate_references = true;
        assert_eq!(overlay_mate_references_3d(&ui).len(), 3);
        crate::connector_tree::tests::hide_in_assembly(&mut ui, 11);
        let drawn = overlay_mate_references_3d(&ui);
        assert_eq!(drawn.len(), 2, "connector 11 is not drawn");
    }
}
