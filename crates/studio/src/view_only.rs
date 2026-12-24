#![forbid(unsafe_code)]
//! View-only mode (read-only document): client-local display overrides.
//!
//! A viewer can hide / show parts, instances, mate references, sketches, planes and datums,
//! make parts transparent, measure and drag assembly instances, but none of it reaches the
//! node. While the document is read-only, `RpcClientHandle` holds every
//! mutating request back (`take_diverted`); [`LocalView::record`] turns the display ones into
//! overrides kept per tab, and [`LocalView::apply`] writes them onto every snapshot the node
//! sends, so the viewer's changes survive server updates. Everything is thrown away when the
//! document is closed or another one is opened.

use std::collections::HashMap;

use inventia_protocol::{ClientRequest, DatumKind, DocumentSnapshot, FeatureId, FeatureNode, PartId, StudioTabId};

/// Overrides of one tab (ids are tab-local).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabOverrides {
    pub part_visible: HashMap<PartId, bool>,
    pub part_transparent: HashMap<PartId, bool>,
    pub instance_visible: HashMap<u64, bool>,
    /// `(translation_mm, rotation_deg)` from a local drag.
    pub instance_pose: HashMap<u64, ([f64; 3], [f64; 3])>,
    pub connector_visible: HashMap<u64, bool>,
    pub feature_visible: HashMap<FeatureId, bool>,
    pub datum_visible: HashMap<DatumKind, bool>,
}

impl TabOverrides {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Client-local display state of a read-only document, per tab.
#[derive(Clone, Debug, Default)]
pub struct LocalView {
    tabs: HashMap<StudioTabId, TabOverrides>,
}

impl LocalView {
    pub fn is_empty(&self) -> bool {
        self.tabs.values().all(TabOverrides::is_empty)
    }

    pub fn clear(&mut self) {
        self.tabs.clear();
    }

    pub fn tab(&self, tab_id: StudioTabId) -> Option<&TabOverrides> {
        self.tabs.get(&tab_id)
    }

    /// Records the display part of a request held back by the view-only gate (for the
    /// snapshot's active tab). Returns `false` for requests that are not a display change
    /// (edits): those are dropped.
    pub fn record(&mut self, snap: &DocumentSnapshot, req: &ClientRequest) -> bool {
        let tab = self.tabs.entry(snap.active_tab_id).or_default();
        match req {
            ClientRequest::SetPartVisibility { part_ids, visible } => {
                for id in part_ids {
                    tab.part_visible.insert(*id, *visible);
                }
            }
            ClientRequest::SetPartTransparency { part_ids, transparent } => {
                for id in part_ids {
                    tab.part_transparent.insert(*id, *transparent);
                }
            }
            ClientRequest::SetFeatureVisibility { feature_ids, visible } => {
                tab.feature_visible.extend(feature_ids.iter().map(|id| (*id, *visible)));
            }
            ClientRequest::SetDatumDisplay { datums, visible: Some(v), name: None, bounds_mm: None, .. } => {
                for d in datums {
                    tab.datum_visible.insert(*d, *v);
                }
            }
            ClientRequest::UpsertMateReference { connector } if connector.id != 0 => {
                tab.connector_visible.insert(connector.id, connector.visible);
            }
            // Instance Hide / Show / Isolate / Show All: only the visibility of existing
            // instances is taken; any other field change is an edit and is ignored.
            ClientRequest::UpsertAssemblyInstance { instance } => {
                return record_instance_visibility(tab, snap, std::slice::from_ref(instance));
            }
            ClientRequest::UpsertAssemblyInstances { instances, .. } => {
                return record_instance_visibility(tab, snap, instances);
            }
            _ => return false,
        }
        true
    }

    /// Poses of a local (view-only) assembly drag, kept on top of the stored poses.
    pub fn record_poses(&mut self, tab_id: StudioTabId, poses: impl IntoIterator<Item = (u64, [f64; 3], [f64; 3])>) {
        let tab = self.tabs.entry(tab_id).or_default();
        for (id, t, r) in poses {
            tab.instance_pose.insert(id, (t, r));
        }
    }

