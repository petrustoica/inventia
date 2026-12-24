#![forbid(unsafe_code)]

//! Shared "insert from another document" picker used by the Derived dialog and the assembly
//! Insert dialog: scope tabs -> search -> document -> branch/version -> outline tab -> parts.
//!
//! Inserting from another document pins a named VERSION (the latest one by
//! default); the inserted geometry only changes when the user accepts an "update available"
//! notice for a newer version. When the source has no versions yet the picker says so and
//! offers "Create version and insert" (needs edit access on the source) or an explicit
//! "Live link to workspace" (`follow_branch`, updates automatically).

use std::time::Instant;

use egui::{Color32, RichText, ScrollArea, vec2};
use inventia_protocol::cloud::{
    CloudRequest, DocFilter, DocId, DocScope, DocumentOutline, ExternalDocRef, OpenTarget, OutlineTab, Permissions, RemoteId,
    TeamId,
};
use inventia_protocol::{PartId, StudioTabId};

use super::state::{CloudState, SEARCH_DEBOUNCE};
use super::util::{self, MUTED};
use crate::rpc_client::RpcClientHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerScope {
    ThisDocument,
    Mine,
    Shared,
    Team,
    Libraries,
    Public,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickTarget {
    Version(String),
    BranchHead(String),
    Commit(String),
}

impl PickTarget {
    fn open_target(&self) -> OpenTarget {
        match self {
            PickTarget::Version(v) => OpenTarget::Version(v.clone()),
            PickTarget::BranchHead(b) => OpenTarget::Branch(b.clone()),
            PickTarget::Commit(c) => OpenTarget::Commit(c.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PickedDoc {
    pub doc_id: DocId,
    pub name: String,
    pub default_branch: String,
}

#[derive(Clone, Debug)]
pub struct DocPickerState {
    pub scope: PickerScope,
    pub team: Option<(RemoteId, TeamId)>,
    pub search: String,
    search_dirty_at: Option<Instant>,
    requested: Option<DocFilter>,
    pub doc: Option<PickedDoc>,
    pub target: Option<PickTarget>,
    pub follow_branch: bool,
    awaiting_outline: bool,
    /// Outline must be requested on first draw (re-opened existing reference).
    needs_outline: bool,
    pub tab_id: Option<StudioTabId>,
    pub selected_parts: Vec<PartId>,
    /// (name, value, expression text) of configurable variables to override.
    pub overrides: Vec<(String, f64, String)>,
    /// Version tag carried over from an existing reference (commit-pinned edits).
    pub carried_tag: Option<String>,
    /// The source has no versions and the user has not chosen how to link yet (create a
    /// version, or live link). Nothing can be inserted until then.
    pub needs_source_choice: bool,
    /// "Create version and insert" was clicked: the owning dialog inserts as soon as the new
    /// version's outline arrived (see [`DocPickerState::take_insert_request`]).
    insert_requested: bool,
}

impl Default for DocPickerState {
    fn default() -> Self {
        Self {
            scope: PickerScope::ThisDocument,
            team: None,
            search: String::new(),
            search_dirty_at: None,
            requested: None,
            doc: None,
            target: None,
            follow_branch: false,
            awaiting_outline: false,
            needs_outline: false,
            tab_id: None,
            selected_parts: Vec::new(),
            overrides: Vec::new(),
            carried_tag: None,
            needs_source_choice: false,
            insert_requested: false,
        }
    }
}

/// The source chosen in the picker, ready to be stored in a feature / instance.
pub struct ResolvedSource {
    pub external_doc_path: String,
    pub source_tab_id: StudioTabId,
    pub version_tag: Option<String>,
    pub doc_name: String,
}

impl DocPickerState {
    /// Re-opens the picker on an existing reference (editing a Derived feature).
    pub fn from_existing(
        external_doc_path: Option<&str>,
        tab_id: StudioTabId,
        part_ids: &[PartId],
        version_tag: Option<String>,
        overrides: &[(String, f64)],
    ) -> Self {
        let mut s = Self::default();
        let Some(path) = external_doc_path else { return s };
        s.overrides = overrides.iter().map(|(n, v)| (n.clone(), *v, format!("{v}"))).collect();
        // Only `inventia://` document references exist (no file-path references).
        if let Some(r) = ExternalDocRef::parse(path) {
            {
                s.scope = PickerScope::Mine;
                s.doc = Some(PickedDoc {
                    doc_id: r.doc_id.clone(),
                    name: "Linked document".into(),
                    default_branch: r.follow_branch.clone().unwrap_or_else(|| "main".into()),
                });
                s.target = Some(match &r.follow_branch {
                    Some(b) => PickTarget::BranchHead(b.clone()),
                    None => match &version_tag {
                        Some(v) if !v.is_empty() => PickTarget::Version(v.clone()),
                        _ => PickTarget::Commit(r.commit.clone()),
                    },
                });
                s.follow_branch = r.follow_branch.is_some();
                s.carried_tag = version_tag;
                s.tab_id = Some(tab_id);
                s.selected_parts = part_ids.to_vec();
                s.needs_outline = true;
            }
        }
        s
    }

    pub fn is_external(&self) -> bool {
        self.scope != PickerScope::ThisDocument
    }

    fn filter(&self) -> Option<DocFilter> {
        let (scope, remote_id) = match self.scope {
            PickerScope::ThisDocument => return None,
            PickerScope::Mine => (DocScope::Mine, None),
            PickerScope::Shared => (DocScope::SharedWithMe, None),
            PickerScope::Team => {
                let (rid, tid) = self.team.clone()?;
                (DocScope::Team(tid), Some(rid))
            }
            PickerScope::Libraries => (DocScope::Libraries, None),
            PickerScope::Public => (DocScope::Public, None),
        };
        Some(DocFilter { scope, search: self.search.trim().to_string(), remote_id })
    }

    fn request_outline(&mut self, cloud: &mut CloudState, rpc: &RpcClientHandle) {
        let (Some(doc), Some(target)) = (&self.doc, &self.target) else { return };
        self.awaiting_outline = true;
        cloud.request_outline(rpc, &doc.doc_id, target.open_target());
    }

    /// The outline matching the current selection (None while loading).
    pub fn outline<'a>(&self, cloud: &'a CloudState) -> Option<&'a DocumentOutline> {
        if self.awaiting_outline {
            return None;
        }
        let doc = self.doc.as_ref()?;
        cloud.outline.as_ref().filter(|o| o.info.doc_id == doc.doc_id)
    }

    pub fn current_tab<'a>(&self, cloud: &'a CloudState) -> Option<&'a OutlineTab> {
        let tab_id = self.tab_id?;
        self.outline(cloud)?.tabs.iter().find(|t| t.tab_id == tab_id)
    }

    /// Reference to store for the current selection (external document scopes only).
    pub fn resolve(&self, cloud: &CloudState) -> Option<ResolvedSource> {
        let outline = self.outline(cloud)?;
        let tab = self.current_tab(cloud)?;
        let doc = self.doc.as_ref()?;
        if self.needs_source_choice {
            return None;
        }
        let (follow, tag) = match self.target.as_ref()? {
            PickTarget::Version(v) => (None, Some(v.clone())),
            PickTarget::BranchHead(b) => (if self.follow_branch { Some(b.clone()) } else { None }, None),
            PickTarget::Commit(_) => (None, self.carried_tag.clone()),
        };
        let r = ExternalDocRef { doc_id: doc.doc_id.clone(), commit: outline.commit.clone(), follow_branch: follow };
        Some(ResolvedSource {
            external_doc_path: r.to_uri(),
            source_tab_id: tab.tab_id,
            version_tag: tag,
            doc_name: outline.info.name.clone(),
        })
    }

    /// True once after "Create version and insert" when the new version is ready to insert.
    /// Dialogs OR this into their confirm-button click (still gated by their own checks).
    pub fn take_insert_request(&mut self, cloud: &CloudState) -> bool {
        if self.insert_requested && !self.awaiting_outline && self.resolve(cloud).is_some() {
            self.insert_requested = false;
            return true;
        }
        false
    }

    /// Creates a version at the source's current workspace head (node-side, the source
    /// document does not have to be open) and pins it.
    fn create_version_and_pin(&mut self, cloud: &mut CloudState, rpc: &RpcClientHandle, existing: &[String]) {
        let Some(doc) = &self.doc else { return };
        let name = (1..).map(|n| format!("V{n}")).find(|n| !existing.contains(n)).unwrap_or_else(|| "V1".into());
        cloud.outline_loading = true;
        cloud.outline = None;
        cloud.send(
            rpc,
            CloudRequest::CreateDocumentVersion {
                doc_id: doc.doc_id.clone(),
                name: name.clone(),
                description: "Created when inserting into another document".into(),
            },
        );
        self.target = Some(PickTarget::Version(name));
        self.follow_branch = false;
        self.needs_source_choice = false;
        self.awaiting_outline = true;
    }

    pub fn override_values(&self) -> Vec<(String, f64)> {
        self.overrides.iter().map(|(n, v, _)| (n.clone(), *v)).collect()
    }

    /// Processes an arrived outline (default target choice, default tab, overrides).
    fn on_outline(&mut self, cloud: &mut CloudState, rpc: &RpcClientHandle) {
        if !self.awaiting_outline || cloud.outline_loading {
            return;
        }
        let Some(doc) = self.doc.as_mut() else { return };
        let Some(o) = cloud.outline.as_ref().filter(|o| o.info.doc_id == doc.doc_id) else {
            // Request failed (error toast already shown).
            self.awaiting_outline = false;
            return;
        };
        self.awaiting_outline = false;
        doc.name = o.info.name.clone();
        doc.default_branch = o.info.default_branch.clone();
        if self.target.is_none() {
            // Default: pin the latest version. Without versions, show the workspace for preview
            // but require an explicit choice (create a version / live link) before inserting.
            if let Some(v) = o.versions.iter().max_by_key(|v| v.created_at_ms) {
                self.target = Some(PickTarget::Version(v.name.clone()));
                self.follow_branch = false;
                self.needs_source_choice = false;
                self.request_outline(cloud, rpc);
                return;
            }
            self.target = Some(PickTarget::BranchHead(o.info.default_branch.clone()));
            self.follow_branch = false;
            self.needs_source_choice = true;
        }
        let tab_ok = self.tab_id.is_some_and(|id| o.tabs.iter().any(|t| t.tab_id == id));
        if !tab_ok {
            self.tab_id = o.tabs.iter().find(|t| t.kind.is_part_studio()).or(o.tabs.first()).map(|t| t.tab_id);
            self.selected_parts.clear();
        }
        self.sync_overrides(cloud);
    }

    fn sync_overrides(&mut self, cloud: &CloudState) {
        let Some(tab) = self.current_tab(cloud) else { return };
        let old = std::mem::take(&mut self.overrides);
        self.overrides = tab
            .configurable_variables
            .iter()
            .map(|v| match old.iter().find(|(n, _, _)| *n == v.name) {
                Some(prev) => prev.clone(),
                None => (v.name.clone(), v.value_mm, v.expression.clone()),
            })
            .collect();
        let valid: Vec<PartId> = tab.parts.iter().map(|p| p.part_id).collect();
        self.selected_parts.retain(|p| valid.contains(p));
    }
}

/// Scope tabs. Returns true when the scope changed.
pub fn draw_scope_tabs(ui: &mut egui::Ui, picker: &mut DocPickerState, cloud: &mut CloudState, rpc: &RpcClientHandle) -> bool {
    let before = (picker.scope, picker.team.clone());
    ui.horizontal_wrapped(|ui| {
        for (scope, label) in [
            (PickerScope::ThisDocument, "This document"),
            (PickerScope::Mine, "My documents"),
            (PickerScope::Shared, "Shared"),
        ] {
            if ui.selectable_label(picker.scope == scope, label).clicked() {
                picker.scope = scope;
            }
        }
        for (rid, t) in cloud.all_teams() {
            let sel = picker.scope == PickerScope::Team && picker.team.as_ref().is_some_and(|(_, tid)| *tid == t.team_id);
            if ui.push_id((&rid, &t.team_id), |ui| ui.selectable_label(sel, format!("Team {}", t.name))).inner.clicked() {
                picker.scope = PickerScope::Team;
                picker.team = Some((rid.to_string(), t.team_id.clone()));
            }
        }
        for (scope, label) in [
            (PickerScope::Libraries, "Libraries"),
            (PickerScope::Public, "Public"),
        ] {
            if ui.selectable_label(picker.scope == scope, label).clicked() {
                picker.scope = scope;
            }
        }
    });
    let changed = before != (picker.scope, picker.team.clone());
    if changed {
        picker.doc = None;
        picker.target = None;
        picker.tab_id = None;
        picker.selected_parts.clear();
        picker.overrides.clear();
        picker.awaiting_outline = false;
        picker.needs_outline = false;
        picker.requested = None;
    }
    if picker.filter().is_some() && picker.requested.is_none() {
        let f = picker.filter();
        picker.requested = f.clone();
        if let Some(f) = f {
            cloud.request_picker_docs(rpc, f);
        }
    }
    changed
}

/// Document list + version selector + tab selector for external scopes.
/// `allow_assembly_tabs`: list assembly tabs too (their parts are flattened by the node).
pub fn draw_external_picker(
    ui: &mut egui::Ui,
    picker: &mut DocPickerState,
    cloud: &mut CloudState,
    rpc: &RpcClientHandle,
    allow_assembly_tabs: bool,
) {
    if picker.needs_outline {
        picker.needs_outline = false;
        picker.request_outline(cloud, rpc);
    }
    picker.on_outline(cloud, rpc);

    // ---------------------------------------------------------------- search + list
    ui.horizontal(|ui| {
        let resp = ui.add(egui::TextEdit::singleline(&mut picker.search).hint_text("Search documents").desired_width(220.0));
        if resp.changed() {
            picker.search_dirty_at = Some(Instant::now());
        }
        if cloud.picker_loading {
            ui.spinner();
        }
    });
    if let Some(t) = picker.search_dirty_at {
        if t.elapsed() >= SEARCH_DEBOUNCE {
            picker.search_dirty_at = None;
            picker.requested = picker.filter();
            if let Some(f) = picker.requested.clone() {
                cloud.request_picker_docs(rpc, f);
            }
        } else {
            ui.ctx().request_repaint_after(SEARCH_DEBOUNCE);
        }
    }

    let open_id = cloud.open_doc_id().map(str::to_string);
    let mut pick: Option<PickedDoc> = None;
    let mut pick_this = false;
    ScrollArea::vertical().id_salt("picker_docs").max_height(130.0).show(ui, |ui| {
        if cloud.picker_docs.is_empty() && !cloud.picker_loading {
            ui.label(RichText::new("No documents here. Libraries and documents shared with you appear once you sign in to a server.").color(MUTED));
        }
        for d in &cloud.picker_docs {
            let sel = picker.doc.as_ref().is_some_and(|p| p.doc_id == d.doc_id);
            let is_this = open_id.as_deref() == Some(d.doc_id.as_str());
            let linkable = d.my_permissions.contains(inventia_protocol::cloud::Permissions::LINK);
            let label = format!(
                "{}{}   -   {}",
                d.name,
                if is_this { " (this document)" } else { "" },
                util::owner_label(&d.owner)
            );
            let resp = ui.push_id(&d.doc_id, |ui| ui.add_enabled(linkable || is_this, egui::SelectableLabel::new(sel, label))).inner;
            let resp = resp.on_disabled_hover_text("You do not have permission to link this document");
            if resp.clicked() {
                if is_this {
                    pick_this = true;
                } else {
                    pick = Some(PickedDoc { doc_id: d.doc_id.clone(), name: d.name.clone(), default_branch: d.default_branch.clone() });
                }
            }
        }
    });
    if pick_this {
        picker.scope = PickerScope::ThisDocument;
        picker.doc = None;
        return;
    }
    if let Some(p) = pick {
        let target = OpenTarget::Branch(p.default_branch.clone());
        picker.doc = Some(p.clone());
        picker.target = None;
        picker.tab_id = None;
        picker.selected_parts.clear();
        picker.carried_tag = None;
        picker.needs_source_choice = false;
        picker.insert_requested = false;
        picker.awaiting_outline = true;
        cloud.request_outline(rpc, &p.doc_id, target);
    }

    let Some(doc) = picker.doc.clone() else {
        ui.label(RichText::new("Select a document to insert from.").color(MUTED));
        return;
    };
    ui.separator();
    ui.label(RichText::new(&doc.name).strong());

    // ---------------------------------------------------------------- branch / version
    let outline_any = cloud.outline.as_ref().filter(|o| o.info.doc_id == doc.doc_id);
    let mut new_target: Option<PickTarget> = None;
    ui.horizontal(|ui| {
        ui.label("Source");
        let current = match &picker.target {
            Some(PickTarget::Version(v)) => format!("Version {v}"),
            Some(PickTarget::BranchHead(b)) if picker.follow_branch => format!("Live link to workspace ({b})"),
            Some(PickTarget::BranchHead(b)) => format!("Current workspace of {b} (pinned)"),
            Some(PickTarget::Commit(c)) => match &picker.carried_tag {
                Some(t) => format!("{t} ({})", util::short_hash(c)),
                None => format!("Pinned state {}", util::short_hash(c)),
            },
            None => "Loading...".to_string(),
        };
        egui::ComboBox::from_id_salt("picker_target").selected_text(current).width(240.0).show_ui(ui, |ui| {
            if let Some(o) = outline_any {
                let mut versions: Vec<_> = o.versions.iter().collect();
                versions.sort_by_key(|v| std::cmp::Reverse(v.created_at_ms));
                for v in versions {
                    let t = PickTarget::Version(v.name.clone());
                    let label = format!("Version {}  ({})", v.name, util::relative_time(v.created_at_ms));
                    if ui.selectable_label(picker.target.as_ref() == Some(&t), label).clicked() {
                        new_target = Some(t);
                    }
                }
                for (b, _) in &o.branches {
                    let t = PickTarget::BranchHead(b.clone());
                    if ui.selectable_label(picker.target.as_ref() == Some(&t), format!("Workspace of branch {b}")).clicked() {
                        new_target = Some(t);
                    }
                }
            }
        });
        let is_branch = matches!(picker.target, Some(PickTarget::BranchHead(_)));
        if is_branch
            && ui
                .checkbox(&mut picker.follow_branch, "Live link to workspace (updates automatically)")
                .on_hover_text("Track every change of the source workspace instead of pinning a version")
                .changed()
            && picker.follow_branch
        {
            picker.needs_source_choice = false;
        }
        if picker.awaiting_outline {
            ui.spinner();
        }
    });
    if let Some(t) = new_target
        && picker.target.as_ref() != Some(&t)
    {
        // Choosing a workspace explicitly pins its current state; live linking is opt-in.
        picker.follow_branch = false;
        picker.needs_source_choice = false;
        picker.target = Some(t);
        picker.request_outline(cloud, rpc);
    }

    // ---------------------------------------------------------------- no versions yet
    let no_versions = cloud
        .outline
        .as_ref()
        .filter(|o| o.info.doc_id == doc.doc_id && o.versions.is_empty())
        .map(|o| (o.info.my_permissions.contains(Permissions::EDIT), o.versions.iter().map(|v| v.name.clone()).collect::<Vec<_>>()));
    if picker.needs_source_choice
        && let Some((can_edit, existing)) = no_versions
    {
        let mut create = false;
        let mut live = false;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new("This document has no versions yet.").strong());
            ui.label(
                RichText::new(
                    "Inserted parts are pinned to a version and only change when you accept an update to a newer version.",
                )
                .color(MUTED),
            );
            ui.horizontal_wrapped(|ui| {
                create = ui
                    .add_enabled(can_edit, egui::Button::new("Create version and insert"))
                    .on_hover_text("Creates a version from the source document's current workspace and pins it")
                    .on_disabled_hover_text("You need edit access on the source document to create a version")
                    .clicked();
                live = ui
                    .button("Live link to workspace (updates automatically)")
                    .on_hover_text("Follow every change of the source workspace (no version pinning)")
                    .clicked();
            });
        });
        if create {
            picker.insert_requested = true;
            picker.create_version_and_pin(cloud, rpc, &existing);
        } else if live {
            picker.follow_branch = true;
            picker.needs_source_choice = false;
        }
    }

    let Some(outline) = picker.outline(cloud) else {
        if !picker.awaiting_outline {
            ui.label(RichText::new("Could not load this document's contents.").color(util::DANGER));
        }
        return;
    };

    // ---------------------------------------------------------------- tab
    let tabs: Vec<(StudioTabId, String, bool)> = outline
        .tabs
        .iter()
        .filter(|t| t.kind.is_part_studio() || (allow_assembly_tabs && t.kind.is_assembly()))
        .map(|t| (t.tab_id, t.name.clone(), t.kind.is_assembly()))
        .collect();
    if tabs.is_empty() {
        ui.label(RichText::new("This document has no Part Studios to insert from.").color(MUTED));
        return;
    }
    let mut tab_changed = false;
    ui.horizontal(|ui| {
        ui.label("Tab");
        let current = tabs.iter().find(|t| Some(t.0) == picker.tab_id).map(|t| t.1.clone()).unwrap_or_else(|| "Choose...".into());
        egui::ComboBox::from_id_salt("picker_tab").selected_text(current).width(240.0).show_ui(ui, |ui| {
            for (id, name, is_asm) in &tabs {
                let label = if *is_asm { format!("{name} (assembly)") } else { name.clone() };
                if ui.selectable_label(picker.tab_id == Some(*id), label).clicked() && picker.tab_id != Some(*id) {
                    picker.tab_id = Some(*id);
                    tab_changed = true;
                }
            }
        });
    });
    if tab_changed {
        picker.selected_parts.clear();
        picker.sync_overrides(cloud);
    }
}

