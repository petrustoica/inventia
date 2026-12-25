// Lofts and surfaces: curves joined into wires, surfaces made from them, cuts, offsets,
// thickening and sewing.
#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <BRepCheck_Analyzer.hxx>
#include <BRepClass3d_SolidClassifier.hxx>
#include <BRepClass_FaceClassifier.hxx>
#include <Bnd_Box.hxx>
#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Splitter.hxx>
#include <BRepBndLib.hxx>
#include <BRepBuilderAPI_Copy.hxx>
#include <BRepBuilderAPI_FindPlane.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepBuilderAPI_MakeSolid.hxx>
#include <BRepBuilderAPI_MakeVertex.hxx>
#include <BRepBuilderAPI_MakeWire.hxx>
#include <BRepBuilderAPI_Sewing.hxx>
#include <BRepBuilderAPI_TransitionMode.hxx>
#include <BRepExtrema_DistShapeShape.hxx>
#include <BRepLProp_SLProps.hxx>
#include <BRepOffsetAPI_MakeFilling.hxx>
#include <BRepOffsetAPI_MakeOffsetShape.hxx>
#include <BRepOffsetAPI_MakePipe.hxx>
#include <BRepOffsetAPI_MakePipeShell.hxx>
#include <BRepOffsetAPI_MakeThickSolid.hxx>
#include <BRepOffsetAPI_ThruSections.hxx>
#include <BRepOffset_MakeOffset.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepPrimAPI_MakeRevol.hxx>
#include <BRepTools.hxx>
#include <BRep_Builder.hxx>
#include <GC_MakeArcOfCircle.hxx>
#include <Geom_BezierCurve.hxx>
#include <TColgp_Array1OfPnt.hxx>
#include <Standard_Failure.hxx>
#include <TopoDS_Compound.hxx>
#include <TopoDS_Shell.hxx>
#include <TopoDS_Vertex.hxx>
#include <TopoDS_Wire.hxx>
#include <gp_Ax1.hxx>
#include <gp_Ax2.hxx>
#include <gp_Ax3.hxx>
#include <gp_Circ.hxx>
#include <gp_Pln.hxx>
#include <gp_Trsf.hxx>

