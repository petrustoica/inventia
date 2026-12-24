#![forbid(unsafe_code)]

//! Variables panel: a resizable table of the active tab's `#variables` with inline editing,
//! live validation (identifier, duplicates, parse errors, unknown references, cycles), usage
//! tracking, rename propagation, drag-to-reorder and a "Configuration" view of the inputs that
//! assemblies / derived parts can override per instance.
//!
//! Toggle: toolbar "Variables" button, tool search, or Alt+X.

use egui::{Color32, CursorIcon, Id, Key, Modifiers, RichText, Sense, Shape, Stroke, vec2};
use inventia_math::StudioVariable;
use inventia_protocol::ClientRequest;

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;
use crate::variables_logic::{self as vl, VarError, VarKind};
use crate::widgets::{self, ACCENT, ColumnSpec, Columns, ERROR_RED, ExprFieldOpts, MUTED};
use crate::widgets::WindowPlacement as _;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Col {
    Name,
    Expr,
}

#[derive(Clone, Debug)]
struct CellEdit {
    row: usize,
    col: Col,
    original_name: String,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct NewRow {
    name: String,
    expr: String,
    focus: Option<Col>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum PanelTab {
    #[default]
    Variables,
    Configuration,
}

/// Variables / configuration UI state (kept in [`ClientUiState::variables_ui`]).
#[derive(Default)]
pub struct VariablesUiState {
    pub tab: PanelTab,
    pub cols: Columns,
    pub cfg_cols: Columns,
    pub filter: String,
    edit: Option<CellEdit>,
    focus_request: Option<(usize, Col)>,
    new_row: Option<NewRow>,
    confirm_delete: Option<String>,
    notice: Option<(String, bool)>,
    drag_row: Option<usize>,
    choices_for: Option<String>,
    choices_text: String,
    /// Instance / derived / insert configuration editors.
    pub config: crate::config_panel::ConfigUiState,
}

enum Action {
    Commit(Vec<StudioVariable>),
    Rename { idx: usize, new: String },
    Delete(usize),
    Add(StudioVariable),
}

const VAR_SPECS: [ColumnSpec; 8] = [
    ColumnSpec::fixed("", 18.0),
    ColumnSpec::new("Name", 90.0, 140.0, 320.0).tip("Use it as #name in any numeric field or expression"),
    ColumnSpec::new("Type", 70.0, 84.0, 120.0),
    ColumnSpec::new("Expression", 110.0, 170.0, 360.0).tip("Units: mm, cm, m, in, ft, deg, rad. Example: #width / 2 + 5mm"),
    ColumnSpec::new("Value", 80.0, 100.0, 200.0),
    ColumnSpec::new("Configurable", 40.0, 96.0, 120.0)
        .tip("Expose as an input that can be changed per instance when this Part Studio is inserted or derived"),
    ColumnSpec::new("Used", 46.0, 60.0, 120.0).tip("Number of feature fields and variables that reference it"),
    ColumnSpec::fixed("", 30.0),
];

const CFG_SPECS: [ColumnSpec; 5] = [
    ColumnSpec::new("Input", 100.0, 160.0, 360.0).tip("Name shown to whoever inserts this Part Studio"),
    ColumnSpec::new("Type", 70.0, 84.0, 120.0),
    ColumnSpec::new("Default", 80.0, 120.0, 240.0).tip("Value used unless an instance overrides it"),
    ColumnSpec::new("Choices", 80.0, 160.0, 420.0),
    ColumnSpec::new("Exposed", 60.0, 70.0, 100.0),
];

fn looks_angular(expr: &str) -> bool {
    let lower = expr.to_ascii_lowercase();
    lower.contains('\u{b0}')
        || lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '#' || c == '.'))
            .filter(|w| !w.starts_with('#'))
            .map(|w| w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.'))
            .any(|w| matches!(w, "deg" | "degree" | "degrees" | "rad" | "radian" | "radians"))
}

fn name_error(vars: &[StudioVariable], skip: Option<usize>, raw: &str) -> Option<String> {
    if let Err(e) = vl::validate_identifier(raw) {
        return Some(e);
    }
    let clean = vl::clean_name(raw);
    if vars.iter().enumerate().any(|(j, v)| Some(j) != skip && vl::names_equal(&v.name, &clean)) {
        return Some(format!("A variable named #{clean} already exists"));
    }
    None
}

/// Expression error for row `idx` if its editable part were `text` (name problems ignored).
fn expr_error(vars: &[StudioVariable], idx: usize, text: &str) -> (Option<String>, Option<f64>) {
    if text.trim().is_empty() {
        return (Some("Enter a value or expression".into()), None);
    }
    let mut cand = vars.to_vec();
    cand[idx].expression = vl::with_base(&cand[idx].expression, text);
    if !vl::metadata_suffix(&vars[idx].expression).contains("bool") && looks_angular(text) && !cand[idx].is_angle {
        cand[idx].is_angle = true;
    }
    let ev = vl::evaluate_table(&cand).swap_remove(idx);
    match ev.error {
        Some(VarError::InvalidName(_) | VarError::DuplicateName) | None => (None, ev.value),
        Some(e) => (Some(e.message()), None),
    }
}

fn cells_in_order(vars: &[StudioVariable]) -> Vec<(usize, Col)> {
    let mut out = Vec::new();
    for (i, v) in vars.iter().enumerate() {
        out.push((i, Col::Name));
        if matches!(vl::var_kind(v), VarKind::Length | VarKind::Angle) {
            out.push((i, Col::Expr));
        }
    }
    out
}

fn neighbor_cell(vars: &[StudioVariable], cur: (usize, Col), back: bool) -> Option<(usize, Col)> {
    let cells = cells_in_order(vars);
    let pos = cells.iter().position(|c| *c == cur)?;
    if back { pos.checked_sub(1).map(|p| cells[p]) } else { cells.get(pos + 1).copied() }
}

/// Draws the panel (and handles its Alt+X shortcut).
pub fn draw_variables_panel(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::X)) {
        ui_state.show_variables_panel = !ui_state.show_variables_panel;
    }
    if !ui_state.show_variables_panel {
        return;
    }
    let mut st = std::mem::take(&mut ui_state.variables_ui);
    let vars = ui_state.snapshot.variables.clone();
    let sites = vl::feature_expression_sites(&ui_state.snapshot.features);
    let read_only = ui_state.is_read_only();
    let mut actions: Vec<Action> = Vec::new();
    let mut open = true;

    // A fixed default place right of the feature tree, below the top bar and left of
    // the view cube (top-right of the 3D viewport, 10 px in from its right edge, 124 px wide).
    let screen = ctx.screen_rect();
    let left = screen.left() + 260.0;
    let width = (screen.right() - 160.0 - left).clamp(440.0, 760.0);
    egui::Window::new("Variables")
        .id(Id::new("variables_panel_window"))
        .open(&mut open)
        .default_pos(egui::pos2(left, screen.top() + 90.0))
        .default_size(vec2(width, 380.0))
        .min_width(440.0)
        .resizable(true)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut st.tab, PanelTab::Variables, "Variables");
                let n_cfg = vars.iter().filter(|v| v.configurable).count();
                ui.selectable_value(&mut st.tab, PanelTab::Configuration, format!("Configuration ({n_cfg})"))
                    .on_hover_text("Inputs that assemblies and derived parts can change per instance");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if read_only {
                        ui.label(RichText::new("Read only").color(MUTED));
                    }
                    let tab_name = ui_state
                        .snapshot
                        .tabs
                        .iter()
                        .find(|t| t.id == ui_state.snapshot.active_tab_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    widgets::elided_label(ui, RichText::new(tab_name).color(MUTED));
                });
            });
            ui.separator();
            match st.tab {
                PanelTab::Variables => draw_variable_table(ui, &mut st, &vars, &sites, read_only, &mut actions),
                PanelTab::Configuration => draw_configuration_tab(ui, &mut st, &vars, read_only, &mut actions),
            }
        });

    // Delete confirmation for referenced variables.
    if let Some(name) = st.confirm_delete.clone() {
        let idx = vars.iter().position(|v| vl::names_equal(&v.name, &name));
        let uses = vl::usage_of(&name, &sites, &vars);
        let mut close = idx.is_none();
        egui::Window::new("Delete variable")
            .id(Id::new("variables_delete_confirm"))
            .collapsible(false)
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .open_at(ctx, Id::new("variables_delete_confirm"), egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show_dialog(ctx, |ui| {
                ui.label(RichText::new(format!("#{name} is used in {} place{}:", uses.len(), if uses.len() == 1 { "" } else { "s" })).strong());
                egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                    for u in &uses {
                        ui.label(format!("  {u}"));
                    }
                });
                ui.add_space(4.0);
                ui.label(RichText::new("Those expressions will stop updating and report an unknown variable.").color(MUTED));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Delete").color(ERROR_RED)).clicked() {
                        if let Some(i) = idx {
                            actions.push(Action::Delete(i));
                        }
                        close = true;
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        close = true;
                    }
                });
            });
        if close {
            st.confirm_delete = None;
        }
    }

    for a in actions {
        apply_action(ui_state, rpc, &mut st, &vars, a);
    }
    if !open {
        st.edit = None;
        st.new_row = None;
        st.focus_request = None;
    }
    ui_state.show_variables_panel = open;
    ui_state.variables_ui = st;
}

