#![forbid(unsafe_code)]
//! Mate reference rows of the Part Studio / Assembly trees (select, hide / show, delete) and
//! the pure Hide / Hide Other / Hide All request builders shared by the sketch, plane and
//! connector context menus.

use egui::{Color32, RichText};
use inventia_protocol::{ClientRequest, DatumKind, FeatureId, FeatureNode, MateReferenceDef};

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;

/// Manual mate references of the active tab as `(owner name, connector)`, de-duplicated by id
/// (the snapshot lists them both flat and per part) and sorted by id = creation order.
/// `with_catalog` also lists connectors of catalog parts (Assembly).
pub fn manual_connectors(ui_state: &ClientUiState, with_catalog: bool) -> Vec<(String, MateReferenceDef)> {
    let snap = &ui_state.snapshot;
    let mut out: Vec<(String, MateReferenceDef)> = Vec::new();
    let mut push = |owner: &str, mc: &MateReferenceDef| {
        if !out.iter().any(|(_, m)| m.id == mc.id) {
            out.push((owner.to_string(), mc.clone()));
        }
    };
    for p in &snap.parts {
        for mc in &p.mate_references {
            push(&p.name, mc);
        }
    }
    if with_catalog {
        for cat in &snap.part_catalog {
            for mc in &cat.part.mate_references {
                push(&cat.part.name, mc);
            }
        }
    }
    for mc in &snap.mate_references {
        let owner = snap.parts.iter().find(|p| p.part_id == mc.part_id).map_or("Part Studio", |p| p.name.as_str());
        push(owner, mc);
    }
    out.sort_by_key(|(_, m)| m.id);
    out
}

/// Mate references of the part an assembly instance shows (its own evaluated part first, else
/// the tab's part), sorted by id: the children of the instance row.
pub fn instance_connectors(ui_state: &ClientUiState, inst: &inventia_protocol::AssemblyInstance) -> Vec<MateReferenceDef> {
    let snap = &ui_state.snapshot;
    let part = crate::scene_sync::catalog_entry_for_instance(&snap.part_catalog, inst)
        .map(|c| &c.part)
        .or_else(|| snap.parts.iter().find(|p| p.part_id == inst.source_part_id));
    let mut out: Vec<MateReferenceDef> = part.map(|p| p.mate_references.clone()).unwrap_or_default();
    out.sort_by_key(|m| m.id);
    out
}

/// Every connector an Assembly shows (all instances' parts plus the assembly's own): the scope
/// of Hide Other / Hide All in an instance's connector dropdown, not just that instance.
pub fn assembly_connectors(ui_state: &ClientUiState) -> Vec<MateReferenceDef> {
    manual_connectors(ui_state, true).into_iter().map(|(_, mc)| mc).collect()
}

/// A connector sequenced after the rollback bar (its id is later than the feature the bar
/// sits before) is rolled back.
pub fn connector_rolled_back(rollback_before: Option<FeatureId>, connector_id: u64) -> bool {
    rollback_before.is_some_and(|r| connector_id > r)
}

/// Row click: plain replaces the whole selection (a second click unselects), Ctrl / Shift
/// toggles the connector.
pub fn click_connector_row(ui_state: &mut ClientUiState, connector_id: u64, toggle: bool) {
    let toggle = toggle || ui_state.selected_connector_ids == [connector_id];
    ui_state.click_connector(connector_id, crate::selection::ClickMode::from_modifiers(toggle, false));
}

/// Upsert that sets `mc.visible` (the server keeps the flag, the viewport skips hidden ones).
pub fn connector_visibility_request(mc: &MateReferenceDef, visible: bool) -> ClientRequest {
    let mut connector = mc.clone();
    connector.visible = visible;
    ClientRequest::UpsertMateReference { connector }
}

/// Hide Other (`keep = Some(id)`) / Hide All (`keep = None`) for connectors: one upsert per
/// connector that is currently shown.
pub fn connector_hide_requests(connectors: &[MateReferenceDef], keep: Option<u64>) -> Vec<ClientRequest> {
    connectors
        .iter()
        .filter(|mc| mc.visible && Some(mc.id) != keep)
        .map(|mc| connector_visibility_request(mc, false))
        .collect()
}

