#![forbid(unsafe_code)]
//! The tool row under the top bar: one table of tools per kind of work (sketch, part studio,
//! assembly), used by the row itself and by the tool search. The row is always one line:
//! tools that do not fit are under "More", grouped by their headings, so nothing jumps when the
//! window or the tool set changes.

use egui::{Align, Color32, Layout, RichText, Sense, TextStyle};
use inventia_math::{AssemblyMateKind, DatumPlane};
use inventia_render::OrbitCamera;

use crate::collab::state::ToastKind;
use crate::rpc_client::RpcClientHandle;
use crate::sketch_session::{ActiveSketchSession, SketchTool};
use crate::modelling_dialog::Kind;
use crate::ui_state::{AssemblyPatternDialogState, ClientUiState, SweepDialogState};

/// Green of the one button that completes the current work ("Finish sketch").
const DONE: Color32 = Color32::from_rgb(39, 134, 78);

pub type ToolAction = fn(&mut ClientUiState, &mut OrbitCamera, &RpcClientHandle);

pub struct Tool {
    pub group: &'static str,
    pub label: &'static str,
    /// Keyboard shortcut as shown to the user ("" = none).
    pub key: &'static str,
    /// What it does and what to click next, in plain words.
    pub tip: &'static str,
    /// Also works in a read-only document.
    pub view_only: bool,
    pub on: fn(&ClientUiState) -> bool,
    pub act: ToolAction,
}

const fn tool(group: &'static str, label: &'static str, key: &'static str, tip: &'static str, act: ToolAction) -> Tool {
    Tool { group, label, key, tip, view_only: false, on: |_| false, act }
}

const fn toggle(mut t: Tool, on: fn(&ClientUiState) -> bool) -> Tool {
    t.on = on;
    t
}

const fn for_viewers(mut t: Tool) -> Tool {
    t.view_only = true;
    t
}

fn pick(s: &mut ClientUiState, tool: SketchTool) {
    if let Some(sk) = &mut s.active_sketch {
        sk.set_tool(tool);
    }
}

fn is(s: &ClientUiState, tool: SketchTool) -> bool {
    s.active_sketch.as_ref().is_some_and(|sk| sk.tool == tool)
}

/// Applies a constraint to the selection (or waits for the next clicks) and says what happened.
fn constrain(s: &mut ClientUiState, name: &str, apply: impl FnOnce(&mut ActiveSketchSession) -> Result<String, String>) {
    let Some(sk) = &mut s.active_sketch else { return };
    match apply(sk) {
        Ok(msg) => s.status_banner = msg,
        Err(e) => {
            s.status_banner = format!("{name}: {e}");
            s.cloud.toast(ToastKind::Error, format!("{name}: {e}"));
        }
    }
    s.geometry_dirty = true;
    s.overlay_dirty = true;
}

macro_rules! draw_tool {
    ($group:expr, $label:expr, $key:expr, $tool:ident, $tip:expr) => {
        toggle(tool($group, $label, $key, $tip, |s, _, _| pick(s, SketchTool::$tool)), |s| is(s, SketchTool::$tool))
    };
}