fn send_variables(ui_state: &mut ClientUiState, rpc: &RpcClientHandle, mut vars: Vec<StudioVariable>) {
    // Optimistic local values (the server re-evaluates and answers with a snapshot).
    let evals = vl::evaluate_table(&vars);
    for (v, e) in vars.iter_mut().zip(evals) {
        if let Some(x) = e.value {
            v.value_mm = x;
        }
    }
    ui_state.snapshot.variables = vars.clone();
    rpc.send(ClientRequest::UpsertVariables { variables: vars });
}

fn apply_action(ui_state: &mut ClientUiState, rpc: &RpcClientHandle, st: &mut VariablesUiState, vars: &[StudioVariable], a: Action) {
    match a {
        Action::Commit(v) => send_variables(ui_state, rpc, v),
        Action::Add(v) => {
            let mut all = vars.to_vec();
            all.push(v);
            send_variables(ui_state, rpc, all);
        }
        Action::Delete(i) => {
            if i < vars.len() {
                let mut all = vars.to_vec();
                let gone = all.remove(i);
                st.notice = Some((format!("Deleted #{}", gone.name), false));
                send_variables(ui_state, rpc, all);
            }
        }
        Action::Rename { idx, new } => {
            let Some(old) = vars.get(idx).map(|v| v.name.clone()) else { return };
            let feats = vl::rename_in_features(&ui_state.snapshot.features, &old, &new);
            if !feats.is_empty() && ui_state.active_sketch.is_some() {
                st.notice = Some((
                    format!("#{old} is used by features. Finish or cancel the open sketch, then rename it."),
                    true,
                ));
                return;
            }
            let renamed = vl::rename_in_variables(vars, idx, &new);
            let var_updates = vars.iter().zip(&renamed).filter(|(a, b)| a.expression != b.expression).count();
            let n_feats = feats.len();
            // Optimistic local table; the node renames + rewrites every reference atomically
            // (one undo step) and answers with a snapshot.
            ui_state.snapshot.variables = renamed;
            rpc.send(ClientRequest::RenameVariable { old_name: old.clone(), new_name: vl::clean_name(&new) });
            let total = var_updates + n_feats;
            if total > 0 {
                st.notice = Some((
                    format!(
                        "Renamed #{old} to #{} and updated {total} referencing item{} ({n_feats} feature{}, {var_updates} variable{}).",
                        vl::clean_name(&new),
                        if total == 1 { "" } else { "s" },
                        if n_feats == 1 { "" } else { "s" },
                        if var_updates == 1 { "" } else { "s" },
                    ),
                    false,
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_variable_table(
    ui: &mut egui::Ui,
    st: &mut VariablesUiState,
    vars: &[StudioVariable],
    sites: &[vl::FeatureExprSite],
    read_only: bool,
    actions: &mut Vec<Action>,
) {
    let evals = vl::evaluate_table(vars);
    let usage: Vec<Vec<String>> = vars.iter().map(|v| vl::usage_of(&v.name, sites, vars)).collect();

    // ------------------------------------------------------------ toolbar
    ui.horizontal(|ui| {
        if vars.len() > 5 || !st.filter.is_empty() {
            ui.add(egui::TextEdit::singleline(&mut st.filter).hint_text("Filter by name or expression").desired_width(200.0));
            if !st.filter.is_empty() && ui.small_button("Clear").clicked() {
                st.filter.clear();
            }
        }
        let n_err = evals.iter().filter(|e| e.error.is_some()).count();
        let summary = match (vars.len(), n_err) {
            (0, _) => String::new(),
            (n, 0) => format!("{n} variable{}", if n == 1 { "" } else { "s" }),
            (n, e) => format!("{n} variables, {e} with errors"),
        };
        ui.label(RichText::new(summary).color(if n_err > 0 { ERROR_RED } else { MUTED }));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let can_add = !read_only && st.new_row.is_none();
            if ui
                .add_enabled(can_add, egui::Button::new("Add variable"))
                .on_hover_text("Adds a row at the bottom of the table")
                .clicked()
            {
                st.edit = None;
                st.new_row = Some(NewRow { focus: Some(Col::Name), ..Default::default() });
            }
        });
    });
    if let Some((msg, is_err)) = st.notice.clone() {
        ui.horizontal(|ui| {
            ui.label(RichText::new(msg).color(if is_err { ERROR_RED } else { ACCENT }));
            if ui.small_button("Dismiss").clicked() {
                st.notice = None;
            }
        });
    }
    ui.add_space(2.0);

    if vars.is_empty() && st.new_row.is_none() {
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("No variables yet").strong());
            ui.label(
                RichText::new("Variables drive dimensions from one place. Type #name in any numeric field to use one.")
                    .color(MUTED),
            );
            ui.add_space(6.0);
            if ui.add_enabled(!read_only, egui::Button::new("Add the first variable")).clicked() {
                st.new_row = Some(NewRow { focus: Some(Col::Name), ..Default::default() });
            }
        });
        return;
    }

    // ------------------------------------------------------------ column fitting
    st.cols.ensure(&VAR_SPECS);
    let name_w = vars.iter().map(|v| widgets::text_width(ui, &format!("#{}", v.name))).fold(widgets::text_width(ui, "Name"), f32::max);
    st.cols.fit(&VAR_SPECS, 1, name_w);
    let expr_w = vars.iter().map(|v| widgets::text_width(ui, vl::base_expression(&v.expression))).fold(80.0, f32::max);
    st.cols.fit(&VAR_SPECS, 3, expr_w + 10.0);
    let val_w = vars
        .iter()
        .map(|v| widgets::text_width(ui, &vl::format_value(v.value_mm, &vl::var_kind(v))))
        .fold(widgets::text_width(ui, "Value"), f32::max);
    st.cols.fit(&VAR_SPECS, 4, val_w);

    let filter = st.filter.trim().to_ascii_lowercase();
    let row_h = ui.spacing().interact_size.y + 6.0;
    let footer_h = 26.0;
    let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();

    egui::ScrollArea::both()
        .id_salt("variables_table_scroll")
        .auto_shrink([false, true])
        .max_height((ui.available_height() - footer_h).max(80.0))
        .show(ui, |ui| {
            widgets::column_header(ui, Id::new("variables_cols"), &VAR_SPECS, &mut st.cols);
            let w = st.cols.widths.clone();
            let mut shown = 0usize;
            for (i, v) in vars.iter().enumerate() {
                let involved = st.edit.as_ref().is_some_and(|e| e.row == i) || st.focus_request.is_some_and(|f| f.0 == i);
                if !filter.is_empty()
                    && !involved
                    && !(v.name.to_ascii_lowercase().contains(&filter) || v.expression.to_ascii_lowercase().contains(&filter))
                {
                    continue;
                }
                let bg = ui.painter().add(Shape::Noop);
                let resp = ui
                    .push_id(("var_row", i), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            draw_row(ui, st, i, v, vars, &evals[i], &usage[i], &w, row_h, read_only, filter.is_empty(), actions);
                        })
                        .response
                    })
                    .inner;
                let rect = egui::Rect::from_min_size(resp.rect.min, vec2(w.iter().sum(), resp.rect.height()));
                let fill = if st.drag_row == Some(i) {
                    ACCENT.gamma_multiply(0.25)
                } else if shown % 2 == 1 {
                    ui.visuals().faint_bg_color
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().set(bg, Shape::rect_filled(rect, 2.0, fill));
                row_rects.push((i, rect));
                shown += 1;

                if st.choices_for.as_deref().is_some_and(|n| vl::names_equal(n, &v.name)) {
                    draw_choices_editor(ui, st, i, v, vars, &w, actions);
                }
            }
            if shown == 0 && !vars.is_empty() {
                ui.label(RichText::new("No variable matches the filter.").color(MUTED));
            }
            if st.new_row.is_some() {
                draw_new_row(ui, st, vars, &w, row_h, actions);
            }

            // -------------------------------------------------------- drag to reorder
            if let Some(from) = st.drag_row {
                let pointer = ui.input(|i| i.pointer.interact_pos());
                let released = ui.input(|i| !i.pointer.primary_down());
                if let Some(p) = pointer {
                    let target = row_rects.iter().find(|(_, r)| p.y < r.center().y).map(|(i, _)| *i).unwrap_or(vars.len());
                    let y = row_rects
                        .iter()
                        .find(|(i, _)| *i == target)
                        .map(|(_, r)| r.top())
                        .or_else(|| row_rects.last().map(|(_, r)| r.bottom()));
                    if let Some(y) = y {
                        let x0 = row_rects.first().map(|(_, r)| r.left()).unwrap_or(0.0);
                        ui.painter().hline(x0..=x0 + w.iter().sum::<f32>(), y, Stroke::new(2.0_f32, ACCENT));
                    }
                    if released {
                        if target != from && target != from + 1 && from < vars.len() {
                            let mut all = vars.to_vec();
                            let item = all.remove(from);
                            let to = if target > from { target - 1 } else { target };
                            all.insert(to.min(all.len()), item);
                            actions.push(Action::Commit(all));
                        }
                        st.drag_row = None;
                    }
                } else if released {
                    st.drag_row = None;
                }
            }
        });

    ui.add_space(2.0);
    ui.label(
        RichText::new("Click a cell to edit. Enter applies, Esc cancels, Tab moves on. Type # in an expression for suggestions. Alt+X toggles this panel.")
            .small()
            .color(MUTED),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    ui: &mut egui::Ui,
    st: &mut VariablesUiState,
    i: usize,
    v: &StudioVariable,
    vars: &[StudioVariable],
    eval: &vl::VarEval,
    uses: &[String],
    w: &[f32],
    row_h: f32,
    read_only: bool,
    can_reorder: bool,
    actions: &mut Vec<Action>,
) {
    let kind = vl::var_kind(v);
    let unused = uses.is_empty();

    // ---------------------------------------------------------------- drag handle
    widgets::cell(ui, w[0], row_h, |ui| {
        if can_reorder && !read_only && vars.len() > 1 {
            let r = ui.add(egui::Label::new(RichText::new("::").color(MUTED)).sense(Sense::drag()));
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::Grab);
            }
            if r.drag_started() {
                st.drag_row = Some(i);
                st.edit = None;
            }
            r.on_hover_text("Drag to reorder (order is cosmetic; evaluation follows dependencies)");
        }
    });

    // ---------------------------------------------------------------- name
    widgets::cell(ui, w[1], row_h, |ui| {
        let editing = st.edit.as_ref().is_some_and(|e| e.row == i && e.col == Col::Name);
        let requested = st.focus_request == Some((i, Col::Name));
        if requested && !editing {
            st.edit = Some(CellEdit { row: i, col: Col::Name, original_name: v.name.clone(), text: v.name.clone() });
        }
        if let Some(edit) = st.edit.as_mut().filter(|e| e.row == i && e.col == Col::Name) {
            let err = name_error(vars, Some(i), &edit.text);
            let out = widgets::plain_field(ui, Id::new(("var_name_cell", i)), &mut edit.text, w[1] - 12.0, "name", err.as_deref());
            if requested {
                out.response.request_focus();
                st.focus_request = None;
            }
            let new_name = vl::clean_name(&edit.text);
            let original = edit.original_name.clone();
            if out.escape {
                st.edit = None;
            } else if out.enter || out.tab.is_some() || out.clicked_away {
                if err.is_none() {
                    if new_name != original && vars.get(i).is_some_and(|x| x.name == original) {
                        actions.push(Action::Rename { idx: i, new: new_name });
                    }
                    st.edit = None;
                    if let Some(back) = out.tab {
                        st.focus_request = neighbor_cell(vars, (i, Col::Name), back);
                    }
                } else if !out.clicked_away {
                    out.response.request_focus();
                }
            }
        } else {
            let name_err = matches!(eval.error, Some(VarError::InvalidName(_) | VarError::DuplicateName));
            let color = if name_err {
                ERROR_RED
            } else if unused {
                MUTED
            } else {
                ui.visuals().strong_text_color()
            };
            let mut text = RichText::new(format!("#{}", v.name)).color(color);
            if v.configurable {
                text = text.strong();
            }
            let r = ui.add(egui::Label::new(text).truncate().sense(Sense::click()));
            let r = if unused { r.on_hover_text("Not used by any feature or variable") } else { r };
            if r.clicked() && !read_only {
                st.focus_request = Some((i, Col::Name));
            }
        }
    });

    // ---------------------------------------------------------------- type
    widgets::cell(ui, w[2], row_h, |ui| {
        ui.add_enabled_ui(!read_only, |ui| {
            egui::ComboBox::from_id_salt(("var_kind", i)).selected_text(kind.label()).width(w[2] - 12.0).show_ui(ui, |ui| {
                let choice_kind = match &kind {
                    VarKind::Choice(c) => VarKind::Choice(c.clone()),
                    _ => VarKind::Choice(Vec::new()),
                };
                for (k, tip) in [
                    (VarKind::Length, "A distance in mm (other units are converted)"),
                    (VarKind::Angle, "An angle in degrees"),
                    (VarKind::Boolean, "On / off switch (1 / 0)"),
                    (choice_kind, "A list of named values to choose from"),
                ] {
                    let selected = k.label() == kind.label();
                    if ui.selectable_label(selected, k.label()).on_hover_text(tip).clicked() && !selected {
                        let mut all = vars.to_vec();
                        all[i] = vl::convert_kind(v, &k);
                        actions.push(Action::Commit(all));
                    }
                }
            });
        });
    });

    // ---------------------------------------------------------------- expression
    let mut preview: Option<Result<f64, String>> = None;
    widgets::cell(ui, w[3], row_h, |ui| match &kind {
        VarKind::Boolean => {
            let mut on = v.value_mm > 0.5;
            let label = if on { "On" } else { "Off" };
            if ui.add_enabled(!read_only, egui::Checkbox::new(&mut on, label)).changed() {
                let mut all = vars.to_vec();
                all[i].expression = format!("{} /*bool*/", if on { "1" } else { "0" });
                actions.push(Action::Commit(all));
            }
        }
        VarKind::Choice(choices) => {
            let current = choices
                .iter()
                .find(|(_, val)| {
                    inventia_math::eval_cad_expression(val, &[], v.is_angle).is_ok_and(|x| (x - v.value_mm).abs() < 1e-9)
                })
                .map(|(l, _)| l.clone())
                .unwrap_or_else(|| vl::base_expression(&v.expression).to_string());
            ui.add_enabled_ui(!read_only, |ui| {
                egui::ComboBox::from_id_salt(("var_choice", i)).selected_text(current.clone()).width((w[3] - 60.0).max(60.0)).show_ui(
                    ui,
                    |ui| {
                        for (label, val) in choices {
                            if ui.selectable_label(*label == current, format!("{label}  ({val})")).clicked() {
                                let mut all = vars.to_vec();
                                all[i].expression = vl::with_base(&v.expression, val);
                                actions.push(Action::Commit(all));
                            }
                        }
                    },
                );
                if ui.small_button("Edit").on_hover_text("Edit the list of choices").clicked() {
                    st.choices_for = Some(v.name.clone());
                    st.choices_text = vl::format_choices(choices);
                }
            });
        }
        VarKind::Length | VarKind::Angle => {
            let editing = st.edit.as_ref().is_some_and(|e| e.row == i && e.col == Col::Expr);
            let requested = st.focus_request == Some((i, Col::Expr));
            if requested && !editing {
                st.edit = Some(CellEdit {
                    row: i,
                    col: Col::Expr,
                    original_name: v.name.clone(),
                    text: vl::base_expression(&v.expression).to_string(),
                });
            }
            if let Some(edit) = st.edit.as_mut().filter(|e| e.row == i && e.col == Col::Expr) {
                let (err, val) = expr_error(vars, i, &edit.text);
                preview = Some(match (&err, val) {
                    (None, Some(x)) => Ok(x),
                    (Some(e), _) => Err(e.clone()),
                    (None, None) => Err("No value".into()),
                });
                let others: Vec<StudioVariable> = vars.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, x)| x.clone()).collect();
                let mut opts = ExprFieldOpts::new(&others, v.is_angle, w[3] - 12.0);
                opts.error_override = Some(err.clone());
                opts.hint = "e.g. 25 mm or #width / 2";
                let out = widgets::expr_field(ui, Id::new(("var_expr_cell", i)), &mut edit.text, opts);
                if requested {
                    out.response.request_focus();
                    st.focus_request = None;
                }
                let text = edit.text.trim().to_string();
                if out.escape {
                    st.edit = None;
                } else if out.enter || out.tab.is_some() || out.clicked_away {
                    if err.is_none() {
                        if text != vl::base_expression(&v.expression) {
                            let mut all = vars.to_vec();
                            all[i].expression = vl::with_base(&v.expression, &text);
                            if looks_angular(&text) && !all[i].is_angle && matches!(kind, VarKind::Length) {
                                all[i].is_angle = true;
                            }
                            actions.push(Action::Commit(all));
                        }
                        st.edit = None;
                        if let Some(back) = out.tab {
                            st.focus_request = neighbor_cell(vars, (i, Col::Expr), back);
                        }
                    } else if !out.clicked_away {
                        out.response.request_focus();
                    }
                }
            } else {
                let base = vl::base_expression(&v.expression).to_string();
                let color = match &eval.error {
                    Some(VarError::InvalidName(_) | VarError::DuplicateName) | None => ui.visuals().text_color(),
                    Some(_) => ERROR_RED,
                };
                let r = ui.add(egui::Label::new(RichText::new(if base.is_empty() { " ".into() } else { base }).monospace().color(color)).truncate().sense(Sense::click()));
                let r = match &eval.error {
                    Some(e) if !matches!(e, VarError::InvalidName(_) | VarError::DuplicateName) => {
                        r.on_hover_text(RichText::new(e.message()).color(ERROR_RED))
                    }
                    _ => r.on_hover_text("Click to edit"),
                };
                if r.clicked() && !read_only {
                    st.focus_request = Some((i, Col::Expr));
                }
            }
        }
    });

    // ---------------------------------------------------------------- value
    widgets::cell(ui, w[4], row_h, |ui| match (&preview, &eval.error) {
        (Some(Ok(x)), _) => {
            widgets::elided_label(ui, RichText::new(vl::format_value(*x, &kind)).italics().color(ACCENT));
        }
        (Some(Err(e)), _) => {
            ui.label(RichText::new("invalid").color(ERROR_RED)).on_hover_text(e);
        }
        (None, Some(e)) => {
            ui.label(RichText::new("error").color(ERROR_RED)).on_hover_text(e.message());
        }
        (None, None) => {
            let x = eval.value.unwrap_or(v.value_mm);
            widgets::elided_label(ui, vl::format_value(x, &kind));
        }
    });

    // ---------------------------------------------------------------- configurable
    widgets::cell(ui, w[5], row_h, |ui| {
        let mut c = v.configurable;
        if ui
            .add_enabled(!read_only, egui::Checkbox::without_text(&mut c))
            .on_hover_text("Expose as an input that can be changed per instance when inserted or derived")
            .changed()
        {
            let mut all = vars.to_vec();
            all[i].configurable = c;
            actions.push(Action::Commit(all));
        }
    });

    // ---------------------------------------------------------------- usage
    widgets::cell(ui, w[6], row_h, |ui| {
        if uses.is_empty() {
            ui.label(RichText::new("unused").color(MUTED)).on_hover_text("Not used by any feature or variable");
        } else {
            let mut list = String::from("Used by:");
            for u in uses {
                list.push_str("\n  ");
                list.push_str(u);
            }
            ui.label(format!("{}", uses.len())).on_hover_text(list);
        }
    });

    // ---------------------------------------------------------------- actions
    widgets::cell(ui, w[7], row_h, |ui| {
        if ui
            .add_enabled(!read_only, egui::Button::new("x").small().frame(false))
            .on_hover_text(if uses.is_empty() { "Delete variable".to_string() } else { format!("Delete variable (used in {} places)", uses.len()) })
            .clicked()
        {
            if uses.is_empty() {
                actions.push(Action::Delete(i));
            } else {
                st.confirm_delete = Some(v.name.clone());
            }
        }
    });
}

