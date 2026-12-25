#![forbid(unsafe_code)]

//! Small reusable egui widgets shared by the Variables panel and the configuration editors:
//!
//! * [`expr_field`]: single-line expression input. Shows the expression while focused and the
//!   evaluated value (+ unit) when idle, outlines invalid input in red with the reason as
//!   tooltip, and pops up a `#variable` completion list.
//! * [`Columns`] + [`column_header`] / [`cell`]: a lightweight table with user-resizable,
//!   content-fitted columns whose widths live in UI state.

use egui::text::{CCursor, CCursorRange};
use egui::{Align, Color32, CursorIcon, Id, Key, Layout, Modifiers, Rect, Response, RichText, Sense, Stroke, Ui, vec2};
use inventia_math::StudioVariable;

use crate::variables_logic::{self, format_number};

pub const ERROR_RED: Color32 = Color32::from_rgb(232, 86, 76);
pub const ACCENT: Color32 = Color32::from_rgb(86, 156, 214);
pub const MUTED: Color32 = Color32::from_rgb(140, 146, 156);

// ---------------------------------------------------------------------------------------------
// Expression field
// ---------------------------------------------------------------------------------------------

pub struct ExprFieldOut {
    pub response: Response,
    /// Enter pressed (field lost focus by Enter).
    pub enter: bool,
    /// Escape pressed (field lost focus by Escape).
    pub escape: bool,
    /// Tab pressed while focused: `Some(shift)`. Focus stays in the field; callers move it.
    pub tab: Option<bool>,
    /// Focus lost by clicking elsewhere (not Enter / Escape / the completion popup).
    pub clicked_away: bool,
    pub error: Option<String>,
    pub value: Option<f64>,
}

/// Options for [`expr_field`].
pub struct ExprFieldOpts<'a> {
    /// Variables available for `#` completion and evaluation.
    pub vars: &'a [StudioVariable],
    pub is_angle: bool,
    pub width: f32,
    /// Text shown while not focused (e.g. "12.5 mm"); `None` = always show the expression.
    pub idle_text: Option<String>,
    /// Overrides the built-in evaluation error (e.g. cycle detection done by the caller).
    /// `Some(None)` = caller validated, no error.
    pub error_override: Option<Option<String>>,
    pub hint: &'a str,
    pub enabled: bool,
}

impl<'a> ExprFieldOpts<'a> {
    pub fn new(vars: &'a [StudioVariable], is_angle: bool, width: f32) -> Self {
        Self { vars, is_angle, width, idle_text: None, error_override: None, hint: "", enabled: true }
    }
}

#[derive(Clone, Default)]
struct CompletionState {
    selected: usize,
    popup_rect: Option<Rect>,
}

/// `#partial` immediately before the cursor: (byte start of the `#`, partial text).
fn completion_prefix(text: &str, cursor_chars: usize) -> Option<(usize, String)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let cur = cursor_chars.min(chars.len());
    let mut i = cur;
    while i > 0 && (chars[i - 1].1.is_alphanumeric() || chars[i - 1].1 == '_') {
        i -= 1;
    }
    if i == 0 || chars[i - 1].1 != '#' {
        return None;
    }
    let hash_byte = chars[i - 1].0;
    let start_byte = chars.get(i).map(|c| c.0).unwrap_or(text.len());
    let end_byte = chars.get(cur).map(|c| c.0).unwrap_or(text.len());
    Some((hash_byte, text[start_byte..end_byte].to_string()))
}

/// Call right before showing the `TextEdit` with this `id`: when the field just got the focus
/// (click, Tab or `request_focus`), its whole text is selected, so typing replaces it. A
/// selection dragged with the mouse is left alone.
pub fn select_on_focus(ui: &Ui, id: Id, text: &str) {
    #[derive(Clone, Copy, Default)]
    struct Focus {
        last_pass: Option<u64>,
        pending: bool,
        /// Focused without a click and nothing typed yet: the first click selects again.
        untouched: bool,
    }
    let ctx = ui.ctx();
    if !ctx.memory(|m| m.has_focus(id)) {
        return;
    }
    let key = id.with("select_on_focus");
    let pass = ctx.cumulative_pass_nr();
    let mut st: Focus = ctx.data(|d| d.get_temp(key)).unwrap_or_default();
    if st.last_pass.is_none_or(|p| p + 1 < pass) {
        st.pending = true;
        st.untouched = !ui.input(|i| i.pointer.any_down());
    }
    st.last_pass = Some(pass);
    if st.untouched {
        let (pressed, typed) = ui.input(|i| (i.pointer.any_pressed(), i.events.iter().any(|e| matches!(e, egui::Event::Text(_) | egui::Event::Key { .. }))));
        st.pending |= pressed;
        st.untouched = !pressed && !typed;
    }
    if st.pending {
        let (down, dragged) = ui.input(|i| (i.pointer.any_down(), i.pointer.is_decidedly_dragging()));
        if dragged {
            st.pending = false;
        } else if !down {
            // Only now: while the button is down the field keeps moving its cursor to the pointer.
            st.pending = false;
            let mut edit = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
            let n = text.chars().count();
            edit.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(n))));
            edit.store(ctx, id);
        }
    }
    ctx.data_mut(|d| d.insert_temp(key, st));
}

/// Single-line text field for a value: typing after a click replaces what is there.
pub fn value_text_edit(ui: &mut Ui, id: Id, text: &mut String, width: f32) -> Response {
    select_on_focus(ui, id, text);
    ui.add(egui::TextEdit::singleline(text).id(id).desired_width(width))
}

