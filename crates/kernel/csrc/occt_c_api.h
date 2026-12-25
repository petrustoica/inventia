#pragma once

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct OcctShapeHandle OcctShapeHandle;

typedef struct OcctWireSegC {
    uint32_t kind; // 0 = Line (p0->p1), 1 = Arc3Pt (p0->pmid->p1), 2 = FullCircle (center=p0, radius=pmid[0], cw=pmid[1]>0.5),
                   // 3 = cubic Bezier (p0, pmid, c2, p1)
    double p0[2];
    double pmid[2];
    double p1[2];
    double c2[2];
} OcctWireSegC;

typedef struct OcctWireSegC OcctWireSeg2DC;

typedef struct OcctWireLoopC {
    const OcctWireSegC* segs;
    size_t num_segs;
    int32_t parent_loop; // -1 for outer, >=0 for hole index
} OcctWireLoopC;

typedef struct OcctSpineSeg3DC {
    double p0[3];
    double p1[3];
    int is_arc;
    double mid[3];
} OcctSpineSeg3DC;

typedef struct OcctFaceInfoC {
    uint32_t face_id;
    uint32_t surface_kind; // 0 = Plane, 1 = Cylinder, 2 = Other
    double area_mm2;
    double param0[3];      // Plane: origin | Cylinder: axis_origin
    double param1[3];      // Plane: outward normal | Cylinder: axis_dir
    double radius_mm;      // Cylinder: radius
    uint64_t maker;        // feature that made it; 0 = unknown
} OcctFaceInfoC;

typedef struct OcctMeshBufferC {
    float* positions_xyz;       // 3 * num_vertices
    float* normals_xyz;         // 3 * num_vertices
    uint32_t* vertex_face_ids;  // num_vertices
    size_t num_vertices;

    uint32_t* indices;          // num_indices (multiple of 3)
    size_t num_indices;

    OcctFaceInfoC* faces;       // num_faces
    size_t num_faces;

    uint32_t* edge_ids;         // num_edges (local_edge_index)
    uint64_t* edge_makers;      // 2 * num_edges (features of the adjacent faces, 0 = none)
    uint8_t* edge_smooth;       // num_edges (1 = its two faces go on into each other)
    uint32_t* edge_offsets;     // num_edges + 1 (offsets into edge_points_xyz / 3)
    float* edge_points_xyz;     // 3 * total_edge_points
    size_t num_edges;
    size_t total_edge_points;
} OcctMeshBufferC;

typedef struct OcctEdgeRefC {
    uint32_t local_edge_index;
    double midpoint_mm[3];
} OcctEdgeRefC;

typedef struct OcctMassPropsC {
    double volume_mm3;
    double surface_area_mm2;
    double center_of_mass_mm[3];
    double inertia_at_com_mm5[3][3];
} OcctMassPropsC;

/// One part of a STEP export: written as one named, coloured, material-tagged product.
typedef struct OcctStepPartC {
    const OcctShapeHandle* shape;
    const char* name_utf8;          // NULL / empty = unnamed
    int has_color;                  // 0 = no colour
    float color_rgba[4];            // sRGB 0..1, alpha 1 = opaque
    const char* material_name_utf8; // NULL / empty = no material
    double density_g_cm3;
} OcctStepPartC;

/// Metadata of one top-level product read back from a STEP file (XCAF).
typedef struct OcctStepPartMetaC {
    char* name_utf8;          // NULL = no name
    int has_color;
    float color_rgba[4];
    char* material_name_utf8; // NULL = no material
    double density_g_cm3;
} OcctStepPartMetaC;

const char* occt_get_version(void);

OcctShapeHandle* occt_copy_shape(const OcctShapeHandle* handle);
void occt_free_shape(OcctShapeHandle* handle);
void occt_free_error(char* err_str);
void occt_free_mesh(OcctMeshBufferC* mesh);

OcctShapeHandle* occt_extrude_planar_loops(
    const double origin[3],
    const double u_axis[3],
    const double v_axis[3],
    const double normal[3],
    const OcctWireSegC* segs,
    const uint32_t* wire_seg_offsets,
    const int32_t* parent_loop,
    size_t num_loops,
    double depth_mm,
    int symmetric,
    uint64_t feature_id,     // persistent naming; 0 = unnamed
    const uint64_t* seg_tags, // per-segment sketch entity tags (nullable)
    char** out_error
);