/// One request that shows / hides the sketches `pick` names (none when nothing changes).
fn sketch_visibility_request(features: &[FeatureNode], visible: bool, pick: impl Fn(FeatureId) -> bool) -> Option<ClientRequest> {
    let feature_ids: Vec<FeatureId> = features
        .iter()
        .filter_map(|f| match f {
            FeatureNode::Sketch(sk) if sk.visible != visible && pick(sk.id) => Some(sk.id),
            _ => None,
        })
        .collect();
    (!feature_ids.is_empty()).then_some(ClientRequest::SetFeatureVisibility { feature_ids, visible })
}

/// Hide Other (`keep`) / Hide All sketches.
pub fn sketch_hide_request(features: &[FeatureNode], keep: Option<FeatureId>) -> Option<ClientRequest> {
    sketch_visibility_request(features, false, |id| Some(id) != keep)
}

/// Hide / Show, Hide Other / Hide All / Show All Sketches. `sketch` is the one the menu is
/// about. Returns `true` when an item was clicked.
pub fn sketch_menu_items(ui: &mut egui::Ui, features: &[FeatureNode], sketch: Option<FeatureId>, rpc: &RpcClientHandle) -> bool {
    let mut request = None;
    let mut clicked = false;
    let mut item = |ui: &mut egui::Ui, text: &str, r: Option<ClientRequest>| {
        if ui.add_enabled(r.is_some(), egui::Button::new(text)).clicked() {
            request = r;
            clicked = true;
        }
    };
    let this = sketch.and_then(|id| features.iter().find_map(|f| if let FeatureNode::Sketch(s) = f { (s.id == id).then_some(s) } else { None }));
    if let Some(sk) = this {
        let toggle = ClientRequest::SetFeatureVisibility { feature_ids: vec![sk.id], visible: !sk.visible };
        item(ui, if sk.visible { "Hide Sketch" } else { "Show Sketch" }, Some(toggle));
        item(ui, "Hide Other Sketches", sketch_hide_request(features, Some(sk.id)));
    }
    item(ui, "Hide All Sketches", sketch_hide_request(features, None));
    item(ui, "Show All Sketches", sketch_visibility_request(features, true, |_| true));
    if let Some(r) = request {
        rpc.send(r);
    }
    clicked
}

/// The plane a Hide Other keeps: a default datum plane or a custom (offset) plane feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepPlane {
    Datum(DatumKind),
    Feature(FeatureId),
}

/// Hide Other / Hide All planes: shown default datum planes (ONE `SetDatumDisplay`) and shown
/// custom plane features (one `SetFeatureVisibility`). `keep = None` hides every plane.
pub fn plane_hide_requests(ui_state: &ClientUiState, features: &[FeatureNode], keep: Option<KeepPlane>) -> Vec<ClientRequest> {
    let mut out = Vec::new();
    let datums: Vec<DatumKind> = DatumKind::ALL
        .into_iter()
        .filter(|k| k.plane().is_some() && ui_state.datum_shown(*k) && keep != Some(KeepPlane::Datum(*k)))
        .collect();
    if !datums.is_empty() {
        out.push(ClientRequest::SetDatumDisplay {
            tab_id: ui_state.snapshot.active_tab_id,
            datums,
            name: None,
            visible: Some(false),
            bounds_mm: None,
        });
    }
    let feature_ids: Vec<FeatureId> = features
        .iter()
        .filter_map(|f| match f {
            FeatureNode::Plane(pl) if pl.visible && keep != Some(KeepPlane::Feature(pl.id)) => Some(pl.id),
            _ => None,
        })
        .collect();
    if !feature_ids.is_empty() {
        out.push(ClientRequest::SetFeatureVisibility { feature_ids, visible: false });
    }
    out
}