/// Name field of a rename window: focused and selected when the window opens. `true` when Enter
/// was pressed in it.
pub fn rename_field(ui: &mut Ui, id: Id, name: &mut String) -> bool {
    let key = id.with("opened");
    let pass = ui.ctx().cumulative_pass_nr();
    // (last pass it was shown, it got the focus since the window opened)
    let (last, had) = ui.ctx().data(|d| d.get_temp::<(u64, bool)>(key)).unwrap_or((0, false));
    let had = had && last + 1 >= pass;
    // Asked until it sticks: a window's first pass is invisible and drops the focus again.
    if !had {
        ui.ctx().memory_mut(|m| m.request_focus(id));
    }
    let r = value_text_edit(ui, id, name, 240.0);
    let had = had || (ui.is_enabled() && ui.is_visible() && r.has_focus());
    ui.ctx().data_mut(|d| d.insert_temp(key, (pass, had)));
    r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

/// Expression input; see module docs. `id` must be stable across frames.
pub fn expr_field(ui: &mut Ui, id: Id, text: &mut String, opts: ExprFieldOpts<'_>) -> ExprFieldOut {
    let ctx = ui.ctx().clone();
    let ac_id = id.with("completion");
    let focused = ctx.memory(|m| m.has_focus(id));
    let mut ac: CompletionState = ctx.data(|d| d.get_temp(ac_id)).unwrap_or_default();

    // ------------------------------------------------ completion candidates
    let cursor_chars = egui::TextEdit::load_state(&ctx, id)
        .and_then(|s| s.cursor.char_range())
        .map(|r| r.primary.index)
        .unwrap_or_else(|| text.chars().count());
    let prefix = if focused { completion_prefix(text, cursor_chars) } else { None };
    let candidates: Vec<&StudioVariable> = match &prefix {
        Some((_, p)) => opts
            .vars
            .iter()
            .filter(|v| v.name.to_ascii_lowercase().starts_with(&p.to_ascii_lowercase()) && !v.name.eq_ignore_ascii_case(p))
            .take(8)
            .collect(),
        None => Vec::new(),
    };
    if ac.selected >= candidates.len() {
        ac.selected = 0;
    }
    let mut accept: Option<usize> = None;
    if focused && !candidates.is_empty() {
        ui.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                ac.selected = (ac.selected + 1) % candidates.len();
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                ac.selected = (ac.selected + candidates.len() - 1) % candidates.len();
            }
            if i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Tab) {
                accept = Some(ac.selected);
            }
        });
    }

    // Was the press that may steal focus inside last frame's popup?
    let press_in_popup = ac.popup_rect.is_some_and(|r| {
        ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| r.contains(p)))
    });

    // ------------------------------------------------ the text edit
    select_on_focus(ui, id, text);
    let show_idle = !focused && opts.idle_text.is_some();
    let mut idle_buf = opts.idle_text.clone().unwrap_or_default();
    let error = match &opts.error_override {
        Some(e) => e.clone(),
        None => variables_logic::eval_with_table(text, opts.vars, opts.is_angle).err(),
    };
    let value = if error.is_none() { variables_logic::eval_with_table(text, opts.vars, opts.is_angle).ok() } else { None };
    let te = egui::TextEdit::singleline(if show_idle { &mut idle_buf } else { text })
        .id(id)
        .desired_width(opts.width)
        .hint_text(opts.hint)
        .lock_focus(true);
    let output = ui.add_enabled_ui(opts.enabled, |ui| te.show(ui)).inner;
    let response = output.response;

    if let Some(k) = accept
        && let Some((hash, _)) = &prefix
        && let Some(v) = candidates.get(k)
    {
        // Replace "#partial" (up to the cursor) by "#name".
        let end_byte = text.char_indices().nth(cursor_chars).map(|c| c.0).unwrap_or(text.len());
        let inserted = format!("#{}", v.name);
        text.replace_range(*hash..end_byte, &inserted);
        let new_cursor = text[..*hash].chars().count() + inserted.chars().count();
        if let Some(mut st) = egui::TextEdit::load_state(&ctx, id) {
            st.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor))));
            st.store(&ctx, id);
        }
        response.request_focus();
    }

    let still_focused = response.has_focus();
    if still_focused {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false },
            )
        });
    }

    let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    let escape = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape));
    let tab = if still_focused && accept.is_none() && ui.input(|i| i.key_pressed(Key::Tab)) {
        Some(ui.input(|i| i.modifiers.shift))
    } else {
        None
    };
    let mut clicked_away = response.lost_focus() && !enter && !escape;
    if clicked_away && press_in_popup {
        // Clicking a completion entry: keep editing.
        clicked_away = false;
        response.request_focus();
    }

    // ------------------------------------------------ decoration
    if error.is_some()
        && !(show_idle && text.trim().is_empty())
    {
        ui.painter().rect_stroke(response.rect.expand(1.0), 3.0, Stroke::new(1.5_f32, ERROR_RED), egui::StrokeKind::Outside);
    }
    let response = match (&error, show_idle) {
        (Some(e), _) => response.on_hover_text(RichText::new(e).color(ERROR_RED)),
        (None, true) if !text.trim().is_empty() => response.on_hover_text(format!("= {}", text.trim())),
        _ => response,
    };

    // ------------------------------------------------ completion popup
    ac.popup_rect = None;
    let mut clicked: Option<usize> = None;
    if still_focused && accept.is_none() && !candidates.is_empty() {
        let area = egui::Area::new(id.with("completion_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(response.rect.left_bottom() + vec2(0.0, 2.0))
            .show(&ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(response.rect.width().max(160.0));
                    for (k, v) in candidates.iter().enumerate() {
                        let kind = variables_logic::var_kind(v);
                        let label = format!("#{}   {}", v.name, variables_logic::format_value(v.value_mm, &kind));
                        if ui.selectable_label(k == ac.selected, label).clicked() {
                            clicked = Some(k);
                        }
                    }
                    ui.label(RichText::new("Up/Down to choose, Enter or Tab to insert").small().color(MUTED));
                });
            });
        ac.popup_rect = Some(area.response.rect);
        if let Some(k) = clicked
            && let Some((hash, _)) = &prefix
            && let Some(v) = candidates.get(k)
        {
            let end_byte = text.char_indices().nth(cursor_chars).map(|c| c.0).unwrap_or(text.len());
            let inserted = format!("#{}", v.name);
            text.replace_range(*hash..end_byte, &inserted);
            let new_cursor = text[..*hash].chars().count() + inserted.chars().count();
            if let Some(mut st) = egui::TextEdit::load_state(&ctx, id) {
                st.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor))));
                st.store(&ctx, id);
            }
            response.request_focus();
        }
    }
    ctx.data_mut(|d| d.insert_temp(ac_id, ac));

    ExprFieldOut { response, enter, escape, tab, clicked_away, error, value }
}

