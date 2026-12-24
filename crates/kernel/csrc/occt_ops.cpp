#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <Standard_Failure.hxx>
#include <gp_Pnt.hxx>
#include <gp_Dir.hxx>
#include <gp_Vec.hxx>
#include <gp_Pln.hxx>
#include <gp_Ax2.hxx>
#include <gp_Trsf.hxx>
#include <TopLoc_Location.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Compound.hxx>
#include <TopExp.hxx>
#include <TopTools_ShapeMapHasher.hxx>
#include <NCollection_IndexedMap.hxx>
#include <TopTools_IndexedDataMapOfShapeListOfShape.hxx>
#include <TopTools_ListOfShape.hxx>
#include <BRep_Builder.hxx>
#include <BRep_Tool.hxx>
#include <BRepBuilderAPI_MakeVertex.hxx>
#include <BRepBuilderAPI_Transform.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Common.hxx>
#include <BRepFilletAPI_MakeFillet.hxx>
#include <BRepFilletAPI_MakeChamfer.hxx>
#include <Bnd_Box.hxx>
#include <BRepBndLib.hxx>
#include <BRepExtrema_DistShapeShape.hxx>
#include <BRepAdaptor_Curve.hxx>
#include <BRepAdaptor_Surface.hxx>
#include <BRepPrimAPI_MakeCone.hxx>
#include <BRepClass3d_SolidClassifier.hxx>
#include <gp_Circ.hxx>
#include <gp_Cylinder.hxx>

#include <algorithm>
#include <cmath>
#include <vector>

extern "C" OcctShapeHandle* occt_combine_shapes(
    const OcctShapeHandle* base, const OcctShapeHandle* tool, int op_mode, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!base || !tool) { set_err(out_error, "Null shape handle passed to occt_combine_shapes."); return nullptr; }
    try {
        TopoDS_Shape result;
        // Face names of both operands, carried through the boolean and unify histories.
        NameMap names = naming::names_of(base);
        naming::merge_into(names, naming::names_of(tool));
        if (op_mode == 0) {
            TopoDS_Compound comp;
            BRep_Builder builder;
            builder.MakeCompound(comp);
            builder.Add(comp, base->shape);
            builder.Add(comp, tool->shape);
            result = comp;
        } else if (op_mode == 1) {
            BRepAlgoAPI_Fuse fuser(base->shape, tool->shape);
            fuser.SetRunParallel(true);
            fuser.Build();
            if (!fuser.IsDone()) { set_err(out_error, "OCCT Boolean Fuse (Add) failed."); return nullptr; }
            names = naming::propagate(names, fuser, fuser.Shape());
            result = naming::unify_named(fuser.Shape(), names);
        } else if (op_mode == 2) {
            BRepAlgoAPI_Cut cutter(base->shape, tool->shape);
            cutter.SetRunParallel(true);
            cutter.Build();
            if (!cutter.IsDone()) { set_err(out_error, "OCCT Boolean Cut (Remove) failed."); return nullptr; }
            names = naming::propagate(names, cutter, cutter.Shape());
            result = naming::unify_named(cutter.Shape(), names);
        } else if (op_mode == 3) {
            BRepAlgoAPI_Common common(base->shape, tool->shape);
            common.SetRunParallel(true);
            common.Build();
            if (!common.IsDone()) { set_err(out_error, "OCCT Boolean Intersect failed."); return nullptr; }
            names = naming::propagate(names, common, common.Shape());
            result = naming::unify_named(common.Shape(), names);
        } else {
            set_err(out_error, "Unknown op_mode in occt_combine_shapes.");
            return nullptr;
        }
        return naming::make_handle(result, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT boolean exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_combine_shapes.");
        return nullptr;
    }
}

extern "C" int occt_explode_solids(
    const OcctShapeHandle* handle, OcctShapeHandle*** out_solids, size_t* out_count, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!handle || !out_solids || !out_count) {
        set_err(out_error, "Null pointer passed to occt_explode_solids.");
        return 0;
    }
    *out_solids = nullptr;
    *out_count = 0;
    try {
        NCollection_IndexedMap<TopoDS_Shape, TopTools_ShapeMapHasher> solid_map;
        TopExp::MapShapes(handle->shape, TopAbs_SOLID, solid_map);
        size_t count = solid_map.Extent();
        if (count == 0) return 1;
        // Every solid shares the parent's (complete) face names.
        std::shared_ptr<const NameMap> names = handle->names
            ? handle->names
            : std::make_shared<const NameMap>(naming::names_of(handle));
        OcctShapeHandle** arr = new OcctShapeHandle*[count];
        for (int i = 1; i <= solid_map.Extent(); ++i) {
            arr[i - 1] = new OcctShapeHandle{solid_map(i), names};
        }
        *out_solids = arr;
        *out_count = count;
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT exception in explode_solids: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_explode_solids.");
        return 0;
    }
}