/// One tree row for a manual mate reference: select (click), Show / Hide button and context
/// menu (Show / Hide, Hide Other, Hide All, Delete). `all` is every connector of the tab.
/// `instance`: the assembly instance the row belongs to; a click then fills an open mate dialog.
pub fn draw_connector_row(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    owner: &str,
    mc: &MateReferenceDef,
    rolled_back: bool,
    all: &[MateReferenceDef],
    instance: Option<u64>,
) {
    let read_only = ui_state.is_read_only();
    let selected = ui_state.selected_connector_ids.contains(&mc.id);
    ui.horizontal(|ui| {
        let mut text = RichText::new(format!("[MR] {} ({owner})", mc.name));
        if rolled_back {
            text = text.color(Color32::from_rgb(130, 130, 140));
        } else if !mc.visible {
            text = text.color(Color32::from_rgb(120, 124, 132)).italics();
        }
        let resp = crate::widgets::row_label(ui, selected, text, 48.0);
        if resp.clicked()
            && let Some(instance) = instance.filter(|_| ui_state.assembly_mate_dialog.is_some())
        {
            crate::viewport_input::apply_mate_pick(ui_state, (instance, mc.resolved_frame()));
        } else if resp.clicked() || (resp.secondary_clicked() && !selected) {
            let toggle = resp.clicked() && (ui_state.ctrl_held || ui_state.shift_held || ui.input(|i| i.modifiers.command || i.modifiers.shift));
            click_connector_row(ui_state, mc.id, toggle);
        }
        // A reference of a part shown in an assembly is edited in its Part Studio.
        let editable = !read_only && !ui_state.snapshot.is_assembly;
        if resp.double_clicked() && editable {
            ui_state.open_edit_mate_reference(mc);
        }
        if rolled_back {
            ui.add(egui::Label::new(RichText::new("(rolled back)").color(Color32::from_rgb(110, 110, 120))).selectable(false));
        }

        // View only: Show / Hide / Hide Other / Hide All are client-local (view_only.rs) and
        // stay enabled; Delete is an edit.
        resp.context_menu(|ui| {
            if !ui_state.snapshot.is_assembly && ui.add_enabled(editable, egui::Button::new("Edit Mate Reference...")).clicked() {
                ui_state.open_edit_mate_reference(mc);
                ui.close_menu();
            }
            let vis_label = if mc.visible { "Hide Mate Reference" } else { "Show Mate Reference" };
            if ui.button(vis_label).clicked() {
                rpc.send(connector_visibility_request(mc, !mc.visible));
                ui.close_menu();
            }
            if ui.button("Hide Other Mate References").clicked() {
                for r in connector_hide_requests(all, Some(mc.id)) {
                    rpc.send(r);
                }
                ui.close_menu();
            }
            if ui.button("Hide All Mate References").clicked() {
                for r in connector_hide_requests(all, None) {
                    rpc.send(r);
                }
                ui.close_menu();
            }
            ui.separator();
            let n_sel = ui_state.selected_connector_ids.len();
            let label = if n_sel > 1 { format!("Delete ({n_sel})") } else { "Delete Mate Reference".to_string() };
            if ui.add_enabled(!read_only, egui::Button::new(label)).clicked() {
                if !ui_state.selected_connector_ids.contains(&mc.id) {
                    ui_state.selected_connector_ids = vec![mc.id];
                }
                crate::viewport_input::delete_selection(ui_state, rpc);
                ui.close_menu();
            }
        });

        let txt = if mc.visible { "Hide" } else { "Show" };
        if ui.small_button(txt).on_hover_text("Toggle mate reference visibility").clicked() {
            rpc.send(connector_visibility_request(mc, !mc.visible));
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_ui::UiHarness;
    use inventia_math::MateFrame;
    use inventia_protocol::CatalogPartEntry;

    fn mc(id: u64, part_id: u32) -> MateReferenceDef {
        MateReferenceDef::new(id, format!("MC{id}"), part_id, MateFrame::new([0.0, 0.0, 50.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]))
    }

    /// Assembly (tab 2) with instance 1 of part 1 (connectors 11, 12) and instance 2 of part 2
    /// (connector 21), both parts from Part Studio tab 1.
    pub(crate) fn assembly_with_connectors() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.active_tab_id = 2;
        let mut a = crate::measure::tests::plate_part();
        a.mate_references = vec![mc(11, 1), mc(12, 1)];
        let mut b = crate::measure::tests::plate_part();
        b.part_id = 2;
        b.name = "B".into();
        b.mate_references = vec![mc(21, 2)];
        ui.snapshot.part_catalog = [a, b]
            .into_iter()
            .map(|part| CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part, instance_id: None })
            .collect();
        let inst = |id: u64, part: u32, x: f64| inventia_protocol::AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: part,
            translation_mm: [x, 0.0, 0.0],
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        ui.snapshot.assembly_instances = vec![inst(1, 1, 0.0), inst(2, 2, 100.0)];
        ui
    }

    /// What the node's snapshot reports after hiding `id` in the assembly.
    pub(crate) fn hide_in_assembly(ui: &mut ClientUiState, id: u64) {
        for e in &mut ui.snapshot.part_catalog {
            for m in e.part.mate_references.iter_mut().filter(|m| m.id == id) {
                m.visible = false;
            }
        }
        ui.snapshot.hidden_connector_ids.push(id);
    }

    fn hidden_ids(reqs: &[ClientRequest]) -> Vec<u64> {
        let mut ids: Vec<u64> = reqs
            .iter()
            .map(|r| match r {
                ClientRequest::UpsertMateReference { connector } if !connector.visible => connector.id,
                other => panic!("unexpected request {other:?}"),
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    /// With the mate dialog open, a click on a reference row picks it for that instance.
    #[test]
    fn a_row_click_fills_the_open_mate_dialog() {
        let mut ui = assembly_with_connectors();
        let rpc = RpcClientHandle::detached_for_test();
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
        let inst = ui.snapshot.assembly_instances[0].clone();
        let row = instance_connectors(&ui, &inst).into_iter().find(|m| m.id == 11).expect("row of connector 11");
        let mut draw = |ctx: &egui::Context| {
            egui::CentralPanel::default().show(ctx, |eui| draw_connector_row(eui, &mut ui, &rpc, &inst.name, &row, false, &[], Some(inst.instance_id)));
        };
        let mut h = UiHarness::new();
        h.settle(&mut draw);
        h.click_exact_text("[MR] MC11 (I1)", &mut draw);
        let dlg = ui.assembly_mate_dialog.as_ref().expect("dialog open");
        assert_eq!((dlg.instance_a, dlg.connector_a, dlg.picking_first), (Some(1), Some(row.resolved_frame()), false));
        assert!(ui.selected_connector_ids.is_empty());
    }

    /// In an Assembly, the instance dropdown's Hide / Hide Other / Hide All send the
    /// assembly-level `UpsertMateReference { visible: false }` (to the active assembly tab), and
    /// Hide Other / Hide All cover the connectors of every instance.
    #[test]
    fn assembly_connector_menu_hides_one_other_and_all() {
        for (action, expected) in [
            ("Hide Mate Reference", vec![11]),
            ("Hide Other Mate References", vec![12, 21]),
            ("Hide All Mate References", vec![11, 12, 21]),
        ] {
            let mut ui = assembly_with_connectors();
            let rpc = RpcClientHandle::detached_for_test();
            let inst = ui.snapshot.assembly_instances[0].clone();
            let row = instance_connectors(&ui, &inst).into_iter().find(|m| m.id == 11).expect("row of connector 11");
            let all = assembly_connectors(&ui);
            assert_eq!(all.iter().map(|m| m.id).collect::<Vec<_>>(), vec![11, 12, 21]);
            let mut draw = |ctx: &egui::Context| {
                egui::CentralPanel::default().show(ctx, |eui| draw_connector_row(eui, &mut ui, &rpc, &inst.name, &row, false, &all, Some(inst.instance_id)));
            };
            let mut h = UiHarness::new();
            h.settle(&mut draw);
            h.secondary_click_text("[MR] MC11", &mut draw);
            h.click_exact_text(action, &mut draw);
            let (sent, _) = rpc.take_queued();
            assert_eq!(hidden_ids(&sent), expected, "{action}");
        }
    }
}