/// Plain single-line text cell with the same key semantics as [`expr_field`] (Enter / Escape /
/// Tab / click-away) and an optional red error outline.
pub fn plain_field(ui: &mut Ui, id: Id, text: &mut String, width: f32, hint: &str, error: Option<&str>) -> ExprFieldOut {
    select_on_focus(ui, id, text);
    let output = egui::TextEdit::singleline(text).id(id).desired_width(width).hint_text(hint).lock_focus(true).show(ui);
    let response = output.response;
    let focused = response.has_focus();
    let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    let escape = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape));
    let tab = if focused && ui.input(|i| i.key_pressed(Key::Tab)) { Some(ui.input(|i| i.modifiers.shift)) } else { None };
    let clicked_away = response.lost_focus() && !enter && !escape;
    let response = match error {
        Some(e) => {
            ui.painter().rect_stroke(response.rect.expand(1.0), 3.0, Stroke::new(1.5_f32, ERROR_RED), egui::StrokeKind::Outside);
            response.on_hover_text(RichText::new(e).color(ERROR_RED))
        }
        None => response,
    };
    ExprFieldOut { response, enter, escape, tab, clicked_away, error: error.map(str::to_string), value: None }
}

/// Idle text for a value: "12.5 mm" / "30 deg".
pub fn idle_value_text(v: f64, is_angle: bool) -> String {
    format!("{} {}", format_number(v), if is_angle { "deg" } else { "mm" })
}

// ---------------------------------------------------------------------------------------------
// Resizable columns
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct ColumnSpec {
    pub title: &'static str,
    pub tooltip: &'static str,
    pub min: f32,
    /// Upper bound for automatic fitting (the user may drag wider).
    pub max_auto: f32,
    pub default: f32,
    pub resizable: bool,
}

impl ColumnSpec {
    pub const fn new(title: &'static str, min: f32, default: f32, max_auto: f32) -> Self {
        Self { title, tooltip: "", min, max_auto, default, resizable: true }
    }
    pub const fn fixed(title: &'static str, width: f32) -> Self {
        Self { title, tooltip: "", min: width, max_auto: width, default: width, resizable: false }
    }
    pub const fn tip(mut self, tooltip: &'static str) -> Self {
        self.tooltip = tooltip;
        self
    }
}

/// Column widths remembered in UI state. `user_sized` columns are no longer auto-fitted
/// (double-click the divider to auto-fit again).
#[derive(Clone, Debug, Default)]
pub struct Columns {
    pub widths: Vec<f32>,
    pub user_sized: Vec<bool>,
}

pub const MAX_USER_WIDTH: f32 = 900.0;

impl Columns {
    pub fn ensure(&mut self, specs: &[ColumnSpec]) {
        if self.widths.len() != specs.len() {
            self.widths = specs.iter().map(|s| s.default).collect();
            self.user_sized = vec![false; specs.len()];
        }
    }

    /// Fits column `i` to `content_w` (text width) unless the user resized it.
    pub fn fit(&mut self, specs: &[ColumnSpec], i: usize, content_w: f32) {
        if i < self.widths.len() && !self.user_sized[i] && specs[i].resizable {
            self.widths[i] = (content_w + 18.0).clamp(specs[i].min, specs[i].max_auto.max(specs[i].min));
        }
    }

    pub fn total(&self) -> f32 {
        self.widths.iter().sum()
    }
}

/// Width of `text` in the body font.
pub fn text_width(ui: &Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    ui.fonts(|f| f.layout_no_wrap(text.to_string(), font, Color32::WHITE).size().x)
}

