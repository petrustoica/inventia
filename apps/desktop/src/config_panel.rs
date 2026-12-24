#![forbid(unsafe_code)]

//! Configuration editors: the per-instance "Configure" popup for assembly instances (same
//! document or linked `inventia://` documents) and the shared override table used by the
//! Insert / Derived dialogs.
//!
//! Source variables come from `snapshot.studio_variables_catalog` (same document) or from the
//! linked document's outline (`CloudRequest::GetDocumentOutline`, cached in `CloudState`).
//! Overrides store only values that differ from the source default; "Reset" removes one.

use egui::{Id, RichText, Shape, vec2};
use inventia_math::StudioVariable;
use inventia_protocol::cloud::{CloudRequest, ExternalDocRef, OpenTarget};
use inventia_protocol::{ClientRequest, StudioTabId};

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;
use crate::variables_logic::{self as vl, ConfigRow, VarKind};
use crate::widgets::{self, ACCENT, ColumnSpec, Columns, ERROR_RED, ExprFieldOpts, MUTED};
use crate::widgets::WindowPlacement as _;

const ROW_SPECS: [ColumnSpec; 4] = [
    ColumnSpec::new("Input", 90.0, 150.0, 340.0),
    ColumnSpec::new("Value", 110.0, 150.0, 260.0).tip("Number or expression; units are converted (e.g. 1in, 30deg)"),
    ColumnSpec::new("Default", 70.0, 100.0, 220.0),
    ColumnSpec::fixed("", 58.0),
];

/// Editable override rows for one source (key identifies source + target).
#[derive(Clone, Debug, Default)]
pub struct RowsCache {
    pub key: String,
    pub rows: Vec<ConfigRow>,
    pub orphans: Vec<(String, f64)>,
    pub errors: Vec<Option<String>>,
    pub dirty: bool,
    /// Overrides the rows were built from (to pick up external changes while not dirty).
    seeded_from: Vec<(String, f64)>,
}

impl RowsCache {
    /// Rebuilds the rows when the key changes, or when the stored overrides changed elsewhere
    /// and the user has no pending edits.
    pub fn sync(&mut self, key: &str, source: &[StudioVariable], overrides: &[(String, f64)]) {
        let source_changed = self.key != key;
        let external_change = !self.dirty && self.seeded_from.as_slice() != overrides;
        if source_changed || external_change || self.rows.len() != source.iter().filter(|v| v.configurable).count() && !self.dirty {
            let (rows, orphans) = vl::build_config_rows(source, overrides);
            self.errors = vec![None; rows.len()];
            self.rows = rows;
            self.orphans = orphans;
            self.key = key.to_string();
            self.dirty = false;
            self.seeded_from = overrides.to_vec();
        }
    }

    pub fn overrides(&self) -> Vec<(String, f64)> {
        vl::rows_to_overrides(&self.rows, &self.orphans)
    }

    pub fn has_errors(&self) -> bool {
        self.errors.iter().any(Option::is_some)
    }

    pub fn reset_all(&mut self) {
        for (r, e) in self.rows.iter_mut().zip(self.errors.iter_mut()) {
            r.override_value = None;
            r.text = vl::format_number(r.default_value);
            *e = None;
        }
        self.dirty = true;
    }
}

#[derive(Default)]
struct PopupState {
    instance_id: u64,
    cache: RowsCache,
    requested: bool,
}

/// Configuration editor state (inside `VariablesUiState`).
#[derive(Default)]
pub struct ConfigUiState {
    pub cols: Columns,
    popup: Option<PopupState>,
    /// Same-document / linked override rows of the Insert dialog.
    pub insert_cache: RowsCache,
    /// Override rows of the Derived dialog.
    pub derived_cache: RowsCache,
}

/// Where the source's configurable variables are.
pub enum SourceVars {
    Ready(Vec<StudioVariable>),
    Loading,
    /// Not requested yet: (doc, target) to request.
    NeedsRequest(String, OpenTarget),
    Unavailable(String),
    /// Legacy project file reference: variables cannot be listed.
    Legacy,
}

