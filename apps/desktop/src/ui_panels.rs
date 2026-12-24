#![forbid(unsafe_code)]

use inventia_math::{AssemblyMateKind, DatumPlane};
use inventia_protocol::{ClientRequest, FaceSurfaceKind, StudioTabKind, StudioTabSummary};
use inventia_render::OrbitCamera;

use crate::dialogs::draw_floating_dialogs;
use crate::feature_dialogs::draw_feature_dialogs;
use crate::inspector_panels::{
    draw_assembly_pattern_dialog,
    draw_config_popup, draw_appearance_popup, draw_isolate_banner, draw_material_popup, draw_measure_inspector,
    draw_part_properties_panel, draw_part_studio_mate_reference_dialog, draw_sketch_inspector,
    draw_variables_panel, draw_viewport_context_menu, pick_open_step_dialog,
};
use crate::collab::state::ToastKind;
use crate::launcher::{LauncherState, pick_save_step_dialog};
use inventia_protocol::cloud::Permissions;
use crate::profiler_window::ProfilerTelemetry;
use crate::rpc_client::RpcClientHandle;
use crate::sketch_session::SketchTool;
use crate::tree_panel::draw_tree_panel;
pub use crate::ui_state::ClientUiState;
use crate::ui_state::{AssemblyPatternDialogState, SweepDialogState};
use crate::view_cube::draw_view_cube;
use crate::widgets::WindowPlacement as _;

/// The `[+]` menu's "Create Part Studio / Assembly / Drawing / Simulation": a new tab of `kind` named
/// "<Kind> <n>", `n` = tabs of that kind + 1.
pub fn create_tab_request(tabs: &[StudioTabSummary], kind: StudioTabKind) -> ClientRequest {
    let base = match kind {
        StudioTabKind::PartStudio => "Part Studio",
        StudioTabKind::Assembly => "Assembly",
        StudioTabKind::Drawing => "Drawing",
        StudioTabKind::Simulation => "Simulation",
    };
    let num = tabs.iter().filter(|t| t.kind == kind).count() + 1;
    ClientRequest::CreateTab { name: format!("{base} {num}"), kind }
}

type SearchAction = Box<dyn FnOnce(&mut ClientUiState, &mut OrbitCamera, &RpcClientHandle)>;
type ToolAction = fn(&mut ClientUiState, &mut OrbitCamera, &RpcClientHandle);