/// Draws the header row with draggable dividers.
pub fn column_header(ui: &mut Ui, id: Id, specs: &[ColumnSpec], cols: &mut Columns) {
    cols.ensure(specs);
    let h = ui.spacing().interact_size.y + 2.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (i, spec) in specs.iter().enumerate() {
            let w = cols.widths[i];
            let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            let text_rect = rect.shrink2(vec2(6.0, 0.0));
            let galley = ui.painter().layout(
                spec.title.to_string(),
                egui::TextStyle::Body.resolve(ui.style()),
                ui.visuals().strong_text_color(),
                f32::INFINITY,
            );
            let clipped = ui.painter().with_clip_rect(text_rect.intersect(ui.clip_rect()));
            clipped.galley(egui::pos2(text_rect.left(), rect.center().y - galley.size().y / 2.0), galley.clone(), Color32::WHITE);
            let elided = galley.size().x > text_rect.width();
            if !spec.tooltip.is_empty() || elided {
                let tip = if spec.tooltip.is_empty() { spec.title.to_string() } else { format!("{}: {}", spec.title, spec.tooltip) };
                resp.on_hover_text(tip);
            }
            if spec.resizable {
                let handle = Rect::from_center_size(rect.right_center(), vec2(8.0, h));
                let hr = ui.interact(handle, id.with(("col_handle", i)), Sense::click_and_drag());
                let active = hr.hovered() || hr.dragged();
                if active {
                    ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                }
                let stroke = if active { Stroke::new(2.0_f32, ACCENT) } else { ui.visuals().widgets.noninteractive.bg_stroke };
                ui.painter().vline(rect.right() - 1.0, rect.y_range().shrink(3.0), stroke);
                if hr.dragged() {
                    cols.widths[i] = (cols.widths[i] + hr.drag_delta().x).clamp(spec.min, MAX_USER_WIDTH);
                    cols.user_sized[i] = true;
                }
                if hr.double_clicked() {
                    cols.user_sized[i] = false;
                }
                hr.on_hover_text("Drag to resize, double-click to fit content");
            }
        }
    });
    let r = ui.min_rect();
    ui.painter().hline(r.x_range(), ui.cursor().top(), ui.visuals().widgets.noninteractive.bg_stroke);
}

/// A fixed-size table cell (content clipped to the cell).
pub fn cell<R>(ui: &mut Ui, width: f32, height: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.allocate_ui_with_layout(vec2(width, height), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(vec2(width, height));
        ui.set_max_width(width);
        let clip = ui.max_rect().intersect(ui.clip_rect());
        ui.set_clip_rect(clip);
        ui.add_space(4.0);
        add(ui)
    })
    .inner
}

/// Label that never silently truncates: elided text shows the full text on hover.
pub fn elided_label(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    ui.add(egui::Label::new(text).truncate())
}

/// Painter for things drawn over the 3D viewport (handles, gizmo, markers): below every window,
/// menu and popup, and never outside the viewport.
pub fn viewport_painter(ctx: &egui::Context, viewport: Option<Rect>, name: &'static str) -> egui::Painter {
    ctx.layer_painter(egui::LayerId::new(egui::Order::Background, Id::new(name)))
        .with_clip_rect(viewport.unwrap_or_else(|| ctx.screen_rect()))
}

/// Smallest size a dialog window can be resized to.
pub const DIALOG_MIN_SIZE: egui::Vec2 = vec2(200.0, 60.0);

/// Every `egui::Window` (not tooltips, menus or modals) is movable and resizable down to
/// [`DIALOG_MIN_SIZE`]. A window that opens at a screen corner or the centre uses
/// [`WindowPlacement::open_at`], never `.anchor(..)`, which pins it there for good.
pub fn anchor_pos(ctx: &egui::Context, align: egui::Align2, offset: egui::Vec2) -> egui::Pos2 {
    align.pos_in_rect(&ctx.screen_rect()) + offset
}

/// egui's fonts, with the monospace one as a last resort for normal text too: it is the one that
/// has the arrows and dots (▼ ▲ ●) the buttons use.
pub fn set_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(list) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        list.push("Hack".into());
    }
    ctx.set_fonts(fonts);
}

/// Puts the cursor into field `id` when its window opens (the text gets selected, see
/// [`select_on_focus`]). A frame late, so the key that opened the window is not typed into it.
pub fn focus_when_opened(ctx: &egui::Context, id: Id) {
    let key = id.with("focus_when_opened");
    let frame = ctx.cumulative_pass_nr();
    // (first frame, last frame it was shown, done)
    let (first, last, done) = ctx.data(|d| d.get_temp::<(u64, u64, bool)>(key)).unwrap_or((frame, frame, false));
    let (first, mut done) = if last + 1 < frame { (frame, false) } else { (first, done) };
    if !done {
        if frame > first {
            ctx.memory_mut(|m| m.request_focus(id));
            done = true;
        }
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(key, (first, frame, done)));
}

/// Enter pressed while no field is being typed in: a tool window's "Create" / "Done". Ask before
/// drawing the window: the Enter that ends typing in a field only ends the typing.
pub fn enter_confirms(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused().is_none() && !m.any_popup_open()) && ctx.input(|i| i.key_pressed(Key::Enter))
}

/// The part of the window the 3D view gets this frame (set by `draw_ui`).
pub fn set_dialog_area(ctx: &egui::Context, area: Rect) {
    ctx.data_mut(|d| d.insert_temp(Id::new("dialog_area"), area));
}