/// Resolves the configurable variables of an instance / derived source.
pub fn source_vars(ui_state: &ClientUiState, external_doc_path: Option<&str>, source_tab_id: StudioTabId) -> SourceVars {
    match external_doc_path {
        None => match ui_state.snapshot.studio_variables_catalog.iter().find(|(t, _)| *t == source_tab_id) {
            Some((_, vars)) => SourceVars::Ready(vars.iter().filter(|v| v.configurable).cloned().collect()),
            None => SourceVars::Unavailable("The source Part Studio no longer exists in this document.".into()),
        },
        Some(path) => match ExternalDocRef::parse(path) {
            None => SourceVars::Legacy,
            Some(r) => {
                let cached = match &r.follow_branch {
                    Some(_) => ui_state.cloud.cached_outline(&r.doc_id, None),
                    None => ui_state.cloud.cached_outline(&r.doc_id, Some(&r.commit)),
                };
                match cached {
                    Some(o) => match o.tabs.iter().find(|t| t.tab_id == source_tab_id) {
                        Some(t) => SourceVars::Ready(t.configurable_variables.clone()),
                        None => SourceVars::Unavailable("The source tab no longer exists in the linked document.".into()),
                    },
                    None if ui_state.cloud.outline_pending.contains(&r.doc_id) => SourceVars::Loading,
                    None => {
                        let target = match &r.follow_branch {
                            Some(b) => OpenTarget::Branch(b.clone()),
                            None => OpenTarget::Commit(r.commit.clone()),
                        };
                        SourceVars::NeedsRequest(r.doc_id.clone(), target)
                    }
                }
            }
        },
    }
}