const SKETCH: &[Tool] = &[
    draw_tool!("Draw", "Select", "Esc", Select, "Select and drag points, lines and dimensions"),
    draw_tool!("Draw", "Line", "L", Line, "Click point after point; click the first point to close the shape"),
    draw_tool!("Draw", "Rectangle", "R", Rectangle, "Click one corner, then the opposite corner"),
    draw_tool!("Draw", "Circle", "C", Circle, "Click the center, then a point on the circle"),
    draw_tool!("Draw", "Arc", "A", Arc, "Click the start, the end, then a point on the arc"),
    draw_tool!("Size", "Dimension", "D", SmartDimension, "Click a line, circle or two points, then where the number goes; double-click a number to change it"),
    draw_tool!("Change", "Trim", "", Trim, "Click the piece of a line or curve to remove"),
    draw_tool!("Change", "Offset", "O", Offset, "Copy lines at a fixed distance: select them, then type the distance"),
    tool("Change", "Mirror", "M", "Select the shapes and the mirror line", |s, _, _| {
        constrain(s, "Mirror", |sk| sk.apply_mirror().map(str::to_string).map_err(str::to_string));
    }),
    draw_tool!("Change", "Use edges", "U", UseProject, "Click edges of the part to copy them into the sketch"),
    toggle(
        tool("Change", "Construction", "Q", "Dashed helper lines: they guide the sketch but make no solid", |s, _, _| {
            if let Some(sk) = &mut s.active_sketch {
                sk.toggle_construction_key();
                s.sketch_construction_mode = sk.construction_mode;
            }
            s.geometry_dirty = true;
            s.overlay_dirty = true;
        }),
        |s| s.active_sketch.as_ref().is_some_and(|sk| sk.construction_mode),
    ),
    draw_tool!("More shapes", "Spline", "B", Spline, "A smooth curve through the points you click; click the last point again to end it, the first one to close it"),
    draw_tool!("More shapes", "Slot", "", Slot, "Click both ends of the slot, then its width"),
    draw_tool!("More shapes", "Polygon", "", Polygon, "Click the center, then a corner"),
    draw_tool!("More shapes", "Center arc", "A A", CenterPointArc, "Click the center, the start, then the end"),
    draw_tool!("More shapes", "Tangent arc", "A A A", TangentArc, "Continues a line or arc smoothly: click its end, then where the arc ends"),
    draw_tool!("More shapes", "Point", "P", Point, "Click where the point goes"),
    draw_tool!("Repeat", "Linear pattern", "", LinearPattern, "Repeat the selected shapes in a row"),
    draw_tool!("Repeat", "Circular pattern", "", CircularPattern, "Repeat the selected shapes around a point"),
    tool("Constraints", "Coincident", "I", "Put a point on another point or line", |s, _, _| constrain(s, "Coincident", ActiveSketchSession::apply_coincident)),
    tool("Constraints", "Horizontal", "H", "Make a line (or two points) horizontal", |s, _, _| constrain(s, "Horizontal", ActiveSketchSession::apply_horizontal)),
    tool("Constraints", "Vertical", "V", "Make a line (or two points) vertical", |s, _, _| constrain(s, "Vertical", ActiveSketchSession::apply_vertical)),
    tool("Constraints", "Parallel", "", "Keep two lines parallel", |s, _, _| constrain(s, "Parallel", ActiveSketchSession::apply_parallel_cmd)),
    tool("Constraints", "Equal", "E", "Same length or same radius", |s, _, _| constrain(s, "Equal", ActiveSketchSession::apply_equal)),
    tool("Constraints", "Tangent", "T", "Let a line and a curve meet smoothly", |s, _, _| constrain(s, "Tangent", ActiveSketchSession::apply_tangent)),
    tool("Constraints", "Concentric", "", "Same center for two circles or arcs", |s, _, _| constrain(s, "Concentric", ActiveSketchSession::apply_concentric)),
    tool("Constraints", "Midpoint", "", "Put a point in the middle of a line", |s, _, _| constrain(s, "Midpoint", ActiveSketchSession::apply_midpoint_cmd)),
    tool("Constraints", "Symmetric", "S", "Two points or shapes mirrored about a line", |s, _, _| constrain(s, "Symmetric", ActiveSketchSession::apply_symmetric_cmd)),
    tool("Constraints", "Fix", "Shift+F", "Lock the selection where it is", |s, _, _| constrain(s, "Fix", ActiveSketchSession::apply_fix)),
];

const MEASURE: Tool = toggle(
    for_viewers(tool("Inspect", "Measure", "", "Distance and angle between what you click", |s, _, _| s.measure_open = !s.measure_open)),
    |s| s.measure_open,
);
const SECTION: Tool = toggle(
    for_viewers(tool("Inspect", "Section", "", "Cut the view open to look inside; the part itself does not change", |s, cam, _| s.toggle_section_tool(cam))),
    |s| s.section_view.enabled || s.section_dialog_open,
);