namespace {

using Tagged = std::pair<TopoDS_Shape, uint64_t>;

gp_Pnt pnt(const double p[3]) { return gp_Pnt(p[0], p[1], p[2]); }
gp_Dir dir(const double p[3]) { return gp_Dir(p[0], p[1], p[2]); }

/// Runs `f`, turning exceptions into an error that starts with `what`.
template <class F>
OcctShapeHandle* guarded(const char* what, char** out_error, F f) {
    if (out_error) *out_error = nullptr;
    try {
        return f();
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string(what) + " failed: " + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
    } catch (...) {
        set_err(out_error, std::string(what) + " failed.");
    }
    return nullptr;
}

OcctShapeHandle* fail(char** out_error, const std::string& msg) {
    set_err(out_error, msg);
    return nullptr;
}

/// Joins edges end to end. The names of a curve handle are those of its edges.
OcctShapeHandle* chain(std::vector<Tagged> edges, char** out_error) {
    if (edges.empty()) return fail(out_error, "There are no curves to work with");
    constexpr double TOL = 1e-3;
    struct Item { TopoDS_Edge e; uint64_t tag; gp_Pnt a, b; bool closed; bool used = false; };
    std::vector<Item> items;
    for (auto& t : edges) {
        const TopoDS_Edge e = TopoDS::Edge(t.first);
        BRepAdaptor_Curve c(e);
        Item it{e, t.second, c.Value(c.FirstParameter()), c.Value(c.LastParameter()), false};
        it.closed = it.a.Distance(it.b) < 1e-7;
        items.push_back(it);
    }
    auto degree = [&](const gp_Pnt& p) {
        int k = 0;
        for (const Item& i : items) if (!i.closed) k += (i.a.Distance(p) < TOL) + (i.b.Distance(p) < TOL);
        return k;
    };
    std::vector<TopoDS_Wire> wires;
    NameMap names;
    for (;;) {
        // An open chain starts at one of its ends.
        int first = -1;
        for (size_t i = 0; i < items.size(); ++i) {
            if (items[i].used) continue;
            if (first < 0) first = static_cast<int>(i);
            if (!items[i].closed && (degree(items[i].a) == 1 || degree(items[i].b) == 1)) { first = static_cast<int>(i); break; }
        }
        if (first < 0) break;
        std::vector<size_t> order{static_cast<size_t>(first)};
        items[first].used = true;
        if (!items[first].closed) {
            gp_Pnt end = degree(items[first].b) == 1 && degree(items[first].a) > 1 ? items[first].a : items[first].b;
            for (bool grew = true; grew;) {
                grew = false;
                for (size_t i = 0; i < items.size() && !grew; ++i) {
                    if (items[i].used || items[i].closed) continue;
                    if (items[i].a.Distance(end) < TOL) end = items[i].b;
                    else if (items[i].b.Distance(end) < TOL) end = items[i].a;
                    else continue;
                    items[i].used = grew = true;
                    order.push_back(i);
                }
            }
        }
        BRepBuilderAPI_MakeWire mk;
        for (size_t i : order) {
            mk.Add(items[i].e);
            if (mk.IsDone()) names[mk.Edge()] = SubName{items[i].tag, 0};
        }
        if (!mk.IsDone()) return fail(out_error, "The curves do not join up end to end");
        wires.push_back(mk.Wire());
    }
    if (wires.size() == 1) return new OcctShapeHandle{wires[0], std::make_shared<const NameMap>(std::move(names))};
    TopoDS_Compound comp;
    BRep_Builder b;
    b.MakeCompound(comp);
    for (const auto& w : wires) b.Add(comp, w);
    return new OcctShapeHandle{comp, std::make_shared<const NameMap>(std::move(names))};
}

std::vector<Tagged> edges_of(const OcctShapeHandle* curves) {
    std::vector<Tagged> out;
    naming::ShapeIndex map;
    TopExp::MapShapes(curves->shape, TopAbs_EDGE, map);
    for (int i = 1; i <= map.Extent(); ++i) {
        uint64_t tag = 0;
        if (curves->names) if (auto it = curves->names->find(map(i)); it != curves->names->end()) tag = it->second.key;
        out.push_back({map(i), tag});
    }
    return out;
}

std::vector<TopoDS_Wire> wires_of(const TopoDS_Shape& s) {
    std::vector<TopoDS_Wire> out;
    for (TopExp_Explorer ex(s, TopAbs_WIRE); ex.More(); ex.Next()) out.push_back(TopoDS::Wire(ex.Current()));
    return out;
}

uint64_t least_tag(const OcctShapeHandle* curves, const TopoDS_Shape& wire) {
    uint64_t best = 0;
    for (TopExp_Explorer ex(wire, TopAbs_EDGE); ex.More(); ex.Next()) {
        if (!curves->names) break;
        auto it = curves->names->find(ex.Current());
        if (it != curves->names->end() && (best == 0 || it->second.key < best)) best = it->second.key;
    }
    return best;
}

/// Offset of an open or closed set of faces.
TopoDS_Shape offset_surface(const TopoDS_Shape& s, double d, NameMap& names, const SubName& feat) {
    const NameMap in = names;
    auto carry = [&](auto& mk, const TopoDS_Shape& res) {
        NameMap out;
        std::vector<Tagged> none;
        std::vector<std::pair<TopoDS_Shape, SubName>> from;
        for (const auto& kv : in) from.push_back({kv.first, naming::derive(feat, naming::ROLE_OFFSET, kv.second.key)});
        naming::name_generated(out, mk, from, res);
        naming::name_rest(out, res, feat);
        names = std::move(out);
        return res;
    };
    try {
        BRepOffsetAPI_MakeOffsetShape mk;
        mk.PerformByJoin(s, d, 1e-3, BRepOffset_Skin, false, false, GeomAbs_Intersection);
        if (mk.IsDone() && !mk.Shape().IsNull() && TopExp_Explorer(mk.Shape(), TopAbs_FACE).More()) return carry(mk, mk.Shape());
    } catch (...) {}
    BRepOffsetAPI_MakeOffsetShape mk;
    mk.PerformBySimple(s, d);
    if (!mk.IsDone() || mk.Shape().IsNull()) return TopoDS_Shape();
    return carry(mk, mk.Shape());
}

/// Whether `solid` holds the whole wall between `skin` and its offset by `d`: points halfway into
/// the wall, spread over every face, lie inside.
bool holds_wall(const TopoDS_Shape& solid, const TopoDS_Shape& skin, double d) {
    BRepClass3d_SolidClassifier in(solid);
    int hits = 0, misses = 0;
    for (TopExp_Explorer ex(skin, TopAbs_FACE); ex.More(); ex.Next()) {
        const TopoDS_Face& f = TopoDS::Face(ex.Current());
        double u0, u1, v0, v1;
        BRepTools::UVBounds(f, u0, u1, v0, v1);
        BRepAdaptor_Surface s(f, false);
        for (int i = 0; i < 5; ++i) for (int j = 0; j < 5; ++j) {
            const double u = u0 + (u1 - u0) * (0.1 + 0.2 * i), v = v0 + (v1 - v0) * (0.1 + 0.2 * j);
            if (BRepClass_FaceClassifier(f, gp_Pnt2d(u, v), 1e-7).State() != TopAbs_IN) continue;
            BRepLProp_SLProps p(s, u, v, 1, 1e-7);
            if (!p.IsNormalDefined()) continue;
            const gp_Vec n = gp_Vec(p.Normal()) * (f.Orientation() == TopAbs_REVERSED ? -0.5 * d : 0.5 * d);
            in.Perform(p.Value().Translated(n), 1e-6);
            ++(in.State() == TopAbs_IN ? hits : misses);
        }
    }
    return hits > 0 && misses == 0;
}

double solid_volume(const TopoDS_Shape& s) {
    GProp_GProps g;
    BRepGProp::VolumeProperties(s, g);
    return g.Mass();
}

TopoDS_Shape shell_of(const std::vector<TopoDS_Shape>& faces) {
    if (faces.size() == 1) return faces[0];
    TopoDS_Shell shell;
    BRep_Builder b;
    b.MakeShell(shell);
    for (const auto& f : faces) b.Add(shell, f);
    return shell;
}

/// Groups of faces joined by edges that are not in `apart`.
std::vector<TopoDS_Shape> connected(const TopoDS_Shape& s, const TopTools_ListOfShape& apart) {
    naming::ShapeIndex faces, cut;
    TopExp::MapShapes(s, TopAbs_FACE, faces);
    for (TopTools_ListOfShape::Iterator it(apart); it.More(); it.Next()) cut.Add(it.Value());
    std::vector<int> group(faces.Extent());
    std::iota(group.begin(), group.end(), 0);
    auto root = [&](int i) { while (group[i] != i) i = group[i] = group[group[i]]; return i; };
    TopTools_IndexedDataMapOfShapeListOfShape ef;
    TopExp::MapShapesAndAncestors(s, TopAbs_EDGE, TopAbs_FACE, ef);
    for (int e = 1; e <= ef.Extent(); ++e) {
        if (cut.Contains(ef.FindKey(e))) continue;
        const TopTools_ListOfShape& fl = ef(e);
        if (fl.IsEmpty()) continue;
        const int a = root(faces.FindIndex(fl.First()) - 1);
        for (TopTools_ListOfShape::Iterator it(fl); it.More(); it.Next()) group[root(faces.FindIndex(it.Value()) - 1)] = root(a);
    }
    std::vector<TopoDS_Shape> out;
    for (int g = 0; g < faces.Extent(); ++g) {
        std::vector<TopoDS_Shape> mine;
        for (int i = 0; i < faces.Extent(); ++i) if (root(i) == g) mine.push_back(faces(i + 1));
        if (!mine.empty()) out.push_back(shell_of(mine));
    }
    return out;
}

/// Which side of `tool` a piece lies on: > 0 where the tool's normal points.
double side_of(const TopoDS_Shape& piece, const TopoDS_Shape& tool) {
    std::vector<gp_Pnt> samples;
    naming::ShapeIndex vs, fs;
    TopExp::MapShapes(piece, TopAbs_VERTEX, vs);
    TopExp::MapShapes(piece, TopAbs_FACE, fs);
    for (int i = 1; i <= vs.Extent() && i <= 24; ++i) samples.push_back(BRep_Tool::Pnt(TopoDS::Vertex(vs(i))));
    for (int i = 1; i <= fs.Extent() && i <= 24; ++i) {
        GProp_GProps g;
        BRepGProp::SurfaceProperties(fs(i), g);
        samples.push_back(g.CentreOfMass());
    }
    double far = -1.0, side = 0.0;
    for (const gp_Pnt& p : samples) {
        BRepExtrema_DistShapeShape d(BRepBuilderAPI_MakeVertex(p).Shape(), tool);
        if (!d.IsDone() || d.NbSolution() < 1 || d.Value() <= far) continue;
        const gp_Pnt q = d.PointOnShape2(1);
        TopoDS_Shape on = d.SupportOnShape2(1);
        TopoDS_Face face;
        double u = 0.0, v = 0.0;
        if (d.SupportTypeShape2(1) == BRepExtrema_IsInFace) {
            face = TopoDS::Face(on);
            d.ParOnFaceS2(1, u, v);
        } else {
            for (TopExp_Explorer ex(tool, TopAbs_FACE); ex.More() && face.IsNull(); ex.Next()) {
                naming::ShapeIndex subs;
                TopExp::MapShapes(ex.Current(), subs);
                if (subs.Contains(on)) face = TopoDS::Face(ex.Current());
            }
            if (face.IsNull()) continue;
            BRepAdaptor_Surface s(face);
            u = 0.5 * (s.FirstUParameter() + s.LastUParameter());
            v = 0.5 * (s.FirstVParameter() + s.LastVParameter());
        }
        BRepAdaptor_Surface s(face);
        BRepLProp_SLProps props(s, u, v, 1, 1e-6);
        if (!props.IsNormalDefined()) continue;
        gp_Dir n = props.Normal();
        if (face.Orientation() == TopAbs_REVERSED) n.Reverse();
        far = d.Value();
        side = gp_Vec(q, p).Dot(gp_Vec(n));
    }
    return side;
}

std::vector<std::pair<TopoDS_Shape, SubName>> side_names(const OcctShapeHandle* curves, const SubName& feat) {
    std::vector<std::pair<TopoDS_Shape, SubName>> from;
    for (const Tagged& t : edges_of(curves)) if (t.second) from.push_back({t.first, naming::derive(feat, naming::ROLE_SIDE, t.second)});
    return from;
}

} // namespace