/// Where a tool's window opens: the top left corner of the 3D view, beside the tree and below
/// the tools, so neither they nor the middle of the model are covered.
pub fn dialog_pos(ctx: &egui::Context) -> egui::Pos2 {
    let area = ctx.data(|d| d.get_temp::<Rect>(Id::new("dialog_area"))).unwrap_or_else(|| Rect::from_min_max(egui::pos2(255.0, 60.0), ctx.screen_rect().max));
    area.left_top() + vec2(10.0, 10.0)
}

pub trait WindowPlacement {
    /// Opens the window with its `align` point at the `align` point of the screen + `offset`
    /// (where `.anchor(align, offset)` would pin it), then lets it be dragged and resized from
    /// there. `id` is the window's id (`.id(..)`, else `Id::new(title)`).
    fn open_at(self, ctx: &egui::Context, id: Id, align: egui::Align2, offset: egui::Vec2) -> Self;

    /// `Window::show` for dialogs: the content is followed by [`fill_resized`], so a size the
    /// user drags the window to sticks (egui otherwise snaps a window back to its content).
    /// A resize drag stops at the smallest size the content allows ([`ResizeLimit`]).
    #[track_caller]
    fn show_dialog<R>(self, ctx: &egui::Context, add: impl FnOnce(&mut Ui) -> R) -> Option<egui::InnerResponse<Option<R>>>;
}

/// A window-edge drag in progress. egui moves the dragged edge to the pointer even when the
/// content cannot get that small: the left / top edge then pushes the window along, the right /
/// bottom one lays the content out narrower than the window. Once an axis reaches the content's
/// size, that axis is held there until the pointer comes back.
#[derive(Clone, Copy, Debug, Default)]
struct ResizeLimit {
    /// The dragged edge per axis: -1 = left / top, 1 = right / bottom, 0 = not dragged.
    side: [i8; 2],
    /// The opposite edge, which stays where it was when the drag started.
    fixed: [f32; 2],
    /// Smallest window size reached, once the drag went past it.
    min: [Option<f32>; 2],
}

impl ResizeLimit {
    /// Window size the pointer asks for along `axis`.
    fn wanted(&self, axis: usize, pointer: egui::Pos2) -> f32 {
        (pointer[axis] - self.fixed[axis]) * f32::from(self.side[axis])
    }

    /// Axes held at their minimum for this pointer position.
    fn held(&self, pointer: egui::Pos2) -> [Option<f32>; 2] {
        [0, 1].map(|a| self.min[a].filter(|&m| self.side[a] != 0 && self.wanted(a, pointer) < m))
    }
}

/// Which edges of the window on `layer` are being dragged (`ResizeLimit::side`), from the ids of
/// egui's resize handles (`containers/window.rs`, `resize_interaction`).
fn dragged_window_edges(ctx: &egui::Context, layer: egui::LayerId) -> Option<[i8; 2]> {
    let edge = Id::new(layer).with("edge_drag");
    let dragged = ctx.dragged_id()?;
    [
        ("right", [1, 0]),
        ("left", [-1, 0]),
        ("bottom", [0, 1]),
        ("top", [0, -1]),
        ("right_bottom", [1, 1]),
        ("right_top", [1, -1]),
        ("left_bottom", [-1, 1]),
        ("left_top", [-1, -1]),
    ]
    .into_iter()
    .find(|(h, _)| edge.with(h) == dragged)
    .map(|(_, side)| side)
}

impl WindowPlacement for egui::Window<'_> {
    fn open_at(self, ctx: &egui::Context, id: Id, align: egui::Align2, offset: egui::Vec2) -> Self {
        match egui::AreaState::load(ctx, id) {
            // First frame (egui's sizing pass): placed by `align`.
            None => self.pivot(align).default_pos(anchor_pos(ctx, align, offset)),
            // Then pinned by its top-left corner (the default pivot), where it is now: egui
            // keeps the pivot point fixed while resizing, so a centre pivot would grow both ways.
            Some(st) if st.pivot != egui::Align2::LEFT_TOP => self.current_pos(st.left_top_pos()),
            Some(_) => self,
        }
    }

    #[track_caller]
    fn show_dialog<R>(self, ctx: &egui::Context, add: impl FnOnce(&mut Ui) -> R) -> Option<egui::InnerResponse<Option<R>>> {
        // An `egui::Window` does not tell its id before it is shown; each dialog has one call site.
        let at = std::panic::Location::caller();
        let key = Id::new(("dialog_resize_limit", at.file(), at.line(), at.column()));
        let pointer = ctx.input(|i| i.pointer.interact_pos());
        let mut window = self;
        let mut held = [None; 2];
        if let Some((layer, limit)) = ctx.data(|d| d.get_temp::<(egui::LayerId, ResizeLimit)>(key))
            && let Some(p) = pointer
            && dragged_window_edges(ctx, layer).is_some()
        {
            held = limit.held(p);
            if held.iter().any(Option::is_some) {
                window = window.resizable([held[0].is_none(), held[1].is_none()]);
                if let Some(st) = egui::AreaState::load(ctx, layer.id) {
                    let mut pos = st.left_top_pos();
                    for a in 0..2 {
                        if let Some(m) = held[a]
                            && limit.side[a] < 0
                        {
                            pos[a] = limit.fixed[a] - m;
                        }
                    }
                    window = window.current_pos(pos);
                }
            }
        }
        // egui pushes a window into view when the screen gets small (minimized, a hidden browser
        // tab) and leaves it in the corner afterwards: put it back when the size changes again.
        let home_key = Id::new(("dialog_home", at.file(), at.line(), at.column()));
        let screen = ctx.screen_rect().size();
        let home = ctx.data(|d| d.get_temp::<(egui::Pos2, egui::Vec2, egui::Pos2)>(home_key));
        // One that was not dragged away from its usual place also follows that place (the tree
        // beside it can get wider).
        let usual = dialog_pos(ctx);
        let home = home.map(|(pos, seen, was)| (if pos.distance(was) < 2.0 { usual } else { pos }, seen, was));
        if let Some((pos, seen, was)) = home
            && (seen != screen || was != usual)
        {
            window = window.current_pos(pos);
        }
        let shown = window.show(ctx, |ui| {
            let r = add(ui);
            fill_resized(ui);
            r
        })?;
        let (layer, rect) = (shown.response.layer_id, shown.response.rect);
        let pos = home.map(|h| h.0).filter(|_| !ctx.input(|i| i.pointer.any_down())).unwrap_or(rect.min);
        ctx.data_mut(|d| d.insert_temp(home_key, (pos, screen, usual)));
        match (dragged_window_edges(ctx, layer), pointer) {
            (Some(side), Some(p)) => {
                let previous = ctx.data(|d| d.get_temp::<(egui::LayerId, ResizeLimit)>(key)).map(|(_, l)| l).filter(|l| l.side == side);
                let mut limit = previous.unwrap_or_else(|| {
                    let fixed = [0, 1].map(|a| if side[a] < 0 { rect.max[a] } else { rect.min[a] });
                    ResizeLimit { side, fixed, min: [None; 2] }
                });
                let mut passed = false;
                for a in (0..2).filter(|&a| side[a] != 0) {
                    if held[a].is_some() {
                        limit.min[a] = Some(rect.size()[a]);
                    } else if previous.is_some() && rect.size()[a] > limit.wanted(a, p) + 2.0 {
                        limit.min[a] = Some(rect.size()[a]);
                        passed = true;
                    }
                }
                ctx.data_mut(|d| d.insert_temp(key, (layer, limit)));
                if passed {
                    ctx.request_discard("window reached its smallest size");
                }
            }
            _ => ctx.data_mut(|d| d.remove::<(egui::LayerId, ResizeLimit)>(key)),
        }
        Some(shown)
    }
}