    /// Writes the overrides of the snapshot's tab onto it. Idempotent.
    pub fn apply(&self, snap: &mut DocumentSnapshot) {
        let Some(tab) = self.tabs.get(&snap.active_tab_id) else { return };
        for p in &mut snap.parts {
            if let Some(&v) = tab.part_visible.get(&p.part_id) {
                p.visible = v;
            }
            if let Some(&t) = tab.part_transparent.get(&p.part_id) {
                p.transparent = t;
            }
        }
        for inst in &mut snap.assembly_instances {
            if let Some(&v) = tab.instance_visible.get(&inst.instance_id) {
                inst.visible = v;
            }
            if let Some(&(t, r)) = tab.instance_pose.get(&inst.instance_id) {
                inst.translation_mm = t;
                inst.rotation_deg = r;
            }
        }
        let connectors = snap
            .parts
            .iter_mut()
            .flat_map(|p| p.mate_references.iter_mut())
            .chain(snap.part_catalog.iter_mut().flat_map(|c| c.part.mate_references.iter_mut()))
            .chain(snap.mate_references.iter_mut());
        for mc in connectors {
            if let Some(&v) = tab.connector_visible.get(&mc.id) {
                mc.visible = v;
            }
        }
        if snap.is_assembly {
            for (&id, &v) in &tab.connector_visible {
                snap.hidden_connector_ids.retain(|h| *h != id);
                if !v {
                    snap.hidden_connector_ids.push(id);
                }
            }
        }
        for f in &mut snap.features {
            let id = f.id();
            if let Some(&v) = tab.feature_visible.get(&id) {
                match f {
                    FeatureNode::Sketch(s) => s.visible = v,
                    FeatureNode::Plane(p) => p.visible = v,
                    _ => {}
                }
            }
        }
        for (&d, &v) in &tab.datum_visible {
            inventia_protocol::datum::apply_datum_display(&mut snap.datum_display, d, None, Some(v), None);
        }
    }
}

fn record_instance_visibility(tab: &mut TabOverrides, snap: &DocumentSnapshot, instances: &[inventia_protocol::AssemblyInstance]) -> bool {
    let mut any = false;
    for inst in instances {
        if let Some(cur) = snap.assembly_instances.iter().find(|i| i.instance_id == inst.instance_id)
            && cur.visible != inst.visible
        {
            tab.instance_visible.insert(inst.instance_id, inst.visible);
            any = true;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use crate::rpc_client::{is_mutating_request, RpcClientHandle};
    use crate::test_ui::UiHarness;
    use crate::ui_state::ClientUiState;
    use inventia_render::OrbitCamera;

    /// In a read-only Part Studio the tree's Hide Part / Toggle Transparent work as
    /// client-local overrides, editing items (Rename) stay disabled and nothing mutating is
    /// sent; the overrides are gone after the document is reopened.
    #[test]
    fn read_only_tree_hides_and_makes_transparent_locally_but_does_not_edit() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let mut other = crate::measure::tests::plate_part();
        other.part_id = 2;
        other.name = "Other".into();
        ui.snapshot.parts = vec![crate::measure::tests::plate_part(), other];
        ui.snapshot.active_tab_id = 1;
        ui.snapshot.read_only = true;
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut draw = |ctx: &egui::Context| {
            // As `draw_ui`: gate first, apply held-back requests after the panels.
            ui.sync_view_only(&rpc);
            egui::SidePanel::left("tree").min_width(400.0).show(ctx, |eui| crate::tree_panel::draw_tree_panel(eui, &mut ui, &mut cam, &rpc));
            ui.sync_view_only(&rpc);
        };
        let mut h = UiHarness::new();
        h.settle(&mut draw);
        h.secondary_click_text("[Part] Plate", &mut draw);
        h.click_exact_text("Hide Part", &mut draw);
        h.secondary_click_text("[Part] Other", &mut draw);
        h.click_exact_text("Toggle Transparent", &mut draw);
        h.secondary_click_text("[Part] Other", &mut draw);
        h.click_exact_text("Rename...", &mut draw);
        drop(draw);

        assert!(!ui.snapshot.parts[0].visible, "Plate hidden locally");
        assert!(ui.snapshot.parts[1].transparent, "Other transparent locally");
        assert!(ui.rename_part_dialog.is_none(), "Rename is disabled in view only");
        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().all(|r| !is_mutating_request(r)), "nothing mutating sent: {sent:?}");

        // Reopen: the stored state is shown again.
        ui.on_document_switched();
        ui.snapshot.parts = vec![crate::measure::tests::plate_part()];
        ui.reapply_local_view();
        assert!(ui.snapshot.parts[0].visible && !ui.snapshot.parts[0].transparent);
    }

    /// Mate reference Hide in a read-only assembly is local (no request) and the
    /// connector is reported hidden for drawing / picking.
    #[test]
    fn read_only_assembly_connector_hide_is_local() {
        let mut ui = crate::connector_tree::tests::assembly_with_connectors();
        ui.snapshot.read_only = true;
        let rpc = RpcClientHandle::detached_for_test();
        ui.sync_view_only(&rpc);
        let mc = crate::connector_tree::assembly_connectors(&ui).into_iter().find(|m| m.id == 11).unwrap();
        rpc.send(crate::connector_tree::connector_visibility_request(&mc, false));
        ui.sync_view_only(&rpc);
        assert!(rpc.take_queued().0.is_empty(), "no request reaches the node");
        let shown: Vec<u64> = crate::connector_tree::assembly_connectors(&ui).iter().filter(|m| m.visible).map(|m| m.id).collect();
        assert_eq!(shown, vec![12, 21]);
        assert_eq!(ui.snapshot.hidden_connector_ids, vec![11]);
    }

    /// A viewer cannot enter or edit a sketch, open a feature dialog or run an edit
    /// shortcut (nothing mutating is even attempted), and a sketch / dialog left open when the
    /// document turns read-only is closed. Measure, show / hide, section view, transparency,
    /// isolate and mass properties still work, all client-local.
    #[test]
    fn read_only_refuses_every_edit_entry_but_keeps_view_tools() {
        use inventia_math::{DVec2, DatumPlane, Vec2, Vec3};
        use inventia_protocol::{FeatureNode, SketchData, SketchPlaneRef};
        use winit::keyboard::{KeyCode, ModifiersState};

        let vp = Vec2::new(1000.0, 800.0);
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let mut other = crate::measure::tests::plate_part();
        other.part_id = 2;
        ui.snapshot.parts = vec![crate::measure::tests::plate_part(), other];
        ui.snapshot.active_tab_id = 1;
        let mut sketch = SketchData::new(7, "Sketch 1".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(5.0, 5.0), DVec2::new(8.0, 5.0)];
        sketch.curves = vec![inventia_math::SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        ui.snapshot.features = vec![FeatureNode::Sketch(sketch.clone())];
        let mut cam = OrbitCamera { target: Vec3::new(5.0, 5.0, 0.0), distance_mm: 60.0, ..Default::default() };
        let rpc = RpcClientHandle::detached_for_test();

        // An editor had the sketch and an extrude dialog open; then the document turns read-only.
        ui.start_edit_sketch(7, &mut cam, &rpc);
        assert!(ui.active_sketch.is_some());
        ui.editing_sweep = Some(Default::default());
        ui.snapshot.read_only = true;
        ui.sync_view_only(&rpc);
        assert!(ui.active_sketch.is_none(), "the sketch session is closed in view only");
        assert!(ui.editing_sweep.is_none(), "editing dialogs are closed in view only");
        rpc.take_queued();

        // Entering a sketch (edit or new) and every feature dialog is refused.
        ui.start_edit_sketch(7, &mut cam, &rpc);
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        ui.selected_datum = Some(DatumPlane::Front);
        ui.start_new_sketch_on_selection(&mut cam);
        assert!(ui.active_sketch.is_none() && !ui.selecting_sketch_plane);
        ui.open_extrude_dialog(&rpc);
        ui.open_extrude_for_sketch(7, &rpc);
        ui.open_revolve_dialog(&rpc);
        ui.open_plane_dialog();
        ui.open_fillet_dialog();
        ui.open_chamfer_dialog();
        ui.open_mirror_dialog();
        ui.open_boolean_dialog();
        ui.open_derived_dialog();
        ui.open_insert_part_dialog();
        ui.open_assembly_mate_dialog(inventia_math::AssemblyMateKind::Fastened);
        ui.open_replicate_dialog();
        assert!(
            ui.extrude_dialog.is_none()
                && ui.revolve_dialog.is_none()
                && ui.plane_dialog.is_none()
                && ui.fillet_dialog.is_none()
                && ui.chamfer_dialog.is_none()
                && ui.mirror_dialog.is_none()
                && ui.boolean_dialog.is_none()
                && ui.derived_dialog.is_none()
                && ui.insert_part_dialog.is_none()
                && ui.assembly_mate_dialog.is_none()
                && ui.assembly_replicate_dialog.is_none(),
            "no feature dialog opens in view only"
        );

        // Dragging sketch geometry: no sketch session, so the sketch is untouched.
        let on_point = cam.world_to_screen([5.0, 5.0, 0.0], vp).unwrap();
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &cam, on_point, vp);
        crate::viewport_input::handle_viewport_left_down(&mut ui, &rpc, &mut cam, on_point, vp, 1.0);
        crate::viewport_input::handle_viewport_left_drag(&mut ui, &rpc, &cam, on_point + Vec2::new(40.0, 0.0), vp, 1.0);
        crate::viewport_input::handle_viewport_left_up(&mut ui, &rpc, 1.0);
        assert_eq!(ui.snapshot.features, vec![FeatureNode::Sketch(sketch.clone())]);

        // Edit shortcuts do nothing; F / N / M-then-E (measure) still work.
        let region = crate::view_fit::ViewportRegion::new(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0)),
            None,
        );
        let none = ModifiersState::empty();
        for (m, k) in [
            (none, KeyCode::KeyS),
            (none, KeyCode::KeyE),
            (none, KeyCode::KeyP),
            (none, KeyCode::KeyV),
            (ModifiersState::CONTROL, KeyCode::KeyZ),
            (ModifiersState::CONTROL, KeyCode::KeyY),
            (ModifiersState::CONTROL, KeyCode::KeyV),
            (ModifiersState::CONTROL, KeyCode::KeyD),
            (none, KeyCode::Delete),
        ] {
            crate::viewport_input::handle_shortcut(&mut ui, &mut cam, &rpc, m, k, region, None);
        }
        crate::viewport_input::handle_shortcut(&mut ui, &mut cam, &rpc, none, KeyCode::KeyM, region, None);
        assert!(ui.mirror_dialog.is_none(), "M opens no mirror dialog in view only");
        crate::viewport_input::handle_shortcut(&mut ui, &mut cam, &rpc, none, KeyCode::KeyE, region, None);
        assert!(ui.measure_open, "M then E opens measure in view only");
        crate::viewport_input::handle_shortcut(&mut ui, &mut cam, &rpc, none, KeyCode::KeyF, region, None);
        assert!(ui.active_sketch.is_none() && ui.extrude_dialog.is_none() && ui.plane_dialog.is_none() && ui.revolve_dialog.is_none());
        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().all(|r| !is_mutating_request(r)), "nothing mutating sent: {sent:?}");
        assert!(rpc.take_diverted().is_empty(), "no edit request was even attempted");

        // View tools: hide / show, transparency, isolate, section view, mass properties.
        for r in crate::selection_actions::part_visibility_requests(&[1], false) {
            rpc.send(r);
        }
        ui.sync_view_only(&rpc);
        assert!(!ui.snapshot.parts[0].visible, "hidden locally");
        for r in crate::selection_actions::isolate_transparency_requests(&ui, &[1]) {
            rpc.send(r);
        }
        ui.sync_view_only(&rpc);
        assert!(ui.snapshot.parts[1].transparent && !ui.snapshot.parts[0].transparent, "isolate is local");
        ui.selected_datum = Some(DatumPlane::Top);
        crate::viewport_input::apply_selection_to_section_view(&mut ui, &cam);
        ui.section_view.enabled = true;
        assert!(ui.section_view.enabled && ui.section_view.normal == Vec3::Z);
        ui.mass_props_open = true;
        let mut h = UiHarness::new();
        h.settle(|ctx| crate::inspector_panels::draw_part_properties_panel(ctx, &mut ui, &cam));
        assert!(h.has_text("Physical Mass Properties"));
        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().all(|r| !is_mutating_request(r)), "nothing mutating sent: {sent:?}");
    }
}