const PART: &[Tool] = &[
    tool("Create", "Sketch", "S", "Draw a flat shape on a plane or a flat face: the start of every part", |s, cam, _| s.start_new_sketch_on_selection(cam)),
    tool("Create", "Extrude", "E", "Give a sketch thickness, or cut a hole with it", |s, _, rpc| s.open_extrude_dialog(rpc)),
    tool("Create", "Revolve", "", "Turn a sketch around an axis: shafts, pulleys, cups", |s, _, rpc| s.open_revolve_dialog(rpc)),
    tool("Create", "Sweep", "", "Pull a sketch along a path: pipes, handles", |s, _, _| s.editing_sweep = Some(SweepDialogState::default())),
    tool("Create", "Loft", "", "A shape that changes from one outline to the next", |s, _, rpc| s.open_modelling_dialog(Kind::Loft, rpc)),
    tool("Shape", "Hole", "", "Drilled holes: plain, counterbored, countersunk or for a thread", |s, _, rpc| s.open_modelling_dialog(Kind::Hole, rpc)),
    tool("Shape", "Fillet", "", "Round edges", |s, _, _| s.open_fillet_dialog()),
    tool("Shape", "Chamfer", "", "Bevel edges", |s, _, _| s.open_chamfer_dialog()),
    tool("Shape", "Shell", "", "Hollow a part out, with walls of one thickness", |s, _, rpc| s.open_modelling_dialog(Kind::Shell, rpc)),
    tool("Shape", "Linear pattern", "", "Repeat parts, holes or ribs in a row or a grid", |s, _, rpc| s.open_modelling_dialog(Kind::LinearPattern, rpc)),
    tool("Shape", "Circular pattern", "", "Repeat parts, holes or ribs around an axis", |s, _, rpc| s.open_modelling_dialog(Kind::CircularPattern, rpc)),
    tool("Shape", "Move part", "", "Shift and turn whole parts", |s, _, rpc| s.open_modelling_dialog(Kind::MovePart, rpc)),
    tool("Shape", "Copy part", "", "Put a copy of a part somewhere else in this tab", |s, _, rpc| s.open_modelling_dialog(Kind::CopyPart, rpc)),
    tool("Shape", "Delete part", "", "Take a part away that later steps do not need", |s, _, rpc| s.open_modelling_dialog(Kind::DeletePart, rpc)),
    tool("Shape", "Mirror", "", "Mirror bodies across a plane", |s, _, _| s.open_mirror_dialog()),
    tool("Shape", "Boolean", "", "Join, subtract or intersect bodies", |s, _, _| s.open_boolean_dialog()),
    MEASURE,
    SECTION,
    tool("Reference", "Plane", "P", "A new plane to sketch on: offset, at an angle, through points", |s, _, _| s.open_plane_dialog()),
    tool("Reference", "Mate reference", "", "A named spot on the part where other parts attach in an assembly", |s, _, _| s.creating_mate_reference_part_studio = true),
    tool("Reference", "Derived part", "", "Use a part from another tab or document here", |s, _, _| s.open_derived_dialog()),
    tool("Sheet metal", "Sheet", "", "A flat plate from a sketch: the start of a folded part", |s, _, rpc| s.open_modelling_dialog(Kind::SheetBase, rpc)),
    tool("Sheet metal", "Contour flange", "", "A folded strip that follows sketch lines; corners become bends", |s, _, rpc| s.open_modelling_dialog(Kind::Contour, rpc)),
    tool("Sheet metal", "Flange", "", "Fold a wall up from an edge of a plate", |s, _, rpc| s.open_modelling_dialog(Kind::Flange, rpc)),
    tool("Sheet metal", "Flat pattern", "", "The unfolded part, for laser cutting", |s, _, rpc| s.open_modelling_dialog(Kind::FlatPattern, rpc)),
    tool("Frames", "Frame", "", "Tubes, angles and beams along sketch lines, with trimmed corners", |s, _, rpc| s.open_modelling_dialog(Kind::Frame, rpc)),
    toggle(
        for_viewers(tool("Frames", "Cut list", "", "How many pieces of which profile and length to saw", |s, _, _| s.cut_list_open = !s.cut_list_open)),
        |s| s.cut_list_open,
    ),
    tool("Surfaces", "Surface extrude", "", "Pull lines or edges into a wall without thickness", |s, _, rpc| s.open_modelling_dialog(Kind::SurfaceExtrude, rpc)),
    tool("Surfaces", "Surface revolve", "", "Turn lines around an axis into a surface", |s, _, rpc| s.open_modelling_dialog(Kind::SurfaceRevolve, rpc)),
    tool("Surfaces", "Surface sweep", "", "Pull lines along a path into a surface", |s, _, rpc| s.open_modelling_dialog(Kind::SurfaceSweep, rpc)),
    tool("Surfaces", "Fill", "", "A patch over a closed loop of lines or edges", |s, _, rpc| s.open_modelling_dialog(Kind::Fill, rpc)),
    tool("Surfaces", "Surface offset", "", "Copy faces of a part, in place or at a distance", |s, _, rpc| s.open_modelling_dialog(Kind::Offset, rpc)),
    tool("Surfaces", "Split", "", "Cut parts or surfaces with a plane or another surface", |s, _, rpc| s.open_modelling_dialog(Kind::Split, rpc)),
    tool("Surfaces", "Thicken", "", "Give a surface a thickness: it becomes a solid", |s, _, rpc| s.open_modelling_dialog(Kind::Thicken, rpc)),
    tool("Surfaces", "Sew", "", "Join surfaces; a closed skin becomes a solid", |s, _, rpc| s.open_modelling_dialog(Kind::Sew, rpc)),
];