extern "C" void occt_free_shape_array(OcctShapeHandle** arr, size_t count) {
    if (!arr) return;
    for (size_t i = 0; i < count; ++i) delete arr[i];
    delete[] arr;
}

extern "C" int occt_shape_distance(const OcctShapeHandle* a, const OcctShapeHandle* b, double out[7], char** out_error) {
    if (out_error) *out_error = nullptr;
    if (!a || !b || !out) { set_err(out_error, "Null pointer passed to occt_shape_distance."); return 0; }
    try {
        BRepExtrema_DistShapeShape dist(a->shape, b->shape);
        if (!dist.IsDone() || dist.NbSolution() < 1) { set_err(out_error, "The distance could not be computed."); return 0; }
        const gp_Pnt p = dist.PointOnShape1(1), q = dist.PointOnShape2(1);
        const double v[7] = {dist.Value(), p.X(), p.Y(), p.Z(), q.X(), q.Y(), q.Z()};
        std::copy(v, v + 7, out);
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT distance exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_shape_distance.");
        return 0;
    }
}

extern "C" int occt_shapes_intersect_or_touch(const OcctShapeHandle* a, const OcctShapeHandle* b) {
    if (!a || !b) return 0;
    try {
        Bnd_Box b1, b2;
        BRepBndLib::Add(a->shape, b1);
        BRepBndLib::Add(b->shape, b2);
        if (b1.IsVoid() || b2.IsVoid()) return 0;
        if (b1.IsOut(b2)) return 0;
        BRepExtrema_DistShapeShape dist(a->shape, b->shape);
        dist.Perform();
        if (dist.IsDone() && dist.Value() <= 1e-4) return 1;
        return 0;
    } catch (...) {
        return 0;
    }
}

static bool is_seam_edge(const TopoDS_Edge& edge, const TopTools_IndexedDataMapOfShapeListOfShape& edge_face_map) {
    if (edge_face_map.Contains(edge)) {
        const TopTools_ListOfShape& fl = edge_face_map.FindFromKey(edge);
        if (!fl.IsEmpty()) {
            const TopoDS_Face& f0 = TopoDS::Face(fl.First());
            bool all_same_face = true;
            for (TopTools_ListOfShape::Iterator it(fl); it.More(); it.Next()) {
                if (!it.Value().IsSame(f0)) { all_same_face = false; break; }
            }
            if (all_same_face && BRep_Tool::IsClosed(edge, f0)) {
                return true;
            }
        }
    }
    return false;
}

/// How far (mm) an edge may be from the recorded midpoint and still be the same edge: the
/// midpoint comes from the display mesh, which cuts corners on curves.
static constexpr Standard_Real EDGE_REF_TOLERANCE_MM = 0.2;

/// Resolves an edge reference: the stable local id first (ids survive upstream edits), then the
/// non-seam edge through the recorded midpoint (references from before the edge existed under
/// that id, e.g. a shape with no recorded names). Null when the edge is gone: another edge
/// further away is never taken instead.
static TopoDS_Edge find_matching_edge(const naming::SubIds& ids, uint32_t local_edge_index, const double midpoint_mm[3]) {
    int by_id = ids.edge_index_of_id(local_edge_index);
    if (by_id > 0) return TopoDS::Edge(ids.edges(by_id));

    const TopoDS_Shape target = BRepBuilderAPI_MakeVertex(gp_Pnt(midpoint_mm[0], midpoint_mm[1], midpoint_mm[2])).Shape();
    Standard_Real min_dist = EDGE_REF_TOLERANCE_MM;
    TopoDS_Edge best;
    for (int i = 1; i <= ids.edges.Extent(); ++i) {
        if (ids.edge_ids[i - 1] == 0) continue; // degenerated / seam
        BRepExtrema_DistShapeShape d(target, ids.edges(i));
        if (d.IsDone() && d.Value() <= min_dist) {
            min_dist = d.Value();
            best = TopoDS::Edge(ids.edges(i));
        }
    }
    return best;
}

/// What an edge feature could not do although it built: edges that are gone or refused the size.
static void note_skipped_edges(char** out_error, size_t total, size_t gone, size_t refused, const char* size_name) {
    std::string msg;
    if (gone > 0) msg = std::to_string(gone) + " of its " + std::to_string(total) + " edges no longer exist; edit the feature and pick them again";
    if (refused > 0) {
        if (!msg.empty()) msg += "; ";
        msg += std::string("the ") + size_name + " does not fit " + std::to_string(refused) + " of its " + std::to_string(total) + " edges; use a smaller one";
    }
    if (!msg.empty()) set_err(out_error, msg);
}