fn draw_choices_editor(
    ui: &mut egui::Ui,
    st: &mut VariablesUiState,
    i: usize,
    v: &StudioVariable,
    vars: &[StudioVariable],
    w: &[f32],
    actions: &mut Vec<Action>,
) {
    let parsed: Vec<(String, String)> = st
        .choices_text
        .split(',')
        .filter_map(|p| {
            let mut it = p.splitn(2, '=');
            let l = it.next()?.trim();
            let val = it.next()?.trim();
            (!l.is_empty() && !val.is_empty()).then(|| (l.to_string(), val.to_string()))
        })
        .collect();
    let err = if parsed.is_empty() {
        Some("Write choices as Label=value, separated by commas".to_string())
    } else {
        parsed
            .iter()
            .find_map(|(l, val)| inventia_math::eval_cad_expression(val, &[], v.is_angle).err().map(|e| format!("{l}: {e}")))
            .or_else(|| parsed.iter().find(|(l, _)| l.contains('*') || l.contains('/')).map(|(l, _)| format!("'{l}' cannot contain * or /")))
    };
    ui.horizontal(|ui| {
        ui.add_space(w[0] + 4.0);
        ui.label(RichText::new("Choices").color(MUTED));
        let out = widgets::plain_field(
            ui,
            Id::new(("var_choices", i)),
            &mut st.choices_text,
            (w[1] + w[2] + w[3] - 80.0).max(200.0),
            "Small=10mm, Medium=20mm, Large=30mm",
            err.as_deref(),
        );
        let apply = ui.add_enabled(err.is_none(), egui::Button::new("Apply")).clicked() || (out.enter && err.is_none());
        if apply {
            let mut all = vars.to_vec();
            all[i].expression = vl::set_choices(&v.expression, &parsed);
            actions.push(Action::Commit(all));
            st.choices_for = None;
        }
        if ui.button("Cancel").clicked() || out.escape {
            st.choices_for = None;
        }
    });
}