macro_rules! mate {
    ($label:expr, $kind:ident, $tip:expr) => {
        tool("Mates", $label, "", $tip, |s, _, _| s.open_assembly_mate_dialog(AssemblyMateKind::$kind))
    };
}

const ASSEMBLY: &[Tool] = &[
    tool("Parts", "Insert", "", "Add parts from this or another document", |s, _, _| s.open_insert_part_dialog()),
    mate!("Fastened", Fastened, "Fix two parts together, no movement"),
    mate!("Revolute", Revolute, "Rotates like a hinge"),
    mate!("Slider", Slider, "Slides along one line"),
    mate!("Cylindrical", Cylindrical, "Slides and rotates along one axis"),
    mate!("Planar", Planar, "Stays flat on a face, moves freely on it"),
    mate!("Parallel", Parallel, "Keeps two faces parallel"),
    mate!("Ball", Ball, "Keeps two points together, turns every way"),
    MEASURE,
    SECTION,
    tool("Repeat", "Linear pattern", "", "Repeat parts in a row", |s, _, _| {
        s.assembly_pattern_dialog = Some(AssemblyPatternDialogState { is_circular: false, ..Default::default() });
    }),
    tool("Repeat", "Circular pattern", "", "Repeat parts around an axis", |s, _, _| {
        s.assembly_pattern_dialog = Some(AssemblyPatternDialogState { is_circular: true, ..Default::default() });
    }),
    tool("Repeat", "Replicate", "", "Put copies of a part on every matching face, for example screws in all holes", |s, _, _| s.open_replicate_dialog()),
];

/// The tools of what the user is doing now (Drawing and Simulation tabs have their own rows).
pub fn tools(ui_state: &ClientUiState) -> &'static [Tool] {
    if ui_state.active_sketch.is_some() {
        SKETCH
    } else if ui_state.snapshot.is_assembly {
        ASSEMBLY
    } else {
        PART
    }
}

/// What to do for things that have no tool of their own, by the word people search for.
pub fn how_to(query: &str) -> Option<&'static str> {
    const HOW: &[(&[&str], &str)] = &[
        (&["cut", "pocket"], "Pocket: Sketch on a face, draw the shape, then Extrude with \"Remove (Cut)\"."),
        (&["drill", "bore", "screw", "thread", "tap"], "Hole: click the faces or sketch points where the holes go, then choose the screw."),
        (&["weld", "tube", "beam", "truss"], "Welded frame: draw its lines in sketches, then Frame. Cut list shows what to saw."),
        (&["bend", "fold", "unfold"], "Folded part: Sheet for the plate, Flange for its walls, Flat pattern to unfold it."),
        (&["shell", "hollow"], "Hollow part: Sketch the inside on the top face, then Extrude with \"Remove (Cut)\", less deep than the part."),
        (&["pattern", "repeat", "copy", "array"], "Repeat shapes inside a sketch (Linear / Circular pattern), or parts inside an Assembly."),
        (&["round", "corner"], "Round edges: click them, then Fillet."),
        (&["export", "step", "save", "print"], "File menu: Export STEP. Documents are saved as you work."),
        (&["join", "union", "merge", "subtract"], "Join or subtract bodies: Boolean, or Extrude with Add / Remove."),
        (&["assemble", "mate", "assembly"], "Put parts together: + at the bottom left, Create Assembly, then Insert."),
    ];
    HOW.iter().find(|(words, _)| query.len() >= 3 && words.iter().any(|w| w.starts_with(query) || query.starts_with(w))).map(|(_, text)| *text)
}