/// Last thing in a window's content: once the user has dragged one of the window's resize
/// handles, the content claims the rest of the window, so the dragged size sticks. Until then
/// the window keeps its content size (as before the resize was allowed).
pub fn fill_resized(ui: &mut Ui) {
    let layer = ui.layer_id();
    let dragging = dragged_window_edges(ui.ctx(), layer).is_some();
    let key = layer.id.with("inventia_user_resized");
    if dragging {
        ui.ctx().data_mut(|d| d.insert_temp(key, true));
    }
    if dragging || ui.ctx().data(|d| d.get_temp::<bool>(key)).unwrap_or(false) {
        // Claims what is left of the size the user picked; nothing (not even item spacing)
        // when the content already fills it.
        let rest = ui.available_rect_before_wrap();
        if rest.height() > 0.5 {
            ui.allocate_space(vec2(rest.width().max(0.0), rest.height()));
        } else if rest.right() > ui.min_rect().right() + 0.5 {
            ui.set_min_width(rest.right() - ui.min_rect().left());
        }
    }
}

/// Name of a row in a tree: cut off with "..." where the panel ends (all of it on hover), so that
/// long names never set how wide the panel is. `reserve` = room for buttons behind it.
pub fn row_label(ui: &mut egui::Ui, selected: bool, text: impl Into<egui::RichText>, reserve: f32) -> egui::Response {
    let text: egui::RichText = text.into();
    let full = text.text().to_string();
    let pad = ui.spacing().button_padding;
    let width = (ui.available_width() - reserve - 2.0 * pad.x).max(20.0);
    let galley = egui::WidgetText::from(text).into_galley(ui, Some(egui::TextWrapMode::Truncate), width, egui::TextStyle::Button);
    let mut size = galley.size() + 2.0 * pad;
    size.y = size.y.max(ui.spacing().interact_size.y);
    let (rect, response) = ui.allocate_at_least(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, &full));
    let elided = galley.elided;
    if ui.is_rect_visible(rect) {
        let look = ui.style().interact_selectable(&response, selected);
        if selected || response.hovered() || response.highlighted() || response.has_focus() {
            ui.painter().rect(rect.expand(look.expansion), look.corner_radius, look.weak_bg_fill, look.bg_stroke, egui::StrokeKind::Inside);
        }
        let at = ui.layout().align_size_within_rect(galley.size(), rect.shrink2(pad)).min;
        ui.painter().galley(at, galley, look.text_color());
    }
    if elided { response.on_hover_text(full) } else { response }
}

