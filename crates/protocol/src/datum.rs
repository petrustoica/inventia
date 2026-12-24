#![forbid(unsafe_code)]
//! Per-tab display state of the default origin geometry (datum planes, origin point, axes)
//! and display extents of plane cards. Display only: never read by the kernel.
//!
//! A plane card is an axis-aligned rectangle in its frame's UV space, stored as bounds
//! `[u_min, v_min, u_max, v_max]` (mm). Cards are NOT centred on the frame origin: dragging a
//! corner or edge moves only that side ([`drag_plane_bounds`]).

use inventia_math::DatumPlane;
use serde::{Deserialize, Serialize};

/// Default edge length (mm) of a displayed plane card (datum or user plane).
pub const DEFAULT_PLANE_SIZE_MM: f64 = 110.0;
/// Allowed displayed plane edge length (mm).
pub const MIN_PLANE_SIZE_MM: f64 = 1.0;
pub const MAX_PLANE_SIZE_MM: f64 = 100_000.0;
/// Default card bounds `[u_min, v_min, u_max, v_max]`: a [`DEFAULT_PLANE_SIZE_MM`] square
/// centred on the frame origin.
pub const DEFAULT_PLANE_BOUNDS_MM: [f64; 4] = [
    -DEFAULT_PLANE_SIZE_MM * 0.5,
    -DEFAULT_PLANE_SIZE_MM * 0.5,
    DEFAULT_PLANE_SIZE_MM * 0.5,
    DEFAULT_PLANE_SIZE_MM * 0.5,
];

/// Default origin geometry present in every Part Studio and Assembly tab.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DatumKind {
    Top,
    Front,
    Right,
    Origin,
    AxisX,
    AxisY,
    AxisZ,
}

impl DatumKind {
    pub const ALL: [DatumKind; 7] = [
        DatumKind::Top,
        DatumKind::Front,
        DatumKind::Right,
        DatumKind::Origin,
        DatumKind::AxisX,
        DatumKind::AxisY,
        DatumKind::AxisZ,
    ];
    pub const PLANES: [DatumKind; 3] = [DatumKind::Top, DatumKind::Front, DatumKind::Right];

    pub fn default_name(self) -> &'static str {
        match self {
            DatumKind::Top => "Top Plane (XY)",
            DatumKind::Front => "Front Plane (XZ)",
            DatumKind::Right => "Right Plane (YZ)",
            DatumKind::Origin => "Origin",
            DatumKind::AxisX => "X Axis",
            DatumKind::AxisY => "Y Axis",
            DatumKind::AxisZ => "Z Axis",
        }
    }

    pub fn plane(self) -> Option<DatumPlane> {
        match self {
            DatumKind::Top => Some(DatumPlane::Top),
            DatumKind::Front => Some(DatumPlane::Front),
            DatumKind::Right => Some(DatumPlane::Right),
            _ => None,
        }
    }

    pub fn from_plane(plane: DatumPlane) -> Self {
        match plane {
            DatumPlane::Top => DatumKind::Top,
            DatumPlane::Front => DatumKind::Front,
            DatumPlane::Right => DatumKind::Right,
        }
    }
}

/// Clamps a requested plane display size; `None` for non-finite input.
pub fn clamp_plane_size(size_mm: [f64; 2]) -> Option<[f64; 2]> {
    if !size_mm.iter().all(|v| v.is_finite()) {
        return None;
    }
    Some(size_mm.map(|v| v.clamp(MIN_PLANE_SIZE_MM, MAX_PLANE_SIZE_MM)))
}

/// Card size `[w, h]` (mm) of `bounds`.
pub fn plane_bounds_size(bounds: [f64; 4]) -> [f64; 2] {
    [bounds[2] - bounds[0], bounds[3] - bounds[1]]
}

/// Card centre `[u, v]` (mm) of `bounds`.
pub fn plane_bounds_center(bounds: [f64; 4]) -> [f64; 2] {
    [(bounds[0] + bounds[2]) * 0.5, (bounds[1] + bounds[3]) * 0.5]
}

/// Bounds of a card of `size_mm` centred on `center_mm` (UV).
pub fn centered_plane_bounds(size_mm: [f64; 2], center_mm: [f64; 2]) -> [f64; 4] {
    let (hu, hv) = (size_mm[0] * 0.5, size_mm[1] * 0.5);
    [center_mm[0] - hu, center_mm[1] - hv, center_mm[0] + hu, center_mm[1] + hv]
}