/// Override table. Returns true when a value changed this frame.
pub fn draw_config_rows(
    ui: &mut egui::Ui,
    id: Id,
    cols: &mut Columns,
    cache: &mut RowsCache,
    source: &[StudioVariable],
    enabled: bool,
) -> bool {
    let mut changed = false;
    if cache.rows.is_empty() {
        ui.label(RichText::new("This source has no configuration inputs.").color(MUTED));
        return false;
    }
    if cache.errors.len() != cache.rows.len() {
        cache.errors = vec![None; cache.rows.len()];
    }
    cols.ensure(&ROW_SPECS);
    let name_w = cache.rows.iter().map(|r| widgets::text_width(ui, &format!("#{}", r.name))).fold(0.0, f32::max);
    cols.fit(&ROW_SPECS, 0, name_w);
    let def_w = cache.rows.iter().map(|r| widgets::text_width(ui, &vl::format_value(r.default_value, &r.kind))).fold(0.0, f32::max);
    cols.fit(&ROW_SPECS, 2, def_w);
    let row_h = ui.spacing().interact_size.y + 6.0;

    egui::ScrollArea::horizontal().id_salt(id.with("scroll")).auto_shrink([true, true]).show(ui, |ui| {
        widgets::column_header(ui, id.with("cols"), &ROW_SPECS, cols);
        let w = cols.widths.clone();
        for k in 0..cache.rows.len() {
            let bg = ui.painter().add(Shape::Noop);
            let resp = ui
                .push_id((id, k), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let row = &mut cache.rows[k];
                        let err = &mut cache.errors[k];
                        let is_angle = matches!(row.kind, VarKind::Angle);
                        // ------------------------------------------------ name
                        widgets::cell(ui, w[0], row_h, |ui| {
                            let over = row.is_overridden();
                            let text = RichText::new(format!("#{}", row.name));
                            let text = if over { text.color(ACCENT).strong() } else { text };
                            let tip = format!(
                                "#{}\nDefault: {} = {}{}",
                                row.name,
                                row.default_expr,
                                vl::format_value(row.default_value, &row.kind),
                                if over { "\nOverridden for this instance" } else { "" }
                            );
                            widgets::elided_label(ui, text).on_hover_text(tip);
                        });
                        // ------------------------------------------------ value
                        widgets::cell(ui, w[1], row_h, |ui| {
                            ui.add_enabled_ui(enabled, |ui| match row.kind.clone() {
                                VarKind::Boolean => {
                                    let mut on = row.effective() > 0.5;
                                    let label = if on { "On" } else { "Off" };
                                    if ui.checkbox(&mut on, label).changed() {
                                        row.override_value = Some(if on { 1.0 } else { 0.0 });
                                        row.text = vl::format_number(row.effective());
                                        changed = true;
                                    }
                                }
                                VarKind::Choice(choices) => {
                                    let eff = row.effective();
                                    let evaluated: Vec<(String, Option<f64>)> = choices
                                        .iter()
                                        .map(|(l, v)| (l.clone(), inventia_math::eval_cad_expression(v, &[], false).ok()))
                                        .collect();
                                    let current = evaluated
                                        .iter()
                                        .find(|(_, v)| v.is_some_and(|x| (x - eff).abs() < 1e-9))
                                        .map(|(l, _)| l.clone())
                                        .unwrap_or_else(|| vl::format_value(eff, &VarKind::Length));
                                    egui::ComboBox::from_id_salt((id, "choice", k)).selected_text(current.clone()).width(w[1] - 14.0).show_ui(
                                        ui,
                                        |ui| {
                                            for (label, v) in &evaluated {
                                                if let Some(x) = v
                                                    && ui.selectable_label(*label == current, format!("{label}  ({})", vl::format_number(*x))).clicked()
                                                {
                                                    row.override_value = Some(*x);
                                                    row.text = vl::format_number(*x);
                                                    changed = true;
                                                }
                                            }
                                        },
                                    );
                                }
                                VarKind::Length | VarKind::Angle => {
                                    let mut opts = ExprFieldOpts::new(source, is_angle, w[1] - 14.0);
                                    opts.idle_text = Some(widgets::idle_value_text(row.effective(), is_angle));
                                    opts.error_override = Some(err.clone());
                                    opts.hint = "value";
                                    let out = widgets::expr_field(ui, Id::new((id, "value", k)), &mut row.text, opts);
                                    if out.response.changed() {
                                        match vl::eval_with_table(&row.text, source, is_angle) {
                                            Ok(v) => {
                                                row.override_value = Some(v);
                                                *err = None;
                                                changed = true;
                                            }
                                            Err(e) => *err = Some(e),
                                        }
                                    }
                                    if out.escape {
                                        row.text = vl::format_number(row.effective());
                                        *err = None;
                                    }
                                }
                            });
                        });
                        // ------------------------------------------------ default
                        widgets::cell(ui, w[2], row_h, |ui| {
                            widgets::elided_label(ui, RichText::new(vl::format_value(row.default_value, &row.kind)).color(MUTED))
                                .on_hover_text(format!("= {}", row.default_expr));
                        });
                        // ------------------------------------------------ reset
                        widgets::cell(ui, w[3], row_h, |ui| {
                            let can = enabled && (row.is_overridden() || err.is_some());
                            if ui
                                .add_enabled(can, egui::Button::new("Reset").small())
                                .on_hover_text("Use the source default again")
                                .clicked()
                            {
                                row.override_value = None;
                                row.text = vl::format_number(row.default_value);
                                *err = None;
                                changed = true;
                            }
                        });
                    })
                    .response
                })
                .inner;
            let rect = egui::Rect::from_min_size(resp.rect.min, vec2(cols.total(), resp.rect.height()));
            if k % 2 == 1 {
                ui.painter().set(bg, Shape::rect_filled(rect, 2.0, ui.visuals().faint_bg_color));
            }
        }
    });

    if !cache.orphans.is_empty() {
        ui.horizontal_wrapped(|ui| {
            let names: Vec<String> = cache.orphans.iter().map(|(n, _)| format!("#{n}")).collect();
            ui.label(
                RichText::new(format!("Kept overrides for inputs the source no longer has: {}", names.join(", "))).small().color(MUTED),
            );
            if ui.add_enabled(enabled, egui::Button::new("Remove").small()).clicked() {
                cache.orphans.clear();
                changed = true;
            }
        });
    }
    if let Some(e) = cache.errors.iter().flatten().next() {
        ui.label(RichText::new(e).small().color(ERROR_RED));
    }
    if changed {
        cache.dirty = true;
    }
    changed
}

/// Requests the outline if needed and returns the rows' source state.
pub fn resolve_and_request(
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    path: Option<&str>,
    tab: StudioTabId,
    requested: &mut bool,
) -> SourceVars {
    match source_vars(ui_state, path, tab) {
        SourceVars::NeedsRequest(doc, target) => {
            if *requested {
                SourceVars::Unavailable(
                    "The source document could not be loaded. It may be offline, deleted, or no longer shared with you.".into(),
                )
            } else {
                *requested = true;
                ui_state.cloud.request_outline_quiet(rpc, &doc, target);
                SourceVars::Loading
            }
        }
        other => other,
    }
}

