#![forbid(unsafe_code)]
//! Which materials can be picked, and the window that makes the user's own.
//!
//! The user's own materials are kept by the node for all their documents
//! (`ClientRequest::Materials`); a part keeps a copy of its material, so a document opens the
//! same everywhere.

use inventia_protocol::{ClientRequest, MaterialRequest, PartMaterial};

use crate::selection_actions::MaterialField;
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;
use crate::rpc_client::RpcClientHandle;

/// The materials to choose from, in groups: the user's own, others used in this document, the
/// library.
pub fn groups(ui_state: &ClientUiState) -> Vec<(&'static str, Vec<PartMaterial>)> {
    let library = PartMaterial::library();
    let own = ui_state.own_materials.clone();
    let mut here: Vec<PartMaterial> = Vec::new();
    let studies = ui_state.snapshot.simulation.iter().flat_map(|s| s.bodies.iter().filter_map(|b| b.material.as_ref()));
    let parts = ui_state.snapshot.parts.iter().chain(ui_state.snapshot.part_catalog.iter().map(|c| &c.part));
    for m in parts.filter_map(|p| p.material.as_ref()).chain(studies) {
        if ![&library, &own, &here].iter().any(|l| l.iter().any(|x| x.name == m.name)) {
            here.push(m.clone());
        }
    }
    here.sort_by(|a, b| a.name.cmp(&b.name));
    let all = vec![("My materials", own), ("In this document", here), ("Library", library)];
    all.into_iter().filter(|g| !g.1.is_empty()).collect()
}

pub fn find(ui_state: &ClientUiState, name: &str) -> Option<PartMaterial> {
    groups(ui_state).into_iter().flat_map(|g| g.1).find(|m| m.name == name)
}

/// The window's text fields; empty = not known.
#[derive(Clone, Debug, Default)]
pub struct MaterialEditor {
    name: String,
    values: [String; 5],
    /// Name of the saved material being changed.
    saved_as: Option<String>,
}

impl MaterialEditor {
    /// Starts from `m`: the saved material of that name is changed, anything else becomes a new one.
    pub fn from(m: &PartMaterial, own: &[PartMaterial]) -> Self {
        let show = |f: MaterialField| Some(f.get(m)).filter(|v| *v != 0.0).map(crate::inspector_panels::format_material_value).unwrap_or_default();
        let saved_as = own.iter().any(|x| x.name == m.name).then(|| m.name.clone());
        Self { name: m.name.clone(), values: MaterialField::ALL.map(show), saved_as }
    }

    fn material(&self) -> Result<PartMaterial, String> {
        let mut m = PartMaterial { name: self.name.trim().to_string(), ..Default::default() };
        for (field, text) in MaterialField::ALL.into_iter().zip(&self.values) {
            let text = text.trim().replace(',', ".");
            if !text.is_empty() {
                field.set(&mut m, text.parse().map_err(|_| format!("{}: {text:?} is not a number", field.label_and_unit().0))?);
            }
        }
        if PartMaterial::library_material(&m.name).is_some() {
            return Err(format!("\"{}\" is a built-in material: choose another name", m.name));
        }
        m.problem().map_or(Ok(m), Err)
    }
}