pub fn draw_ui(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
    launcher: &mut LauncherState,
    telemetry: &mut ProfilerTelemetry,
) {
    // View only: gate the RPC before anything can send, apply what the viewport held back.
    ui_state.sync_view_only(rpc);
    // A preview only lives as long as its feature dialog (before any dialog is drawn this frame).
    ui_state.reconcile_feature_preview(rpc);
    let mut execute_search_action: Option<SearchAction> = None;
    // View tools (Measure) also run in a read-only document.
    let mut search_action_is_view_tool = false;
    // A Drawing tab shows a 2D sheet editor instead of the Part Studio tools / tree / viewport.
    let drawing_tab = crate::drawing_tab::is_drawing_tab(&ui_state.snapshot);
    // A Simulation tab swaps the modelling toolbar and tree for the study UI; the 3D
    // viewport (model / results, face picking) and the view buttons stay.
    let simulation_tab = crate::simulation_tab::is_simulation_tab(&ui_state.snapshot);

    // The right-hand controls are laid out first (right to left) and the wrapped
    // toolbar only gets the width left of them, so nothing is drawn over wrapped items.
    egui::TopBottomPanel::top("inventia_top_bar").show(ctx, |ui| {
        let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Top-right controls: Status, Sync, Spectate, Live, Search bar & Variables
                if !ui_state.connected {
                    let red = egui::Color32::from_rgb(231, 76, 60);
                    if ui_state.status_banner.starts_with(inventia_protocol::transport::PIN_MISMATCH_PREFIX) {
                        // A node whose TLS certificate changed is refused: say why, loudly.
                        ui.colored_label(red, "Node certificate changed - connection refused")
                            .on_hover_text(ui_state.status_banner.as_str());
                    } else {
                        ui.colored_label(red, "Disconnected from local server - reconnecting...");
                    }
                    ui.separator();
                }

                // Sync status pill + collaborator presence.
                crate::collab::versions::draw_sync_pill(ui, &mut ui_state.cloud, &ui_state.snapshot, rpc);
                crate::collab::versions::draw_presence_chips(ui, &mut ui_state.cloud);
                ui.separator();

                // Spectating exit button
                if ui_state.spectating_client_id.is_some() {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Exit Spectate")
                                    .color(egui::Color32::WHITE)
                                    .strong(),
                            )
                            .fill(egui::Color32::from_rgb(231, 76, 60)),
                        )
                        .on_hover_text("Stop spectating and return to free viewport")
                        .clicked()
                    {
                        rpc.send(ClientRequest::SpectatePeer { target_client_id: None });
                        ui_state.spectating_client_id = None;
                    }
                    ui.separator();
                }

                // Clickable Live collaborators button
                let client_count = ui_state.snapshot.connected_clients.max(1);
                let live_text = if ui_state.spectator_count_for_you > 0 {
                    format!("● Live ({client_count}) [{} watching]", ui_state.spectator_count_for_you)
                } else {
                    format!("● Live ({client_count})")
                };
                if ui
                    .button(egui::RichText::new(live_text).color(egui::Color32::from_rgb(52, 152, 219)))
                    .on_hover_text("View connected collaborators and spectate their viewport")
                    .clicked()
                {
                    ui_state.live_peers_popup_open = !ui_state.live_peers_popup_open;
                    rpc.send(ClientRequest::RequestPeersList);
                }
                ui.separator();

                // Tool search box
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut ui_state.tool_search_query)
                        .hint_text("Search tools...")
                        .desired_width(145.0)
                );

                // The tool list opens while typing / on focus and closes on a click elsewhere or Esc.
                if search_resp.gained_focus() || search_resp.changed() {
                    ui_state.tool_search_open = true;
                }

                // Variables button
                if ui
                    .selectable_label(ui_state.show_variables_panel, "Variables")
                    .on_hover_text("Variables and configuration inputs of this tab (Alt+X)")
                    .clicked()
                {
                    ui_state.show_variables_panel = !ui_state.show_variables_panel;
                }

                // Tool search dropdown popup
                let query = ui_state.tool_search_query.trim().to_lowercase();
                if ui_state.tool_search_open && !query.is_empty() {
                    let search_rect = search_resp.rect;
                    let popup_id = egui::Id::new("tool_search_popup");
                    let popup = egui::Area::new(popup_id)
                        .fixed_pos(egui::pos2(search_rect.left(), search_rect.bottom() + 4.0))
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style())
                                .fill(egui::Color32::from_rgb(30, 34, 42))
                                .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(70, 75, 85)))
                                .corner_radius(4.0)
                                .inner_margin(egui::Margin::same(6))
                                .show(ui, |ui| {
                                    ui.set_min_width(180.0);
                                    let mut matches = Vec::new();

                                    if ui_state.active_sketch.is_some() {
                                        // Active sketch tools
                                        let tools: &[(&str, ToolAction)] = &[
                                            ("Line [L]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Line); } }),
                                            ("Rectangle [R]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Rectangle); } }),
                                            ("Circle [C]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Circle); } }),
                                            ("3-Point Arc [A]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Arc); } }),
                                            ("Centerpoint Arc", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::CenterPointArc); } }),
                                            ("Tangent Arc", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::TangentArc); } }),
                                            ("Polygon", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Polygon); } }),
                                            ("Point [P]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Point); } }),
                                            ("Slot", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Slot); } }),
                                            ("Trim", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Trim); } }),
                                            ("Use / Project [U]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::UseProject); } }),
                                            ("Offset [O]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::Offset); } }),
                                            ("Dimension [D]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::SmartDimension); } }),
                                            ("Linear Pattern", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::LinearPattern); } }),
                                            ("Circular Pattern", |s, _, _| { if let Some(sk) = &mut s.active_sketch { sk.set_tool(SketchTool::CircularPattern); } }),
                                            ("Fix [Shift+F]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_fix(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Coincident [I]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_coincident(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Midpoint", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_midpoint_cmd(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Concentric", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_concentric(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Horizontal [H]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_horizontal(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Vertical [V]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_vertical(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Parallel", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_parallel_cmd(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Tangent [T]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_tangent(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Equal [E]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_equal(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                            ("Symmetric [S]", |s, _, _| { if let Some(sk) = &mut s.active_sketch { let _ = sk.apply_symmetric_cmd(); s.geometry_dirty = true; s.overlay_dirty = true; } }),
                                        ];
                                        for &(label, act) in tools {
                                            if label.to_lowercase().contains(&query) {
                                                matches.push((label, act));
                                            }
                                        }
                                    } else if ui_state.snapshot.is_assembly {
                                        // Assembly tools
                                        let tools: &[(&str, ToolAction)] = &[
                                            ("Insert Part", |s, _, _| s.open_insert_part_dialog()),
                                            ("Fastened Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Fastened)),
                                            ("Revolute Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Revolute)),
                                            ("Slider Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Slider)),
                                            ("Cylindrical Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Cylindrical)),
                                            ("Planar Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Planar)),
                                            ("Parallel Mate", |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::Parallel)),
                                            ("Linear Pattern", |s, _, _| s.assembly_pattern_dialog = Some(AssemblyPatternDialogState { is_circular: false, ..Default::default() })),
                                            ("Circular Pattern", |s, _, _| s.assembly_pattern_dialog = Some(AssemblyPatternDialogState { is_circular: true, ..Default::default() })),
                                            ("Replicate", |s, _, _| s.open_replicate_dialog()),
                                            ("Measure [M+E]", |s, _, _| s.measure_open = true),
                                        ];
                                        for &(label, act) in tools {
                                            if label.to_lowercase().contains(&query) {
                                                matches.push((label, act));
                                            }
                                        }
                                    } else {
                                        // Part Studio tools
                                        let tools: &[(&str, ToolAction)] = &[
                                            ("New Sketch [S]", |s, cam, _| s.start_new_sketch_on_selection(cam)),
                                            ("Extrude [E]", |s, _, rpc| s.open_extrude_dialog(rpc)),
                                            ("Revolve", |s, _, rpc| s.open_revolve_dialog(rpc)),
                                            ("Sweep", |s, _, _| s.editing_sweep = Some(SweepDialogState::default())),
                                            ("Fillet", |s, _, _| s.open_fillet_dialog()),
                                            ("Chamfer", |s, _, _| s.open_chamfer_dialog()),
                                            ("Mirror", |s, _, _| s.open_mirror_dialog()),
                                            ("Boolean", |s, _, _| s.open_boolean_dialog()),
                                            ("Plane [P]", |s, _, _| s.open_plane_dialog()),
                                            ("Mate Reference", |s, _, _| s.creating_mate_reference_part_studio = true),
                                            ("Derived Part", |s, _, _| s.open_derived_dialog()),
                                            ("Variables [Alt+X]", |s, _, _| s.show_variables_panel = true),
                                            ("Measure [M+E]", |s, _, _| s.measure_open = true),
                                        ];
                                        for &(label, act) in tools {
                                            if label.to_lowercase().contains(&query) {
                                                matches.push((label, act));
                                            }
                                        }
                                    }

                                    if matches.is_empty() {
                                        ui.weak("No matching tools");
                                    } else {
                                        let hit_enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        for (i, (label, act)) in matches.into_iter().enumerate() {
                                            let btn = ui.button(label);
                                            if btn.clicked() || (hit_enter && i == 0) {
                                                execute_search_action = Some(Box::new(act));
                                                search_action_is_view_tool = label.starts_with("Measure");
                                                ui_state.tool_search_query.clear();
                                                break;
                                            }
                                        }
                                    }
                                });
                        });
                    let close = ctx.input(|i| {
                        i.key_pressed(egui::Key::Escape)
                            || (i.pointer.any_pressed()
                                && i.pointer.interact_pos().is_none_or(|p| !popup.response.rect.contains(p) && !search_rect.contains(p)))
                    });
                    if close {
                        ui_state.tool_search_open = false;
                    }
                }
            let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
            ui.allocate_ui_with_layout(row, egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true), |ui| {
            let read_only = ui_state.is_read_only();
            let perms = ui_state.doc_permissions();
            egui::menu::menu_button(ui, "File", |ui| {
                ui.set_min_width(220.0);
                if ui.button("Home").clicked() {
                    ui.close_menu();
                    launcher.in_launcher = true;
                    ui_state.cloud.home.needs_refresh = true;
                }
                if ui.button("New document...").clicked() {
                    ui.close_menu();
                    ui_state.cloud.new_doc = Some(crate::collab::state::NewDocDialog {
                        name: "Untitled document".into(),
                        location: crate::collab::state::DocLocation::Local,
                        post_open: None,
                        focus_once: true,
                    });
                }
                ui.separator();
                if ui.add_enabled(!read_only, egui::Button::new("Import STEP into this document...")).clicked() {
                    ui.close_menu();
                    if let Some(path) = pick_open_step_dialog() {
                        ui_state.close_all_dialogs(rpc);
                        rpc.send(ClientRequest::ImportStep { path });
                    }
                }
                if perms.contains(Permissions::EXPORT) {
                    ui.separator();
                    if ui.button("Export STEP...").clicked() {
                        ui.close_menu();
                        if let Some(path) = pick_save_step_dialog(&launcher.project_name) {
                            rpc.send(ClientRequest::ExportStep { path });
                        }
                    }
                }
                ui.separator();
                if let Some(doc) = ui_state.cloud.open_doc.clone()
                    && (perms.contains(Permissions::SHARE) || doc.remote_id == inventia_protocol::cloud::LOCAL_REMOTE_ID)
                    && ui.button("Share...").clicked()
                {
                    ui.close_menu();
                    ui_state.cloud.open_share_dialog(rpc, doc);
                }
                if let Some(link) = ui_state.cloud.open_doc.as_ref().and_then(|d| ui_state.cloud.document_link(d))
                    && ui.button("Copy link").on_hover_text("Public documents open read-only without an account").clicked()
                {
                    ui.close_menu();
                    ui.ctx().copy_text(link);
                    ui_state.cloud.toast(crate::collab::state::ToastKind::Success, "Link copied");
                }
                if ui.button("Versions & history").clicked() {
                    ui.close_menu();
                    ui_state.cloud.version_panel_open = true;
                }
                if ui.button("Servers & teams...").clicked() {
                    ui.close_menu();
                    ui_state.cloud.accounts_window_open = true;
                    ui_state.cloud.request_remotes(rpc);
                }
                ui.separator();
                let can_undo = !read_only && ui_state.active_sketch.as_ref().map_or(ui_state.snapshot.can_undo, |s| s.can_undo());
                let can_redo = !read_only && ui_state.active_sketch.as_ref().map_or(ui_state.snapshot.can_redo, |s| s.can_redo());
                if ui.add_enabled(can_undo, egui::Button::new("Undo  (Ctrl+Z)")).clicked() {
                    ui.close_menu();
                    if let Some(session) = &mut ui_state.active_sketch {
                        if session.undo() {
                            ui_state.geometry_dirty = true;
                            ui_state.overlay_dirty = true;
                        }
                    } else {
                        crate::assembly_drag::abandon_settle(ui_state);
                        rpc.send(ClientRequest::Undo);
                    }
                }
                if ui.add_enabled(can_redo, egui::Button::new("Redo  (Ctrl+Y)")).clicked() {
                    ui.close_menu();
                    if let Some(session) = &mut ui_state.active_sketch {
                        if session.redo() {
                            ui_state.geometry_dirty = true;
                            ui_state.overlay_dirty = true;
                        }
                    } else {
                        crate::assembly_drag::abandon_settle(ui_state);
                        rpc.send(ClientRequest::Redo);
                    }
                }
                ui.separator();
                if ui.button("Settings").clicked() {
                    ui.close_menu();
                    launcher.settings_open = true;
                }
            });

            // Version control: branch button opens the Versions & history panel.
            if ui
                .selectable_label(ui_state.cloud.version_panel_open, format!("Branch: {}", ui_state.snapshot.active_branch))
                .on_hover_text("Versions, branches and history")
                .clicked()
            {
                ui_state.cloud.version_panel_open = !ui_state.cloud.version_panel_open;
            }

            // Top Bar Undo & Redo buttons
            let can_undo = !read_only && ui_state.active_sketch.as_ref().map_or(ui_state.snapshot.can_undo, |s| s.can_undo());
            let can_redo = !read_only && ui_state.active_sketch.as_ref().map_or(ui_state.snapshot.can_redo, |s| s.can_redo());
            if ui.add_enabled(can_undo, egui::Button::new("Undo")).on_hover_text("Undo last change [Ctrl+Z]").clicked() {
                if let Some(s) = &mut ui_state.active_sketch {
                    if s.undo() {
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                } else {
                    crate::assembly_drag::abandon_settle(ui_state);
                    rpc.send(ClientRequest::Undo);
                }
            }
            if ui.add_enabled(can_redo, egui::Button::new("Redo")).on_hover_text("Redo last undone change [Ctrl+Y]").clicked() {
                if let Some(s) = &mut ui_state.active_sketch {
                    if s.redo() {
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                } else {
                    crate::assembly_drag::abandon_settle(ui_state);
                    rpc.send(ClientRequest::Redo);
                }
            }

            // Share (hidden without SHARE permission; local documents explain how to share).
            if let Some(doc) = ui_state.cloud.open_doc.clone()
                && (perms.contains(Permissions::SHARE) || doc.remote_id == inventia_protocol::cloud::LOCAL_REMOTE_ID)
                && ui.button("Share").on_hover_text("Share this document with people and teams").clicked()
            {
                ui_state.cloud.open_share_dialog(rpc, doc);
            }

            let comment_count = ui_state.snapshot.folders.iter().filter(|f| f.kind == "comment").count();
            let comments_label = if comment_count > 0 {
                format!("Comments ({comment_count})")
            } else {
                "Comments".to_string()
            };
            if ui.selectable_label(ui_state.comments_panel_open, comments_label).on_hover_text("Open 3D spatial comments and feedback").clicked() {
                ui_state.comments_panel_open = !ui_state.comments_panel_open;
            }

            ui.separator();

            if drawing_tab {
                crate::drawing_tab::draw_toolbar(ui, ui_state, rpc);
            } else if simulation_tab {
                crate::simulation_tab::draw_toolbar(ui, ui_state, rpc);
            } else if ui_state.active_sketch.is_none() {
                ui.add_enabled_ui(!read_only, |ui| {
                if ui_state.snapshot.is_assembly {
                    // Assembly Mode Toolbar
                    if ui.button("Insert").on_hover_text("Insert parts from this or another document").clicked() {
                        ui_state.open_insert_part_dialog();
                    }

                    ui.separator();
                    for (kind, label) in [
                        (AssemblyMateKind::Fastened, "Fastened"),
                        (AssemblyMateKind::Revolute, "Revolute"),
                        (AssemblyMateKind::Slider, "Slider"),
                        (AssemblyMateKind::Cylindrical, "Cylindrical"),
                        (AssemblyMateKind::Planar, "Planar"),
                        (AssemblyMateKind::Parallel, "Parallel"),
                    ] {
                        if ui.button(label).clicked() {
                            ui_state.open_assembly_mate_dialog(kind);
                        }
                    }

                    ui.separator();
                    if ui.button("Linear Pattern").on_hover_text("Pattern assembly instances along direction").clicked() {
                        ui_state.assembly_pattern_dialog = Some(AssemblyPatternDialogState {
                            is_circular: false,
                            ..Default::default()
                        });
                    }
                    if ui.button("Circular Pattern").on_hover_text("Pattern assembly instances around axis").clicked() {
                        ui_state.assembly_pattern_dialog = Some(AssemblyPatternDialogState {
                            is_circular: true,
                            ..Default::default()
                        });
                    }
                    if ui.button("Replicate").on_hover_text("Replicate an instance onto faces matching its seed mate").clicked() {
                        ui_state.open_replicate_dialog();
                    }
                } else {
                    // Part Studio Toolbar
                    if ui.button("[S] Sketch").on_hover_text("Create sketch on plane or planar face").clicked() {
                        // Pre-selected plane / planar face: start on it; otherwise enter
                        // "pick a plane" mode (the next viewport click starts the sketch).
                        ui_state.start_new_sketch_on_selection(camera);
                    }
                    if ui.button("[E] Extrude").on_hover_text("Extrude sketch regions or planar faces").clicked() {
                        ui_state.open_extrude_dialog(rpc);
                    }
                    if ui.button("Revolve").on_hover_text("Revolve sketch regions around axis").clicked() {
                        ui_state.open_revolve_dialog(rpc);
                    }
                    if ui.button("Sweep").on_hover_text("Sweep sketch profile along trajectory path").clicked() {
                        ui_state.editing_sweep = Some(SweepDialogState::default());
                    }
                    if ui.button("Fillet").on_hover_text("Round selected 3D edges").clicked() {
                        ui_state.open_fillet_dialog();
                    }
                    if ui.button("Chamfer").on_hover_text("Bevel selected 3D edges").clicked() {
                        ui_state.open_chamfer_dialog();
                    }
                    if ui.button("Mirror").on_hover_text("Mirror bodies across a plane").clicked() {
                        ui_state.open_mirror_dialog();
                    }
                    if ui.button("Boolean").on_hover_text("Union, Subtract, or Intersect solid bodies").clicked() {
                        ui_state.open_boolean_dialog();
                    }
                    if ui.button("[+] Plane [P]").on_hover_text("Create construction plane (Offset, 3-Point, Point+Plane, Angle)").clicked() {
                        ui_state.open_plane_dialog();
                    }
                    if ui.button("Mate Reference").on_hover_text("Create persistent Mate Reference on face, vertex, or edge").clicked() {
                        ui_state.creating_mate_reference_part_studio = true;
                    }
                    if ui.button("Derived").on_hover_text("Derive parts from another Part Studio or document").clicked() {
                        ui_state.open_derived_dialog();
                    }
                    egui::menu::menu_button(ui, "Custom Scripts", |ui| {
                        // The document's registered scripts only, once per uuid.
                        let mut seen = std::collections::HashSet::new();
                        let scripts: Vec<_> = ui_state
                            .snapshot
                            .custom_scripts
                            .iter()
                            .filter(|m| seen.insert(m.uuid.clone()))
                            .cloned()
                            .collect();
                        if scripts.is_empty() {
                            ui.weak("No custom scripts in this document");
                        }
                        for manifest in scripts {
                            if ui.button(&manifest.name).on_hover_text(&manifest.description).clicked() {
                                ui.close_menu();
                                crate::feature_dialogs::open_custom_script_dialog(ui_state, manifest, None, None);
                            }
                        }
                        ui.separator();
                        if ui.button("New Python Custom Script...").clicked() {
                            ui.close_menu();
                            ui_state.custom_script_editor = Some(Default::default());
                        }
                    });
                }

                });

                if ui.selectable_label(ui_state.measure_open, "[M] Measure").on_hover_text("Interactive 3D distance and angle inspector").clicked() {
                    ui_state.measure_open = !ui_state.measure_open;
                }
                if ui.selectable_label(ui_state.section_view.enabled || ui_state.section_dialog_open, "Section").on_hover_text("Toggle Section View and plane controls").clicked() {
                    ui_state.toggle_section_tool(camera);
                }
            } else {
                // Active Sketch Toolbar
                let mut finish_clicked = false;

                if let Some(session) = &mut ui_state.active_sketch {
                    if ui.selectable_label(session.tool == SketchTool::Select, "Select [Esc]").clicked() {
                        session.set_tool(SketchTool::Select);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Point, "• Point [P]").clicked() {
                        session.set_tool(SketchTool::Point);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Line, "Line [L]").clicked() {
                        session.set_tool(SketchTool::Line);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Rectangle, "Rect [R]").clicked() {
                        session.set_tool(SketchTool::Rectangle);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Circle, "Circle [C]").clicked() {
                        session.set_tool(SketchTool::Circle);
                    }
                    for (tool, label, tip) in [
                        (SketchTool::Arc, "Arc [A]", "3-point arc: start, end, then a point on it"),
                        (SketchTool::CenterPointArc, "Center Arc", "Centerpoint arc: center, start, then sweep to the end [A twice]"),
                        (SketchTool::TangentArc, "Tan Arc", "Tangent arc: the end of a line or arc, then where the arc ends [A three times]"),
                    ] {
                        if ui.selectable_label(session.tool == tool, label).on_hover_text(tip).clicked() {
                            session.set_tool(tool);
                        }
                    }
                    if ui.selectable_label(session.tool == SketchTool::Polygon, "Polygon").clicked() {
                        session.set_tool(SketchTool::Polygon);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Slot, "Slot").clicked() {
                        session.set_tool(SketchTool::Slot);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Trim, "Trim").clicked() {
                        session.set_tool(SketchTool::Trim);
                    }
                    if ui.selectable_label(session.tool == SketchTool::Offset, "Offset [O]").clicked() {
                        session.set_tool(SketchTool::Offset);
                    }
                    if ui.selectable_label(session.tool == SketchTool::SmartDimension, "Dim [D]").clicked() {
                        session.set_tool(SketchTool::SmartDimension);
                    }
                    if ui.selectable_label(session.tool == SketchTool::UseProject, "Use [U]").clicked() {
                        session.set_tool(SketchTool::UseProject);
                    }
                    if ui.selectable_label(session.tool == SketchTool::LinearPattern, "Lin Pattern").clicked() {
                        session.set_tool(SketchTool::LinearPattern);
                    }
                    if ui.selectable_label(session.tool == SketchTool::CircularPattern, "Circ Pattern").clicked() {
                        session.set_tool(SketchTool::CircularPattern);
                    }
                    if ui.button("Mirror [M]").clicked() {
                        match session.apply_mirror() {
                            Ok(msg) => ui_state.status_banner = msg.into(),
                            Err(e) => ui_state.status_banner = format!("Mirror: {e}"),
                        }
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.selectable_label(session.construction_mode, "Constr [Q]").clicked() {
                        session.toggle_construction_key();
                        ui_state.sketch_construction_mode = session.construction_mode;
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }

                    ui.separator();
                    if ui.button("Fix [Shift+F]").clicked() {
                        let res = session.apply_fix();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Fix: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Coincident [I]").clicked() {
                        let res = session.apply_coincident();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Coincident: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("• Midpoint").clicked() {
                        let res = session.apply_midpoint_cmd();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Midpoint: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Concentric").clicked() {
                        let res = session.apply_concentric();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Concentric: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Horiz [H]").clicked() {
                        let res = session.apply_horizontal();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Horiz: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Vert [V]").clicked() {
                        let res = session.apply_vertical();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Vert: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("|| Parallel").clicked() {
                        let res = session.apply_parallel_cmd();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Parallel: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Tangent [T]").clicked() {
                        let res = session.apply_tangent();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Tangent: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("= Equal [E]").clicked() {
                        let res = session.apply_equal();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Equal: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("Symmetric [S]").clicked() {
                        let res = session.apply_symmetric_cmd();
                        ui_state.status_banner = res.unwrap_or_else(|e| format!("Symmetric: {e}"));
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }

                    ui.separator();
                    if ui.add_enabled(session.can_undo(), egui::Button::new("Undo [Ctrl+Z]")).clicked() && session.undo() {
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.add_enabled(session.can_redo(), egui::Button::new("Redo [Ctrl+Y]")).clicked() && session.redo() {
                        ui_state.geometry_dirty = true;
                        ui_state.overlay_dirty = true;
                    }
                    if ui.button("[V] Finish Sketch [Enter]").clicked() {
                        finish_clicked = true;
                    }
                }

                if finish_clicked {
                    ui_state.commit_active_sketch(rpc);
                }
            }

            if !drawing_tab {
            // Fit frames the visible viewport; a study fits its model / results
            // (`view_fit::fit_bounds`).
            let region = crate::view_fit::ViewportRegion::of(ctx, ui_state);
            ui.separator();
            if ui.button("Iso").clicked() {
                camera.set_isometric();
                crate::view_fit::fit_view(ui_state, camera, region);
            }
            if ui.button("Top").clicked() {
                camera.view_datum(DatumPlane::Top);
            }
            if ui.button("Front").clicked() {
                camera.view_datum(DatumPlane::Front);
            }
            if ui.button("Right").clicked() {
                camera.view_datum(DatumPlane::Right);
            }
            if ui.button("Normal [N]").clicked() {
                ui_state.view_normal_to_active_or_selected(camera, region);
            }
            if ui.button("Fit [F]").clicked() {
                crate::view_fit::fit_view(ui_state, camera, region);
            }
            // Ortho / Persp is the button under the view cube.
            if ui.checkbox(&mut ui_state.show_datums, "Planes").changed() {
                ui_state.refresh_sketch_refs();
                ui_state.geometry_dirty = true;
                ui_state.overlay_dirty = true;
            }
            }
            });
        });
    });

    if let Some(act) = execute_search_action {
        if ui_state.is_read_only() && !search_action_is_view_tool {
            ui_state.cloud.toast(ToastKind::Info, "This document is read only");
        } else {
            act(ui_state, camera, rpc);
        }
    }

    crate::collab::versions::draw_read_only_banner(ctx, &mut ui_state.cloud, &ui_state.snapshot, rpc);

    // Live Collaborators popup window
    if ui_state.live_peers_popup_open {
        let mut open = ui_state.live_peers_popup_open;
        egui::Window::new("Live Collaborators")
            .open(&mut open)
            .open_at(ctx, egui::Id::new("Live Collaborators"), egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 42.0))
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .show_dialog(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Connected Peers:").strong());
                    if ui.small_button("Refresh").clicked() {
                        rpc.send(ClientRequest::RequestPeersList);
                    }
                });
                ui.separator();
                if ui_state.connected_peers.is_empty() {
                    ui.weak("No other collaborators currently connected.");
                } else {
                    for peer in &ui_state.connected_peers {
                        ui.horizontal(|ui| {
                            let is_spectating = ui_state.spectating_client_id == Some(peer.client_id);
                            ui.label(format!("{} ({})", peer.email, peer.active_tab_name));
                            if is_spectating {
                                if ui.button(egui::RichText::new("Stop").color(egui::Color32::from_rgb(231, 76, 60))).clicked() {
                                    rpc.send(ClientRequest::SpectatePeer { target_client_id: None });
                                    ui_state.spectating_client_id = None;
                                }
                            } else {
                                if ui.button("Spectate").clicked() {
                                    rpc.send(ClientRequest::SpectatePeer { target_client_id: Some(peer.client_id) });
                                    ui_state.spectating_client_id = Some(peer.client_id);
                                }
                            }
                        });
                    }
                }
            });
        ui_state.live_peers_popup_open = open;
    }

    // Document Bottom Tab Bar
    egui::TopBottomPanel::bottom("inventia_tab_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            // Far left [+] tab creation menu
            let read_only = ui_state.is_read_only();
            ui.add_enabled_ui(!read_only, |ui| egui::menu::menu_button(ui, "+", |ui| {
                for (label, kind) in [
                    ("Create Part Studio", StudioTabKind::PartStudio),
                    ("Create Assembly", StudioTabKind::Assembly),
                    ("Create Drawing", StudioTabKind::Drawing),
                    ("Create Simulation", StudioTabKind::Simulation),
                ] {
                    if ui.button(label).clicked() {
                        ui.close_menu();
                        rpc.send(create_tab_request(&ui_state.snapshot.tabs, kind));
                    }
                }
                ui.separator();
                if ui.button("Import STEP File...").clicked() {
                    ui.close_menu();
                    if let Some(path) = pick_open_step_dialog() {
                        ui_state.close_all_dialogs(rpc);
                        rpc.send(ClientRequest::ImportStep { path });
                    }
                }
            }));

            ui.separator();

            // Right-aligned inspection tools
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let quick_summary = ui_state.compute_quick_measure_summary();
                let (measure_label, is_green) = if let Some(summary) = &quick_summary {
                    (format!("[M+E] {summary}"), true)
                } else if let Some((p0, p1)) = ui_state.measure_line_mm {
                    let dx = (p1[0] - p0[0]) as f64;
                    let dy = (p1[1] - p0[1]) as f64;
                    let dz = (p1[2] - p0[2]) as f64;
                    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                    (format!("[M+E] {:.2} mm", dist), true)
                } else if !ui_state.measure_items.is_empty() {
                    (format!("[M+E] ({}) Items", ui_state.measure_items.len()), false)
                } else {
                    ("[M+E] Measure".to_string(), false)
                };

                let resp = if is_green {
                    let text = egui::RichText::new(&measure_label).color(egui::Color32::from_rgb(46, 204, 113));
                    ui.selectable_label(ui_state.measure_open, text)
                } else {
                    ui.selectable_label(ui_state.measure_open, &measure_label)
                };
                if resp.on_hover_text("Interactive 3D Distance & Angle Measurement").clicked() {
                    ui_state.measure_open = !ui_state.measure_open;
                }

                if ui.selectable_label(ui_state.mass_props_open, "[P] Mass Properties").on_hover_text("Mass, Volume, & Inertia Properties").clicked() {
                    ui_state.mass_props_open = !ui_state.mass_props_open;
                }

                ui.separator();

                // Left-to-right tabs list
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let tabs = ui_state.snapshot.tabs.clone();
                    for tab in tabs {
                        let is_active = tab.id == ui_state.snapshot.active_tab_id;
                        let icon = match tab.kind {
                            StudioTabKind::PartStudio => "[Part]",
                            StudioTabKind::Assembly => "[Asm]",
                            StudioTabKind::Drawing => "[Drw]",
                            StudioTabKind::Simulation => "[Sim]",
                        };
                        let label = format!("{icon} {}", tab.name);
                        let resp = ui.selectable_label(is_active, label);
                        if resp.clicked() && !is_active {
                            ui_state.close_all_dialogs(rpc);
                            rpc.send(ClientRequest::SelectTab { tab_id: tab.id });
                        }
                        resp.context_menu(|ui| {
                            if read_only {
                                ui.label("Read only");
                                return;
                            }
                            if ui.button("Rename...").clicked() {
                                ui.close_menu();
                                ui_state.rename_tab_dialog = Some((tab.id, tab.name.clone()));
                            }
                            if ui.button("Delete Tab").clicked() {
                                ui.close_menu();
                                rpc.send(ClientRequest::DeleteTab { tab_id: tab.id });
                            }
                        });
                    }
                });
            });
        });
    });

    // Rename Tab Modal Dialog
    if let Some((tab_id, mut name)) = ui_state.rename_tab_dialog.take() {
        let mut close_modal = false;
        let mut do_rename = false;
        egui::Window::new("Rename Tab")
            .open_at(ctx, egui::Id::new("Rename Tab"), egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .show_dialog(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut name);
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        do_rename = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close_modal = true;
                    }
                });
            });

        if do_rename {
            rpc.send(ClientRequest::RenameTab {
                tab_id,
                name: name.clone(),
            });
        } else if !close_modal {
            ui_state.rename_tab_dialog = Some((tab_id, name));
        }
    }

    egui::TopBottomPanel::bottom("inventia_status_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            if let Some(err) = &ui_state.snapshot.last_error {
                ui.colored_label(egui::Color32::from_rgb(230, 80, 60), format!("Error: {err}"));
                ui.separator();
            } else {
                ui.label(&ui_state.status_banner);
                ui.separator();
            }

            if let Some(sk) = &ui_state.active_sketch && let Some((uv, snapped)) = sk.cursor_uv {
                ui.monospace(format!("Sketch UV: ({:+.1}, {:+.1}) mm{}", uv.x, uv.y, if snapped { " [SNAP]" } else { "" }));
                ui.separator();
            } else if let Some(e) = ui_state.hovered_edge {
                ui.monospace(format!("Edge #{} (Part #{})", e.edge_id, e.part_id));
                ui.separator();
            } else if let Some(rref) = ui_state.hovered_region {
                ui.monospace(format!("Region #{} (Sketch #{})", rref.region_index, rref.sketch_id));
                ui.separator();
            } else if let Some(fid) = ui_state.primary_face_id().or(ui_state.hovered_face_id)
                && let Some(fd) = ui_state.snapshot.scene.faces.iter().find(|f| f.face_id == fid)
            {
                let kind_str = match fd.kind {
                    FaceSurfaceKind::Plane { .. } => "Planar".to_string(),
                    FaceSurfaceKind::Cylinder { radius_mm, .. } => format!("Cyl R={radius_mm:.1}mm"),
                    FaceSurfaceKind::Other => "Freeform".to_string(),
                };
                ui.monospace(format!("Face #{fid} ({kind_str}, {:.1} mm²)", fd.area_mm2));
                ui.separator();
            }

            telemetry.draw_status_micro_bar(ui);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak("RMB: Orbit | MMB/Ctrl+RMB: Pan | Wheel: Zoom | N: Normal To | F: Fit");
            });
        });
    });

    egui::SidePanel::left("inventia_feature_tree").default_width(245.0).resizable(true).show(ctx, |ui| {
        // Read-only workspaces (view only): selection, hide / show and transparency stay
        // enabled (client-local, see `view_only.rs`); every editing control is disabled inside.
        if drawing_tab {
            crate::drawing_tab::draw_drawing_panel(ui, ui_state, rpc);
        } else if simulation_tab {
            crate::simulation_tab::draw_simulation_panel(ui, ui_state, rpc);
        } else {
            draw_tree_panel(ui, ui_state, camera, rpc);
        }
    });
    // What the panels leave of the window is the visible 3D viewport.
    ui_state.viewport_rect = Some(ctx.available_rect());
    if drawing_tab {
        // The sheet covers the (empty) 3D viewport; it is the last panel.
        crate::drawing_tab::draw_sheet(ctx, ui_state, rpc);
    }
    if simulation_tab {
        crate::simulation_tab::draw_editor(ctx, ui_state, rpc);
        crate::simulation_tab::draw_results_window(ctx, ui_state, rpc);
        crate::simulation_tab::draw_probe_label(ctx, ui_state);
    }

    draw_floating_dialogs(ctx, ui_state, rpc, camera);
    draw_feature_dialogs(ctx, ui_state, rpc);
    crate::feature_dialogs::draw_sketch_plane_selector_dialog(ctx, ui_state, camera);
    crate::feature_dialogs::draw_custom_script_dialog(ctx, ui_state, rpc);
    draw_sketch_inspector(ctx, ui_state);
    draw_variables_panel(ctx, ui_state, rpc);
    if let Some(entry_id) = crate::collab::versions::draw_version_panel(ctx, &mut ui_state.cloud, &ui_state.snapshot, rpc) {
        // Restore the camera that was active when this history entry was last viewed.
        let current = (ui_state.snapshot.active_tab_id, ui_state.current_camera.clone());
        if let Some(prev) = ui_state.snapshot.active_history_id {
            ui_state.history_cameras.insert(prev, current);
        }
        if let Some(&(saved_tab, ref saved_cam)) = ui_state.history_cameras.get(&entry_id) {
            if saved_tab != ui_state.snapshot.active_tab_id {
                rpc.send(ClientRequest::SelectTab { tab_id: saved_tab });
            }
            ui_state.camera_override_pending = Some(saved_cam.clone());
        }
    }
    crate::inspector_panels::draw_comments_window(ctx, ui_state, rpc);
    crate::inspector_panels::draw_custom_script_editor(ctx, ui_state, rpc);
    crate::inspector_panels::draw_script_review(ctx, ui_state, rpc);
    draw_measure_inspector(ctx, ui_state, camera);
    draw_part_properties_panel(ctx, ui_state, camera);
    draw_viewport_context_menu(ctx, ui_state, rpc);
    crate::hover_list::draw(ctx, ui_state, rpc, camera);
    draw_isolate_banner(ctx, ui_state, rpc);
    draw_config_popup(ctx, ui_state, rpc);
    draw_material_popup(ctx, ui_state, rpc);
    draw_appearance_popup(ctx, ui_state, rpc);
    draw_part_studio_mate_reference_dialog(ctx, ui_state, rpc);
    draw_assembly_pattern_dialog(ctx, ui_state, rpc);
    crate::replicate::draw_dialog(ctx, ui_state, rpc);
    crate::replicate::draw_report(ctx, ui_state);
    if !drawing_tab {
        let viewport = ui_state.viewport_rect.unwrap_or_else(|| ctx.available_rect());
        let region = crate::view_fit::ViewportRegion::new(ctx.screen_rect(), Some(viewport));
        draw_view_cube(ctx, camera, crate::view_fit::fit_bounds(ui_state), region);
    }

    // Non-blocking rotating spinner overlay when kernel compute RPC is busy
    if rpc.is_busy() {
        ctx.request_repaint();
        let time = ctx.input(|i| i.time);
        let angle = (time * 6.0) as f32;

        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("busy_loading_circle"))
            .fixed_pos(egui::pos2(screen.center().x - 18.0, screen.bottom() - 105.0))
            .order(egui::Order::Tooltip)
            .interactable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
                let center = rect.center();
                ui.painter().circle_filled(center, 17.0, egui::Color32::from_rgba_premultiplied(20, 24, 30, 210));
                let radius = 10.5;
                let n_pts = 20;
                let mut points = Vec::with_capacity(n_pts);
                for i in 0..n_pts {
                    let a = angle + (i as f32 / n_pts as f32) * std::f32::consts::PI * 1.55;
                    points.push(center + egui::vec2(a.cos() * radius, a.sin() * radius));
                }
                ui.painter().add(egui::Shape::line(
                    points,
                    egui::Stroke::new(2.6_f32, egui::Color32::from_rgb(52, 152, 219)),
                ));
            });
    }
    // Apply this frame's view-only hide / show at once (no frame of lag).
    ui_state.sync_view_only(rpc);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_studio(ui: &mut ClientUiState) -> impl FnMut(&egui::Context) + '_ {
        let mut launcher = crate::launcher::LauncherState::load();
        launcher.in_launcher = false;
        let mut telemetry = crate::profiler_window::ProfilerTelemetry::new();
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        move |ctx| draw_ui(ctx, ui, &mut cam, &rpc, &mut launcher, &mut telemetry)
    }

    #[test]
    fn the_tool_search_list_closes_on_a_click_elsewhere_and_reopens_on_focus() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let mut h = crate::test_ui::UiHarness::with_size(1600.0, 900.0);
        {
            let mut draw = draw_studio(&mut ui);
            h.settle(&mut draw);
            h.click_text("Search tools...", &mut draw);
            h.frame(vec![egui::Event::Text("cham".into())], &mut draw);
            h.frame(Vec::new(), &mut draw);
            assert!(h.find_exact("Chamfer").is_some());
            let count = h.texts_equal("Chamfer");
            h.click_at(egui::pos2(900.0, 600.0), &mut draw);
            h.frame(Vec::new(), &mut draw);
            assert_eq!(h.texts_equal("Chamfer"), count - 1, "the list closed");
            h.click_text("cham", &mut draw);
            h.frame(Vec::new(), &mut draw);
            assert_eq!(h.texts_equal("Chamfer"), count, "focus opens it again");
        }
        assert_eq!(ui.tool_search_query, "cham", "the text is kept");
    }

    #[test]
    fn the_viewport_menu_closes_on_a_press_outside_it() {
        for at in [egui::pos2(900.0, 700.0), egui::pos2(60.0, 500.0)] {
            let mut ui = ClientUiState::new("127.0.0.1:9099");
            ui.viewport_context_menu_pos = Some([500.0, 300.0]);
            let mut h = crate::test_ui::UiHarness::with_size(1600.0, 900.0);
            {
                let mut draw = draw_studio(&mut ui);
                h.settle(&mut draw);
                assert!(h.find_exact("Show All Parts").is_some(), "menu shown");
                h.click_at(at, &mut draw);
                assert!(h.find_exact("Show All Parts").is_none(), "menu closed by a press at {at:?}");
            }
            assert_eq!(ui.viewport_context_menu_pos, None);
        }
    }

    /// "Create Drawing" creates a real Drawing tab (not a Part Studio named "Drawing").
    #[test]
    fn create_drawing_sends_the_drawing_kind() {
        let tab = |id, name: &str, kind| StudioTabSummary { id, name: name.into(), kind };
        let tabs = vec![
            tab(1, "Part Studio 1", StudioTabKind::PartStudio),
            tab(2, "Assembly 1", StudioTabKind::Assembly),
            tab(3, "Drawing of bracket", StudioTabKind::PartStudio),
            tab(4, "Drawing 1", StudioTabKind::Drawing),
        ];
        let ClientRequest::CreateTab { name, kind } = create_tab_request(&tabs, StudioTabKind::Drawing) else {
            panic!("expected CreateTab")
        };
        assert_eq!((name.as_str(), kind), ("Drawing 2", StudioTabKind::Drawing));
        let ClientRequest::CreateTab { name, kind } = create_tab_request(&tabs, StudioTabKind::PartStudio) else {
            panic!("expected CreateTab")
        };
        assert_eq!((name.as_str(), kind), ("Part Studio 3", StudioTabKind::PartStudio));
        let ClientRequest::CreateTab { kind, .. } = create_tab_request(&tabs, StudioTabKind::Assembly) else {
            panic!("expected CreateTab")
        };
        assert_eq!(kind, StudioTabKind::Assembly);
    }

    /// "Create Simulation" creates a Simulation tab.
    #[test]
    fn create_simulation_sends_the_simulation_kind() {
        let tabs = vec![StudioTabSummary { id: 1, name: "Part Studio 1".into(), kind: StudioTabKind::PartStudio }];
        let ClientRequest::CreateTab { name, kind } = create_tab_request(&tabs, StudioTabKind::Simulation) else {
            panic!("expected CreateTab")
        };
        assert_eq!((name.as_str(), kind), ("Simulation 1", StudioTabKind::Simulation));
    }

    // --- Top bar through the whole studio UI ---

    use crate::test_ui::UiHarness;

    struct Studio {
        ui: ClientUiState,
        cam: OrbitCamera,
        launcher: LauncherState,
        telemetry: ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn studio() -> Studio {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        Studio {
            ui: ClientUiState::new("127.0.0.1:9099"),
            cam: OrbitCamera::default(),
            launcher,
            telemetry: ProfilerTelemetry::new(),
            rpc: RpcClientHandle::detached_for_test(),
        }
    }

    #[test]
    fn the_top_bar_has_no_ortho_toggle_and_the_view_cube_button_still_switches_projection() {
        let mut s = studio();
        s.cam.orthographic = false;
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Planes") && h.find_exact("Fit [F]").is_some(), "the view group is drawn");
        assert_eq!(h.texts_equal("Ortho"), 0, "no Ortho checkbox in the top bar");
        assert_eq!(h.texts_equal("Persp"), 1, "the view cube projection button");
        h.click_exact_text("Persp", &mut draw);
        assert_eq!(h.texts_equal("Ortho"), 1, "only the view cube button, now showing Ortho");
        drop(draw);
        assert!(s.cam.orthographic, "the view cube button switches to orthographic");
    }

    /// Rect of the first painted text equal to `text`.
    fn exact(h: &UiHarness, text: &str) -> egui::Rect {
        h.find_exact(text).unwrap_or_else(|| panic!("{text:?} not drawn"))
    }

    #[test]
    fn at_a_narrow_width_the_variables_button_does_not_overlap_the_view_group() {
        // Every width from a small laptop window to full HD, in 20 px steps.
        for width in (0..=56).map(|i| 860.0 + 20.0 * i as f32) {
            let mut s = studio();
            s.ui.connected = true;
            let mut h = UiHarness::with_size(width, 800.0);
            h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
            let right = ["Variables", "Search tools..."].map(|t| exact(&h, t));
            for left in ["Planes", "Fit [F]", "Normal [N]", "Iso", "Top", "Front", "Right", "File"] {
                let l = exact(&h, left);
                for r in &right {
                    assert!(!l.intersects(*r), "at width {width}: {left:?} {l:?} overlaps {r:?}");
                }
            }
            for r in &right {
                assert!(r.right() <= width + 0.5, "at width {width}: {r:?} off screen");
            }
        }
    }

    /// With a wrapped (taller) top bar and the side panel open, the view cube lies inside
    /// the central viewport, top-right with a margin.
    #[test]
    fn the_view_cube_stays_in_the_top_right_of_the_viewport() {
        for width in [900.0, 1100.0, 1280.0, 1920.0] {
            let mut s = studio();
            s.ui.connected = true;
            let mut h = UiHarness::with_size(width, 800.0);
            h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
            let vp = s.ui.viewport_rect.expect("viewport rect recorded");
            let cube = h.ctx().memory(|m| m.area_rect(egui::Id::new("inventia_view_cube"))).expect("view cube drawn");
            assert!(vp.left() > 100.0, "at width {width}: the tree panel is open {vp:?}");
            assert!(vp.contains_rect(cube), "at width {width}: cube {cube:?} outside the viewport {vp:?}");
            let (right_gap, top_gap) = (vp.right() - cube.right(), cube.top() - vp.top());
            assert!((4.0..=30.0).contains(&right_gap), "at width {width}: right margin {right_gap}");
            assert!((4.0..=30.0).contains(&top_gap), "at width {width}: top margin {top_gap}");
            // Nothing of the (possibly wrapped) top bar is under the cube.
            let top_bar_bottom = h
                .texts_with_rects()
                .iter()
                .filter(|(t, _)| ["Planes", "Fit [F]", "Variables", "File"].contains(&t.as_str()))
                .map(|(_, r)| r.bottom())
                .fold(0.0_f32, f32::max);
            assert!(cube.top() > top_bar_bottom, "at width {width}: cube {cube:?} over the top bar (bottom {top_bar_bottom})");
        }
        // A narrow window wraps the top bar to more rows than a wide one.
        let tops: Vec<f32> = [900.0, 1920.0]
            .iter()
            .map(|&w| {
                let mut s = studio();
                let mut h = UiHarness::with_size(w, 800.0);
                h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
                s.ui.viewport_rect.unwrap().top()
            })
            .collect();
        assert!(tops[0] > tops[1] + 10.0, "the top bar wraps at 900 px: viewport tops {tops:?}");
    }

    #[test]
    fn the_variables_window_opens_left_of_the_view_cube() {
        for width in [1100.0, 1280.0, 1600.0] {
            let mut s = studio();
            s.ui.show_variables_panel = true;
            let mut h = UiHarness::with_size(width, 800.0);
            h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
            let area = |id: egui::Id| h.ctx().memory(|m| m.area_rect(id)).unwrap_or_else(|| panic!("no area {id:?}"));
            let window = area(egui::Id::new("variables_panel_window"));
            let cube = area(egui::Id::new("inventia_view_cube"));
            assert!(!window.intersects(cube), "at width {width}: Variables window {window:?} covers the view cube {cube:?}");
            assert!(window.top() > 30.0, "below the top bar: {window:?}");
        }
    }
}