/// Validates requested card bounds: min/max ordered per axis, size clamped to
/// [`MIN_PLANE_SIZE_MM`]..[`MAX_PLANE_SIZE_MM`] about the card centre, centre kept within
/// `MAX_PLANE_SIZE_MM` of the frame origin. `None` for non-finite input.
pub fn clamp_plane_bounds(bounds_mm: [f64; 4]) -> Option<[f64; 4]> {
    if !bounds_mm.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [u0, v0, u1, v1] = bounds_mm;
    let b = [u0.min(u1), v0.min(v1), u0.max(u1), v0.max(v1)];
    let size = plane_bounds_size(b);
    if size.iter().all(|s| (MIN_PLANE_SIZE_MM..=MAX_PLANE_SIZE_MM).contains(s))
        && plane_bounds_center(b).iter().all(|c| c.abs() <= MAX_PLANE_SIZE_MM)
    {
        return Some(b);
    }
    let size = clamp_plane_size(size)?;
    let center = plane_bounds_center(b).map(|c| c.clamp(-MAX_PLANE_SIZE_MM, MAX_PLANE_SIZE_MM));
    Some(centered_plane_bounds(size, center))
}

/// New card bounds when the sides selected by `side` are dragged to `cursor_uv` (plane-local
/// mm). `side[axis]` is `+1` (the max side moves), `-1` (the min side moves) or `0` (that axis
/// is untouched): a corner moves both axes, an edge one. The opposite side of every moved axis
/// stays fixed in UV; a side dragged past the opposite one collapses to [`MIN_PLANE_SIZE_MM`]
/// (no flipping). `keep_aspect` (corners only) keeps the start width / height ratio. Non-finite
/// input returns `start_bounds` unchanged.
pub fn drag_plane_bounds(start_bounds: [f64; 4], side: [i8; 2], cursor_uv: [f64; 2], keep_aspect: bool) -> [f64; 4] {
    if !cursor_uv.iter().chain(start_bounds.iter()).all(|v| v.is_finite()) {
        return start_bounds;
    }
    let start_size = plane_bounds_size(start_bounds);
    // Fixed coordinate of each moved axis; the extent is measured away from it.
    let anchor = |axis: usize| if side[axis] > 0 { start_bounds[axis] } else { start_bounds[axis + 2] };
    let mut ext = [0.0; 2];
    for axis in 0..2 {
        if side[axis] != 0 {
            ext[axis] = (cursor_uv[axis] - anchor(axis)) * f64::from(side[axis].signum());
        }
    }
    if keep_aspect && side[0] != 0 && side[1] != 0 {
        let len2 = (start_size[0] * start_size[0] + start_size[1] * start_size[1]).max(1e-12);
        let k = ((ext[0] * start_size[0] + ext[1] * start_size[1]) / len2).max(0.0);
        ext = [start_size[0] * k, start_size[1] * k];
    }
    let mut out = start_bounds;
    for axis in 0..2 {
        if side[axis] == 0 {
            continue;
        }
        let e = ext[axis].clamp(MIN_PLANE_SIZE_MM, MAX_PLANE_SIZE_MM);
        if side[axis] > 0 {
            out[axis + 2] = anchor(axis) + e;
        } else {
            out[axis] = anchor(axis) - e;
        }
    }
    out
}

/// Non-default display state of one datum (absent fields = default).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DatumDisplay {
    pub datum: DatumKind,
    /// Custom name (`None` = [`DatumKind::default_name`]).
    #[serde(default)]
    pub name: Option<String>,
    /// `Some(false)` = hidden (`None` = visible).
    #[serde(default)]
    pub visible: Option<bool>,
    /// Plane card bounds `[u_min, v_min, u_max, v_max]` in mm (planes only; `None` =
    /// [`DEFAULT_PLANE_BOUNDS_MM`]).
    #[serde(default)]
    pub bounds_mm: Option<[f64; 4]>,
}

impl DatumDisplay {
    fn is_default(&self) -> bool {
        self.name.is_none() && self.visible.is_none_or(|v| v) && self.bounds_mm.is_none()
    }
}

/// Sparse per-tab datum display table, kept sorted by datum with default entries removed
/// (canonical: equal states serialize to equal bytes).
pub type DatumDisplayTable = Vec<DatumDisplay>;

fn entry(table: &[DatumDisplay], datum: DatumKind) -> Option<&DatumDisplay> {
    table.iter().find(|e| e.datum == datum)
}