/// How many of `widths` fit into `room`, keeping `more` free for the "More" button when some do not.
fn fitting(widths: &[f32], room: f32, more: f32) -> usize {
    if widths.iter().sum::<f32>() <= room {
        return widths.len();
    }
    let mut used = more;
    widths.iter().take_while(|w| { used += **w; used <= room }).count()
}

fn button(ui: &mut egui::Ui, t: &Tool, on: bool, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(t.label).selected(on).frame(true)).on_hover_ui(|ui| tip(ui, t)).on_disabled_hover_text("This document is view only")
}

fn tip(ui: &mut egui::Ui, t: &Tool) {
    ui.set_max_width(260.0);
    let title = if t.key.is_empty() { t.label.to_string() } else { format!("{}  ({})", t.label, t.key) };
    ui.label(RichText::new(title).strong());
    ui.label(t.tip);
}

/// The left part of the row. Returns the tool that was clicked.
pub fn draw_tools(ui: &mut egui::Ui, ui_state: &ClientUiState) -> Option<ToolAction> {
    let list = tools(ui_state);
    let read_only = ui_state.is_read_only();
    let pad = 2.0 * ui.spacing().button_padding.x + ui.spacing().item_spacing.x;
    let width = |ui: &egui::Ui, text: &str| {
        let font = TextStyle::Button.resolve(ui.style());
        ui.fonts(|f| f.layout_no_wrap(text.to_string(), font, Color32::WHITE).size().x) + pad
    };
    // A separator before each new group.
    let gap = ui.spacing().item_spacing.x + 6.0;
    let widths: Vec<f32> =
        list.iter().enumerate().map(|(i, t)| width(ui, t.label) + if i > 0 && list[i - 1].group != t.group { gap } else { 0.0 }).collect();
    let more = width(ui, "More ▼") + gap;
    let shown = fitting(&widths, ui.available_width(), more);

    let mut clicked = None;
    for (i, t) in list[..shown].iter().enumerate() {
        if i > 0 && list[i - 1].group != t.group {
            ui.add(egui::Separator::default().spacing(6.0));
        }
        if button(ui, t, (t.on)(ui_state), !read_only || t.view_only).clicked() {
            clicked = Some(t.act);
        }
    }
    if shown < list.len() {
        ui.add(egui::Separator::default().spacing(6.0));
        egui::menu::menu_button(ui, "More ▼", |ui| {
            ui.set_min_width(190.0);
            let room = (ui.ctx().screen_rect().height() - 120.0).max(120.0);
            egui::ScrollArea::vertical().max_height(room).min_scrolled_height(room).show(ui, |ui| {
                let mut group = "";
                for t in &list[shown..] {
                    if t.group != group {
                        group = t.group;
                        ui.label(RichText::new(group).small().weak());
                    }
                    let label = egui::Button::new(t.label).shortcut_text(t.key).selected((t.on)(ui_state));
                    if ui.add_enabled(!read_only || t.view_only, label).on_hover_text(t.tip).clicked() {
                        ui.close_menu();
                        clicked = Some(t.act);
                    }
                }
            });
        });
    }
    clicked
}