extern "C" OcctShapeHandle* occt_curves(const OcctCurve3C* curves, size_t n, char** out_error) {
    return guarded("Joining the curves", out_error, [&]() -> OcctShapeHandle* {
        std::vector<Tagged> edges;
        for (size_t i = 0; i < n; ++i) {
            const OcctCurve3C& c = curves[i];
            if (c.kind == 2) {
                edges.push_back({BRepBuilderAPI_MakeEdge(gp_Circ(gp_Ax2(pnt(c.a), dir(c.b), dir(c.c)), c.radius)).Edge(), c.tag});
                continue;
            }
            if (c.kind == 3) {
                TColgp_Array1OfPnt poles(1, 4);
                poles(1) = pnt(c.a);
                poles(2) = pnt(c.b);
                poles(3) = pnt(c.c);
                poles(4) = pnt(c.d);
                edges.push_back({BRepBuilderAPI_MakeEdge(occ::handle<Geom_Curve>(new Geom_BezierCurve(poles))).Edge(), c.tag});
                continue;
            }
            const gp_Pnt a = pnt(c.a), b = c.kind == 1 ? pnt(c.c) : pnt(c.b);
            if (c.kind == 1) {
                GC_MakeArcOfCircle arc(a, pnt(c.b), b);
                if (arc.IsDone()) { edges.push_back({BRepBuilderAPI_MakeEdge(arc.Value()).Edge(), c.tag}); continue; }
            }
            if (a.Distance(b) > 1e-6) edges.push_back({BRepBuilderAPI_MakeEdge(a, b).Edge(), c.tag});
        }
        return chain(std::move(edges), out_error);
    });
}