/// Parts checklist with color swatch, bounding size and volume.
pub fn draw_parts_checklist(ui: &mut egui::Ui, tab: &OutlineTab, selected: &mut Vec<PartId>) {
    if tab.parts.is_empty() {
        ui.label(RichText::new("This tab has no parts.").color(MUTED));
        return;
    }
    ui.horizontal(|ui| {
        if ui.small_button("Select all").clicked() {
            *selected = tab.parts.iter().map(|p| p.part_id).collect();
        }
        if ui.small_button("Clear").clicked() {
            selected.clear();
        }
    });
    ScrollArea::vertical().id_salt("picker_parts").max_height(180.0).show(ui, |ui| {
        egui::Grid::new("picker_parts_grid").num_columns(3).striped(true).spacing(vec2(10.0, 4.0)).show(ui, |ui| {
            for p in &tab.parts {
                ui.push_id(p.part_id, |ui| {
                    ui.horizontal(|ui| {
                        let mut on = selected.contains(&p.part_id);
                        if ui.checkbox(&mut on, "").changed() {
                            if on {
                                selected.push(p.part_id);
                            } else {
                                selected.retain(|x| *x != p.part_id);
                            }
                        }
                        let c = p.color_rgba;
                        let color = Color32::from_rgb((c[0] * 255.0) as u8, (c[1] * 255.0) as u8, (c[2] * 255.0) as u8);
                        let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 2.0, color);
                        ui.label(&p.name);
                    });
                });
                let size: Vec<String> = (0..3).map(|i| format!("{:.1}", (p.bounds_max_mm[i] - p.bounds_min_mm[i]).max(0.0))).collect();
                ui.label(RichText::new(format!("{} mm", size.join(" x "))).size(11.0).color(MUTED));
                ui.label(RichText::new(format!("{:.2} cm3", p.volume_mm3 / 1000.0)).size(11.0).color(MUTED));
                ui.end_row();
            }
        });
    });
}

