#![forbid(unsafe_code)]
//! Context-menu actions that apply to the WHOLE selection (tree rows and viewport menu share
//! these pure builders, so a menu can never act on just the row / last item it was opened on).
//!
//! Part Studio parts: Hide / Show, Change Material, Change Appearance (color + transparency)
//! and Export STEP. Every part builder sends ONE request carrying all target ids (the node makes
//! it one undo step / one commit), never one request per part. Assembly instances: Hide / Show (ONE batched `UpsertAssemblyInstances`).

use inventia_protocol::{AssemblyInstance, ClientRequest, PartId, PartMaterial};

use crate::ui_state::ClientUiState;

/// Colour + transparency chosen in the Change Appearance popup.
#[derive(Clone, Debug, PartialEq)]
pub struct AppearancePopup {
    pub part_ids: Vec<PartId>,
    pub color_rgba: [f32; 4],
    pub transparent: bool,
}

/// Parts the selection holds, in tree order.
pub fn selected_parts(ui: &ClientUiState) -> Vec<PartId> {
    ui.snapshot
        .parts
        .iter()
        .map(|p| p.part_id)
        .filter(|id| ui.selected_part_ids.contains(id) || ui.selected_part_id == Some(*id))
        .collect()
}

/// Parts an action opened on `row` applies to: the whole selection when the row is part of
/// it, else the row alone. `None` = no row (viewport menu): the selection.
pub fn part_targets(ui: &ClientUiState, row: Option<PartId>) -> Vec<PartId> {
    let set = selected_parts(ui);
    match row {
        Some(id) if !set.contains(&id) => vec![id],
        _ => set,
    }
}

/// `true` when the next Hide/Show action should hide: any target is still visible.
pub fn parts_should_hide(ui: &ClientUiState, targets: &[PartId]) -> bool {
    ui.snapshot.parts.iter().any(|p| targets.contains(&p.part_id) && p.visible)
}

/// One `SetPartVisibility` for all targets (none without targets).
pub fn part_visibility_requests(targets: &[PartId], visible: bool) -> Vec<ClientRequest> {
    if targets.is_empty() {
        return Vec::new();
    }
    vec![ClientRequest::SetPartVisibility { part_ids: targets.to_vec(), visible }]
}

/// `true` when the next transparency toggle should make the targets transparent.
pub fn parts_should_go_transparent(ui: &ClientUiState, targets: &[PartId]) -> bool {
    ui.snapshot.parts.iter().any(|p| targets.contains(&p.part_id) && !p.transparent)
}

/// One `SetPartTransparency` for all targets (none without targets).
pub fn part_transparency_requests(targets: &[PartId], transparent: bool) -> Vec<ClientRequest> {
    if targets.is_empty() {
        return Vec::new();
    }
    vec![ClientRequest::SetPartTransparency { part_ids: targets.to_vec(), transparent }]
}

/// Isolate: every part outside `keep` becomes transparent, in one request.
pub fn isolate_transparency_requests(ui: &ClientUiState, keep: &[PartId]) -> Vec<ClientRequest> {
    let others: Vec<PartId> = ui.snapshot.parts.iter().map(|p| p.part_id).filter(|id| !keep.contains(id)).collect();
    part_transparency_requests(&others, true)
}

/// Leaving isolate: restores each part's saved transparency with at most one request per value.
pub fn restore_transparency_requests(saved: &[(PartId, bool)]) -> Vec<ClientRequest> {
    let pick = |want: bool| saved.iter().filter(|(_, t)| *t == want).map(|(id, _)| *id).collect::<Vec<_>>();
    let mut out = part_transparency_requests(&pick(false), false);
    out.extend(part_transparency_requests(&pick(true), true));
    out
}