fn draw_new_row(ui: &mut egui::Ui, st: &mut VariablesUiState, vars: &[StudioVariable], w: &[f32], row_h: f32, actions: &mut Vec<Action>) {
    let Some(mut nr) = st.new_row.take() else { return };
    let name_err = name_error(vars, None, &nr.name);
    let probe_name = if name_err.is_none() { vl::clean_name(&nr.name) } else { "__new_variable__".to_string() };
    let mut cand = vars.to_vec();
    cand.push(StudioVariable {
        name: probe_name,
        expression: nr.expr.clone(),
        value_mm: 0.0,
        is_angle: looks_angular(&nr.expr),
        configurable: false,
    });
    let (expr_err, val) = expr_error(&cand, vars.len(), &nr.expr);
    let mut keep = true;
    let mut add = false;

    let bg = ui.painter().add(Shape::Noop);
    let resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            widgets::cell(ui, w[0], row_h, |ui| {
                ui.label(RichText::new("+").color(ACCENT));
            });
            widgets::cell(ui, w[1], row_h, |ui| {
                let shown_err = if nr.name.is_empty() { None } else { name_err.as_deref() };
                let out = widgets::plain_field(ui, Id::new("var_new_name"), &mut nr.name, w[1] - 12.0, "name", shown_err);
                if nr.focus == Some(Col::Name) {
                    out.response.request_focus();
                    nr.focus = None;
                }
                if out.escape {
                    keep = false;
                } else if out.enter || out.tab.is_some() {
                    if name_err.is_none() {
                        nr.focus = Some(Col::Expr);
                    } else {
                        out.response.request_focus();
                    }
                }
            });
            widgets::cell(ui, w[2], row_h, |ui| {
                ui.label(RichText::new(if looks_angular(&nr.expr) { "Angle" } else { "Length" }).color(MUTED));
            });
            widgets::cell(ui, w[3], row_h, |ui| {
                let mut opts = ExprFieldOpts::new(vars, looks_angular(&nr.expr), w[3] - 12.0);
                opts.error_override = Some(if nr.expr.is_empty() { None } else { expr_err.clone() });
                opts.hint = "e.g. 25 mm";
                let out = widgets::expr_field(ui, Id::new("var_new_expr"), &mut nr.expr, opts);
                if nr.focus == Some(Col::Expr) {
                    out.response.request_focus();
                    nr.focus = None;
                }
                if out.escape {
                    keep = false;
                } else if out.tab == Some(true) {
                    nr.focus = Some(Col::Name);
                } else if out.enter || out.tab == Some(false) {
                    if name_err.is_some() {
                        nr.focus = Some(Col::Name);
                    } else if expr_err.is_none() {
                        add = true;
                    } else {
                        out.response.request_focus();
                    }
                }
            });
            widgets::cell(ui, w[4], row_h, |ui| match (val, &expr_err) {
                (Some(x), None) => {
                    let kind = if looks_angular(&nr.expr) { VarKind::Angle } else { VarKind::Length };
                    widgets::elided_label(ui, RichText::new(vl::format_value(x, &kind)).italics().color(ACCENT));
                }
                _ => {
                    ui.label("");
                }
            });
            widgets::cell(ui, w[5], row_h, |_| {});
            widgets::cell(ui, w[6], row_h, |_| {});
            widgets::cell(ui, w[7], row_h, |ui| {
                if ui.add(egui::Button::new("x").small().frame(false)).on_hover_text("Discard new row (Esc)").clicked() {
                    keep = false;
                }
            });
        })
        .response;
    let rect = egui::Rect::from_min_size(resp.rect.min, vec2(w.iter().sum(), resp.rect.height()));
    ui.painter().set(bg, Shape::rect_filled(rect, 2.0, ACCENT.gamma_multiply(0.12)));
    let hint = match (&name_err, &expr_err) {
        (Some(e), _) if !nr.name.is_empty() => Some(e.clone()),
        (_, Some(e)) if !nr.expr.is_empty() => Some(e.clone()),
        _ => None,
    };
    match hint {
        Some(h) => {
            ui.label(RichText::new(h).small().color(ERROR_RED));
        }
        None => {
            ui.label(RichText::new("Name, then Enter; value, then Enter to add. Esc discards.").small().color(MUTED));
        }
    }

    if add {
        actions.push(Action::Add(StudioVariable {
            name: vl::clean_name(&nr.name),
            expression: nr.expr.trim().to_string(),
            value_mm: val.unwrap_or(0.0),
            is_angle: looks_angular(&nr.expr),
            configurable: false,
        }));
        keep = false;
    }
    if keep {
        st.new_row = Some(nr);
    }
}