OcctShapeHandle* occt_revolve_planar_loops(
    const double origin[3],
    const double u_axis[3],
    const double v_axis[3],
    const double normal[3],
    const OcctWireSegC* segs,
    const uint32_t* wire_seg_offsets,
    const int32_t* parent_loop,
    size_t num_loops,
    const double axis_origin[3],
    const double axis_dir[3],
    double angle_rad,
    int symmetric,
    uint64_t feature_id,
    const uint64_t* seg_tags,
    char** out_error
);

double occt_volume(const OcctShapeHandle* h);
int occt_contains(const OcctShapeHandle* h, const double* p, double tolerance);
void occt_watch_cancel(const uint8_t* flag);
/// What is computed now, for a crash report.
void occt_note_step(const char* name);
/// Crashes of this process are written to `dir` from now on.
void occt_report_crashes(const char* dir);
double occt_known_volume(const OcctShapeHandle* h);
OcctShapeHandle* occt_empty_shape(void);
int occt_shape_to_bytes(const OcctShapeHandle* h, uint8_t** data, size_t* len);
void occt_free_bytes(uint8_t* data);
OcctShapeHandle* occt_shape_from_bytes(const uint8_t* data, size_t len);

OcctShapeHandle* occt_combine_shapes(
    const OcctShapeHandle* base,
    const OcctShapeHandle* const* tools, // all applied in one operation
    size_t tool_count,
    int op_mode, // 0 = Compound, 1 = Fuse, 2 = Cut, 3 = Intersect with the union of the tools
    char** out_error
);

int occt_explode_solids(
    const OcctShapeHandle* handle,
    OcctShapeHandle*** out_solids,
    size_t* out_count,
    char** out_error
);

void occt_free_shape_array(OcctShapeHandle** arr, size_t count);

/// Smallest distance between two shapes (0 = they touch or overlap) and where it is:
/// out = distance, point on a (3), point on b (3). Returns 1 on success.
int occt_shape_distance(const OcctShapeHandle* a, const OcctShapeHandle* b, double out[7], char** out_error);

int occt_shapes_touch(
    const OcctShapeHandle* a,
    const OcctShapeHandle* b,
    int exact // 0 = only whether their faces are near each other (quick)
);

/// out[i] = 1 when others[i] touches or crosses `a`. Returns 0 when that could not be found out.
int occt_touching(const OcctShapeHandle* a, const OcctShapeHandle* const* others, size_t count, uint8_t* out);

OcctShapeHandle* occt_fillet_edges(
    const OcctShapeHandle* shape,
    const OcctEdgeRefC* edges,
    size_t num_edges,
    double radius_mm,
    uint64_t feature_id,
    char** out_error
);

OcctShapeHandle* occt_chamfer_edges(
    const OcctShapeHandle* shape,
    const OcctEdgeRefC* edges,
    size_t num_edges,
    int mode, // 0 = EqualDistance, 1 = TwoDistances
    double dist1_mm,
    double dist2_mm,
    int flip_direction,
    uint64_t feature_id,
    char** out_error
);

OcctShapeHandle* occt_mirror_shape(
    const OcctShapeHandle* shape,
    const double plane_origin[3],
    const double plane_normal[3],
    const double plane_u_axis[3],
    char** out_error
);

OcctShapeHandle* occt_make_compound(
    const OcctShapeHandle* const* shapes,
    size_t num_shapes,
    char** out_error
);

OcctShapeHandle* occt_locate_shape(
    const OcctShapeHandle* shape,
    const double translation[3],
    const double rotation_rad[3],
    char** out_error
);

OcctShapeHandle* occt_transform_solid(
    const OcctShapeHandle* shape,
    const double translation[3],
    const double rotation_rad[3],
    char** out_error
);

int occt_tessellate_shape(
    const OcctShapeHandle* shape,
    double linear_deflection_mm,
    double angular_deflection_rad,
    OcctMeshBufferC* out_mesh,
    char** out_error
);

int occt_tessellate_shape_adaptive(
    const OcctShapeHandle* shape,
    size_t num_parts_hint,
    OcctMeshBufferC* out_mesh,
    char** out_error
);

int occt_export_step_parts(
    const OcctStepPartC* parts,
    size_t num_parts,
    const char* utf8_path,
    char** out_error
);

int occt_read_step_part_meta(
    const char* utf8_path,
    OcctStepPartMetaC** out_parts,
    size_t* out_count,
    char** out_error
);

void occt_free_step_part_meta(OcctStepPartMetaC* parts, size_t count);