/// One `SetPartMaterial` for every target (none without targets).
pub fn part_material_requests(targets: &[PartId], material: Option<&PartMaterial>) -> Vec<ClientRequest> {
    if targets.is_empty() {
        return Vec::new();
    }
    vec![ClientRequest::SetPartMaterial { part_ids: targets.to_vec(), material: material.cloned() }]
}

/// One editable value of a material (the Change Material table).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MaterialField {
    Density,
    YoungsModulus,
    PoissonRatio,
    YieldStrength,
    UltimateStrength,
}

impl MaterialField {
    pub const ALL: [MaterialField; 5] =
        [Self::Density, Self::YoungsModulus, Self::PoissonRatio, Self::YieldStrength, Self::UltimateStrength];

    /// Row label and unit of the table.
    pub fn label_and_unit(self) -> (&'static str, &'static str) {
        match self {
            Self::Density => ("Density", "g/cm³"),
            Self::YoungsModulus => ("Young's modulus", "MPa"),
            Self::PoissonRatio => ("Poisson ratio", ""),
            Self::YieldStrength => ("Yield strength", "MPa"),
            Self::UltimateStrength => ("Ultimate strength", "MPa"),
        }
    }

    pub fn get(self, m: &PartMaterial) -> f64 {
        match self {
            Self::Density => m.density_g_cm3,
            Self::YoungsModulus => m.youngs_modulus_mpa,
            Self::PoissonRatio => m.poisson_ratio,
            Self::YieldStrength => m.yield_strength_mpa,
            Self::UltimateStrength => m.ultimate_strength_mpa,
        }
    }

    pub fn set(self, m: &mut PartMaterial, value: f64) {
        *self.slot(m) = value;
    }

    fn slot(self, m: &mut PartMaterial) -> &mut f64 {
        match self {
            Self::Density => &mut m.density_g_cm3,
            Self::YoungsModulus => &mut m.youngs_modulus_mpa,
            Self::PoissonRatio => &mut m.poisson_ratio,
            Self::YieldStrength => &mut m.yield_strength_mpa,
            Self::UltimateStrength => &mut m.ultimate_strength_mpa,
        }
    }
}

/// `base` with one value changed: a custom material named "Custom <base>" (not prefixed
/// twice) that keeps every other value (stored on the target parts only).
pub fn custom_material(base: &PartMaterial, field: MaterialField, value: f64) -> PartMaterial {
    let name = if base.name.starts_with("Custom ") { base.name.clone() } else { format!("Custom {}", base.name) };
    let mut m = PartMaterial { name, ..base.clone() };
    *field.slot(&mut m) = value;
    m
}

/// One colour request for every target, then one transparency request for the targets whose
/// transparency differs from the popup (if any).
pub fn appearance_requests(ui: &ClientUiState, popup: &AppearancePopup) -> Vec<ClientRequest> {
    if popup.part_ids.is_empty() {
        return Vec::new();
    }
    let mut out = vec![ClientRequest::SetPartColor { part_ids: popup.part_ids.clone(), color_rgba: popup.color_rgba }];
    let changed: Vec<PartId> = popup
        .part_ids
        .iter()
        .copied()
        .filter(|id| ui.snapshot.parts.iter().find(|p| p.part_id == *id).map(|p| p.transparent) != Some(popup.transparent))
        .collect();
    out.extend(part_transparency_requests(&changed, popup.transparent));
    out
}

pub fn export_step_request(path: String, targets: &[PartId]) -> ClientRequest {
    ClientRequest::ExportSelectedStep { path, part_ids: targets.to_vec() }
}

/// Opens the Change Appearance popup seeded from the first target.
pub fn open_appearance_popup(ui: &mut ClientUiState, targets: Vec<PartId>) {
    let Some(first) = ui.snapshot.parts.iter().find(|p| targets.contains(&p.part_id)) else { return };
    ui.appearance_popup =
        Some(AppearancePopup { part_ids: targets, color_rgba: first.color_rgba, transparent: first.transparent });
}