fn draw_configuration_tab(
    ui: &mut egui::Ui,
    st: &mut VariablesUiState,
    vars: &[StudioVariable],
    read_only: bool,
    actions: &mut Vec<Action>,
) {
    ui.label(
        RichText::new(
            "Configuration inputs are variables that whoever inserts or derives this Part Studio can change per instance. \
             Defaults come from the variable's current value.",
        )
        .color(MUTED),
    );
    ui.add_space(4.0);
    let cfg: Vec<(usize, &StudioVariable)> = vars.iter().enumerate().filter(|(_, v)| v.configurable).collect();
    let others: Vec<(usize, &StudioVariable)> = vars.iter().enumerate().filter(|(_, v)| !v.configurable).collect();

    ui.horizontal(|ui| {
        ui.add_enabled_ui(!read_only && !others.is_empty(), |ui| {
            egui::ComboBox::from_id_salt("cfg_expose_more").selected_text("Expose a variable...").width(200.0).show_ui(ui, |ui| {
                for (i, v) in &others {
                    if ui.selectable_label(false, format!("#{}", v.name)).clicked() {
                        let mut all = vars.to_vec();
                        all[*i].configurable = true;
                        actions.push(Action::Commit(all));
                    }
                }
            });
        });
        if others.is_empty() && cfg.is_empty() {
            ui.label(RichText::new("Create variables first in the Variables tab.").color(MUTED));
        }
    });
    ui.add_space(4.0);

    if cfg.is_empty() {
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("No configuration inputs").strong());
            ui.label(RichText::new("Expose a variable above, or tick Configurable in the Variables tab.").color(MUTED));
        });
        return;
    }

    st.cfg_cols.ensure(&CFG_SPECS);
    let name_w = cfg.iter().map(|(_, v)| widgets::text_width(ui, &format!("#{}", v.name))).fold(0.0, f32::max);
    st.cfg_cols.fit(&CFG_SPECS, 0, name_w);
    let choice_w = cfg
        .iter()
        .map(|(_, v)| match vl::var_kind(v) {
            VarKind::Choice(c) => widgets::text_width(ui, &vl::format_choices(&c)),
            _ => 0.0,
        })
        .fold(60.0, f32::max);
    st.cfg_cols.fit(&CFG_SPECS, 3, choice_w);
    let row_h = ui.spacing().interact_size.y + 6.0;

    egui::ScrollArea::both().id_salt("cfg_table_scroll").auto_shrink([false, true]).show(ui, |ui| {
        widgets::column_header(ui, Id::new("cfg_cols"), &CFG_SPECS, &mut st.cfg_cols);
        let w = st.cfg_cols.widths.clone();
        for (n, (i, v)) in cfg.iter().enumerate() {
            let kind = vl::var_kind(v);
            let bg = ui.painter().add(Shape::Noop);
            let resp = ui
                .push_id(("cfg_row", i), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        widgets::cell(ui, w[0], row_h, |ui| {
                            widgets::elided_label(ui, RichText::new(format!("#{}", v.name)).strong());
                        });
                        widgets::cell(ui, w[1], row_h, |ui| {
                            ui.label(kind.label());
                        });
                        widgets::cell(ui, w[2], row_h, |ui| {
                            widgets::elided_label(ui, vl::format_value(v.value_mm, &kind)).on_hover_text(format!("= {}", vl::base_expression(&v.expression)));
                        });
                        widgets::cell(ui, w[3], row_h, |ui| match &kind {
                            VarKind::Choice(c) => {
                                widgets::elided_label(ui, vl::format_choices(c));
                            }
                            VarKind::Boolean => {
                                ui.label(RichText::new("on / off").color(MUTED));
                            }
                            _ => {
                                ui.label(RichText::new("any value").color(MUTED));
                            }
                        });
                        widgets::cell(ui, w[4], row_h, |ui| {
                            let mut c = true;
                            if ui
                                .add_enabled(!read_only, egui::Checkbox::without_text(&mut c))
                                .on_hover_text("Untick to stop exposing this variable")
                                .changed()
                            {
                                let mut all = vars.to_vec();
                                all[*i].configurable = false;
                                actions.push(Action::Commit(all));
                            }
                        });
                    })
                    .response
                })
                .inner;
            let rect = egui::Rect::from_min_size(resp.rect.min, vec2(w.iter().sum(), resp.rect.height()));
            let fill = if n % 2 == 1 { ui.visuals().faint_bg_color } else { Color32::TRANSPARENT };
            ui.painter().set(bg, Shape::rect_filled(rect, 2.0, fill));
        }
    });
}