/// Draws into what is left of a side panel; what is wider is cut off instead of widening the panel.
pub fn keep_width(ui: &mut egui::Ui, draw: impl FnOnce(&mut egui::Ui)) {
    let rect = ui.available_rect_before_wrap();
    let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    inside.set_clip_rect(rect.expand2(egui::vec2(4.0, 0.0)).intersect(ui.clip_rect()));
    draw(&mut inside);
    ui.advance_cursor_after_rect(rect);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_fit_respects_user_size() {
        let specs = [ColumnSpec::new("Name", 80.0, 120.0, 260.0), ColumnSpec::fixed("x", 20.0)];
        let mut c = Columns::default();
        c.ensure(&specs);
        c.fit(&specs, 0, 400.0);
        assert_eq!(c.widths[0], 260.0);
        c.fit(&specs, 0, 10.0);
        assert_eq!(c.widths[0], 80.0);
        c.user_sized[0] = true;
        c.fit(&specs, 0, 200.0);
        assert_eq!(c.widths[0], 80.0);
        c.fit(&specs, 1, 200.0);
        assert_eq!(c.widths[1], 20.0);
    }

    // --- Every egui::Window is movable and resizable ---

    /// Drags the title bar of window `id` by `by`, then its bottom-right corner by `grow`;
    /// the window moves by `by` and its size changes by `grow`.
    fn assert_movable_and_resizable(h: &mut crate::test_ui::UiHarness, id: egui::Id, by: egui::Vec2, grow: egui::Vec2, mut draw: impl FnMut(&egui::Context), what: &str) {
        let rect = |h: &crate::test_ui::UiHarness| h.ctx().memory(|m| m.area_rect(id)).unwrap_or_else(|| panic!("{what}: window not shown"));
        let r0 = rect(h);
        let title = egui::pos2(r0.left() + 40.0, r0.top() + 10.0);
        h.drag(title, title + by, &mut draw);
        let r1 = rect(h);
        assert!((r1.min - (r0.min + by)).length() < 1.5, "{what}: dragged {r0:?} by {by:?} -> {r1:?}");
        let corner = r1.right_bottom() - egui::vec2(1.0, 1.0);
        h.drag(corner, corner + grow, &mut draw);
        let r2 = rect(h);
        assert!((r2.size() - (r1.size() + grow)).length() < 3.0, "{what}: resized {r1:?} by {grow:?} -> {r2:?}");
        assert!((r2.min - r1.min).length() < 1.5, "{what}: a resize keeps the top-left corner");
    }

    #[test]
    fn settings_opens_centred_and_moves_and_resizes() {
        let mut launcher = crate::launcher::LauncherState::load();
        launcher.settings_open = true;
        let mut h = crate::test_ui::UiHarness::with_size(1600.0, 1400.0);
        let mut draw = |ctx: &egui::Context| {
            launcher.draw_settings_modal(ctx);
        };
        h.settle(&mut draw);
        let id = egui::Id::new("Settings — INVENTIA");
        let r = h.ctx().memory(|m| m.area_rect(id)).expect("settings shown");
        assert!((r.center() - egui::pos2(800.0, 700.0)).length() < 2.0, "opens centred: {r:?}");
        assert_movable_and_resizable(&mut h, id, vec2(-300.0, -200.0), vec2(80.0, -100.0), &mut draw, "Settings");
    }

    #[test]
    fn studio_dialogs_move_and_resize() {
        use crate::ui_state::ClientUiState;
        let cases: Vec<(&str, egui::Id, fn(&mut ClientUiState))> = vec![
            ("Variables", egui::Id::new("variables_panel_window"), |ui| ui.show_variables_panel = true),
            ("Plane dialog", egui::Id::new("New Construction Plane"), |ui| ui.open_plane_dialog()),
            ("Rename Feature", egui::Id::new("Rename Feature"), |ui| ui.rename_feature_dialog = Some((3, "Extrude 1".into()))),
            ("Rename Tab", egui::Id::new("Rename Tab"), |ui| ui.rename_tab_dialog = Some((1, "Part Studio 1".into()))),
        ];
        for (what, id, open) in cases {
            let mut launcher = crate::launcher::LauncherState::load();
            launcher.in_launcher = false;
            let mut telemetry = crate::profiler_window::ProfilerTelemetry::new();
            let rpc = crate::rpc_client::RpcClientHandle::detached_for_test();
            let mut ui = ClientUiState::new("127.0.0.1:9099");
            let mut cam = inventia_render::OrbitCamera::default();
            open(&mut ui);
            let mut h = crate::test_ui::UiHarness::with_size(1600.0, 1000.0);
            let mut draw = |ctx: &egui::Context| crate::ui_panels::draw_ui(ctx, &mut ui, &mut cam, &rpc, &mut launcher, &mut telemetry);
            h.settle(&mut draw);
            assert_movable_and_resizable(&mut h, id, vec2(60.0, 40.0), vec2(50.0, 30.0), &mut draw, what);
        }
    }

    /// Drags an edge of a window past the content's minimum, checking every frame: the opposite
    /// edge stays put, separators span the window, and the edge follows the pointer again when
    /// it comes back.
    #[test]
    fn a_window_at_its_minimum_width_neither_moves_nor_shortens_its_separators() {
        let id = egui::Id::new("limit_window");
        for from_left in [true, false] {
            let line = std::cell::Cell::new(0.0_f32);
            let mut draw = |ctx: &egui::Context| {
                egui::Window::new("Limit").id(id).default_pos([400.0, 200.0]).default_width(500.0).resizable(true).min_size(DIALOG_MIN_SIZE).show_dialog(ctx, |ui| {
                    ui.allocate_space(vec2(300.0, 40.0));
                    line.set(ui.separator().rect.width());
                    ui.allocate_space(vec2(300.0, 40.0));
                });
            };
            let mut h = crate::test_ui::UiHarness::new();
            h.settle(&mut draw);
            let rect = |h: &crate::test_ui::UiHarness| h.ctx().memory(|m| m.area_rect(id)).unwrap();
            // Widen first, so there is room to shrink.
            let r = rect(&h);
            h.drag(egui::pos2(r.right() - 0.5, r.center().y), egui::pos2(r.left() + 600.0, r.center().y), &mut draw);
            let r0 = rect(&h);
            assert!((r0.width() - 600.0).abs() < 3.0, "widened: {r0:?}");
            let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            let y = r0.center().y;
            let (grab, dir) = if from_left { (r0.left() + 0.5, 1.0) } else { (r0.right() - 0.5, -1.0) };
            h.frame(vec![egui::Event::PointerMoved(egui::pos2(grab, y))], &mut draw);
            h.frame(vec![button(egui::pos2(grab, y), true)], &mut draw);
            for step in [100.0, 200.0, 280.0, 350.0, 420.0, 500.0, 560.0, 400.0, 150.0] {
                let p = egui::pos2(grab + dir * step, y);
                h.frame(vec![egui::Event::PointerMoved(p)], &mut draw);
                let r = rect(&h);
                let (fixed, was) = if from_left { (r.right(), r0.right()) } else { (r.left(), r0.left()) };
                assert!((fixed - was).abs() < 1.5, "left {from_left}, {step}: the other edge moved {was} -> {fixed}");
                let margin = r.width() - line.get();
                assert!((0.0..30.0).contains(&margin), "left {from_left}, {step}: separator {} in a window {} wide", line.get(), r.width());
                if step <= 200.0 {
                    assert!((r.width() - (r0.width() - step)).abs() < 3.0, "left {from_left}, {step}: follows the pointer, {}", r.width());
                }
            }
        }
    }

    #[test]
    fn viewport_overlays_paint_below_windows_and_inside_the_viewport() {
        let h = crate::test_ui::UiHarness::new();
        let view = Rect::from_min_max(egui::pos2(200.0, 80.0), egui::pos2(900.0, 700.0));
        let p = viewport_painter(h.ctx(), Some(view), "test_overlay");
        assert_eq!(p.layer_id().order, egui::Order::Background);
        assert_eq!(p.clip_rect(), view);
    }

    /// Guard over the sources: no egui::Window is pinned (`.anchor`, `.fixed_pos`,
    /// `.movable(false)`) or made non-resizable, each sets a minimum size and is shown with
    /// `show_dialog` (so a user resize sticks).
    #[test]
    fn the_symbols_on_buttons_have_glyphs() {
        let h = crate::test_ui::UiHarness::new();
        let mut h = h;
        h.settle(|ctx| {
            for c in "▼▲●±Ø°×".chars() {
                assert!(ctx.fonts(|f| f.has_glyph(&egui::FontId::proportional(14.0), c)), "no glyph for {c}");
            }
        });
    }

    #[test]
    fn no_window_is_pinned_or_fixed_size() {
        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    rs_files(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let mut checked = 0;
        for f in files.into_iter().filter(|f| !f.ends_with("widgets.rs")) {
            let src = std::fs::read_to_string(&f).unwrap();
            for (at, _) in src.match_indices("egui::Window::new(").chain(src.match_indices(" Window::new(\"")) {
                let end = src[at..].find(".show").unwrap();
                let chain = &src[at..at + end];
                assert!(src[at + end..].starts_with(".show_dialog("), "{}: window not shown with show_dialog: {chain}", f.display());
                for bad in [".anchor(", ".fixed_pos(", ".fixed_size(", ".movable(false)", ".resizable(false)"] {
                    assert!(!chain.contains(bad), "{}: window pinned / fixed ({bad}): {chain}", f.display());
                }
                assert!(chain.contains("min_size(") || chain.contains("min_width("), "{}: no minimum size: {chain}", f.display());
                checked += 1;
            }
        }
        assert!(checked >= 40, "found {checked} windows");
    }

    fn typed(text: &str) -> Vec<egui::Event> {
        vec![egui::Event::Text(text.into())]
    }

    /// Click a value and type: the old value is replaced; later clicks only move the cursor.
    #[test]
    fn typing_after_a_click_replaces_the_value() {
        let mut h = crate::test_ui::UiHarness::new();
        let mut text = "44".to_string();
        fn draw(ctx: &egui::Context, text: &mut String) {
            egui::CentralPanel::default().show(ctx, |ui| value_text_edit(ui, Id::new("v"), text, 80.0));
        }
        h.settle(|ctx| draw(ctx, &mut text));
        h.click_exact_text("44", |ctx| draw(ctx, &mut text));
        h.frame(typed("40"), |ctx| draw(ctx, &mut text));
        assert_eq!(text, "40");
        h.frame(typed("5"), |ctx| draw(ctx, &mut text));
        assert_eq!(text, "405", "selected once, not on every key");
    }

    /// The same when the program gives the focus (dimension popup, rename window).
    #[test]
    fn a_rename_window_starts_selected_and_enter_confirms() {
        let mut h = crate::test_ui::UiHarness::new();
        let (mut name, mut done) = ("Extrude 1".to_string(), false);
        fn draw(ctx: &egui::Context, name: &mut String, done: &mut bool) {
            egui::Window::new("t").show(ctx, |ui| *done |= rename_field(ui, Id::new("n"), name));
        }
        h.settle(|ctx| draw(ctx, &mut name, &mut done));
        h.frame(typed("Base"), |ctx| draw(ctx, &mut name, &mut done));
        assert_eq!(name, "Base");
        assert!(!done);
        h.press_key(Key::Enter, |ctx| draw(ctx, &mut name, &mut done));
        assert!(done);
    }

}