/// "Configure <instance>" popup (opened via `config_popup_instance_id`).
pub fn draw_instance_config_popup(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(inst_id) = ui_state.config_popup_instance_id else {
        return;
    };
    let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == inst_id).cloned() else {
        ui_state.config_popup_instance_id = None;
        return;
    };
    let mut cs = std::mem::take(&mut ui_state.variables_ui.config);
    let mut popup = cs.popup.take().filter(|p| p.instance_id == inst_id).unwrap_or_else(|| PopupState { instance_id: inst_id, ..Default::default() });

    let source = resolve_and_request(ui_state, rpc, inst.external_doc_path.as_deref(), inst.source_tab_id, &mut popup.requested);
    let (source_vars_list, legacy) = match &source {
        SourceVars::Ready(v) => (Some(v.clone()), false),
        SourceVars::Legacy => {
            // Existing overrides are the only known inputs of a legacy file reference.
            let vars: Vec<StudioVariable> = inst
                .config_overrides
                .iter()
                .map(|(n, v)| StudioVariable { name: n.clone(), expression: vl::format_number(*v), value_mm: *v, is_angle: false, configurable: true })
                .collect();
            (Some(vars), true)
        }
        _ => (None, false),
    };
    if let Some(vars) = &source_vars_list {
        let key = format!("inst:{inst_id}:{}:{}", inst.external_doc_path.clone().unwrap_or_default(), inst.source_tab_id);
        popup.cache.sync(&key, vars, &inst.config_overrides);
    }

    let read_only = ui_state.is_read_only();
    let mut keep_open = true;
    let mut apply = false;
    let mut retry = false;
    egui::Window::new(format!("Configure {}", inst.name))
        .id(Id::new("instance_config_popup"))
        .default_pos(egui::pos2(380.0, 160.0))
        .default_width(440.0)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            // ------------------------------------------------------------ source line
            match inst.external_doc_path.as_deref() {
                None => {
                    let tab_name = ui_state
                        .snapshot
                        .tabs
                        .iter()
                        .find(|t| t.id == inst.source_tab_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| format!("tab {}", inst.source_tab_id));
                    ui.label(RichText::new(format!("Source: {tab_name} (this document)")).color(MUTED));
                }
                Some(path) => match ExternalDocRef::parse(path) {
                    Some(r) => {
                        let doc_name = ui_state.cloud.cached_outline(&r.doc_id, None).map(|o| o.info.name.clone()).unwrap_or_else(|| "linked document".into());
                        let pin = match (&r.follow_branch, &inst.source_version_tag) {
                            (Some(b), _) => format!("live link to {b}"),
                            (None, Some(v)) => format!("version {v}"),
                            (None, None) => format!("state {}", &r.commit[..r.commit.len().min(8)]),
                        };
                        ui.label(RichText::new(format!("Source: {doc_name}, {pin}")).color(MUTED));
                        if let Some(upd) =
                            ui_state.cloud.reference_updates.iter().find(|u| u.is_instance && u.item_id == inst.instance_id).cloned()
                        {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("Update available: {}", upd.latest_label)).color(ACCENT));
                                if ui.add_enabled(!read_only, egui::Button::new("Update")).clicked() {
                                    rpc.send(ClientRequest::Cloud(CloudRequest::UpdateExternalReference {
                                        item_id: upd.item_id,
                                        is_instance: true,
                                        new_ref: upd.latest.clone(),
                                    }));
                                }
                            });
                        }
                    }
                    None => {
                        ui.label(RichText::new(format!("Source: file {path}")).color(MUTED));
                    }
                },
            }
            ui.separator();

            // ------------------------------------------------------------ body
            match &source {
                SourceVars::Loading | SourceVars::NeedsRequest(..) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading the source's configuration inputs...");
                    });
                }
                SourceVars::Unavailable(msg) => {
                    ui.label(RichText::new(msg).color(ERROR_RED));
                    if !inst.config_overrides.is_empty() {
                        let list: Vec<String> =
                            inst.config_overrides.iter().map(|(n, v)| format!("#{n} = {}", vl::format_number(*v))).collect();
                        ui.label(RichText::new(format!("Current overrides: {}", list.join(", "))).color(MUTED));
                    }
                    if ui.button("Retry").clicked() {
                        retry = true;
                    }
                }
                SourceVars::Ready(_) | SourceVars::Legacy => {
                    if legacy {
                        ui.label(
                            RichText::new("Inputs of a file reference cannot be listed; existing overrides are editable.").small().color(MUTED),
                        );
                    }
                    if popup.cache.rows.is_empty() {
                        ui.label(RichText::new("The source has no configuration inputs.").strong());
                        ui.label(
                            RichText::new("Open the source Part Studio's Variables panel (Alt+X) and tick Configurable on the variables to expose.")
                                .color(MUTED),
                        );
                    } else {
                        let vars = source_vars_list.clone().unwrap_or_default();
                        draw_config_rows(ui, Id::new(("inst_cfg", inst_id)), &mut cs.cols, &mut popup.cache, &vars, !read_only);
                    }
                }
            }

            ui.separator();
            ui.horizontal(|ui| {
                let can_apply = !read_only && popup.cache.dirty && !popup.cache.has_errors();
                if ui
                    .add_enabled(can_apply, egui::Button::new(RichText::new("Apply").strong()))
                    .on_hover_text("Rebuild this instance with the new values")
                    .clicked()
                {
                    apply = true;
                }
                if ui.add_enabled(popup.cache.dirty, egui::Button::new("Revert")).on_hover_text("Discard unapplied changes").clicked() {
                    popup.cache.key.clear();
                }
                let any_over = popup.cache.rows.iter().any(|r| r.is_overridden());
                if ui.add_enabled(!read_only && any_over, egui::Button::new("Reset all")).on_hover_text("Use every source default").clicked() {
                    popup.cache.reset_all();
                }
                if ui.button("Close").clicked() {
                    keep_open = false;
                }
                if popup.cache.dirty {
                    ui.label(RichText::new("Unapplied changes").small().color(ACCENT));
                }
            });
        });

    if retry {
        popup.requested = false;
    }
    if apply {
        let mut updated = inst.clone();
        updated.config_overrides = popup.cache.overrides();
        rpc.send(ClientRequest::UpsertAssemblyInstance { instance: updated.clone() });
        // Optimistic: keep the snapshot in step so the rows do not flicker back.
        if let Some(i) = ui_state.snapshot.assembly_instances.iter_mut().find(|i| i.instance_id == inst_id) {
            i.config_overrides = updated.config_overrides.clone();
        }
        popup.cache.dirty = false;
        popup.cache.seeded_from = updated.config_overrides;
    }
    if keep_open {
        cs.popup = Some(popup);
    } else {
        ui_state.config_popup_instance_id = None;
    }
    ui_state.variables_ui.config = cs;
}