/// Instances a menu opened on `row` acts on (`None` = viewport menu): the whole selection
/// (selected instances plus owners of selected faces / edges) when the row is part of it.
pub fn instance_targets(ui: &ClientUiState, row: Option<u64>) -> Vec<u64> {
    let set = ui.selected_instance_set();
    match row {
        Some(id) if !set.contains(&id) => vec![id],
        _ => set,
    }
}

/// `true` when the next Hide/Show action should hide: any target is still visible.
pub fn instances_should_hide(ui: &ClientUiState, targets: &[u64]) -> bool {
    ui.snapshot.assembly_instances.iter().any(|i| targets.contains(&i.instance_id) && i.visible)
}

/// Applies `edit` to every instance in `ids` and returns them as ONE batched upsert (one
/// undo step).
pub fn instance_update_request(
    ui: &ClientUiState,
    ids: &[u64],
    edit: impl Fn(&mut AssemblyInstance),
) -> Option<ClientRequest> {
    let instances: Vec<AssemblyInstance> = ui
        .snapshot
        .assembly_instances
        .iter()
        .filter(|i| ids.contains(&i.instance_id))
        .map(|i| {
            let mut u = i.clone();
            edit(&mut u);
            u
        })
        .collect();
    (!instances.is_empty()).then_some(ClientRequest::UpsertAssemblyInstances { instances, fixed_instance_id: None })
}

