#![forbid(unsafe_code)]
//! Display-only state of planes: default datum names / visibility / card bounds (per tab) and
//! user plane card bounds. Every change is one undo step + one commit and NEVER rebuilds
//! geometry.

use inventia_protocol::datum::{apply_datum_display, apply_datum_plane_bounds, clamp_plane_bounds, datum_name};
use inventia_protocol::{DatumKind, FeatureId, FeatureNode, ServerResponse, StudioTabId};

use crate::ServerEngine;

impl ServerEngine {
    /// [client] `ClientRequest::SetDatumDisplay`.
    pub(crate) fn handle_set_datum_display(
        &mut self,
        tab_id: StudioTabId,
        datums: &[DatumKind],
        name: Option<&str>,
        visible: Option<bool>,
        bounds_mm: Option<[f64; 4]>,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return (ServerResponse::Error { message: format!("Tab #{tab_id} not found") }, false);
        };
        if bounds_mm.is_some_and(|b| clamp_plane_bounds(b).is_none()) {
            return (ServerResponse::Error { message: "Invalid plane bounds".into() }, false);
        }
        let mut next = self.tabs[idx].datum_display.clone();
        let mut changed = false;
        for &d in datums {
            changed |= apply_datum_display(&mut next, d, name, visible, None);
            if let Some(b) = bounds_mm {
                changed |= apply_datum_plane_bounds(&mut next, d, b);
            }
        }
        if !changed {
            let snap = self.snapshot_for_tab(tab_id, connected_clients);
            return (ServerResponse::Snapshot(Box::new(snap)), false);
        }
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        tab.datum_display = next;
        let tab_name = tab.name.clone();
        let what = match datums {
            [d] => format!("\"{}\"", datum_name(&tab.datum_display, *d)),
            _ => format!("{} datums", datums.len()),
        };
        let action = if name.is_some() {
            "Rename"
        } else if visible == Some(false) {
            "Hide"
        } else if visible == Some(true) {
            "Show"
        } else {
            "Resize"
        };
        self.record_mutation(format!("{tab_name} : {action} {what}"));
        let snap = self.snapshot_for_tab(tab_id, connected_clients);
        (ServerResponse::Snapshot(Box::new(snap)), true)
    }

    /// [client] `ClientRequest::SetPlaneDisplayBounds` (active tab). The plane feature changes
    /// but its geometry does not: no rebuild.
    pub(crate) fn handle_set_plane_display_bounds(
        &mut self,
        tab_id: StudioTabId,
        feature_id: FeatureId,
        bounds_mm: [f64; 4],
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let Some(bounds) = clamp_plane_bounds(bounds_mm) else {
            return (ServerResponse::Error { message: "Invalid plane bounds".into() }, false);
        };
        let idx = self.tab_index(tab_id);
        let Some(pos) = self.tabs[idx]
            .features
            .iter()
            .position(|f| matches!(f, FeatureNode::Plane(p) if p.id == feature_id))
        else {
            return (ServerResponse::Error { message: format!("Plane #{feature_id} not found") }, false);
        };
        let FeatureNode::Plane(p) = &self.tabs[idx].features[pos] else { unreachable!() };
        if p.display_bounds() == bounds {
            let snap = self.snapshot_for_tab(tab_id, connected_clients);
            return (ServerResponse::Snapshot(Box::new(snap)), false);
        }
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        let FeatureNode::Plane(p) = &mut tab.features[pos] else { unreachable!() };
        p.set_display_bounds(bounds);
        let pl_name = p.name.clone();
        self.record_mutation(format!("{tab_name} : Resize \"{pl_name}\""));
        let snap = self.snapshot_for_tab(tab_id, connected_clients);
        (ServerResponse::Snapshot(Box::new(snap)), true)
    }
}

#[cfg(test)]
mod tests {
    use inventia_math::{DatumPlane, PlaneFrame3};
    use inventia_protocol::datum::{datum_name, datum_plane_size, datum_visible};
    use inventia_protocol::{ClientRequest, DatumKind, FeatureNode, PlaneCreationMode, PlaneData, ServerResponse, SketchPlaneRef};

    use crate::ServerEngine;

    fn engine() -> ServerEngine {
        ServerEngine::from_document_state(&ServerEngine::initial_document_state(), None)
    }

    fn req(e: &mut ServerEngine, tab: u64, r: ClientRequest) -> ServerResponse {
        let mut t = tab;
        e.handle_client_request(1, &mut t, r, 1).0
    }