/// The right end of the row: how the model is looked at.
pub fn draw_view_buttons(ui: &mut egui::Ui, ui_state: &mut ClientUiState, camera: &mut OrbitCamera) {
    let region = crate::view_fit::ViewportRegion::of(ui.ctx(), ui_state);
    egui::menu::menu_button(ui, "View ▼", |ui| {
        ui.set_min_width(170.0);
        if ui.button("3D view").clicked() {
            ui.close_menu();
            camera.set_isometric();
            crate::view_fit::fit_view(ui_state, camera, region);
        }
        for (label, plane) in [("From the top", DatumPlane::Top), ("From the front", DatumPlane::Front), ("From the right", DatumPlane::Right)] {
            if ui.button(label).clicked() {
                ui.close_menu();
                camera.view_datum(plane);
            }
        }
        if ui.add(egui::Button::new("Straight at the selection").shortcut_text("N")).clicked() {
            ui.close_menu();
            ui_state.view_normal_to_active_or_selected(camera, region);
        }
        ui.separator();
        if ui.checkbox(&mut ui_state.show_datums, "Show planes").changed() {
            ui_state.refresh_sketch_refs();
            ui_state.geometry_dirty = true;
            ui_state.overlay_dirty = true;
        }
    });
    if ui.button("Fit").on_hover_text("Show the whole model (F)").clicked() {
        crate::view_fit::fit_view(ui_state, camera, region);
    }
}

/// "Finish sketch" / "Cancel" at the right end of the row while sketching.
pub fn draw_sketch_end(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let finish = egui::Button::new(RichText::new("Finish sketch").strong().color(Color32::WHITE)).fill(DONE);
    if ui.add(finish).on_hover_text("Keep the sketch and go back to the part (Enter)").clicked() {
        ui_state.commit_active_sketch(rpc);
    }
}

/// The document's Python features.
pub fn draw_scripts_menu(ui: &mut egui::Ui, ui_state: &mut ClientUiState) {
    egui::menu::menu_button(ui, "Scripts ▼", |ui| {
        // Registered scripts only, once per uuid.
        let mut seen = std::collections::HashSet::new();
        let scripts: Vec<_> = ui_state.snapshot.custom_scripts.iter().filter(|m| seen.insert(m.uuid.clone())).cloned().collect();
        if scripts.is_empty() {
            ui.weak("No custom scripts in this document");
        }
        for manifest in scripts {
            if ui.button(&manifest.name).on_hover_text(&manifest.description).clicked() {
                ui.close_menu();
                crate::feature_dialogs::open_custom_script_dialog(ui_state, manifest, None, None);
            }
        }
        ui.separator();
        if ui.button("New Python Custom Script...").clicked() {
            ui.close_menu();
            ui_state.custom_script_editor = Some(Default::default());
        }
    });
}

/// One line as high as a button: `right` is laid out first from the right end, `left` gets the rest.
pub fn row(ui: &mut egui::Ui, right: impl FnOnce(&mut egui::Ui), left: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 2.0);
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
        right(ui);
        let rest = ui.available_size();
        ui.allocate_ui_with_layout(rest, Layout::left_to_right(Align::Center), |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect().expand2(egui::vec2(2.0, 6.0))));
            left(ui);
        });
    });
}

/// Draws the document's name, cut short when there is no room. `true` when clicked.
pub fn document_name(ui: &mut egui::Ui, name: &str) -> bool {
    let room = (ui.available_width() * 0.3).clamp(60.0, 260.0);
    let text = egui::WidgetText::from(RichText::new(name).strong()).into_galley(ui, Some(egui::TextWrapMode::Truncate), room, TextStyle::Button);
    let r = ui.add(egui::Label::new(text).sense(Sense::click())).on_hover_text(format!("{name}\nClick for versions and history"));
    r.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_that_do_not_fit_go_under_more() {
        assert_eq!(fitting(&[50.0, 50.0, 50.0], 150.0, 40.0), 3, "all fit: no More button");
        assert_eq!(fitting(&[50.0, 50.0, 50.0], 149.0, 40.0), 2);
        assert_eq!(fitting(&[50.0, 50.0, 50.0], 60.0, 40.0), 0);
    }

    #[test]
    fn every_tool_explains_itself_and_groups_are_contiguous() {
        for list in [SKETCH, PART, ASSEMBLY] {
            let mut seen: Vec<&str> = Vec::new();
            for t in list {
                assert!(!t.tip.is_empty(), "{}", t.label);
                if seen.last() != Some(&t.group) {
                    assert!(!seen.contains(&t.group), "group {} appears twice", t.group);
                    seen.push(t.group);
                }
            }
        }
    }
}