int occt_compute_mass_props(
    const OcctShapeHandle* handle,
    OcctMassPropsC* out_props,
    char** out_error
);

OcctShapeHandle* occt_extrude_face_ref(
    const OcctShapeHandle* part_shape,
    uint32_t local_face_index,
    const double centroid_mm[3],
    const double normal_hint[3],
    double depth_mm,
    int symmetric,
    uint64_t feature_id,
    char** out_error
);

OcctShapeHandle* occt_import_step(
    const char* utf8_path,
    char** out_error
);

OcctShapeHandle* occt_sweep_wire_segments(
    const OcctWireLoopC* profile_loops,
    size_t num_profile_loops,
    const double profile_origin[3],
    const double profile_u[3],
    const double profile_v[3],
    const double profile_normal[3],
    const OcctWireSeg2DC* path_segs,
    size_t num_path_segs,
    const double path_origin[3],
    const double path_u[3],
    const double path_v[3],
    uint64_t feature_id,
    const uint64_t* seg_tags,
    char* out_error,
    size_t err_cap
);

OcctShapeHandle* occt_sweep_wire_along_3d_points(
    const OcctWireLoopC* profile_loops,
    size_t num_profile_loops,
    const double profile_origin[3],
    const double profile_u[3],
    const double profile_v[3],
    const double profile_normal[3],
    const OcctSpineSeg3DC* spine_segs,
    size_t num_spine_segs,
    char* out_error,
    size_t err_cap
);

OcctShapeHandle* occt_sweep_planar_loops(
    const double profile_origin[3],
    const double profile_u_axis[3],
    const double profile_v_axis[3],
    const double profile_normal[3],
    const OcctWireSegC* profile_segs,
    const uint32_t* profile_wire_seg_offsets,
    const int32_t* profile_parent_loop,
    size_t num_profile_loops,
    const OcctSpineSeg3DC* spine_segs,
    size_t num_spine_segs,
    uint64_t feature_id,
    const uint64_t* seg_tags,
    char** out_error
);

OcctShapeHandle* occt_revolve_shape(
    const OcctShapeHandle* shape,
    const double axis_origin[3],
    const double axis_dir[3],
    double angle_rad,
    char** out_error
);

/// One hidden-line-projected curve in view coordinates (mm; x = up x toward_viewer, y = up).
typedef struct OcctProjCurveC {
    uint32_t kind;       // 0 = Line (p0 -> p1), 1 = Circle (center, radius), 2 = Arc (ccw a0 -> a1, p0/p1 = ends), 3 = Polyline
    uint32_t visible;    // 1 = visible, 0 = hidden
    double p0[2];
    double p1[2];
    double center[2];
    double radius;
    double a0;           // Arc: start angle (rad)
    double a1;           // Arc: end angle (rad), counter-clockwise from a0
    uint32_t pts_offset; // Polyline: first point index into points_xy
    uint32_t pts_count;  // Polyline: number of points
} OcctProjCurveC;

typedef struct OcctProjResultC {
    OcctProjCurveC* curves;
    size_t num_curves;
    double* points_xy;   // 2 * num_points
    size_t num_points;
} OcctProjResultC;

int occt_project_hlr(
    const OcctShapeHandle* const* shapes,
    size_t num_shapes,
    const double toward_viewer[3],
    const double up[3],
    double deflection_mm,
    OcctProjResultC* out,
    char** out_error
);

void occt_free_projection(OcctProjResultC* result);

/// A reference to an edge and what is known about it (`key == 0`: a new reference).
typedef struct OcctEdgePinC {
    uint32_t src;          // out: which input it answers
    uint32_t local_id;
    double midpoint_mm[3];
    uint64_t key;
    uint64_t faces[2];
    uint32_t siblings;     // edges between the same two faces
} OcctEdgePinC;

typedef struct OcctFacePinC {
    uint32_t local_id;
    double centroid_mm[3];
    double normal[3];      // planes only, else 0
    uint64_t key;
    int planar;
} OcctFacePinC;

/// Finds referenced edges. `only_key`: by persistent name only (searching other bodies).
/// An input may be answered by several edges (a split border) or none.
int occt_resolve_edges(const OcctShapeHandle* shape, const OcctEdgePinC* in, size_t n, int only_key,
                       OcctEdgePinC** out, size_t* out_n, char** out_error);
