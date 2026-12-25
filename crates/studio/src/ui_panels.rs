#![forbid(unsafe_code)]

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
use crate::launcher::{ControlSchema, LauncherState, pick_save_step_dialog};
use inventia_protocol::cloud::Permissions;
use crate::profiler_window::ProfilerTelemetry;
use crate::rpc_client::RpcClientHandle;
use crate::tree_panel::draw_tree_panel;
pub use crate::ui_state::ClientUiState;
use crate::view_cube::draw_view_cube;
use crate::widgets::WindowPlacement as _;

/// A menu that opens above its button, for buttons at the bottom of the window: opened downwards
/// it would be pushed up over the button, and a second click there would choose something.
fn menu_above(ui: &egui::Ui, id: &str, button: &egui::Response, add: impl FnOnce(&mut egui::Ui)) {
    let id = egui::Id::new(id);
    if button.clicked() {
        ui.memory_mut(|m| m.toggle_popup(id));
    }
    egui::popup::popup_above_or_below_widget(ui, id, button, egui::AboveOrBelow::Above, egui::popup::PopupCloseBehavior::CloseOnClick, |ui| {
        ui.set_min_width(170.0);
        add(ui);
    });
}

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
    // Clicked tool, and whether it also works in a read-only document.
    let mut chosen_tool: Option<(crate::toolbar::ToolAction, bool)> = None;
    // A Drawing tab shows a 2D sheet editor instead of the Part Studio tools / tree / viewport.
    let drawing_tab = crate::drawing_tab::is_drawing_tab(&ui_state.snapshot);
    // A Simulation tab swaps the modelling toolbar and tree for the study UI; the 3D
    // viewport (model / results, face picking) and the view buttons stay.
    let simulation_tab = crate::simulation_tab::is_simulation_tab(&ui_state.snapshot);

    // The right-hand controls are laid out first (right to left) and the wrapped
    // toolbar only gets the width left of them, so nothing is drawn over wrapped items.
    egui::TopBottomPanel::top("inventia_top_bar").show(ctx, |ui| {
        ui.add_space(2.0);
        let bar = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(bar, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Top-right controls: Status, Sync, Spectate, Live, Search bar & Variables
                if !ui_state.connected {
                    let red = egui::Color32::from_rgb(231, 76, 60);
                    if ui_state.status_banner.starts_with(inventia_protocol::PIN_MISMATCH_PREFIX) {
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

                #[cfg(not(target_arch = "wasm32"))]
                crate::assistant_panel::draw_button(ui, &mut ui_state.assistant);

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
                                    let matches: Vec<&crate::toolbar::Tool> = crate::toolbar::tools(ui_state)
                                        .iter()
                                        .filter(|t| t.label.to_lowercase().contains(&query) || t.group.to_lowercase().contains(&query))
                                        .collect();

                                    let help = crate::toolbar::how_to(&query);
                                    if let Some(text) = help {
                                        ui.set_max_width(300.0);
                                        ui.label(text);
                                    }
                                    if matches.is_empty() {
                                        if help.is_none() {
                                            ui.weak("No matching tools");
                                        }
                                    } else {
                                        let hit_enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        for (i, t) in matches.into_iter().enumerate() {
                                            let btn = ui.add(egui::Button::new(t.label).shortcut_text(t.key)).on_hover_text(t.tip);
                                            if btn.clicked() || (hit_enter && i == 0) {
                                                chosen_tool = Some((t.act, t.view_only));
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
                        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                            ui_state.tool_search_query.clear();
                        }
                        ui_state.tool_search_open = false;
                    }
                }
            let rest = ui.available_size();
            ui.allocate_ui_with_layout(rest, egui::Layout::left_to_right(egui::Align::Center), |ui| {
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
                        location: ui_state.cloud.default_location(),
                        post_open: None,
                        focus_once: true,
                    });
                }
                ui.separator();
                if !ui_state.cloud.in_browser && ui.add_enabled(!read_only, egui::Button::new("Import STEP into this document...")).clicked() {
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
                        ui_state.status_banner = "Undone".into();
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

            if let Some(name) = ui_state.cloud.open_doc.as_ref().map(|d| d.name.clone())
                && crate::toolbar::document_name(ui, &name)
            {
                ui_state.cloud.version_panel_open = !ui_state.cloud.version_panel_open;
            }

            // Version control: shown once there is more than the one main line of work.
            if ui_state.snapshot.active_branch != "main"
                && ui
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
                    ui_state.status_banner = "Undone".into();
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

            });
        });
        ui.add(egui::Separator::default().spacing(4.0));

        // The tools of this tab: one line, always.
        if drawing_tab {
            ui.horizontal(|ui| crate::drawing_tab::draw_toolbar(ui, ui_state, rpc));
        } else {
            // The two halves need the state one after the other, not at once.
            let shared = std::cell::RefCell::new(&mut *ui_state);
            let cam = std::cell::RefCell::new(&mut *camera);
            crate::toolbar::row(
                ui,
                |ui| {
                    let ui_state = &mut **shared.borrow_mut();
                    if ui_state.active_sketch.is_some() {
                        crate::toolbar::draw_sketch_end(ui, ui_state, rpc);
                        ui.add(egui::Separator::default().spacing(6.0));
                    }
                    crate::toolbar::draw_view_buttons(ui, ui_state, &mut cam.borrow_mut());
                    if !simulation_tab && !ui_state.snapshot.is_assembly && ui_state.active_sketch.is_none() && !ui_state.is_read_only() {
                        crate::toolbar::draw_scripts_menu(ui, ui_state);
                    }
                    ui.add(egui::Separator::default().spacing(6.0));
                },
                |ui| {
                    let ui_state = &mut **shared.borrow_mut();
                    if simulation_tab {
                        crate::simulation_tab::draw_toolbar(ui, ui_state, rpc);
                    } else if let Some(act) = crate::toolbar::draw_tools(ui, ui_state) {
                        chosen_tool = Some((act, true));
                    }
                },
            );
        }
        ui.add_space(2.0);
    });

    if let Some((act, view_only)) = chosen_tool {
        if ui_state.is_read_only() && !view_only {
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
                if ui_state.connected_peers.iter().all(|p| p.client_id == ui_state.my_client_id) {
                    ui.weak("No other collaborators currently connected.");
                } else {
                    for peer in &ui_state.connected_peers {
                        ui.horizontal(|ui| {
                            let is_spectating = ui_state.spectating_client_id == Some(peer.client_id);
                            let who = if peer.agent { format!("AI agent of {}", peer.email) } else { peer.email.clone() };
                            let you = if peer.client_id == ui_state.my_client_id { ", you" } else { "" };
                            ui.label(format!("{who} ({}{you})", peer.active_tab_name));
                            if !you.is_empty() {
                                return;
                            }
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
            let plus = ui.add_enabled(!read_only, egui::Button::new("+")).on_hover_text("New tab");
            menu_above(ui, "new_tab_menu", &plus, |ui| {
                for (label, kind) in [
                    ("Create Part Studio", StudioTabKind::PartStudio),
                    ("Create Assembly", StudioTabKind::Assembly),
                    ("Create Drawing", StudioTabKind::Drawing),
                    ("Create Simulation", StudioTabKind::Simulation),
                ] {
                    if ui.button(label).clicked() {
                        rpc.send(create_tab_request(&ui_state.snapshot.tabs, kind));
                    }
                }
                ui.separator();
                if !ui_state.cloud.in_browser && ui.button("Import STEP File...").clicked() {
                    if let Some(path) = pick_open_step_dialog() {
                        ui_state.close_all_dialogs(rpc);
                        rpc.send(ClientRequest::ImportStep { path });
                    }
                }
            });

            ui.separator();

            // Right-aligned inspection tools
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let quick_summary = ui_state.compute_quick_measure_summary();
                let (measure_label, is_green) = if let Some(summary) = &quick_summary {
                    (format!("{summary}"), true)
                } else if let Some((p0, p1)) = ui_state.measure_line_mm {
                    let dx = (p1[0] - p0[0]) as f64;
                    let dy = (p1[1] - p0[1]) as f64;
                    let dz = (p1[2] - p0[2]) as f64;
                    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                    (format!("{:.2} mm", dist), true)
                } else if !ui_state.measure_items.is_empty() {
                    (format!("({}) Items", ui_state.measure_items.len()), false)
                } else {
                    ("Measure".to_string(), false)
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

                if ui.selectable_label(ui_state.mass_props_open, "Mass properties").on_hover_text("Mass, Volume, & Inertia Properties").clicked() {
                    ui_state.mass_props_open = !ui_state.mass_props_open;
                }

                ui.separator();

                let tabs = ui_state.snapshot.tabs.clone();
                let active = ui_state.snapshot.active_tab_id;
                let label = |tab: &inventia_protocol::StudioTabSummary| {
                    let icon = match tab.kind {
                        StudioTabKind::PartStudio => "[Part]",
                        StudioTabKind::Assembly => "[Asm]",
                        StudioTabKind::Drawing => "[Drw]",
                        StudioTabKind::Simulation => "[Sim]",
                    };
                    format!("{icon} {}", tab.name)
                };
                // More tabs than fit: the row scrolls, and a list has them all.
                let (crowded_key, active_key) = (egui::Id::new("tab_bar_crowded"), egui::Id::new("tab_bar_active"));
                if ui.data(|d| d.get_temp::<bool>(crowded_key)).unwrap_or(false) {
                    let all = ui.button(format!("All tabs ({}) ▲", tabs.len()));
                    menu_above(ui, "all_tabs_menu", &all, |ui| {
                        egui::ScrollArea::vertical().max_height(400.0).min_scrolled_height(400.0).show(ui, |ui| {
                            for tab in &tabs {
                                if ui.selectable_label(tab.id == active, label(tab)).clicked() && tab.id != active {
                                    ui_state.close_all_dialogs(rpc);
                                    rpc.send(ClientRequest::SelectTab { tab_id: tab.id });
                                }
                            }
                        });
                    });
                }
                let moved = ui.data(|d| d.get_temp::<inventia_protocol::StudioTabId>(active_key)) != Some(active);
                ui.data_mut(|d| d.insert_temp(active_key, active));
                ui.style_mut().always_scroll_the_only_direction = true;

                // Left-to-right tabs list
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let row = egui::ScrollArea::horizontal().id_salt("tab_row").auto_shrink([false, true]);
                    let shown = row.scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| ui.horizontal(|ui| for tab in &tabs {
                        let is_active = tab.id == active;
                        let resp = ui.selectable_label(is_active, label(tab));
                        if is_active && moved {
                            resp.scroll_to_me(None);
                        }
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
                    }));
                    let crowded = shown.content_size.x > shown.inner_rect.width() + 1.0;
                    ui.data_mut(|d| d.insert_temp(crowded_key, crowded));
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
                    do_rename |= crate::widgets::rename_field(ui, egui::Id::new(("Rename Tab", tab_id)), &mut name);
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

            let part_name = |id| ui_state.snapshot.parts.iter().find(|p| p.part_id == id).map_or("a part", |p| p.name.as_str());
            if let Some(sk) = &ui_state.active_sketch && let Some((uv, snapped)) = sk.cursor_uv {
                ui.monospace(format!("Sketch UV: ({:+.1}, {:+.1}) mm{}", uv.x, uv.y, if snapped { " [SNAP]" } else { "" }));
                ui.separator();
            } else if let Some(e) = ui_state.hovered_edge {
                ui.label(format!("Edge of {}", part_name(e.part_id)));
                ui.separator();
            } else if let Some(rref) = ui_state.hovered_region {
                ui.label(format!("Closed shape {} of a sketch", rref.region_index + 1));
                ui.separator();
            } else if let Some(fid) = ui_state.primary_face_id().or(ui_state.hovered_face_id)
                && let Some(fd) = ui_state.snapshot.scene.faces.iter().find(|f| f.face_id == fid)
            {
                let kind_str = match fd.kind {
                    FaceSurfaceKind::Plane { .. } => "Flat face".to_string(),
                    FaceSurfaceKind::Cylinder { radius_mm, .. } => format!("Round face, R {radius_mm:.1} mm"),
                    FaceSurfaceKind::Other => "Curved face".to_string(),
                };
                ui.label(format!("{kind_str}, {:.1} mm²", fd.area_mm2));
                ui.separator();
            }

            telemetry.draw_status_micro_bar(ui);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(match launcher.settings.control_schema {
                    ControlSchema::Onshape => "Turn: right-drag   Move: middle-drag   Zoom: wheel   F: show all",
                    ControlSchema::SolidWorks => "Turn: middle-drag   Move: Ctrl + middle-drag   Zoom: wheel   F: show all",
                    ControlSchema::Fusion360 => "Turn: Shift + middle-drag   Move: middle-drag   Zoom: wheel   F: show all",
                });
            });
        });
    });

    #[cfg(not(target_arch = "wasm32"))]
    crate::assistant_panel::draw_panel(ctx, ui_state, rpc, launcher);

    // Each kind of tab keeps its own width: an assembly's rows are longer.
    let panel = if ui_state.snapshot.is_assembly { "inventia_assembly_tree" } else { "inventia_feature_tree" };
    egui::SidePanel::left(panel).default_width(245.0).width_range(150.0..=900.0).resizable(true).show(ctx, |ui| {
        // Read-only workspaces (view only): selection, hide / show and transparency stay
        // enabled (client-local, see `view_only.rs`); every editing control is disabled inside.
        if drawing_tab {
            crate::drawing_tab::draw_drawing_panel(ui, ui_state, rpc);
        } else if simulation_tab {
            crate::simulation_tab::draw_simulation_panel(ui, ui_state, rpc);
        } else {
            crate::widgets::keep_width(ui, |ui| draw_tree_panel(ui, ui_state, camera, rpc));
        }
    });
    // What the panels leave of the window is the visible 3D viewport.
    ui_state.viewport_rect = Some(ctx.available_rect());
    crate::widgets::set_dialog_area(ctx, ctx.available_rect());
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
    draw_viewport_context_menu(ctx, ui_state, camera, rpc);
    crate::hover_list::draw(ctx, ui_state, rpc, camera);
    draw_isolate_banner(ctx, ui_state, rpc);
    draw_config_popup(ctx, ui_state, rpc);
    draw_material_popup(ctx, ui_state, rpc);
    crate::materials::draw_editor(ctx, ui_state, rpc);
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

    if let Some(work) = &ui_state.work {
        draw_work(ctx, work, ui_state.connected_peers.len() > 1, rpc);
    } else if rpc.is_busy() {
        // Non-blocking rotating spinner overlay when kernel compute RPC is busy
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

/// What the server computes for a while now, with a button to stop it. Everything else stays
/// usable meanwhile.
fn draw_work(ctx: &egui::Context, work: &inventia_protocol::WorkProgress, shared: bool, rpc: &RpcClientHandle) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("work_progress"))
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(egui::pos2(screen.center().x, screen.bottom() - 60.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.vertical(|ui| {
                        let what = work_title(&work.what);
                        let by = work.by.as_deref().filter(|_| shared).map(|b| format!(" ({b})")).unwrap_or_default();
                        ui.label(egui::RichText::new(format!("{what}{by}  {:.0} s", work.seconds)).strong());
                        let step = match (work.step.as_str(), work.total) {
                            _ if work.stopping => "Stopping...".to_string(),
                            ("", _) => String::new(),
                            (step, 0) => format!("{step} (step {})", work.done),
                            (step, total) => format!("{step} (step {} of {total})", work.done),
                        };
                        if !step.is_empty() {
                            ui.add(egui::Label::new(egui::RichText::new(step).weak()).truncate());
                        }
                    });
                    if ui.add_enabled(!work.stopping, egui::Button::new("Cancel")).on_hover_text("Stop this; the document stays as it was").clicked() {
                        rpc.send(ClientRequest::CancelWork);
                    }
                });
            });
        });
}