/// Editable configurable-variable overrides.
pub fn draw_overrides(ui: &mut egui::Ui, overrides: &mut [(String, f64, String)]) {
    if overrides.is_empty() {
        return;
    }
    ui.label(RichText::new("Configuration").strong());
    egui::Grid::new("picker_overrides").num_columns(2).spacing(vec2(10.0, 4.0)).show(ui, |ui| {
        for (name, val, expr) in overrides.iter_mut() {
            ui.label(format!("#{name}"));
            let resp = ui.add(egui::TextEdit::singleline(expr).desired_width(120.0));
            if resp.changed()
                && let Ok(num) = inventia_math::eval_cad_expression(expr, &[], false)
            {
                *val = num;
            }
            ui.end_row();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_existing_parses_uri_and_ignores_file_paths() {
        let uri = ExternalDocRef { doc_id: "d1".into(), commit: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(), follow_branch: Some("main".into()) }.to_uri();
        let p = DocPickerState::from_existing(Some(&uri), 3, &[4, 5], None, &[("w".into(), 2.0)]);
        assert_eq!(p.scope, PickerScope::Mine);
        assert_eq!(p.target, Some(PickTarget::BranchHead("main".into())));
        assert!(p.follow_branch);
        assert_eq!(p.tab_id, Some(3));
        assert_eq!(p.selected_parts, vec![4, 5]);
        assert_eq!(p.override_values(), vec![("w".to_string(), 2.0)]);

        let pinned = ExternalDocRef { doc_id: "d1".into(), commit: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(), follow_branch: None }.to_uri();
        let p = DocPickerState::from_existing(Some(&pinned), 1, &[], Some("V3".into()), &[]);
        assert_eq!(p.target, Some(PickTarget::Version("V3".into())));

        // File paths are not references: the picker opens empty.
        let file = DocPickerState::from_existing(Some("C:/lib/bolt.inventia"), 2, &[7], None, &[]);
        assert!(!file.is_external());

        let none = DocPickerState::from_existing(None, 0, &[], None, &[]);
        assert!(!none.is_external());
    }
}