void occt_free_edge_pins(OcctEdgePinC* pins);
/// 1 = found (`pin` updated), 0 = not there.
int occt_resolve_face(const OcctShapeHandle* shape, OcctFacePinC* pin, int only_key);
int occt_has_solid(const OcctShapeHandle* shape);
/// Box around the shape: min x, y, z, max x, y, z.
int occt_bounds(const OcctShapeHandle* shape, double out[6]);

/// A curve in space: 0 = line a->b, 1 = arc a->b->c, 2 = circle (centre a, normal b, x axis c),
/// 3 = cubic Bezier a, b, c, d.
typedef struct OcctCurve3C {
    uint32_t kind;
    double a[3], b[3], c[3], d[3];
    double radius;
    uint64_t tag;
} OcctCurve3C;

/// Curves joined end to end into wires. Their names are the tags / the names of the edges.
OcctShapeHandle* occt_curves(const OcctCurve3C* curves, size_t n, char** out_error);
OcctShapeHandle* occt_edge_curves(const OcctShapeHandle* shape, const uint32_t* local_ids, size_t n, char** out_error);
OcctShapeHandle* occt_join_curves(const OcctShapeHandle* const* sets, size_t n, char** out_error);
/// The `index`-th border of a face (0 = outer); NULL without an error when there is none.
OcctShapeHandle* occt_face_border(const OcctShapeHandle* shape, uint32_t local_id, size_t index, char** out_error);
OcctShapeHandle* occt_point(const double at[3]);

OcctShapeHandle* occt_curves_extrude(const OcctShapeHandle* curves, const double from[3], const double along[3], uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_curves_revolve(const OcctShapeHandle* curves, const double axis_origin[3], const double axis_dir[3],
                                     double angle_rad, int symmetric, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_curves_sweep(const OcctShapeHandle* curves, const OcctShapeHandle* path, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_curves_fill(const OcctShapeHandle* curves, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_loft(const OcctShapeHandle* const* sections, size_t n, int solid, int ruled, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_offset_faces(const OcctShapeHandle* shape, const uint32_t* local_ids, size_t n, double distance_mm, uint64_t feature_id, char** out_error);
/// Hollows a solid out; the faces `local_ids` stay open (none = a closed hollow).
OcctShapeHandle* occt_shell(const OcctShapeHandle* solid, const uint32_t* local_ids, size_t n, double thickness_mm, int outside, uint64_t feature_id, char** out_error);
/// The shape moved like occt_transform_solid does, with names of its own (`mark` tells copies apart).
OcctShapeHandle* occt_place_copy(const OcctShapeHandle* shape, const double translation[3], const double rotation_rad[3], uint64_t mark, char** out_error);
OcctShapeHandle* occt_thicken(const OcctShapeHandle* surface, double thickness_mm, int symmetric, uint64_t feature_id, char** out_error);
/// `keep`: 0 = both sides, 1 = the side the tool's normal points to, 2 = the other.
OcctShapeHandle* occt_split(const OcctShapeHandle* target, const OcctShapeHandle* tool, int keep, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_plane_face(const double origin[3], const double u_axis[3], const double normal[3], double half_size_mm, uint64_t feature_id, char** out_error);
OcctShapeHandle* occt_sew(const OcctShapeHandle* const* shapes, size_t n, double tolerance_mm, char** out_error);
/// Solids and connected surfaces of a shape.
int occt_explode_bodies(const OcctShapeHandle* handle, OcctShapeHandle*** out, size_t* out_count, char** out_error);

/// A straight edge of a plate: `n` = outward normal of the face the wall folds towards, `o` =
/// away from the plate, both across the edge p0 -> p1.
typedef struct OcctSheetEdgeC {
    double p0[3], p1[3], n[3], o[3];
    double thickness_mm;
} OcctSheetEdgeC;
int occt_sheet_edge(const OcctShapeHandle* shape, uint32_t local_id, OcctSheetEdgeC* out, char** out_error);

typedef struct OcctBendC {
    double p0[3], p1[3];
    double angle_rad;      // > 0 folds towards the viewer of the pattern
    double radius_mm;
} OcctBendC;
/// Unfolds a sheet-metal solid into a flat plate on the XY plane, seen from +Z.
/// `local_face == 0`: the largest flat face stays put. `thickness_mm <= 0`: measured.
OcctShapeHandle* occt_unfold(const OcctShapeHandle* shape, uint32_t local_face, double thickness_mm, double k_factor,
                             uint64_t feature_id, OcctBendC** out_bends, size_t* out_n, double* out_thickness, char** out_error);
void occt_free_bends(OcctBendC* bends);

#ifdef __cplusplus
}
#endif