/// The kind of request in words: "UpsertFeature.Extrude" -> "Computing Extrude".
fn work_title(what: &str) -> String {
    if what.contains(' ') {
        return what.to_string();
    }
    let name = what.rsplit('.').next().unwrap_or(what);
    let mut words = String::new();
    for c in name.chars() {
        if c.is_uppercase() && !words.is_empty() {
            words.push(' ');
        }
        words.push(c);
    }
    format!("Computing {words}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::DatumPlane;

    #[test]
    fn a_long_computation_is_shown_and_can_be_stopped() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let work = |step: &str| inventia_protocol::WorkProgress {
            what: "UpsertFeature.SheetMetal".into(),
            client_id: 1,
            by: None,
            step: step.into(),
            done: 3,
            total: 12,
            seconds: 4.0,
            stopping: false,
        };
        ui.work = Some(work("Rib holes"));
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = crate::test_ui::UiHarness::with_size(1000.0, 700.0);
        let mut draw = |ctx: &egui::Context| draw_work(ctx, ui.work.as_ref().unwrap(), false, &rpc);
        h.settle(&mut draw);
        assert!(h.find_exact("Computing Sheet Metal  4 s").is_some());
        assert!(h.find_exact("Rib holes (step 3 of 12)").is_some());
        h.click_text("Cancel", &mut draw);
        assert!(matches!(rpc.take_queued().0[..], [ClientRequest::CancelWork]));
    }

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

    #[test]
    fn a_right_click_on_a_sketch_offers_what_sketches_need() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let sketch = |id, name: &str| inventia_protocol::FeatureNode::Sketch(inventia_protocol::SketchData::new(id, name.into(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top)));
        ui.snapshot.features = vec![sketch(3, "Outline"), sketch(4, "Holes")];
        ui.viewport_context_menu_pos = Some([500.0, 300.0]);
        ui.context_menu_sketch = Some(4);
        let mut launcher = crate::launcher::LauncherState::load();
        launcher.in_launcher = false;
        let mut telemetry = crate::profiler_window::ProfilerTelemetry::new();
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut h = crate::test_ui::UiHarness::with_size(1600.0, 900.0);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut cam, &rpc, &mut launcher, &mut telemetry);
        h.settle(&mut draw);
        for t in ["Edit Sketch", "Hide Sketch", "Hide Other Sketches", "Show All Sketches"] {
            assert!(h.find_exact(t).is_some(), "{t}");
        }
        rpc.take_queued();
        h.click_exact_text("Hide All Sketches", &mut draw);
        let sent = rpc.take_queued().0;
        assert!(matches!(&sent[..], [ClientRequest::SetFeatureVisibility { feature_ids, visible: false }] if feature_ids == &[3, 4]), "one request: {sent:?}");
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
        assert!(h.has_text("View ▼") && h.find_exact("Fit").is_some(), "the view group is drawn");
        assert_eq!(h.texts_equal("Ortho"), 0, "no Ortho checkbox in the top bar");
        assert_eq!(h.texts_equal("Persp"), 1, "the view cube projection button");
        h.click_exact_text("Persp", &mut draw);
        assert_eq!(h.texts_equal("Ortho"), 1, "only the view cube button, now showing Ortho");
        drop(draw);
        assert!(s.cam.orthographic, "the view cube button switches to orthographic");
    }

    #[test]
    fn a_second_click_on_plus_closes_its_menu_and_makes_no_tab() {
        let mut s = studio();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        for _ in 0..3 {
            h.click_exact_text("+", &mut draw);
            h.settle(&mut draw);
            let last = exact(&h, "Create Simulation");
            assert!(last.bottom() < exact(&h, "+").top(), "above the button: {last:?}");
            h.click_exact_text("+", &mut draw);
            h.settle(&mut draw);
            assert!(!h.has_text("Create Simulation"));
        }
        assert!(!s.rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::CreateTab { .. })));
        h.click_exact_text("+", |ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
        h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
        h.click_text("Create Simulation", |ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
        assert!(s.rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::CreateTab { .. })));
    }

    #[test]
    fn the_undo_button_takes_the_last_message_away() {
        let mut s = studio();
        s.ui.connected = true;
        s.ui.snapshot.undo_depth = 1;
        s.ui.snapshot.can_undo = true;
        s.ui.status_banner = "Also deleted: Sheet 1".into();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Also deleted"));
        h.click_exact_text("Undo", &mut draw);
        h.settle(&mut draw);
        assert!(!h.has_text("Also deleted"));
        assert!(s.rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::Undo)));
    }

    #[test]
    fn many_tabs_leave_the_buttons_beside_them_alone() {
        let mut s = studio();
        s.ui.snapshot.tabs = (1..=14).map(|id| StudioTabSummary { id, name: format!("Part Studio {id}"), kind: StudioTabKind::PartStudio }).collect();
        s.ui.snapshot.active_tab_id = 1;
        let mut h = UiHarness::with_size(1000.0, 720.0);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Mass properties", &mut draw);
        h.settle(&mut draw);
        h.click_text("All tabs (14)", &mut draw);
        h.settle(&mut draw);
        h.click_text("Part Studio 13", &mut draw);
        assert!(s.ui.mass_props_open);
        let sent = s.rpc.take_queued().0;
        let picked: Vec<_> = sent.iter().filter_map(|r| if let ClientRequest::SelectTab { tab_id } = r { Some(*tab_id) } else { None }).collect();
        assert_eq!(picked, [13], "only from the list");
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
            for left in ["View ▼", "Fit", "Sketch", "Extrude", "File"] {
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

    /// With the side panel open, the view cube lies inside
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
                .filter(|(t, _)| ["View ▼", "Fit", "Variables", "File"].contains(&t.as_str()))
                .map(|(_, r)| r.bottom())
                .fold(0.0_f32, f32::max);
            assert!(cube.top() > top_bar_bottom, "at width {width}: cube {cube:?} over the top bar (bottom {top_bar_bottom})");
        }
        // Tools that do not fit go under "More": the bar never takes more of a narrow window.
        let tops: Vec<f32> = [900.0, 1920.0]
            .iter()
            .map(|&w| {
                let mut s = studio();
                let mut h = UiHarness::with_size(w, 800.0);
                h.settle(|ctx| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry));
                s.ui.viewport_rect.unwrap().top()
            })
            .collect();
        assert_eq!(tops[0], tops[1], "same height at 900 px: viewport tops {tops:?}");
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

    fn rectangle_with_a_hole() -> inventia_protocol::SketchData {
        use inventia_math::{DVec2, SketchCurve};
        let mut sk = inventia_protocol::SketchData::new(5, "Sketch 1".into(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top));
        sk.points = [(0.0, 0.0), (80.0, 0.0), (80.0, 50.0), (0.0, 50.0), (40.0, 25.0)].map(|(x, y)| DVec2::new(x, y)).to_vec();
        sk.curves = (0..4).map(|i| SketchCurve::Line { id: i + 1, start_idx: i as usize, end_idx: (i as usize + 1) % 4 }).collect();
        sk.curves.push(SketchCurve::Circle { id: 5, center_idx: 4, radius_mm: 6.0 });
        sk
    }

    /// While sketching in a narrow window, "Finish sketch" is in view and every tool that does
    /// not fit is under "More".
    #[test]
    fn a_narrow_window_keeps_every_sketch_tool_reachable() {
        let mut s = studio();
        s.ui.active_sketch = Some(crate::sketch_session::ActiveSketchSession::new(rectangle_with_a_hole()));
        let mut h = UiHarness::with_size(900.0, 800.0);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        assert!(exact(&h, "Finish sketch").right() <= 900.0);
        assert!(h.find_exact("Slot").is_none(), "does not fit");
        h.click_exact_text("More ▼", &mut draw);
        h.click_exact_text("Slot", &mut draw);
        drop(draw);
        assert_eq!(s.ui.active_sketch.unwrap().tool, crate::sketch_session::SketchTool::Slot);
    }

    /// Extrude from the sketch window takes the plate, not the disc in its hole, and is ready
    /// to be created without another click.
    #[test]
    fn extrude_from_a_sketch_picks_its_outer_shape() {
        let mut s = studio();
        let mut session = crate::sketch_session::ActiveSketchSession::new(rectangle_with_a_hole());
        session.refresh_loops();
        assert_eq!(session.sketch.regions.len(), 2, "plate and disc");
        let plate = session.sketch.regions.iter().find(|r| !r.holes_ccw.is_empty()).unwrap().index;
        s.ui.active_sketch = Some(session);
        s.ui.finish_sketch_and_open_extrude(&s.rpc);
        let picked: Vec<u32> = s.ui.extrude_dialog.as_ref().unwrap().selected_regions.iter().map(|r| r.region_index).collect();
        assert_eq!(picked, vec![plate]);
    }

    /// On a face of a part the outline of the face is there too: only what was drawn is picked,
    /// so "Remove" makes a hole and not a missing plate.
    #[test]
    fn extrude_from_a_sketch_on_a_face_picks_the_drawn_shape() {
        let mut s = studio();
        let mut sk = rectangle_with_a_hole();
        // As the node reports it: the rectangle is the face, only the circle was drawn.
        let mut session = crate::sketch_session::ActiveSketchSession::new(sk.clone());
        session.refresh_loops();
        sk.regions = session.sketch.regions.clone();
        let disc = sk.regions.iter().find(|r| r.holes_ccw.is_empty()).unwrap().index;
        sk.curves.retain(|c| matches!(c, inventia_math::SketchCurve::Circle { .. }));
        sk.plane = inventia_protocol::SketchPlaneRef::PlanarFace { source_face_id: 3, frame: Default::default(), pin: Default::default() };
        s.ui.snapshot.features = vec![inventia_protocol::FeatureNode::Sketch(sk)];
        s.ui.open_extrude_dialog(&s.rpc);
        let picked: Vec<u32> = s.ui.extrude_dialog.as_ref().unwrap().selected_regions.iter().map(|r| r.region_index).collect();
        assert_eq!(picked, vec![disc]);

        // From the sketch window: nothing is picked until the node has numbered the shapes.
        s.ui.extrude_dialog = None;
        let Some(inventia_protocol::FeatureNode::Sketch(evaluated)) = s.ui.snapshot.features.pop() else { unreachable!() };
        s.ui.active_sketch = Some(crate::sketch_session::ActiveSketchSession::new(evaluated.clone()));
        s.ui.finish_sketch_and_open_extrude(&s.rpc);
        let mut h = UiHarness::new();
        h.settle(|ctx| crate::feature_dialogs::draw_feature_dialogs(ctx, &mut s.ui, &s.rpc));
        assert!(s.ui.extrude_dialog.as_ref().unwrap().selected_regions.is_empty());
        s.ui.snapshot.features = vec![inventia_protocol::FeatureNode::Sketch(evaluated)];
        h.settle(|ctx| crate::feature_dialogs::draw_feature_dialogs(ctx, &mut s.ui, &s.rpc));
        let picked: Vec<u32> = s.ui.extrude_dialog.as_ref().unwrap().selected_regions.iter().map(|r| r.region_index).collect();
        assert_eq!(picked, vec![disc]);
    }

    /// The dots offered while mating go away with the mate window, without a mouse move.
    #[test]
    fn mate_dots_go_with_the_window() {
        let mut s = studio();
        s.ui.candidate_mate_points = vec![[1.0, 2.0, 3.0]];
        s.ui.overlay_dirty = false;
        UiHarness::new().settle(|ctx| crate::feature_dialogs::draw_feature_dialogs(ctx, &mut s.ui, &s.rpc));
        assert!(s.ui.candidate_mate_points.is_empty() && s.ui.overlay_dirty);
    }

    /// Resting on a tool explains it.
    #[test]
    fn hovering_a_tool_shows_what_it_does() {
        let mut s = studio();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut s.ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        let at = exact(&h, "Extrude").center();
        h.frame(vec![egui::Event::PointerMoved(at)], &mut draw);
        for _ in 0..90 {
            h.frame(Vec::new(), &mut draw);
        }
        let tip = crate::toolbar::tools(&ClientUiState::default()).iter().find(|t| t.label == "Extrude").unwrap().tip;
        assert!(h.has_text(&tip[..12]), "{tip}");
    }

    /// Typing right after the window opens replaces the depth.
    #[test]
    fn a_depth_can_be_typed_at_once() {
        let mut s = studio();
        s.ui.open_extrude_dialog(&s.rpc);
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| crate::feature_dialogs::draw_feature_dialogs(ctx, &mut s.ui, &s.rpc);
        h.settle(&mut draw);
        h.frame(vec![egui::Event::Text("12".into())], &mut draw);
        h.settle(&mut draw);
        drop(draw);
        assert_eq!(s.ui.extrude_dialog.as_ref().unwrap().depth_mm, 12.0);
    }
}