extern "C" OcctShapeHandle* occt_edge_curves(const OcctShapeHandle* shape, const uint32_t* local_ids, size_t n, char** out_error) {
    return guarded("Joining the edges", out_error, [&]() -> OcctShapeHandle* {
        const naming::SubIds ids = naming::compute_ids(shape);
        std::vector<Tagged> edges;
        for (size_t i = 0; i < n; ++i) {
            const int e = ids.edge_index_of_id(local_ids[i]);
            if (e > 0) edges.push_back({ids.edges(e).Oriented(TopAbs_FORWARD), ids.edge_names[e - 1].key});
        }
        return chain(std::move(edges), out_error);
    });
}

extern "C" OcctShapeHandle* occt_join_curves(const OcctShapeHandle* const* sets, size_t n, char** out_error) {
    return guarded("Joining the curves", out_error, [&]() -> OcctShapeHandle* {
        std::vector<Tagged> edges;
        for (size_t i = 0; i < n; ++i) for (Tagged& t : edges_of(sets[i])) edges.push_back(t);
        return chain(std::move(edges), out_error);
    });
}

extern "C" OcctShapeHandle* occt_face_border(const OcctShapeHandle* shape, uint32_t local_id, size_t index, char** out_error) {
    return guarded("Reading the face", out_error, [&]() -> OcctShapeHandle* {
        const naming::SubIds ids = naming::compute_ids(shape);
        const int f = ids.face_index_of_id(local_id);
        if (f == 0) return fail(out_error, "The face does not exist any more");
        const TopoDS_Face face = TopoDS::Face(ids.faces(f));
        const TopoDS_Wire outer = BRepTools::OuterWire(face);
        TopoDS_Wire want = index == 0 ? outer : TopoDS_Wire();
        size_t k = 0;
        for (const TopoDS_Wire& w : wires_of(face)) if (index > 0 && !w.IsSame(outer) && ++k == index) want = w;
        if (want.IsNull()) return nullptr;
        NameMap names;
        for (TopExp_Explorer ex(want, TopAbs_EDGE); ex.More(); ex.Next()) {
            if (const SubName* en = ids.edge_name(ex.Current())) names[ex.Current()] = *en;
        }
        return new OcctShapeHandle{want, std::make_shared<const NameMap>(std::move(names))};
    });
}

extern "C" OcctShapeHandle* occt_point(const double at[3]) {
    return new OcctShapeHandle{BRepBuilderAPI_MakeVertex(pnt(at)).Shape(), nullptr};
}