/// The window for one of the user's own materials. Saving also gives it to `targets`.
pub fn draw_editor(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut ed) = ui_state.material_editor.take() else { return };
    let (mut open, mut save, mut delete, mut cancel) = (true, false, false, false);
    let material = ed.material();
    let targets = if ui_state.is_read_only() { Vec::new() } else { ui_state.material_popup_part_ids.clone() };
    let title = if ed.saved_as.is_some() { "Change My Material" } else { "New Material" };
    egui::Window::new(title).id(egui::Id::new("material_editor")).open(&mut open).collapsible(false).resizable(true).min_size(crate::widgets::DIALOG_MIN_SIZE).show_dialog(ctx, |ui| {
        egui::Grid::new("material_editor_grid").num_columns(3).spacing([6.0, 4.0]).show(ui, |ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut ed.name).desired_width(180.0));
            ui.end_row();
            for (i, field) in MaterialField::ALL.into_iter().enumerate() {
                let (label, unit) = field.label_and_unit();
                ui.label(label);
                let hint = if field == MaterialField::Density { "needed" } else { "optional" };
                ui.add(egui::TextEdit::singleline(&mut ed.values[i]).hint_text(hint).desired_width(90.0));
                ui.weak(unit);
                ui.end_row();
            }
        });
        ui.weak("1000 kg/m³ = 1 g/cm³. The optional values are for simulations: a study needs Young's modulus and Poisson's ratio, a safety factor also the yield strength.");
        if let Err(e) = &material
            && !ed.name.trim().is_empty()
            && !ed.values[0].trim().is_empty()
        {
            ui.colored_label(crate::widgets::ERROR_RED, e);
        }
        ui.horizontal(|ui| {
            let text = if targets.is_empty() { "Save" } else { "Save and use" };
            save = ui.add_enabled(material.is_ok(), egui::Button::new(text)).on_hover_text("Kept for all your documents").clicked();
            if ed.saved_as.is_some() {
                delete = ui.button("Delete").on_hover_text("Parts that have it keep it").clicked();
            }
            cancel = ui.button("Cancel").clicked();
        });
    });
    if save && let Ok(m) = material {
        if let Some(old) = ed.saved_as.as_ref().filter(|o| **o != m.name) {
            rpc.send(ClientRequest::Materials(MaterialRequest::Delete { name: old.clone() }));
        }
        rpc.send(ClientRequest::Materials(MaterialRequest::Save(m.clone())));
        for r in crate::selection_actions::part_material_requests(&targets, Some(&m)) {
            rpc.send(r);
        }
    } else if delete && let Some(name) = &ed.saved_as {
        rpc.send(ClientRequest::Materials(MaterialRequest::Delete { name: name.clone() }));
    } else if open && !cancel && !ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        ui_state.material_editor = Some(ed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;

    /// Name and density are enough; a changed name replaces the saved material.
    #[test]
    fn a_material_needs_only_a_name_and_a_density() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let rpc = RpcClientHandle::detached_for_test();
        let mut ed = MaterialEditor::default();
        assert!(ed.material().is_err());
        ed.name = "Depron".into();
        ed.values[0] = "0,033".into();
        assert_eq!(ed.material().unwrap(), PartMaterial::with_density("Depron", 0.033));
        ed.values[1] = "soft".into();
        assert!(ed.material().unwrap_err().contains("Young's modulus"));
        ed.name = "Balsa".into();
        ed.values[1].clear();
        assert!(ed.material().unwrap_err().contains("built-in"));

        ui.own_materials = vec![PartMaterial::with_density("Depron", 0.033)];
        let mut ed = MaterialEditor::from(&ui.own_materials[0], &ui.own_materials);
        ed.name = "Depron 6 mm".into();
        ui.material_editor = Some(ed);
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_editor(ctx, &mut ui, &rpc));
        h.click_exact_text("Save", |ctx| draw_editor(ctx, &mut ui, &rpc));
        assert!(ui.material_editor.is_none());
        let sent = rpc.take_queued().0;
        assert!(
            matches!(&sent[..], [ClientRequest::Materials(MaterialRequest::Delete { name }), ClientRequest::Materials(MaterialRequest::Save(m))] if name == "Depron" && m.name == "Depron 6 mm"),
            "{sent:?}"
        );
    }

    #[test]
    fn own_materials_come_first_and_one_of_the_document_is_offered_too() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.own_materials = vec![PartMaterial::with_density("Depron", 0.033)];
        ui.snapshot.parts = vec![inventia_protocol::PartBody {
            part_id: 1,
            name: "Plate".into(),
            color_rgba: [0.5, 0.5, 0.5, 1.0],
            visible: true,
            transparent: false,
            mate_references: Vec::new(),
            mesh: Default::default(),
            material: Some(PartMaterial::with_density("Unobtainium", 3.0)),
            mass_props: Default::default(),
            info: Default::default(),
        }];
        let names: Vec<&str> = groups(&ui).iter().map(|g| g.0).collect();
        assert_eq!(names, ["My materials", "In this document", "Library"]);
        assert_eq!(groups(&ui)[2].1, PartMaterial::library());
        assert!(find(&ui, "Unobtainium").is_some() && find(&ui, "Depron").is_some() && find(&ui, "Balsa").is_some());
    }
}
