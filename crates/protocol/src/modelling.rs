//! Feature data of holes, lofts, surfaces, sheet metal and frames, plus the pins that keep every
//! reference on its geometry.

use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use crate::features::{EdgeRef, ExtrudeMode, FaceRef, FeatureId, PartId, RegionRef, RevolveAxis, SketchPlaneRef, default_true};

/// Declares a pin: what the kernel recorded about the geometry a reference stands for. A new
/// reference has the default (empty) pin; the next rebuild fills it in and from then on finds the
/// geometry by it, whatever number it has by then. Two references to the same thing are equal
/// whether or not one is pinned already.
macro_rules! pin {
    ($(#[$doc:meta])* $name:ident { $($(#[$fdoc:meta])* $field:ident: $ty:ty),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
        pub struct $name { $($(#[$fdoc])* pub $field: $ty),* }
        impl PartialEq for $name {
            fn eq(&self, _: &Self) -> bool { true }
        }
        impl Eq for $name {}
        impl Hash for $name {
            fn hash<H: Hasher>(&self, _: &mut H) {}
        }
    };
}

pin! {
    /// Identity of a sketch region: the curves around it and the side of each it lies on.
    RegionPin {
        key: u64,
        /// A point inside the region (sketch coordinates), for when its outline changed.
        at: [f64; 2],
    }
}
pin! {
    /// Identity of a face: its persistent name.
    FacePin { key: u64 }
}
pin! {
    /// Identity of an edge: its persistent name and those of the two faces it separates.
    EdgePin {
        key: u64,
        faces: [u64; 2],
        /// How many edges separated those two faces. 1 = the whole border was meant: when a later
        /// cut splits it, every piece in line with it still counts.
        siblings: u32,
    }
}

/// What a part is besides a plain solid.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartInfo {
    /// A surface (no thickness, no volume) rather than a solid.
    #[serde(default)]
    pub surface: bool,
    #[serde(default)]
    pub sheet: Option<SheetParams>,
    /// Bends of a flat pattern.
    #[serde(default)]
    pub bends: Vec<BendLine>,
    #[serde(default)]
    pub beam: Option<BeamInfo>,
}

// ---------------------------------------------------------------- holes

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HolePlacement {
    /// At points of a sketch; none listed = its free points and the centres of its circles.
    Sketch { sketch_id: FeatureId, #[serde(default)] points: Vec<usize> },
    /// At `at_mm` (coordinates of that plane or face).
    Plane { plane: SketchPlaneRef, at_mm: Vec<[f64; 2]> },
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum HoleStyle {
    #[default]
    Plain,
    Counterbore { diameter_mm: f64, depth_mm: f64 },
    Countersink { diameter_mm: f64, angle_deg: f64 },
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum HoleDepth {
    #[default]
    Through,
    /// `depth_mm` of full diameter, then a cone of `tip_angle_deg` (0 = flat bottom).
    Blind { depth_mm: f64, tip_angle_deg: f64 },
}

/// An internal thread. It is not modelled: the hole has its drill diameter and carries this note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HoleThread {
    /// "M6x1"
    pub size: String,
    pub pitch_mm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HoleData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    pub placement: HolePlacement,
    pub diameter_mm: f64,
    #[serde(default)]
    pub depth: HoleDepth,
    #[serde(default)]
    pub style: HoleStyle,
    #[serde(default)]
    pub thread: Option<HoleThread>,
    /// Drill along the plane's normal instead of against it.
    #[serde(default)]
    pub flip: bool,
    #[serde(default)]
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
}

// ---------------------------------------------------------------- lofts and surfaces

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LoftSection {
    /// One region of a sketch, or its whole outline (which may be open for a surface).
    Sketch { sketch_id: FeatureId, #[serde(default)] region: Option<RegionRef> },
    Face(FaceRef),
    /// Joined edges of a part.
    Edges(Vec<EdgeRef>),
    /// A sketch point: the loft ends in a tip. First or last section only.
    Point { sketch_id: FeatureId, pt_idx: usize },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoftData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    pub sections: Vec<LoftSection>,
    /// Straight between sections instead of one smooth shape through them.
    #[serde(default)]
    pub ruled: bool,
    /// Make a surface instead of a solid (`mode` is then not used).
    #[serde(default)]
    pub surface: bool,
    pub mode: ExtrudeMode,
    #[serde(default)]
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
}

/// Curves a surface is made from: lines and arcs of a sketch, edges of parts, or both.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CurveSet {
    /// 0 = no sketch.
    #[serde(default)]
    pub sketch_id: FeatureId,
    /// Empty = every curve of the sketch that is not construction.
    #[serde(default)]
    pub curve_ids: Vec<u32>,
    #[serde(default)]
    pub edges: Vec<EdgeRef>,
}

/// What a cut keeps, seen along the normal of the cutting plane or surface.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CutKeep {
    #[default]
    Both,
    Front,
    Back,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CutTool {
    Plane(SketchPlaneRef),
    Part(PartId),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SurfaceOp {
    Extrude { curves: CurveSet, depth_mm: f64, #[serde(default)] symmetric: bool },
    Revolve { curves: CurveSet, axis: RevolveAxis, angle_deg: f64, #[serde(default)] symmetric: bool },
    Sweep { curves: CurveSet, path: CurveSet },
    /// A patch over a closed outline, flat when the outline is.
    Fill { curves: CurveSet },
    /// Copies of faces, `distance_mm` along their normals (0 = in place).
    Offset { faces: Vec<FaceRef>, distance_mm: f64 },
    /// Cuts solids or surfaces with a plane or another body.
    Cut { targets: Vec<PartId>, tool: CutTool, #[serde(default)] keep: CutKeep, #[serde(default)] keep_tool: bool },
    /// Gives a surface a thickness.
    Thicken {
        part_id: PartId,
        thickness_mm: f64,
        #[serde(default)]
        symmetric: bool,
        mode: ExtrudeMode,
        #[serde(default)]
        target_parts: Vec<PartId>,
        #[serde(default = "default_true")]
        merge_all: bool,
    },
    /// Joins surfaces along their borders; a closed result becomes a solid.
    Sew { parts: Vec<PartId>, tolerance_mm: f64 },
}

impl SurfaceOp {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Extrude { .. } => "Surface Extrude",
            Self::Revolve { .. } => "Surface Revolve",
            Self::Sweep { .. } => "Surface Sweep",
            Self::Fill { .. } => "Fill",
            Self::Offset { .. } => "Surface Offset",
            Self::Cut { .. } => "Split",
            Self::Thicken { .. } => "Thicken",
            Self::Sew { .. } => "Sew",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    pub op: SurfaceOp,
}

// ---------------------------------------------------------------- whole parts

/// What is done with whole parts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BodyOp {
    /// Hollows a part out. `faces` stay open; none = a closed hollow.
    Shell {
        part_id: PartId,
        #[serde(default)]
        faces: Vec<FaceRef>,
        thickness_mm: f64,
        /// The wall grows outwards: the part's own size becomes the inside.
        #[serde(default)]
        outside: bool,
    },
    /// Turns parts about an axis, then shifts them; `copy` leaves the originals where they are.
    Move {
        parts: Vec<PartId>,
        #[serde(default)]
        by_mm: [f64; 3],
        axis: RevolveAxis,
        #[serde(default)]
        angle_deg: f64,
        #[serde(default)]
        copy: bool,
    },
    Delete { parts: Vec<PartId> },
    /// `count` in a row (the original included), `spacing_mm` apart; with `axis2` a grid.
    Linear {
        #[serde(default)]
        parts: Vec<PartId>,
        /// Earlier features whose material is added or cut again at every place.
        #[serde(default)]
        features: Vec<FeatureId>,
        /// Copies of parts become one with their original.
        #[serde(default)]
        join: bool,
        axis: RevolveAxis,
        spacing_mm: f64,
        count: u32,
        #[serde(default)]
        axis2: Option<RevolveAxis>,
        #[serde(default)]
        spacing2_mm: f64,
        #[serde(default)]
        count2: u32,
    },
    /// `count` around an axis (the original included): evenly over a full turn, else the last one
    /// at `angle_deg`.
    Circular {
        #[serde(default)]
        parts: Vec<PartId>,
        #[serde(default)]
        features: Vec<FeatureId>,
        #[serde(default)]
        join: bool,
        axis: RevolveAxis,
        angle_deg: f64,
        count: u32,
    },
}

/// Most copies one pattern makes.
pub const MAX_PATTERN: u32 = 1000;

impl BodyOp {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Shell { .. } => "Shell",
            Self::Move { copy: true, .. } => "Copy part",
            Self::Move { .. } => "Move part",
            Self::Delete { .. } => "Delete part",
            Self::Linear { .. } => "Linear pattern",
            Self::Circular { .. } => "Circular pattern",
        }
    }

    pub fn parts(&self) -> Vec<PartId> {
        match self {
            Self::Shell { part_id, .. } => vec![*part_id],
            Self::Move { parts, .. } | Self::Delete { parts } | Self::Linear { parts, .. } | Self::Circular { parts, .. } => parts.clone(),
        }
    }

    /// The features a pattern repeats.
    pub fn features(&self) -> &[FeatureId] {
        match self {
            Self::Linear { features, .. } | Self::Circular { features, .. } => features,
            _ => &[],
        }
    }

    pub fn axes(&self) -> Vec<RevolveAxis> {
        match self {
            Self::Move { axis, .. } | Self::Circular { axis, .. } => vec![*axis],
            Self::Linear { axis, axis2, .. } => std::iter::once(*axis).chain(*axis2).collect(),
            Self::Shell { .. } | Self::Delete { .. } => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BodyData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    pub op: BodyOp,
}

// ---------------------------------------------------------------- sheet metal

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetParams {
    pub thickness_mm: f64,
    /// Inner bend radius.
    pub radius_mm: f64,
    /// Where the neutral line runs through the thickness (0 = inside, 0.5 = middle).
    pub k_factor: f64,
}

impl Default for SheetParams {
    fn default() -> Self {
        Self { thickness_mm: 2.0, radius_mm: 2.0, k_factor: 0.44 }
    }
}

/// One bend of a flat pattern, in the coordinates of the part it belongs to.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BendLine {
    pub start_mm: [f64; 3],
    pub end_mm: [f64; 3],
    /// Positive = folds towards the side the pattern is seen from.
    pub angle_deg: f64,
    pub radius_mm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SheetMetalOp {
    /// A flat plate from closed sketch regions.
    Base { sketch_id: FeatureId, #[serde(default)] selected_regions: Vec<RegionRef>, #[serde(default)] flip: bool, #[serde(default)] params: SheetParams },
    /// A folded strip that follows an open chain of sketch lines; corners become bends.
    Contour {
        sketch_id: FeatureId,
        #[serde(default)]
        curve_ids: Vec<u32>,
        width_mm: f64,
        #[serde(default)]
        symmetric: bool,
        /// Thickness on the other side of the lines.
        #[serde(default)]
        flip: bool,
        #[serde(default)]
        params: SheetParams,
    },
    /// Walls folded up from straight edges of a plate, towards the face each edge belongs to.
    Flange {
        edges: Vec<EdgeRef>,
        /// Outside height of the wall.
        length_mm: f64,
        angle_deg: f64,
        /// `None` = the radius of the part.
        #[serde(default)]
        radius_mm: Option<f64>,
        /// Left free at the two ends of each edge.
        #[serde(default)]
        gap_start_mm: f64,
        #[serde(default)]
        gap_end_mm: f64,
        /// Keep the outside size of the plate (the bend eats into it) instead of adding to it.
        #[serde(default)]
        inside: bool,
        /// Fold towards the other face.
        #[serde(default)]
        flip: bool,
    },
    /// The unfolded part, as a new flat part next to it.
    FlatPattern { part_id: PartId, #[serde(default)] face: Option<FaceRef>, #[serde(default)] k_factor: Option<f64> },
}

impl SheetMetalOp {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Base { .. } => "Sheet",
            Self::Contour { .. } => "Contour Flange",
            Self::Flange { .. } => "Flange",
            Self::FlatPattern { .. } => "Flat Pattern",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetMetalData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    pub op: SheetMetalOp,
}

// ---------------------------------------------------------------- frames

/// Cross-section of a frame member: `w` along the sideways axis, `h` along the up axis.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FrameProfile {
    /// Square or rectangular tube; `radius_mm` = outer corner radius.
    RectTube { w_mm: f64, h_mm: f64, wall_mm: f64, radius_mm: f64 },
    RoundTube { d_mm: f64, wall_mm: f64 },
    Angle { w_mm: f64, h_mm: f64, t_mm: f64 },
    Channel { w_mm: f64, h_mm: f64, web_mm: f64, flange_mm: f64 },
    IBeam { w_mm: f64, h_mm: f64, web_mm: f64, flange_mm: f64 },
    Flat { w_mm: f64, h_mm: f64 },
    Round { d_mm: f64 },
}

impl FrameProfile {
    /// Overall `(width, height)`.
    pub fn size(&self) -> (f64, f64) {
        match *self {
            Self::RectTube { w_mm, h_mm, .. }
            | Self::Angle { w_mm, h_mm, .. }
            | Self::Channel { w_mm, h_mm, .. }
            | Self::IBeam { w_mm, h_mm, .. }
            | Self::Flat { w_mm, h_mm } => (w_mm, h_mm),
            Self::RoundTube { d_mm, .. } | Self::Round { d_mm } => (d_mm, d_mm),
        }
    }

    pub fn label(&self) -> String {
        match *self {
            Self::RectTube { w_mm, h_mm, wall_mm, .. } if w_mm == h_mm => format!("Square tube {w_mm}x{h_mm}x{wall_mm}"),
            Self::RectTube { w_mm, h_mm, wall_mm, .. } => format!("Rect tube {w_mm}x{h_mm}x{wall_mm}"),
            Self::RoundTube { d_mm, wall_mm } => format!("Round tube {d_mm}x{wall_mm}"),
            Self::Angle { w_mm, h_mm, t_mm } => format!("Angle {w_mm}x{h_mm}x{t_mm}"),
            Self::Channel { w_mm, h_mm, web_mm, .. } => format!("Channel {h_mm}x{w_mm}x{web_mm}"),
            Self::IBeam { w_mm, h_mm, web_mm, .. } => format!("I-beam {h_mm}x{w_mm}x{web_mm}"),
            Self::Flat { w_mm, h_mm } => format!("Flat bar {w_mm}x{h_mm}"),
            Self::Round { d_mm } => format!("Round bar {d_mm}"),
        }
    }

    /// Why this cross-section cannot be built.
    pub fn problem(&self) -> Option<&'static str> {
        let (w, h) = self.size();
        if !(w > 0.0 && h > 0.0) {
            return Some("the profile needs a width and a height");
        }
        let ok = match *self {
            Self::RectTube { wall_mm, radius_mm, .. } => wall_mm > 0.0 && 2.0 * wall_mm < w.min(h) && radius_mm >= 0.0 && 2.0 * radius_mm < w.min(h),
            Self::RoundTube { wall_mm, .. } => wall_mm > 0.0 && 2.0 * wall_mm < w,
            Self::Angle { t_mm, .. } => t_mm > 0.0 && t_mm < w.min(h),
            Self::Channel { web_mm, flange_mm, .. } | Self::IBeam { web_mm, flange_mm, .. } => {
                web_mm > 0.0 && flange_mm > 0.0 && web_mm < w && 2.0 * flange_mm < h
            }
            Self::Flat { .. } | Self::Round { .. } => true,
        };
        (!ok).then_some("the wall is too thick for the profile")
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameCorner {
    /// Both members cut at half the angle.
    #[default]
    Miter,
    /// The first member runs through, the second stops against it.
    Butt,
    /// No trimming.
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameData {
    #[serde(default)]
    pub id: FeatureId,
    pub name: String,
    /// Straight lines the members run along: sketch lines and part edges.
    #[serde(default)]
    pub paths: Vec<CurveSet>,
    /// More members, given by their two end points.
    #[serde(default)]
    pub lines_mm: Vec<[[f64; 3]; 2]>,
    pub profile: FrameProfile,
    /// Turns the profile around the line.
    #[serde(default)]
    pub rotation_deg: f64,
    #[serde(default)]
    pub corner: FrameCorner,
}

/// Cut-list entry of a frame member.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeamInfo {
    pub profile: String,
    /// Longest side, tip to tip.
    pub length_mm: f64,
    /// How far each end cut is from square.
    pub end_angles_deg: [f64; 2],
    /// Direction it runs in, for members of later frames that end on it.
    pub dir: [f64; 3],
}

/// Equal members counted together.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CutListRow {
    pub count: usize,
    pub beam: BeamInfo,
    pub part_ids: Vec<PartId>,
}

/// Cut list of `parts`: members of the same profile, length (0.1 mm) and end angles (0.1°) share
/// a row, longest first within a profile.
pub fn cut_list(parts: &[crate::scene::PartBody]) -> Vec<CutListRow> {
    let same = |a: &BeamInfo, b: &BeamInfo| {
        let near = |x: f64, y: f64| (x - y).abs() < 0.1;
        let ([a0, a1], [b0, b1]) = (a.end_angles_deg, b.end_angles_deg);
        a.profile == b.profile
            && near(a.length_mm, b.length_mm)
            && ((near(a0, b0) && near(a1, b1)) || (near(a0, b1) && near(a1, b0)))
    };
    let mut rows: Vec<CutListRow> = Vec::new();
    for p in parts {
        let Some(beam) = &p.info.beam else { continue };
        match rows.iter_mut().find(|r| same(&r.beam, beam)) {
            Some(r) => {
                r.count += 1;
                r.part_ids.push(p.part_id);
            }
            None => rows.push(CutListRow { count: 1, beam: beam.clone(), part_ids: vec![p.part_id] }),
        }
    }
    rows.sort_by(|a, b| a.beam.profile.cmp(&b.beam.profile).then(b.beam.length_mm.total_cmp(&a.beam.length_mm)));
    rows
}

// ---------------------------------------------------------------- standard sizes

/// Hole sizes of one metric screw (coarse thread): ISO 273 clearances, ISO 4762 counterbore,
/// ISO 10642 countersink (90°).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ScrewSize {
    pub name: &'static str,
    pub major_mm: f64,
    pub pitch_mm: f64,
    pub tap_drill_mm: f64,
    pub close_mm: f64,
    pub normal_mm: f64,
    pub loose_mm: f64,
    pub counterbore_mm: [f64; 2],
    pub countersink_mm: f64,
}

#[allow(clippy::too_many_arguments)]
const fn screw(name: &'static str, major_mm: f64, pitch_mm: f64, tap_drill_mm: f64, close_mm: f64, normal_mm: f64, loose_mm: f64, cb: f64, cb_depth: f64, countersink_mm: f64) -> ScrewSize {
    ScrewSize { name, major_mm, pitch_mm, tap_drill_mm, close_mm, normal_mm, loose_mm, counterbore_mm: [cb, cb_depth], countersink_mm }
}

pub const SCREW_SIZES: [ScrewSize; 14] = [
    screw("M2", 2.0, 0.4, 1.6, 2.2, 2.4, 2.6, 4.4, 2.0, 4.4),
    screw("M2.5", 2.5, 0.45, 2.05, 2.7, 2.9, 3.1, 5.5, 2.5, 5.5),
    screw("M3", 3.0, 0.5, 2.5, 3.2, 3.4, 3.6, 6.5, 3.0, 6.7),
    screw("M4", 4.0, 0.7, 3.3, 4.3, 4.5, 4.8, 8.0, 4.0, 9.0),
    screw("M5", 5.0, 0.8, 4.2, 5.3, 5.5, 5.8, 10.0, 5.0, 11.2),
    screw("M6", 6.0, 1.0, 5.0, 6.4, 6.6, 7.0, 11.0, 6.0, 13.4),
    screw("M8", 8.0, 1.25, 6.8, 8.4, 9.0, 10.0, 15.0, 8.0, 17.9),
    screw("M10", 10.0, 1.5, 8.5, 10.5, 11.0, 12.0, 18.0, 10.0, 22.4),
    screw("M12", 12.0, 1.75, 10.2, 13.0, 13.5, 14.5, 20.0, 12.0, 26.9),
    screw("M14", 14.0, 2.0, 12.0, 15.0, 15.5, 16.5, 24.0, 14.0, 30.8),
    screw("M16", 16.0, 2.0, 14.0, 17.0, 17.5, 18.5, 26.0, 16.0, 33.6),
    screw("M20", 20.0, 2.5, 17.5, 21.0, 22.0, 24.0, 33.0, 20.0, 40.3),
    screw("M24", 24.0, 3.0, 21.0, 25.0, 26.0, 28.0, 40.0, 24.0, 48.0),
    screw("M30", 30.0, 3.5, 26.5, 31.0, 33.0, 35.0, 50.0, 30.0, 60.0),
];

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoleFit {
    Close,
    Normal,
    Loose,
    Tapped,
}

impl ScrewSize {
    pub fn find(name: &str) -> Option<&'static ScrewSize> {
        SCREW_SIZES.iter().find(|s| s.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn diameter(&self, fit: HoleFit) -> f64 {
        match fit {
            HoleFit::Close => self.close_mm,
            HoleFit::Normal => self.normal_mm,
            HoleFit::Loose => self.loose_mm,
            HoleFit::Tapped => self.tap_drill_mm,
        }
    }

    pub fn thread(&self) -> HoleThread {
        HoleThread { size: format!("{}x{}", self.name, self.pitch_mm), pitch_mm: self.pitch_mm }
    }

    pub fn counterbore(&self) -> HoleStyle {
        HoleStyle::Counterbore { diameter_mm: self.counterbore_mm[0], depth_mm: self.counterbore_mm[1] }
    }

    pub fn countersink(&self) -> HoleStyle {
        HoleStyle::Countersink { diameter_mm: self.countersink_mm, angle_deg: 90.0 }
    }
}

const fn square(s: f64, wall_mm: f64) -> FrameProfile {
    FrameProfile::RectTube { w_mm: s, h_mm: s, wall_mm, radius_mm: 1.5 * wall_mm }
}
const fn rect(h_mm: f64, w_mm: f64, wall_mm: f64) -> FrameProfile {
    FrameProfile::RectTube { w_mm, h_mm, wall_mm, radius_mm: 1.5 * wall_mm }
}
const fn round(d_mm: f64, wall_mm: f64) -> FrameProfile {
    FrameProfile::RoundTube { d_mm, wall_mm }
}
const fn angle(s: f64, t_mm: f64) -> FrameProfile {
    FrameProfile::Angle { w_mm: s, h_mm: s, t_mm }
}

/// Common sizes; any other size can be given by its dimensions.
pub const FRAME_PROFILES: [FrameProfile; 28] = [
    square(20.0, 2.0), square(25.0, 2.0), square(30.0, 2.0), square(40.0, 2.0), square(40.0, 3.0), square(50.0, 3.0), square(60.0, 3.0), square(80.0, 4.0), square(100.0, 5.0),
    rect(40.0, 20.0, 2.0), rect(50.0, 30.0, 3.0), rect(60.0, 40.0, 3.0), rect(80.0, 40.0, 3.0), rect(100.0, 50.0, 4.0),
    round(21.3, 2.0), round(26.9, 2.0), round(33.7, 2.6), round(42.4, 2.6), round(48.3, 3.2), round(60.3, 3.2),
    angle(30.0, 3.0), angle(40.0, 4.0), angle(50.0, 5.0),
    FrameProfile::Channel { w_mm: 45.0, h_mm: 80.0, web_mm: 6.0, flange_mm: 8.0 },
    FrameProfile::Channel { w_mm: 50.0, h_mm: 100.0, web_mm: 6.0, flange_mm: 8.5 },
    FrameProfile::IBeam { w_mm: 46.0, h_mm: 80.0, web_mm: 3.8, flange_mm: 5.2 },
    FrameProfile::IBeam { w_mm: 55.0, h_mm: 100.0, web_mm: 4.1, flange_mm: 5.7 },
    FrameProfile::IBeam { w_mm: 64.0, h_mm: 120.0, web_mm: 4.4, flange_mm: 6.3 },
];