    fn snap_of(r: ServerResponse) -> inventia_protocol::DocumentSnapshot {
        match r {
            ServerResponse::Snapshot(s) => *s,
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    fn set(tab: u64, datums: Vec<DatumKind>, name: Option<&str>, visible: Option<bool>, bounds: Option<[f64; 4]>) -> ClientRequest {
        ClientRequest::SetDatumDisplay { tab_id: tab, datums, name: name.map(str::to_string), visible, bounds_mm: bounds }
    }

    #[test]
    fn rename_hide_resize_persist_snapshot_and_undo_in_both_tab_kinds() {
        let mut e = engine();
        for tab in [1_u64, 2] {
            let s = snap_of(req(&mut e, tab, set(tab, vec![DatumKind::Top], Some("Floor"), None, None)));
            assert_eq!(datum_name(&s.datum_display, DatumKind::Top), "Floor");
            let s = snap_of(req(&mut e, tab, set(tab, vec![DatumKind::AxisX, DatumKind::Origin, DatumKind::Front], None, Some(false), None)));
            for d in [DatumKind::AxisX, DatumKind::Origin, DatumKind::Front] {
                assert!(!datum_visible(&s.datum_display, d), "{d:?} hidden in tab {tab}");
            }
            let s = snap_of(req(&mut e, tab, set(tab, vec![DatumKind::Right], None, None, Some([-150.0, -20.0, 150.0, 20.0]))));
            assert_eq!(datum_plane_size(&s.datum_display, DatumKind::Right), [300.0, 40.0]);

            // Persisted in the document state.
            let st = e.to_document_state();
            let saved = st.tabs.iter().find(|t| t.id == tab).unwrap();
            assert_eq!(datum_name(&saved.datum_display, DatumKind::Top), "Floor");
            assert!(!datum_visible(&saved.datum_display, DatumKind::Origin));
            let reloaded = ServerEngine::from_document_state(&st, None);
            let rs = reloaded.snapshot_for_tab(tab, 1);
            assert_eq!(datum_plane_size(&rs.datum_display, DatumKind::Right), [300.0, 40.0]);

            // Undo: resize, then the multi-hide as ONE step, then the rename.
            let s = snap_of(req(&mut e, tab, ClientRequest::Undo));
            assert_eq!(datum_plane_size(&s.datum_display, DatumKind::Right), [110.0, 110.0]);
            let s = snap_of(req(&mut e, tab, ClientRequest::Undo));
            assert!(datum_visible(&s.datum_display, DatumKind::AxisX) && datum_visible(&s.datum_display, DatumKind::Front));
            assert_eq!(datum_name(&s.datum_display, DatumKind::Top), "Floor");
            let s = snap_of(req(&mut e, tab, ClientRequest::Undo));
            assert!(s.datum_display.is_empty());
            let s = snap_of(req(&mut e, tab, ClientRequest::Redo));
            assert_eq!(datum_name(&s.datum_display, DatumKind::Top), "Floor");
        }
    }

    #[test]
    fn unknown_tab_and_bad_size_are_rejected() {
        let mut e = engine();
        assert!(matches!(req(&mut e, 1, set(999, vec![DatumKind::Top], Some("x"), None, None)), ServerResponse::Error { .. }));
        assert!(matches!(
            req(&mut e, 1, set(1, vec![DatumKind::Top], None, None, Some([f64::INFINITY, 0.0, 1.0, 1.0]))),
            ServerResponse::Error { .. }
        ));
    }

    #[test]
    fn display_changes_never_rebuild() {
        let mut e = engine();
        let plane = PlaneData {
            id: 0,
            name: "Plane 1".into(),
            base: SketchPlaneRef::Datum(DatumPlane::Top),
            offset_mm: 10.0,
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            frame: PlaneFrame3::default(),
            visible: true,
            mode: PlaneCreationMode::OffsetFromPlane,
            offset_expr: None,
            display_size_mm: None,
        };
        let s = snap_of(req(&mut e, 1, ClientRequest::UpsertPlane { plane }));
        let pid = s.features.iter().find_map(|f| match f {
            FeatureNode::Plane(p) => Some(p.id),
            _ => None,
        }).unwrap();
        let idx = e.tab_index(1);
        let rev = e.tabs[idx].geometry_rev;
        let undo_depth = e.tabs[idx].undo_stack.len();

        let s = snap_of(req(&mut e, 1, ClientRequest::SetPlaneDisplayBounds { feature_id: pid, bounds_mm: [-125.0, -40.0, 125.0, 40.0] }));
        let p = s.features.iter().find_map(|f| match f {
            FeatureNode::Plane(p) => Some(p.clone()),
            _ => None,
        }).unwrap();
        assert_eq!(p.display_size(), [250.0, 80.0]);
        req(&mut e, 1, set(1, vec![DatumKind::Top], None, None, Some([-10.0, -10.0, 10.0, 10.0])));
        req(&mut e, 1, set(1, vec![DatumKind::Top], Some("Base"), Some(false), None));
        assert_eq!(e.tabs[idx].geometry_rev, rev, "display changes must not rebuild");
        assert_eq!(e.tabs[idx].undo_stack.len(), undo_depth + 3, "one undo step each");

        // Persisted in the feature; undo restores the default size.
        let st = e.to_document_state();
        assert!(st.tabs[0].features.iter().any(|f| matches!(f, FeatureNode::Plane(p) if p.display_size_mm == Some([-125.0, -40.0, 125.0, 40.0]))));
        req(&mut e, 1, ClientRequest::Undo);
        req(&mut e, 1, ClientRequest::Undo);
        let s = snap_of(req(&mut e, 1, ClientRequest::Undo));
        assert!(s.features.iter().any(|f| matches!(f, FeatureNode::Plane(p) if p.display_size_mm.is_none())));
        assert!(matches!(
            req(&mut e, 1, ClientRequest::SetPlaneDisplayBounds { feature_id: 4242, bounds_mm: [0.0, 0.0, 1.0, 1.0] }),

            ServerResponse::Error { .. }
        ));
    }
}