pub fn datum_name(table: &[DatumDisplay], datum: DatumKind) -> String {
    entry(table, datum).and_then(|e| e.name.clone()).unwrap_or_else(|| datum.default_name().to_string())
}

pub fn datum_visible(table: &[DatumDisplay], datum: DatumKind) -> bool {
    entry(table, datum).and_then(|e| e.visible).unwrap_or(true)
}

/// Card bounds `[u_min, v_min, u_max, v_max]` (mm) of datum plane `datum`.
pub fn datum_plane_bounds(table: &[DatumDisplay], datum: DatumKind) -> [f64; 4] {
    entry(table, datum).and_then(|e| e.bounds_mm).unwrap_or(DEFAULT_PLANE_BOUNDS_MM)
}

/// Card size `[w, h]` (mm) of datum plane `datum`.
pub fn datum_plane_size(table: &[DatumDisplay], datum: DatumKind) -> [f64; 2] {
    plane_bounds_size(datum_plane_bounds(table, datum))
}

fn store_bounds(e: &mut DatumDisplay, bounds: [f64; 4]) {
    e.bounds_mm = (bounds != DEFAULT_PLANE_BOUNDS_MM).then_some(bounds);
}

fn replace_entry(table: &mut DatumDisplayTable, e: DatumDisplay) {
    table.retain(|x| x.datum != e.datum);
    if !e.is_default() {
        table.push(e);
    }
    canonicalize_datum_display(table);
}

/// Applies a change to `datum` (`Some` fields only). A blank name resets to the default name;
/// a size resizes the card about its current centre, clamped and ignored for non-planes /
/// non-finite values. Returns `true` if the table changed.
pub fn apply_datum_display(
    table: &mut DatumDisplayTable,
    datum: DatumKind,
    name: Option<&str>,
    visible: Option<bool>,
    size_mm: Option<[f64; 2]>,
) -> bool {
    let before = table.clone();
    let mut e = entry(table, datum).cloned().unwrap_or(DatumDisplay { datum, name: None, visible: None, bounds_mm: None });
    if let Some(n) = name {
        let n = n.trim();
        e.name = (!n.is_empty() && n != datum.default_name()).then(|| n.to_string());
    }
    if let Some(v) = visible {
        e.visible = (!v).then_some(false);
    }
    if let Some(s) = size_mm
        && datum.plane().is_some()
        && let Some(s) = clamp_plane_size(s)
    {
        let center = plane_bounds_center(e.bounds_mm.unwrap_or(DEFAULT_PLANE_BOUNDS_MM));
        store_bounds(&mut e, centered_plane_bounds(s, center));
    }
    replace_entry(table, e);
    *table != before
}

/// Sets the card bounds of datum plane `datum`: resizes it ([`apply_datum_display`]), then
/// moves it so it covers exactly the clamped `bounds_mm`. Ignored for non-planes / non-finite
/// bounds. Returns `true` if the table changed.
pub fn apply_datum_plane_bounds(table: &mut DatumDisplayTable, datum: DatumKind, bounds_mm: [f64; 4]) -> bool {
    let Some(b) = clamp_plane_bounds(bounds_mm) else { return false };
    if datum.plane().is_none() {
        return false;
    }
    let before = table.clone();
    apply_datum_display(table, datum, None, None, Some(plane_bounds_size(b)));
    let mut e = entry(table, datum).cloned().unwrap_or(DatumDisplay { datum, name: None, visible: None, bounds_mm: None });
    store_bounds(&mut e, b);
    replace_entry(table, e);
    *table != before
}