/// Edges of `edges` that are gone from the shape.
static size_t count_gone(const naming::SubIds& ids, const OcctEdgeRefC* edges, size_t num_edges) {
    size_t gone = 0;
    for (size_t i = 0; i < num_edges; ++i) gone += find_matching_edge(ids, edges[i].local_edge_index, edges[i].midpoint_mm).IsNull();
    return gone;
}

static std::string mm_text(double v) {
    std::string t = std::to_string(v);
    t.erase(t.find_last_not_of('0') + 1);
    if (!t.empty() && t.back() == '.') t.pop_back();
    return t + " mm";
}

extern "C" OcctShapeHandle* occt_fillet_edges(
    const OcctShapeHandle* shape, const OcctEdgeRefC* edges, size_t num_edges, double radius_mm,
    uint64_t feature_id, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape || !edges || num_edges == 0) { set_err(out_error, "Invalid arguments to occt_fillet_edges."); return nullptr; }
    if (radius_mm < 0.01) radius_mm = 0.01;
    try {
        const SubName feat = naming::feature_name(feature_id);
        const NameMap in_names = naming::names_of(shape);
        const naming::SubIds ids = naming::compute_ids(shape->shape, in_names);
        const size_t gone = count_gone(ids, edges, num_edges);
        if (gone == num_edges) { set_err(out_error, "None of its edges exist any more; edit the feature and pick them again"); return nullptr; }
        size_t refused = 0;

        bool multi_ok = false;
        TopoDS_Shape result_shape;
        NameMap result_names;

        try {
            BRepFilletAPI_MakeFillet mk(shape->shape);
            std::vector<std::pair<TopoDS_Shape, SubName>> blend_names;
            for (size_t i = 0; i < num_edges; ++i) {
                TopoDS_Edge edge = find_matching_edge(ids, edges[i].local_edge_index, edges[i].midpoint_mm);
                if (edge.IsNull()) continue;
                mk.Add(radius_mm, edge);
                if (const SubName* en = ids.edge_name(edge)) blend_names.push_back({edge, naming::derive(feat, naming::ROLE_FILLET, en->key)});
            }
            if (!blend_names.empty() || mk.NbContours() > 0) {
                mk.Build();
                if (mk.IsDone() && !mk.Shape().IsNull()) {
                    result_shape = mk.Shape();
                    result_names = naming::propagate(in_names, mk, result_shape);
                    naming::name_generated(result_names, mk, blend_names, result_shape);
                    multi_ok = true;
                }
            }
        } catch (...) {
            multi_ok = false;
        }

        if (!multi_ok) {
            TopoDS_Shape cur = shape->shape;
            NameMap cur_names = in_names;
            size_t success_count = 0;
            for (size_t i = 0; i < num_edges; ++i) {
                naming::SubIds cur_ids = naming::compute_ids(cur, cur_names);
                TopoDS_Edge edge = find_matching_edge(cur_ids, edges[i].local_edge_index, edges[i].midpoint_mm);
                if (edge.IsNull()) continue;

                const size_t built_before = success_count;
                try {
                    BRepFilletAPI_MakeFillet mk(cur);
                    mk.Add(radius_mm, edge);
                    mk.Build();
                    if (mk.IsDone() && !mk.Shape().IsNull()) {
                        TopoDS_Shape next = mk.Shape();
                        NameMap next_names = naming::propagate(cur_names, mk, next);
                        if (const SubName* en = cur_ids.edge_name(edge)) {
                            naming::name_generated(next_names, mk, {{edge, naming::derive(feat, naming::ROLE_FILLET, en->key)}}, next);
                        }
                        naming::resolve_faces(next, next_names);
                        cur = next;
                        cur_names = std::move(next_names);
                        success_count++;
                    }
                } catch (...) {
                }
                if (success_count == built_before) refused++;
            }
            if (success_count == 0) {
                set_err(out_error, "The radius " + mm_text(radius_mm) + " does not fit these edges; use a smaller one");
                return nullptr;
            }
            result_shape = cur;
            result_names = std::move(cur_names);
        }

        note_skipped_edges(out_error, num_edges, gone, refused, "radius");
        fix_volume_orientation(result_shape);
        return naming::make_handle(result_shape, std::move(result_names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT fillet exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_fillet_edges.");
        return nullptr;
    }
}

static bool apply_single_edge_chamfer(
    const TopoDS_Shape& in_shape,
    const TopoDS_Edge& edge,
    int mode,
    double d1,
    double d2,
    double angle_deg,
    TopoDS_Shape& out_shape,
    const NameMap& in_names,
    NameMap& out_names,
    const SubName& chamfer_name
) {
    if (in_shape.IsNull() || edge.IsNull()) return false;
    auto finish = [&](BRepFilletAPI_MakeChamfer& mk) {
        out_shape = mk.Shape();
        out_names = naming::propagate(in_names, mk, out_shape);
        naming::name_generated(out_names, mk, {{edge, chamfer_name}}, out_shape);
    };
    TopTools_IndexedDataMapOfShapeListOfShape edge_face_map;
    TopExp::MapShapesAndAncestors(in_shape, TopAbs_EDGE, TopAbs_FACE, edge_face_map);

    std::vector<TopoDS_Face> candidate_faces;
    if (edge_face_map.Contains(edge)) {
        const TopTools_ListOfShape& fl = edge_face_map.FindFromKey(edge);
        for (TopTools_ListOfShape::Iterator it(fl); it.More(); it.Next()) {
            candidate_faces.push_back(TopoDS::Face(it.Value()));
        }
    }

    // Sort candidate faces by surface area descending
    std::sort(candidate_faces.begin(), candidate_faces.end(), [](const TopoDS_Face& a, const TopoDS_Face& b) {
        GProp_GProps sa, sb;
        BRepGProp::SurfaceProperties(a, sa);
        BRepGProp::SurfaceProperties(b, sb);
        return sa.Mass() > sb.Mass();
    });

    double angle_rad = angle_deg * (3.14159265358979323846 / 180.0);

    // Strategy A (for mode == 0): try mk.Add(d1, edge) without reference face first
    if (mode == 0) {
        try {
            BRepFilletAPI_MakeChamfer mk(in_shape);
            mk.Add(d1, edge);
            mk.Build();
            if (mk.IsDone() && !mk.Shape().IsNull()) {
                finish(mk);
                return true;
            }
        } catch (const Standard_Failure&) {
        } catch (...) {
        }
    }

    // Strategy B: Try with each candidate ref_face
    for (size_t fi = 0; fi < candidate_faces.size(); ++fi) {
        const auto& ref_face = candidate_faces[fi];
        try {
            BRepFilletAPI_MakeChamfer mk(in_shape);
            if (mode == 0) {
                mk.Add(d1, d1, edge, ref_face);
            } else if (mode == 1) {
                mk.Add(d1, d2, edge, ref_face);
            } else if (mode == 2) {
                mk.AddDA(d1, angle_rad, edge, ref_face);
            }
            mk.Build();
            if (mk.IsDone() && !mk.Shape().IsNull()) {
                finish(mk);
                return true;
            }
        } catch (const Standard_Failure&) {
        } catch (...) {
        }

        if (mode == 1) {
            try {
                BRepFilletAPI_MakeChamfer mk(in_shape);
                mk.Add(d2, d1, edge, ref_face);
                mk.Build();
                if (mk.IsDone() && !mk.Shape().IsNull()) {
                    finish(mk);
                    return true;
                }
            } catch (const Standard_Failure&) {
            } catch (...) {
            }
        }
    }

    // Strategy C (fallback for mode == 1 if asymmetric face chamfer fails): try symmetric fallback
    if (mode == 1) {
        try {
            BRepFilletAPI_MakeChamfer mk(in_shape);
            mk.Add(d1 < d2 ? d1 : d2, edge);
            mk.Build();
            if (mk.IsDone() && !mk.Shape().IsNull()) {
                finish(mk);
                return true;
            }
        } catch (const Standard_Failure&) {
        } catch (...) {
        }
    }

    return false;
}

// Chamfers a circular hole rim by cutting a cone frustum: `d_radial` along the planar face,
// `d_axial` down the hole. Unlike BRepFilletAPI_MakeChamfer this works when the chamfer is as
// deep as (or deeper than) the hole wall: the cone runs out of the far side and simply enlarges
// that opening. Only applies to a circle edge between a planar face normal to
// the circle axis and a coaxial cylinder of the same radius with material outside it (a hole).
static bool chamfer_hole_by_cone_cut(
    const TopoDS_Shape& in_shape, const TopoDS_Edge& edge,
    double d_radial, double d_axial, TopoDS_Shape& out_shape,
    const NameMap& in_names, NameMap& out_names, const SubName& chamfer_name
) {
    if (in_shape.IsNull() || edge.IsNull() || d_radial <= 1e-6 || d_axial <= 1e-6) return false;
    try {
        BRepAdaptor_Curve bc(edge);
        if (bc.GetType() != GeomAbs_Circle) return false;
        gp_Circ circ = bc.Circle();
        const double r = circ.Radius();
        const gp_Pnt center = circ.Location();
        const gp_Dir axis = circ.Axis().Direction();

        TopTools_IndexedDataMapOfShapeListOfShape edge_face_map;
        TopExp::MapShapesAndAncestors(in_shape, TopAbs_EDGE, TopAbs_FACE, edge_face_map);
        if (!edge_face_map.Contains(edge)) return false;
        bool has_plane = false;
        TopoDS_Face cyl_face;
        for (TopTools_ListOfShape::Iterator it(edge_face_map.FindFromKey(edge)); it.More(); it.Next()) {
            const TopoDS_Face& f = TopoDS::Face(it.Value());
            BRepAdaptor_Surface su(f, false);
            if (su.GetType() == GeomAbs_Plane) {
                if (std::fabs(su.Plane().Axis().Direction().Dot(axis)) > 1.0 - 1e-6) has_plane = true;
            } else if (su.GetType() == GeomAbs_Cylinder) {
                gp_Cylinder cy = su.Cylinder();
                gp_Vec off(cy.Axis().Location(), center);
                double lateral = off.Crossed(gp_Vec(axis)).Magnitude();
                if (std::fabs(cy.Axis().Direction().Dot(axis)) > 1.0 - 1e-6
                    && std::fabs(cy.Radius() - r) < 1e-6 * std::max(1.0, r) && lateral < 1e-6 * std::max(1.0, r)) {
                    cyl_face = f;
                }
            }
        }
        if (!has_plane || cyl_face.IsNull()) return false;

        // Direction from the rim into the hole: towards the cylinder wall's centre of mass.
        GProp_GProps cprops;
        BRepGProp::SurfaceProperties(cyl_face, cprops);
        double along = gp_Vec(center, cprops.CentreOfMass()).Dot(gp_Vec(axis));
        if (std::fabs(along) < 1e-9) return false;
        gp_Dir dir_in = along > 0.0 ? axis : axis.Reversed();

        // Material must sit outside the cylinder just below the rim (a hole, not a boss).
        gp_Dir radial_dir;
        {
            gp_Vec rv(center, bc.Value(bc.FirstParameter()));
            if (rv.Magnitude() < 1e-12) return false;
            radial_dir = gp_Dir(rv);
        }
        double probe = std::min(0.05, 0.25 * std::min(d_radial, d_axial));
        gp_Pnt probe_pt = center.Translated(gp_Vec(dir_in) * probe).Translated(gp_Vec(radial_dir) * (r + probe));
        BRepClass3d_SolidClassifier classifier(in_shape, probe_pt, 1e-7);
        if (classifier.State() != TopAbs_IN) return false;

        // Frustum: radius r + d_radial at the rim, r at depth d_axial (slope d_radial / d_axial),
        // extended slightly outside the rim and past the depth so no faces are coincident.
        double slope = d_radial / d_axial;
        double m_top = std::min(0.25 * d_axial, 0.5);
        double m_bot = std::min(0.25 * d_axial, 0.5 * r / slope);
        double r_top = r + d_radial + slope * m_top;
        double r_bot = r - slope * m_bot;
        double height = m_top + d_axial + m_bot;
        gp_Pnt base = center.Translated(gp_Vec(dir_in) * -m_top);
        BRepPrimAPI_MakeCone cone(gp_Ax2(base, dir_in), r_top, std::max(r_bot, 1e-4), height);
        cone.Build();
        if (!cone.IsDone()) return false;

        // The conical face is the chamfer face: it takes the chamfer's name.
        NameMap names = in_names;
        int k = 0;
        for (TopExp_Explorer ex(cone.Shape(), TopAbs_FACE); ex.More(); ex.Next(), ++k) {
            BRepAdaptor_Surface cs(TopoDS::Face(ex.Current()), false);
            put_name(names, ex.Current(), cs.GetType() == GeomAbs_Cone ? chamfer_name : naming::derive(chamfer_name, naming::ROLE_DUP, k));
        }
        BRepAlgoAPI_Cut cutter(in_shape, cone.Shape());
        cutter.Build();
        if (!cutter.IsDone() || cutter.Shape().IsNull()) return false;
        names = naming::propagate(names, cutter, cutter.Shape());
        TopoDS_Shape res = naming::unify_named(cutter.Shape(), names);

        NCollection_IndexedMap<TopoDS_Shape, TopTools_ShapeMapHasher> solids;
        TopExp::MapShapes(res, TopAbs_SOLID, solids);
        if (solids.Extent() == 0) return false;
        GProp_GProps before, after;
        BRepGProp::VolumeProperties(in_shape, before);
        BRepGProp::VolumeProperties(res, after);
        if (!(std::fabs(after.Mass()) < std::fabs(before.Mass()) - 1e-9)) return false;
        out_shape = res;
        out_names = std::move(names);
        return true;
    } catch (...) {
        return false;
    }
}

extern "C" OcctShapeHandle* occt_chamfer_edges(
    const OcctShapeHandle* shape, const OcctEdgeRefC* edges, size_t num_edges,
    int mode, double dist1_mm, double dist2_mm, int flip_direction, uint64_t feature_id, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape || !edges || num_edges == 0) { set_err(out_error, "Invalid arguments to occt_chamfer_edges."); return nullptr; }
    if (dist1_mm < 0.01) dist1_mm = 0.01;
    if (dist2_mm < 0.01) dist2_mm = 0.01;

    try {
        const SubName feat = naming::feature_name(feature_id);
        const NameMap in_names = naming::names_of(shape);
        const naming::SubIds ids = naming::compute_ids(shape->shape, in_names);
        const size_t gone = count_gone(ids, edges, num_edges);
        if (gone == num_edges) { set_err(out_error, "None of its edges exist any more; edit the feature and pick them again"); return nullptr; }
        size_t refused = 0;
        TopTools_IndexedDataMapOfShapeListOfShape edge_face_map;
        TopExp::MapShapesAndAncestors(shape->shape, TopAbs_EDGE, TopAbs_FACE, edge_face_map);

        bool multi_ok = false;
        TopoDS_Shape result_shape;
        NameMap result_names;
        std::vector<std::pair<TopoDS_Shape, SubName>> chamfer_names;

        // Strategy 1: First try adding all matched edges into a single BRepFilletAPI_MakeChamfer
        try {
            BRepFilletAPI_MakeChamfer mk(shape->shape);
            size_t added = 0;
            for (size_t i = 0; i < num_edges; ++i) {
                TopoDS_Edge edge = find_matching_edge(ids, edges[i].local_edge_index, edges[i].midpoint_mm);
                if (!edge.IsNull()) {
                    if (const SubName* en = ids.edge_name(edge)) chamfer_names.push_back({edge, naming::derive(feat, naming::ROLE_CHAMFER, en->key)});
                    std::vector<TopoDS_Face> cand_faces;
                    if (edge_face_map.Contains(edge)) {
                        for (TopTools_ListOfShape::Iterator it(edge_face_map.FindFromKey(edge)); it.More(); it.Next()) {
                            cand_faces.push_back(TopoDS::Face(it.Value()));
                        }
                        std::sort(cand_faces.begin(), cand_faces.end(), [](const TopoDS_Face& a, const TopoDS_Face& b) {
                            GProp_GProps sa, sb;
                            BRepGProp::SurfaceProperties(a, sa);
                            BRepGProp::SurfaceProperties(b, sb);
                            return sa.Mass() > sb.Mass();
                        });
                    }

                    if (!cand_faces.empty()) {
                        TopoDS_Face best_face = cand_faces[0];
                        if (flip_direction && cand_faces.size() > 1) {
                            best_face = cand_faces[1];
                        }
                        if (mode == 0) {
                            mk.Add(dist1_mm, edge);
                            added++;
                        } else if (mode == 1) {
                            mk.Add(dist1_mm, dist2_mm, edge, best_face);
                            added++;
                        }
                    } else if (mode == 0) {
                        mk.Add(dist1_mm, edge);
                        added++;
                    }
                }
            }
            if (added > 0) {
                mk.Build();
                if (mk.IsDone() && !mk.Shape().IsNull()) {
                    result_shape = mk.Shape();
                    result_names = naming::propagate(in_names, mk, result_shape);
                    naming::name_generated(result_names, mk, chamfer_names, result_shape);
                    multi_ok = true;
                }
            }
        } catch (...) {
            multi_ok = false;
        }

        // Strategy 2: If multi-edge build fails, fall back to applying sequentially one edgeRef at a time!
        if (!multi_ok) {
            TopoDS_Shape cur = shape->shape;
            NameMap cur_names = in_names;
            size_t success_count = 0;
            for (size_t i = 0; i < num_edges; ++i) {
                naming::SubIds cur_ids = naming::compute_ids(cur, cur_names);
                TopoDS_Edge e = find_matching_edge(cur_ids, edges[i].local_edge_index, edges[i].midpoint_mm);
                if (e.IsNull()) continue;
                const SubName* en = cur_ids.edge_name(e);
                const SubName chamfer_name = naming::derive(feat, naming::ROLE_CHAMFER, en ? en->key : 0);

                double d1 = dist1_mm;
                double d2 = dist2_mm;
                if (flip_direction && mode == 1) {
                    std::swap(d1, d2);
                }

                TopoDS_Shape next_shape;
                NameMap next_names;
                // d1 runs along the planar face, d2 down the hole (already swapped by flip).
                double d_radial = d1;
                double d_axial = (mode == 1) ? d2 : d1;
                if (apply_single_edge_chamfer(cur, e, mode, d1, d2, 45.0, next_shape, cur_names, next_names, chamfer_name)
                    || chamfer_hole_by_cone_cut(cur, e, d_radial, d_axial, next_shape, cur_names, next_names, chamfer_name)) {
                    naming::resolve_faces(next_shape, next_names);
                    cur = next_shape;
                    cur_names = std::move(next_names);
                    success_count++;
                } else {
                    refused++;
                }
            }
            if (success_count == 0) {
                set_err(out_error, "The distance " + mm_text(dist1_mm) + " does not fit these edges; use a smaller one");
                return nullptr;
            }
            result_shape = cur;
            result_names = std::move(cur_names);
        }

        note_skipped_edges(out_error, num_edges, gone, refused, "distance");
        fix_volume_orientation(result_shape);
        return naming::make_handle(result_shape, std::move(result_names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT chamfer exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_chamfer_edges.");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_mirror_shape(
    const OcctShapeHandle* shape, const double plane_origin[3],
    const double plane_normal[3], const double plane_u_axis[3], char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape) { set_err(out_error, "Null shape passed to occt_mirror_shape."); return nullptr; }
    try {
        gp_Pnt org(plane_origin[0], plane_origin[1], plane_origin[2]);
        gp_Dir n_dir(plane_normal[0], plane_normal[1], plane_normal[2]);
        gp_Dir u_dir(plane_u_axis[0], plane_u_axis[1], plane_u_axis[2]);
        gp_Ax2 ax2(org, n_dir, u_dir);
        gp_Trsf trsf;
        trsf.SetMirror(ax2);
        BRepBuilderAPI_Transform xform(shape->shape, trsf, true);
        TopoDS_Shape mirrored = xform.Shape();
        // Mirror copies get names of their own, so a merged mirror never duplicates a name.
        NameMap names = naming::remap_transform(naming::names_of(shape), xform, naming::ROLE_MIRROR);
        fix_volume_orientation(mirrored);
        return naming::make_handle(mirrored, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT mirror exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_mirror_shape.");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_make_compound(
    const OcctShapeHandle* const* shapes, size_t num_shapes, char** out_error
) {
    if (out_error) *out_error = nullptr;
    try {
        TopoDS_Compound comp;
        BRep_Builder builder;
        builder.MakeCompound(comp);
        NameMap names;
        for (size_t i = 0; i < num_shapes; ++i) {
            if (shapes[i]) {
                builder.Add(comp, shapes[i]->shape);
                naming::merge_into(names, naming::names_of(shapes[i]));
            }
        }
        return naming::make_handle(comp, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT compound exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_make_compound.");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_extrude_face_ref(
    const OcctShapeHandle* part_shape, uint32_t local_face_index,
    const double centroid_mm[3], const double normal_hint[3],
    double depth_mm, int symmetric, uint64_t feature_id, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!part_shape) {
        set_err(out_error, "Null part shape passed to occt_extrude_face_ref.");
        return nullptr;
    }
    if (std::fabs(depth_mm) < 1e-6) {
        set_err(out_error, "Extrude depth must be non-zero.");
        return nullptr;
    }

    try {
        const NameMap part_names = naming::names_of(part_shape);
        const naming::SubIds ids = naming::compute_ids(part_shape->shape, part_names);
        const naming::ShapeIndex& face_map = ids.faces;

        gp_Pnt target_com(centroid_mm[0], centroid_mm[1], centroid_mm[2]);
        gp_Dir target_norm(normal_hint[0], normal_hint[1], normal_hint[2]);

        TopoDS_Face best_face;
        Standard_Real min_dist = 1e9;

        // The stable face id first, then the planar face nearest the recorded centroid.
        uint32_t local_id = local_face_index >= 10000 ? local_face_index % 10000 : local_face_index;
        if (int fi = ids.face_index_of_id(local_id); fi > 0) {
            const TopoDS_Face& f = TopoDS::Face(face_map(fi));
            BRepAdaptor_Surface surf(f, false);
            if (surf.GetType() == GeomAbs_Plane) best_face = f;
        }

        if (best_face.IsNull()) for (int i = 1; i <= face_map.Extent(); ++i) {
            const TopoDS_Face& f = TopoDS::Face(face_map(i));
            BRepAdaptor_Surface surf(f, false);
            if (surf.GetType() != GeomAbs_Plane) continue;

            GProp_GProps sprops;
            BRepGProp::SurfaceProperties(f, sprops);
            gp_Pnt com = sprops.CentreOfMass();
            gp_Dir norm = surf.Plane().Axis().Direction();
            if (f.Orientation() == TopAbs_REVERSED) norm.Reverse();

            double dot = norm.Dot(target_norm);
            double dist = com.Distance(target_com);
            if (dot > 0.9 && dist < 5.0) {
                if (dist < min_dist) {
                    min_dist = dist;
                    best_face = f;
                }
            }
        }

        if (best_face.IsNull()) {
            set_err(out_error, "Planar face matching FaceRef not found in part body.");
            return nullptr;
        }

        BRepAdaptor_Surface surf(best_face, false);
        gp_Dir n_dir = surf.Plane().Axis().Direction();
        if (best_face.Orientation() == TopAbs_REVERSED) n_dir.Reverse();

        gp_Vec prism_vec(n_dir.X() * depth_mm, n_dir.Y() * depth_mm, n_dir.Z() * depth_mm);
        // Side faces are named from the part's edge names, caps from the picked face's name.
        const SubName feat = naming::feature_name(feature_id);
        std::vector<std::pair<TopoDS_Shape, uint64_t>> edge_tags;
        for (TopExp_Explorer ex(best_face, TopAbs_EDGE); ex.More(); ex.Next()) {
            if (const SubName* en = ids.edge_name(ex.Current())) edge_tags.push_back({ex.Current(), en->key});
        }
        uint64_t face_tag = 0;
        if (auto it = part_names.find(best_face); it != part_names.end()) face_tag = it->second.key;
        TopoDS_Shape face_to_sweep = best_face;
        if (symmetric) {
            gp_Trsf sym_trsf;
            sym_trsf.SetTranslation(prism_vec * -0.5);
            BRepBuilderAPI_Transform xform(face_to_sweep, sym_trsf, true);
            face_to_sweep = xform.Shape();
            edge_tags = naming::remap_edge_tags(edge_tags, xform);
        }

        BRepPrimAPI_MakePrism prism_maker(face_to_sweep, prism_vec, true);
        prism_maker.Build();
        if (!prism_maker.IsDone()) {
            set_err(out_error, "BRepPrimAPI_MakePrism failed for face extrude.");
            return nullptr;
        }
        TopoDS_Shape res = prism_maker.Shape();
        NameMap names = naming::name_sweep(prism_maker, edge_tags, naming::derive(feat, naming::ROLE_FACE_SIDE, 0), face_tag, res);
        fix_volume_orientation(res);
        res = naming::unify_named(res, names);
        return naming::make_handle(res, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT face extrude exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_extrude_face_ref.");
        return nullptr;
    }
}


extern "C" OcctShapeHandle* occt_transform_solid(
    const OcctShapeHandle* shape,
    const double translation[3],
    const double rotation_rad[3],
    char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape) {
        set_err(out_error, "Null shape passed to occt_transform_solid.");
        return nullptr;
    }
    try {
        gp_Trsf trsf;
        gp_Vec t_vec(translation[0], translation[1], translation[2]);
        trsf.SetTranslation(t_vec);

        if (rotation_rad && (std::fabs(rotation_rad[0]) > 1e-9 || std::fabs(rotation_rad[1]) > 1e-9 || std::fabs(rotation_rad[2]) > 1e-9)) {
            gp_Trsf rot_x, rot_y, rot_z;
            rot_x.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(1,0,0)), rotation_rad[0]);
            rot_y.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(0,1,0)), rotation_rad[1]);
            rot_z.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(0,0,1)), rotation_rad[2]);
            gp_Trsf rot = rot_z * rot_y * rot_x;
            trsf = trsf * rot;
        }

        BRepBuilderAPI_Transform xform(shape->shape, trsf, true);
        TopoDS_Shape res = xform.Shape();
        NameMap names = naming::remap_transform(naming::names_of(shape), xform, 0);
        fix_volume_orientation(res);
        return naming::make_handle(res, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT transform exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_transform_solid.");
        return nullptr;
    }
}

// Instance `shape` under an extra location (shares the TShape; used for assembly-style STEP
// fixtures with nested transforms). Rotation: Rz * Ry * Rx, applied before the translation.
extern "C" OcctShapeHandle* occt_locate_shape(
    const OcctShapeHandle* shape,
    const double translation[3],
    const double rotation_rad[3],
    char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape) {
        set_err(out_error, "Null shape passed to occt_locate_shape.");
        return nullptr;
    }
    try {
        gp_Trsf trsf;
        trsf.SetTranslation(gp_Vec(translation[0], translation[1], translation[2]));
        gp_Trsf rot_x, rot_y, rot_z;
        rot_x.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(1,0,0)), rotation_rad[0]);
        rot_y.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(0,1,0)), rotation_rad[1]);
        rot_z.SetRotation(gp_Ax1(gp_Pnt(0,0,0), gp_Dir(0,0,1)), rotation_rad[2]);
        trsf = trsf * (rot_z * rot_y * rot_x);
        TopoDS_Shape moved = shape->shape.Moved(TopLoc_Location(trsf));
        return naming::make_handle(moved, naming::remap_moved(naming::names_of(shape), shape->shape, moved));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT locate exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_locate_shape.");
        return nullptr;
    }
}