/// True when an instance may have configuration inputs worth offering "Configure..." for
/// (linked documents are always offered: their inputs are only known after loading).
pub fn instance_may_have_config(ui_state: &ClientUiState, inst: &inventia_protocol::AssemblyInstance) -> bool {
    if inst.external_doc_path.is_some() || !inst.config_overrides.is_empty() {
        return true;
    }
    ui_state
        .snapshot
        .studio_variables_catalog
        .iter()
        .find(|(t, _)| *t == inst.source_tab_id)
        .is_some_and(|(_, vars)| vars.iter().any(|v| v.configurable))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_var(name: &str, v: f64) -> StudioVariable {
        StudioVariable { name: name.into(), expression: vl::format_number(v), value_mm: v, is_angle: false, configurable: true }
    }

    #[test]
    fn cache_rebuilds_only_when_clean() {
        let src = vec![cfg_var("w", 10.0)];
        let mut c = RowsCache::default();
        c.sync("a", &src, &[]);
        assert_eq!(c.rows.len(), 1);
        c.rows[0].override_value = Some(12.0);
        c.dirty = true;
        // External change while dirty keeps the user's edit.
        c.sync("a", &src, &[("w".into(), 11.0)]);
        assert_eq!(c.rows[0].override_value, Some(12.0));
        assert_eq!(c.overrides(), vec![("w".to_string(), 12.0)]);
        // Different source key always rebuilds.
        c.sync("b", &src, &[("w".into(), 11.0)]);
        assert_eq!(c.rows[0].override_value, Some(11.0));
        assert!(!c.dirty);
        c.reset_all();
        assert!(c.overrides().is_empty());
        assert!(c.dirty);
    }
}