pub fn instance_visibility_request(ui: &ClientUiState, ids: &[u64], visible: bool) -> Option<ClientRequest> {
    instance_update_request(ui, ids, |i| i.visible = visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::PartBody;

    fn part(id: PartId, visible: bool, transparent: bool) -> PartBody {
        PartBody {
            part_id: id,
            name: format!("P{id}"),
            color_rgba: [0.1, 0.2, 0.3, 1.0],
            visible,
            transparent,
            mate_references: Vec::new(),
            mesh: Default::default(),
            material: None,
            mass_props: Default::default(),
            info: Default::default(),
        }
    }

    pub(crate) fn instance(id: u64) -> AssemblyInstance {
        AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
            sub: None,
        }
    }

    fn two_parts_selected() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![part(1, true, false), part(2, true, false), part(3, true, false)];
        ui.selected_part_ids = vec![1, 3];
        ui.selected_part_id = Some(3);
        ui
    }

    #[test]
    fn menu_on_a_selected_part_row_acts_on_every_selected_part() {
        let ui = two_parts_selected();
        assert_eq!(part_targets(&ui, Some(1)), vec![1, 3]);
        assert_eq!(part_targets(&ui, None), vec![1, 3]);
        assert_eq!(part_targets(&ui, Some(2)), vec![2], "row outside the selection acts alone");
    }

    #[test]
    fn hide_material_appearance_and_export_apply_to_all_selected_parts() {
        let mut ui = two_parts_selected();
        let t = part_targets(&ui, Some(1));
        assert!(parts_should_hide(&ui, &t));
        let hide = part_visibility_requests(&t, false);
        assert!(matches!(
            hide.as_slice(),
            [ClientRequest::SetPartVisibility { part_ids, visible: false }] if *part_ids == vec![1, 3]
        ));
        let mat = part_material_requests(&t, Some(&PartMaterial::steel()));
        assert!(matches!(
            mat.as_slice(),
            [ClientRequest::SetPartMaterial { part_ids, material }] if *part_ids == vec![1, 3] && *material == Some(PartMaterial::steel())
        ));

        open_appearance_popup(&mut ui, t.clone());
        let mut popup = ui.appearance_popup.clone().expect("popup opens");
        assert_eq!(popup.part_ids, vec![1, 3]);
        popup.color_rgba = [1.0, 0.0, 0.0, 1.0];
        popup.transparent = true;
        let reqs = appearance_requests(&ui, &popup);
        assert!(matches!(
            reqs.as_slice(),
            [
                ClientRequest::SetPartColor { part_ids: c, color_rgba },
                ClientRequest::SetPartTransparency { part_ids: t, transparent: true },
            ] if *c == vec![1, 3] && *t == vec![1, 3] && *color_rgba == [1.0, 0.0, 0.0, 1.0]
        ), "{reqs:?}");

        match export_step_request("a.step".into(), &t) {
            ClientRequest::ExportSelectedStep { part_ids, .. } => assert_eq!(part_ids, vec![1, 3]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn two_selected_instances_hide_in_one_batched_upsert() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![instance(10), instance(11), instance(12)];
        ui.selected_instance_ids = vec![10, 11];
        let t = instance_targets(&ui, Some(10));
        assert_eq!(t, vec![10, 11]);
        assert!(instances_should_hide(&ui, &t));
        match instance_visibility_request(&ui, &t, false) {
            Some(ClientRequest::UpsertAssemblyInstances { instances, .. }) => {
                assert_eq!(instances.len(), 2);
                assert!(instances.iter().all(|i| !i.visible));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Hide all / Show all, multi-part color, transparency and material each send ONE
    /// request carrying every part id (one undo step on the node).
    #[test]
    fn bulk_part_actions_send_one_request_with_all_ids() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![part(1, true, false), part(2, true, true), part(3, true, false), part(4, false, false)];
        let all: Vec<PartId> = vec![1, 2, 3, 4];

        let one = |reqs: Vec<ClientRequest>| -> ClientRequest {
            assert_eq!(reqs.len(), 1, "{reqs:?}");
            reqs.into_iter().next().unwrap()
        };
        assert!(matches!(one(part_visibility_requests(&all, false)),
            ClientRequest::SetPartVisibility { part_ids, visible: false } if part_ids == all));
        assert!(matches!(one(part_visibility_requests(&all, true)),
            ClientRequest::SetPartVisibility { part_ids, visible: true } if part_ids == all));
        assert!(matches!(one(part_transparency_requests(&all, true)),
            ClientRequest::SetPartTransparency { part_ids, transparent: true } if part_ids == all));
        assert!(matches!(one(part_material_requests(&all, Some(&PartMaterial::steel()))),
            ClientRequest::SetPartMaterial { part_ids, .. } if part_ids == all));
        assert!(part_visibility_requests(&[], false).is_empty());
        assert!(part_transparency_requests(&[], true).is_empty());

        // Appearance: one color request; transparency only for parts that differ, in one request.
        let popup = AppearancePopup { part_ids: all.clone(), color_rgba: [0.0, 0.0, 1.0, 1.0], transparent: true };
        let reqs = appearance_requests(&ui, &popup);
        assert!(matches!(
            reqs.as_slice(),
            [
                ClientRequest::SetPartColor { part_ids: c, .. },
                ClientRequest::SetPartTransparency { part_ids: t, transparent: true },
            ] if *c == all && *t == vec![1, 3, 4]
        ), "{reqs:?}");
        let same = AppearancePopup { part_ids: vec![2], color_rgba: [0.0, 0.0, 1.0, 1.0], transparent: true };
        assert_eq!(appearance_requests(&ui, &same).len(), 1, "no transparency request when nothing changes");

        // Isolate: every other part goes transparent in one request.
        assert!(matches!(one(isolate_transparency_requests(&ui, &[2])),
            ClientRequest::SetPartTransparency { part_ids, transparent: true } if part_ids == vec![1, 3, 4]));
        // Leaving isolate: at most one request per restored value.
        let restore = restore_transparency_requests(&[(1, false), (2, true), (3, false), (4, true)]);
        assert!(matches!(
            restore.as_slice(),
            [
                ClientRequest::SetPartTransparency { part_ids: a, transparent: false },
                ClientRequest::SetPartTransparency { part_ids: b, transparent: true },
            ] if *a == vec![1, 3] && *b == vec![2, 4]
        ), "{restore:?}");
    }
}