extern "C" OcctShapeHandle* occt_curves_extrude(const OcctShapeHandle* curves, const double from[3], const double along[3], uint64_t feature_id, char** out_error) {
    return guarded("The surface extrude", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        gp_Trsf start;
        start.SetTranslation(gp_Vec(from[0], from[1], from[2]));
        BRepBuilderAPI_Transform x(curves->shape, start, true);
        auto names_from = side_names(curves, feat);
        for (auto& p : names_from) p.first = x.ModifiedShape(p.first);
        BRepPrimAPI_MakePrism mk(x.Shape(), gp_Vec(along[0], along[1], along[2]), true);
        mk.Build();
        if (!mk.IsDone()) return fail(out_error, "The surface extrude failed");
        NameMap names;
        naming::name_generated(names, mk, names_from, mk.Shape());
        naming::name_rest(names, mk.Shape(), feat);
        return naming::make_handle(mk.Shape(), std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_curves_revolve(const OcctShapeHandle* curves, const double axis_origin[3], const double axis_dir[3],
                                                double angle_rad, int symmetric, uint64_t feature_id, char** out_error) {
    return guarded("The surface revolve", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        const gp_Ax1 axis(pnt(axis_origin), dir(axis_dir));
        const double full = 6.283185307179586;
        const double angle = std::clamp(angle_rad, -full, full);
        gp_Trsf start;
        if (symmetric) start.SetRotation(axis, -0.5 * angle);
        BRepBuilderAPI_Transform x(curves->shape, start, true);
        auto names_from = side_names(curves, feat);
        for (auto& p : names_from) p.first = x.ModifiedShape(p.first);
        BRepPrimAPI_MakeRevol mk(x.Shape(), axis, angle, true);
        mk.Build();
        if (!mk.IsDone()) return fail(out_error, "The surface revolve failed; the curves may cross the axis");
        NameMap names;
        naming::name_generated(names, mk, names_from, mk.Shape());
        naming::name_rest(names, mk.Shape(), feat);
        return naming::make_handle(mk.Shape(), std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_curves_sweep(const OcctShapeHandle* curves, const OcctShapeHandle* path, uint64_t feature_id, char** out_error) {
    return guarded("The surface sweep", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        const auto spines = wires_of(path->shape);
        if (spines.size() != 1) return fail(out_error, "The path must be one connected line");
        TopoDS_Compound comp;
        BRep_Builder b;
        b.MakeCompound(comp);
        NameMap names;
        const auto names_from = side_names(curves, feat);
        for (const TopoDS_Wire& w : wires_of(curves->shape)) {
            TopoDS_Shape res;
            NameMap mine;
            try {
                BRepOffsetAPI_MakePipe mk(spines[0], w);
                if (mk.IsDone() && !mk.Shape().IsNull()) {
                    res = mk.Shape();
                    naming::name_generated(mine, mk, names_from, res);
                }
            } catch (...) { res.Nullify(); }
            if (res.IsNull()) {
                BRepOffsetAPI_MakePipeShell mk(spines[0]);
                mk.SetTransitionMode(BRepBuilderAPI_RightCorner);
                mk.Add(w, false, false);
                mk.Build();
                if (!mk.IsDone()) return fail(out_error, "The surface cannot follow this path; its bends may be too tight");
                res = mk.Shape();
                naming::name_generated(mine, mk, names_from, res);
            }
            naming::name_rest(mine, res, feat);
            naming::merge_into(names, mine);
            b.Add(comp, res);
        }
        return naming::make_handle(comp, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_curves_fill(const OcctShapeHandle* curves, uint64_t feature_id, char** out_error) {
    return guarded("The fill", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        TopoDS_Compound comp;
        BRep_Builder b;
        b.MakeCompound(comp);
        NameMap names;
        for (const TopoDS_Wire& w : wires_of(curves->shape)) {
            TopoDS_Vertex v0, v1;
            TopExp::Vertices(w, v0, v1);
            if (v0.IsNull() || !v0.IsSame(v1)) return fail(out_error, "The outline is not closed: its curves must join up end to end");
            TopoDS_Shape res;
            if (BRepBuilderAPI_FindPlane(w, 1e-5).Found()) {
                BRepBuilderAPI_MakeFace mk(w, true);
                if (mk.IsDone()) res = mk.Face();
            }
            if (res.IsNull()) {
                BRepOffsetAPI_MakeFilling mk;
                for (TopExp_Explorer ex(w, TopAbs_EDGE); ex.More(); ex.Next()) mk.Add(TopoDS::Edge(ex.Current()), GeomAbs_C0);
                mk.Build();
                if (!mk.IsDone()) return fail(out_error, "No smooth patch fits this outline");
                res = mk.Shape();
            }
            for (TopExp_Explorer ex(res, TopAbs_FACE); ex.More(); ex.Next()) {
                put_name(names, ex.Current(), naming::derive(feat, naming::ROLE_CAP_START, least_tag(curves, w)));
            }
            b.Add(comp, res);
        }
        return naming::make_handle(comp, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_loft(const OcctShapeHandle* const* sections, size_t n, int solid, int ruled, uint64_t feature_id, char** out_error) {
    return guarded("The loft", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        BRepOffsetAPI_ThruSections mk(solid != 0, ruled != 0, 1e-6);
        mk.CheckCompatibility(true);
        const OcctShapeHandle* named = nullptr;
        for (size_t i = 0; i < n; ++i) {
            if (sections[i]->shape.ShapeType() == TopAbs_VERTEX) {
                mk.AddVertex(TopoDS::Vertex(sections[i]->shape));
                continue;
            }
            const auto w = wires_of(sections[i]->shape);
            if (w.size() != 1) return fail(out_error, "Section " + std::to_string(i + 1) + " must be one connected outline");
            if (!named) named = sections[i];
            mk.AddWire(w[0]);
        }
        mk.Build();
        if (!mk.IsDone() || mk.Shape().IsNull()) return fail(out_error, "No loft fits these sections; check their order and that they do not cross");
        TopoDS_Shape res = mk.Shape();
        NameMap names;
        if (named) naming::name_generated(names, mk, side_names(named, feat), res);
        try { naming::name_faces_of(names, mk.FirstShape(), naming::derive(feat, naming::ROLE_CAP_START, 0), res); } catch (...) {}
        try { naming::name_faces_of(names, mk.LastShape(), naming::derive(feat, naming::ROLE_CAP_END, 0), res); } catch (...) {}
        naming::name_rest(names, res, feat);
        if (solid) fix_volume_orientation(res);
        return naming::make_handle(res, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_offset_faces(const OcctShapeHandle* shape, const uint32_t* local_ids, size_t n, double distance_mm, uint64_t feature_id, char** out_error) {
    return guarded("The surface offset", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        const naming::SubIds ids = naming::compute_ids(shape);
        std::vector<TopoDS_Shape> faces;
        NameMap names;
        for (size_t i = 0; i < n; ++i) {
            const int f = ids.face_index_of_id(local_ids[i]);
            if (f == 0) continue;
            faces.push_back(ids.faces(f));
            names[ids.faces(f)] = ids.face_names[f - 1];
        }
        if (faces.empty()) return fail(out_error, "The faces do not exist any more; edit the feature and pick them again");
        const TopoDS_Shape shell = shell_of(faces);
        if (std::fabs(distance_mm) < 1e-9) {
            BRepBuilderAPI_Copy copy(shell);
            NameMap out;
            for (const auto& kv : names) out[copy.ModifiedShape(kv.first)] = naming::derive(feat, naming::ROLE_OFFSET, kv.second.key);
            return naming::make_handle(copy.Shape(), std::move(out));
        }
        const TopoDS_Shape res = offset_surface(shell, distance_mm, names, feat);
        if (res.IsNull()) return fail(out_error, "The faces cannot be offset this far; use a smaller distance");
        return naming::make_handle(res, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_thicken(const OcctShapeHandle* surface, double thickness_mm, int symmetric, uint64_t feature_id, char** out_error) {
    return guarded("Thickening", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        TopoDS_Shape base = surface->shape;
        NameMap in = naming::names_of(surface);
        const char* too_thick = "The surface cannot be made this thick; use a smaller thickness, or make the outside as a solid and cut the inside out";
        if (symmetric) {
            base = offset_surface(base, -0.5 * thickness_mm, in, feat);
            if (base.IsNull()) return fail(out_error, too_thick);
        }
        TopoDS_Shape res;
        NameMap names;
        auto carry = [&](auto& mk) {
            std::vector<std::pair<TopoDS_Shape, SubName>> from;
            for (const auto& kv : in) from.push_back({kv.first, naming::derive(feat, naming::ROLE_CAP_END, kv.second.key)});
            naming::ShapeIndex rf;
            TopExp::MapShapes(res, TopAbs_FACE, rf);
            for (const auto& kv : in) if (rf.Contains(kv.first)) put_name(names, kv.first, naming::derive(feat, naming::ROLE_CAP_START, kv.second.key));
            naming::name_generated(names, mk, from, res);
            naming::name_rest(names, res, feat);
        };
        // The offset tools report success for broken solids and missing walls too.
        auto good = [&](const TopoDS_Shape& s) {
            return !s.IsNull() && TopExp_Explorer(s, TopAbs_SOLID).More() && BRepCheck_Analyzer(s).IsValid() && holds_wall(s, base, thickness_mm);
        };
        for (const GeomAbs_JoinType join : {GeomAbs_Intersection, GeomAbs_Arc}) {
            try {
                BRepOffset_MakeOffset mk;
                mk.Initialize(base, thickness_mm, 1e-3, BRepOffset_Skin, false, false, join, true);
                mk.MakeOffsetShape();
                if (mk.IsDone() && good(mk.Shape())) { res = mk.Shape(); carry(mk); break; }
            } catch (...) { res.Nullify(); names.clear(); }
        }
        if (res.IsNull()) {
            BRepOffsetAPI_MakeThickSolid mk;
            mk.MakeThickSolidBySimple(base, thickness_mm);
            if (!mk.IsDone() || !good(mk.Shape())) return fail(out_error, too_thick);
            res = mk.Shape();
            carry(mk);
        }
        fix_volume_orientation(res);
        return naming::make_handle(res, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_shell(const OcctShapeHandle* solid, const uint32_t* local_ids, size_t n, double thickness_mm, int outside, uint64_t feature_id, char** out_error) {
    return guarded("The shell", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        const naming::SubIds ids = naming::compute_ids(solid);
        const NameMap in = naming::names_of(solid);
        TopTools_ListOfShape open;
        std::vector<TopoDS_Shape> kept;
        for (size_t i = 0; i < n; ++i) {
            const int f = ids.face_index_of_id(local_ids[i]);
            if (f != 0) open.Append(ids.faces(f));
        }
        if (n > 0 && open.IsEmpty()) return fail(out_error, "The open faces do not exist any more; edit the feature and pick them again");
        for (int i = 1; i <= ids.faces.Extent(); ++i) if (!open.Contains(ids.faces(i))) kept.push_back(ids.faces(i));
        if (kept.empty()) return fail(out_error, "At least one face has to stay closed");
        const TopoDS_Shape skin = shell_of(kept);
        const double d = outside ? thickness_mm : -thickness_mm;
        const double before = std::fabs(solid_volume(solid->shape));
        // The offset tools report success for broken solids and missing walls too.
        auto good = [&](const TopoDS_Shape& s) {
            if (s.IsNull() || !TopExp_Explorer(s, TopAbs_SOLID).More() || !BRepCheck_Analyzer(s).IsValid()) return false;
            const double v = std::fabs(solid_volume(s));
            return v > 1e-9 && (outside || v < before * (1.0 - 1e-6)) && holds_wall(s, skin, d);
        };
        TopoDS_Shape res;
        NameMap names;
        for (const GeomAbs_JoinType join : {GeomAbs_Intersection, GeomAbs_Arc}) {
            try {
                names.clear();
                std::vector<std::pair<TopoDS_Shape, SubName>> from;
                for (const auto& kv : in) from.push_back({kv.first, naming::derive(feat, naming::ROLE_OFFSET, kv.second.key)});
                if (open.IsEmpty()) {
                    BRepOffsetAPI_MakeOffsetShape mk;
                    mk.PerformByJoin(solid->shape, d, 1e-3, BRepOffset_Skin, false, false, join);
                    if (!mk.IsDone()) continue;
                    TopoDS_Shape other = mk.Shape();
                    if (!TopExp_Explorer(other, TopAbs_SOLID).More()) {
                        TopExp_Explorer sh(other, TopAbs_SHELL);
                        if (!sh.More()) continue;
                        other = BRepBuilderAPI_MakeSolid(TopoDS::Shell(sh.Current())).Solid();
                    }
                    fix_volume_orientation(other);
                    NameMap both = in;
                    naming::name_generated(both, mk, from, other);
                    BRepAlgoAPI_Cut cut(outside ? other : solid->shape, outside ? solid->shape : other);
                    if (!cut.IsDone()) continue;
                    res = cut.Shape();
                    names = naming::propagate(both, cut, res);
                } else {
                    BRepOffsetAPI_MakeThickSolid mk;
                    mk.MakeThickSolidByJoin(solid->shape, open, d, 1e-3, BRepOffset_Skin, false, false, join);
                    if (!mk.IsDone()) continue;
                    res = mk.Shape();
                    naming::ShapeIndex rf;
                    TopExp::MapShapes(res, TopAbs_FACE, rf);
                    for (const auto& kv : in) if (rf.Contains(kv.first)) put_name(names, kv.first, kv.second);
                    naming::name_generated(names, mk, from, res);
                }
                if (good(res)) {
                    naming::name_rest(names, res, feat);
                    fix_volume_orientation(res);
                    return naming::make_handle(res, std::move(names));
                }
            } catch (...) {}
        }
        return fail(out_error, "The part cannot be hollowed out with a wall this thick; use a thinner one, or make the shell before small fillets and details");
    });
}

extern "C" OcctShapeHandle* occt_place_copy(const OcctShapeHandle* shape, const double t[3], const double r[3], uint64_t mark, char** out_error) {
    return guarded("The copy", out_error, [&]() -> OcctShapeHandle* {
        gp_Trsf x, y, z, trsf;
        x.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), gp_Dir(1, 0, 0)), r[0]);
        y.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), gp_Dir(0, 1, 0)), r[1]);
        z.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), gp_Dir(0, 0, 1)), r[2]);
        trsf.SetTranslation(gp_Vec(t[0], t[1], t[2]));
        BRepBuilderAPI_Transform xform(shape->shape, trsf * z * y * x, true);
        TopoDS_Shape res = xform.Shape();
        NameMap names = naming::remap_transform(naming::names_of(shape), xform, naming::mix(naming::ROLE_COPY, mark));
        fix_volume_orientation(res);
        return naming::make_handle(res, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_plane_face(const double origin[3], const double u_axis[3], const double normal[3], double half_size_mm, uint64_t feature_id, char** out_error) {
    return guarded("The cutting plane", out_error, [&]() -> OcctShapeHandle* {
        const double s = half_size_mm;
        const TopoDS_Face f = BRepBuilderAPI_MakeFace(gp_Pln(gp_Ax3(pnt(origin), dir(normal), dir(u_axis))), -s, s, -s, s).Face();
        NameMap names;
        names[f] = naming::derive(naming::feature_name(feature_id), naming::ROLE_CAP_START, 0);
        return naming::make_handle(f, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_split(const OcctShapeHandle* target, const OcctShapeHandle* tool, int keep, uint64_t feature_id, char** out_error) {
    return guarded("The split", out_error, [&]() -> OcctShapeHandle* {
        const SubName feat = naming::feature_name(feature_id);
        // The cut faces are the tool's: named after this feature and the tool's face.
        NameMap names = naming::names_of(target);
        for (const auto& kv : naming::names_of(tool)) put_name(names, kv.first, naming::derive(feat, naming::ROLE_FACE_SIDE, kv.second.key));
        TopTools_ListOfShape args, tools;
        args.Append(target->shape);
        tools.Append(tool->shape);
        BRepAlgoAPI_Splitter mk;
        mk.SetArguments(args);
        mk.SetTools(tools);
        mk.SetRunParallel(true);
        mk.Build();
        if (!mk.IsDone()) return fail(out_error, "The split failed");
        names = naming::propagate(names, mk, mk.Shape());
        std::vector<TopoDS_Shape> pieces;
        if (TopExp_Explorer(target->shape, TopAbs_SOLID).More()) {
            naming::ShapeIndex solids;
            TopExp::MapShapes(mk.Shape(), TopAbs_SOLID, solids);
            for (int i = 1; i <= solids.Extent(); ++i) pieces.push_back(solids(i));
        } else {
            pieces = connected(mk.Shape(), mk.SectionEdges());
        }
        if (pieces.size() < 2) return fail(out_error, "It does not cut all the way through the part");
        TopoDS_Compound comp;
        BRep_Builder b;
        b.MakeCompound(comp);
        int kept = 0;
        for (const TopoDS_Shape& p : pieces) {
            if (keep != 0 && (side_of(p, tool->shape) > 0.0) != (keep == 1)) continue;
            b.Add(comp, p);
            kept++;
        }
        if (kept == 0) return fail(out_error, "Nothing would be left on the side that is kept");
        return naming::make_handle(comp, std::move(names));
    });
}

extern "C" OcctShapeHandle* occt_sew(const OcctShapeHandle* const* shapes, size_t n, double tolerance_mm, char** out_error) {
    return guarded("Sewing", out_error, [&]() -> OcctShapeHandle* {
        BRepBuilderAPI_Sewing mk(std::max(tolerance_mm, 1e-6));
        NameMap in;
        for (size_t i = 0; i < n; ++i) {
            mk.Add(shapes[i]->shape);
            naming::merge_into(in, naming::names_of(shapes[i]));
        }
        mk.Perform();
        TopoDS_Shape res = mk.SewedShape();
        if (res.IsNull()) return fail(out_error, "The surfaces could not be sewn");
        NameMap names;
        naming::ShapeIndex rf;
        TopExp::MapShapes(res, TopAbs_FACE, rf);
        for (const auto& kv : in) {
            const TopoDS_Shape m = mk.Modified(kv.first);
            if (rf.Contains(m)) put_name(names, m, kv.second);
            else if (rf.Contains(kv.first)) put_name(names, kv.first, kv.second);
        }
        naming::ShapeIndex shells;
        TopExp::MapShapes(res, TopAbs_SHELL, shells);
        if (connected(res, TopTools_ListOfShape()).size() > 1) {
            return fail(out_error, "The surfaces do not all meet; bring them together or raise the tolerance");
        }
        if (mk.NbFreeEdges() == 0 && shells.Extent() == 1) {
            BRepBuilderAPI_MakeSolid solid(TopoDS::Shell(shells(1)));
            if (solid.IsDone()) {
                res = solid.Solid();
                fix_volume_orientation(res);
            }
        }
        return naming::make_handle(res, std::move(names));
    });
}

extern "C" int occt_explode_bodies(const OcctShapeHandle* handle, OcctShapeHandle*** out, size_t* out_count, char** out_error) {
    if (out_error) *out_error = nullptr;
    *out = nullptr;
    *out_count = 0;
    try {
        std::vector<TopoDS_Shape> bodies;
        naming::ShapeIndex solids;
        TopExp::MapShapes(handle->shape, TopAbs_SOLID, solids);
        for (int i = 1; i <= solids.Extent(); ++i) bodies.push_back(solids(i));
        // Faces outside every solid.
        std::vector<TopoDS_Shape> loose;
        for (TopExp_Explorer ex(handle->shape, TopAbs_FACE, TopAbs_SOLID); ex.More(); ex.Next()) loose.push_back(ex.Current());
        if (!loose.empty()) {
            TopoDS_Compound comp;
            BRep_Builder b;
            b.MakeCompound(comp);
            for (const auto& f : loose) b.Add(comp, f);
            for (const TopoDS_Shape& s : connected(comp, TopTools_ListOfShape())) bodies.push_back(s);
        }
        const std::shared_ptr<const NameMap> names = handle->names ? handle->names : std::make_shared<const NameMap>(naming::names_of(handle));
        OcctShapeHandle** arr = new OcctShapeHandle*[bodies.size()];
        for (size_t i = 0; i < bodies.size(); ++i) arr[i] = new OcctShapeHandle{bodies[i], names};
        *out = arr;
        *out_count = bodies.size();
        return 1;
    } catch (...) {
        set_err(out_error, "Separating the bodies failed.");
        return 0;
    }
}