pub fn canonicalize_datum_display(table: &mut DatumDisplayTable) {
    table.retain(|e| !e.is_default());
    table.sort_by_key(|e| e.datum);
    table.dedup_by_key(|e| e.datum);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_is_sparse_and_canonical() {
        let mut t = DatumDisplayTable::new();
        assert!(apply_datum_display(&mut t, DatumKind::Right, Some("Side"), None, None));
        assert!(apply_datum_display(&mut t, DatumKind::Top, None, Some(false), Some([200.0, 50.0])));
        assert_eq!(t.iter().map(|e| e.datum).collect::<Vec<_>>(), vec![DatumKind::Top, DatumKind::Right]);
        assert_eq!(datum_name(&t, DatumKind::Right), "Side");
        assert!(!datum_visible(&t, DatumKind::Top));
        assert_eq!(datum_plane_size(&t, DatumKind::Top), [200.0, 50.0]);
        assert!(!apply_datum_display(&mut t, DatumKind::Right, Some("Side"), None, None), "no-op");
        // Reset everything: entries vanish.
        apply_datum_display(&mut t, DatumKind::Right, Some("  "), None, None);
        apply_datum_display(&mut t, DatumKind::Top, None, Some(true), Some([DEFAULT_PLANE_SIZE_MM; 2]));
        assert!(t.is_empty());
    }

    #[test]
    fn sizes_are_clamped_and_planes_only() {
        let mut t = DatumDisplayTable::new();
        apply_datum_display(&mut t, DatumKind::Front, None, None, Some([0.0, 1e9]));
        assert_eq!(datum_plane_size(&t, DatumKind::Front), [MIN_PLANE_SIZE_MM, MAX_PLANE_SIZE_MM]);
        assert!(!apply_datum_display(&mut t, DatumKind::AxisX, None, None, Some([5.0, 5.0])));
        assert!(!apply_datum_display(&mut t, DatumKind::Front, None, None, Some([f64::NAN, 5.0])));
    }

    #[test]
    fn corner_drag_moves_only_the_dragged_corner() {
        let start = DEFAULT_PLANE_BOUNDS_MM; // [-55, -55, 55, 55]
        // +u+v corner to (80, 20): the -u-v corner stays at (-55, -55).
        assert_eq!(drag_plane_bounds(start, [1, 1], [80.0, 20.0], false), [-55.0, -55.0, 80.0, 20.0]);
        // -u+v corner to (-90, 70): the +u-v corner stays at (55, -55).
        assert_eq!(drag_plane_bounds(start, [-1, 1], [-90.0, 70.0], false), [-90.0, -55.0, 55.0, 70.0]);
        // Dragged past the opposite corner: minimum size, opposite corner still fixed.
        let b = drag_plane_bounds(start, [1, -1], [-80.0, 80.0], false);
        assert_eq!(b, [-55.0, 55.0 - MIN_PLANE_SIZE_MM, -55.0 + MIN_PLANE_SIZE_MM, 55.0]);
        // Keep aspect: the -u-v corner stays fixed and the ratio of a 200 x 100 card holds.
        let b = drag_plane_bounds([0.0, 0.0, 200.0, 100.0], [1, 1], [300.0, 120.0], true);
        assert_eq!([b[0], b[1]], [0.0, 0.0]);
        assert!((plane_bounds_size(b)[0] / plane_bounds_size(b)[1] - 2.0).abs() < 1e-9);
        assert_eq!(drag_plane_bounds(start, [1, 1], [f64::NAN, 0.0], false), start);
    }

    #[test]
    fn edge_drag_moves_only_that_edge() {
        let start = [10.0, -20.0, 60.0, 30.0];
        assert_eq!(drag_plane_bounds(start, [1, 0], [100.0, 999.0], false), [10.0, -20.0, 100.0, 30.0]);
        assert_eq!(drag_plane_bounds(start, [0, -1], [999.0, -45.0], false), [10.0, -45.0, 60.0, 30.0]);
    }

    #[test]
    fn datum_bounds_are_sparse_clamped_and_not_centred() {
        let mut t = DatumDisplayTable::new();
        assert!(apply_datum_plane_bounds(&mut t, DatumKind::Front, [10.0, 20.0, 110.0, 60.0]));
        assert_eq!(datum_plane_bounds(&t, DatumKind::Front), [10.0, 20.0, 110.0, 60.0]);
        assert_eq!(datum_plane_size(&t, DatumKind::Front), [100.0, 40.0]);
        // Resizing by size keeps the off-origin centre (60, 40).
        apply_datum_display(&mut t, DatumKind::Front, None, None, Some([20.0, 20.0]));
        assert_eq!(datum_plane_bounds(&t, DatumKind::Front), [50.0, 30.0, 70.0, 50.0]);
        assert!(!apply_datum_plane_bounds(&mut t, DatumKind::Origin, [0.0, 0.0, 5.0, 5.0]));
        assert!(!apply_datum_plane_bounds(&mut t, DatumKind::Front, [f64::INFINITY, 0.0, 5.0, 5.0]));
        // Inverted and too-thin input is normalised.
        assert_eq!(clamp_plane_bounds([5.0, 0.0, -5.0, 0.0]), Some([-5.0, -0.5, 5.0, 0.5]));
        // The default bounds vanish from the table.
        assert!(apply_datum_plane_bounds(&mut t, DatumKind::Front, DEFAULT_PLANE_BOUNDS_MM));
        assert!(t.is_empty());
    }

}
