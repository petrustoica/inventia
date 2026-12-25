// Sheet metal: the frame of a plate edge a wall is folded from, and unfolding a folded plate.
#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepBuilderAPI_MakeWire.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepTools.hxx>
#include <BRepTools_WireExplorer.hxx>
#include <ElSLib.hxx>
#include <ShapeFix_Face.hxx>
#include <Standard_Failure.hxx>
#include <TopoDS_Vertex.hxx>
#include <TopoDS_Wire.hxx>
#include <gp_Ax3.hxx>
#include <gp_Cylinder.hxx>
#include <gp_Pln.hxx>
#include <gp_Trsf.hxx>

namespace {

void put3(double out[3], const gp_XYZ& v) { out[0] = v.X(); out[1] = v.Y(); out[2] = v.Z(); }

bool flat(const TopoDS_Face& f, gp_Dir* n = nullptr) {
    BRepAdaptor_Surface s(f, false);
    if (s.GetType() != GeomAbs_Plane) return false;
    if (n) {
        *n = s.Plane().Axis().Direction();
        if (f.Orientation() == TopAbs_REVERSED) n->Reverse();
    }
    return true;
}

bool straight(const TopoDS_Edge& e, gp_Pnt& a, gp_Pnt& b) {
    BRepAdaptor_Curve c(e);
    a = c.Value(c.FirstParameter());
    b = c.Value(c.LastParameter());
    return c.GetType() == GeomAbs_Line;
}

/// How far `f` reaches from `at` along `along`.
double reach(const TopoDS_Face& f, const gp_Pnt& at, const gp_Dir& along) {
    double far = 0.0;
    for (TopExp_Explorer ex(f, TopAbs_VERTEX); ex.More(); ex.Next()) {
        far = std::max(far, gp_Vec(at, BRep_Tool::Pnt(TopoDS::Vertex(ex.Current()))).Dot(gp_Vec(along)));
    }
    return far;
}

/// In the plane of `f`, across the edge a -> b, pointing away from the face.
gp_Dir outward(const TopoDS_Face& f, const TopoDS_Edge& e, const gp_Dir& n) {
    TopoDS_Edge in_face = e;
    for (TopExp_Explorer ex(f, TopAbs_EDGE); ex.More(); ex.Next()) if (ex.Current().IsSame(e)) in_face = TopoDS::Edge(ex.Current());
    BRepAdaptor_Curve c(in_face);
    gp_Pnt p;
    gp_Vec t;
    c.D1(0.5 * (c.FirstParameter() + c.LastParameter()), p, t);
    // The face lies to the left of its edges, seen from outside; exploring already combines the
    // orientations of face and edge.
    if (in_face.Orientation() == TopAbs_REVERSED) t.Reverse();
    return gp_Dir(t.Crossed(gp_Vec(n)));
}

gp_Trsf frame_to_frame(const gp_Pnt& p, const gp_Dir& n, const gp_Dir& o, const gp_Pnt& q, const gp_Dir& m, const gp_Dir& r) {
    gp_Trsf t;
    t.SetDisplacement(gp_Ax3(p, n, o), gp_Ax3(q, m, r));
    return t;
}

double plate_thickness(const naming::SubIds& ids, const TopoDS_Face& base, const gp_Dir& n) {
    GProp_GProps g;
    BRepGProp::SurfaceProperties(base, g);
    double best = 0.0;
    for (int i = 1; i <= ids.faces.Extent(); ++i) {
        const TopoDS_Face& f = TopoDS::Face(ids.faces(i));
        gp_Dir m;
        if (!flat(f, &m) || m.Dot(n) > -0.9999) continue;
        GProp_GProps h;
        BRepGProp::SurfaceProperties(f, h);
        if (h.Mass() < 0.3 * g.Mass()) continue;
        const double d = -gp_Vec(g.CentreOfMass(), h.CentreOfMass()).Dot(gp_Vec(n));
        if (d > 1e-3 && (best == 0.0 || d < best)) best = d;
    }
    return best;
}

} // namespace

extern "C" int occt_sheet_edge(const OcctShapeHandle* shape, uint32_t local_id, OcctSheetEdgeC* out, char** out_error) {
    if (out_error) *out_error = nullptr;
    try {
        const naming::SubIds ids = naming::compute_ids(shape);
        const int ei = ids.edge_index_of_id(local_id);
        if (ei == 0) { set_err(out_error, "The edge does not exist any more"); return 0; }
        const TopoDS_Edge& e = TopoDS::Edge(ids.edges(ei));
        gp_Pnt a, b;
        if (!straight(e, a, b)) { set_err(out_error, "A wall can only be folded from a straight edge"); return 0; }
        TopTools_IndexedDataMapOfShapeListOfShape ef;
        TopExp::MapShapesAndAncestors(shape->shape, TopAbs_EDGE, TopAbs_FACE, ef);
        std::vector<TopoDS_Face> faces;
        for (TopTools_ListOfShape::Iterator it(ef.FindFromKey(e)); it.More(); it.Next()) faces.push_back(TopoDS::Face(it.Value()));
        gp_Dir n0, n1;
        if (faces.size() != 2 || !flat(faces[0], &n0) || !flat(faces[1], &n1) || std::fabs(n0.Dot(n1)) > 1e-3) {
            set_err(out_error, "A wall can only be folded from an edge between a plate's face and its square side");
            return 0;
        }
        // The side face is as deep as the plate is thick; the plate's own face reaches further.
        const double depth1 = reach(faces[1], a, n0.Reversed()), depth0 = reach(faces[0], a, n1.Reversed());
        const bool first_is_plate = depth1 <= depth0;
        const gp_Dir n = first_is_plate ? n0 : n1;
        const TopoDS_Face& plate = first_is_plate ? faces[0] : faces[1];
        put3(out->p0, a.XYZ());
        put3(out->p1, b.XYZ());
        put3(out->n, n.XYZ());
        put3(out->o, outward(plate, e, n).XYZ());
        out->thickness_mm = std::min(depth0, depth1);
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("Reading the edge failed: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Reading the edge failed.");
        return 0;
    }
}

extern "C" void occt_free_bends(OcctBendC* bends) { delete[] bends; }

extern "C" OcctShapeHandle* occt_unfold(const OcctShapeHandle* shape, uint32_t local_face, double thickness_mm, double k_factor,
                                        uint64_t feature_id, OcctBendC** out_bends, size_t* out_n, double* out_thickness, char** out_error) {
    if (out_error) *out_error = nullptr;
    *out_bends = nullptr;
    *out_n = 0;
    try {
        const naming::SubIds ids = naming::compute_ids(shape);
        int base = local_face ? ids.face_index_of_id(local_face) : 0;
        if (base == 0) {
            double area = 0.0;
            for (int i = 1; i <= ids.faces.Extent(); ++i) {
                const TopoDS_Face& f = TopoDS::Face(ids.faces(i));
                GProp_GProps g;
                BRepGProp::SurfaceProperties(f, g);
                if (flat(f) && g.Mass() > area * (1.0 + 1e-9)) { area = g.Mass(); base = i; }
            }
        }
        gp_Dir n0;
        if (base == 0 || !flat(TopoDS::Face(ids.faces(base)), &n0)) { set_err(out_error, "The part has no flat face to unfold from"); return nullptr; }
        const TopoDS_Face base_face = TopoDS::Face(ids.faces(base));
        const double t = thickness_mm > 0.0 ? thickness_mm : plate_thickness(ids, base_face, n0);
        if (t <= 0.0) { set_err(out_error, "The part is not a sheet: no second face runs parallel to the flat one"); return nullptr; }
        *out_thickness = t;

        TopTools_IndexedDataMapOfShapeListOfShape ef;
        TopExp::MapShapesAndAncestors(shape->shape, TopAbs_EDGE, TopAbs_FACE, ef);
        auto neighbours = [&](const TopoDS_Shape& e, const TopoDS_Face& self) {
            std::vector<TopoDS_Face> out;
            for (TopTools_ListOfShape::Iterator it(ef.FindFromKey(e)); it.More(); it.Next()) {
                if (!it.Value().IsSame(self)) out.push_back(TopoDS::Face(it.Value()));
            }
            return out;
        };

        GProp_GProps g;
        BRepGProp::SurfaceProperties(base_face, g);
        const gp_Ax3 at_base(g.CentreOfMass(), n0);
        gp_Trsf to_xy;
        to_xy.SetDisplacement(at_base, gp_Ax3(gp_Pnt(0, 0, 0), gp_Dir(0, 0, 1), gp_Dir(1, 0, 0)));

        struct Panel { TopoDS_Face face; gp_Trsf at; };
        std::vector<Panel> todo{{base_face, to_xy}};
        naming::ShapeIndex done;
        done.Add(base_face);
        std::vector<TopoDS_Shape> pieces;
        std::vector<OcctBendC> bends;
        const gp_Dir up(0, 0, 1);
        const gp_Pln xy;

        while (!todo.empty()) {
            const Panel p = todo.back();
            todo.pop_back();
            gp_Dir n;
            flat(p.face, &n);
            pieces.push_back(BRepBuilderAPI_Transform(p.face, p.at, true).Shape());
            for (TopExp_Explorer ex(p.face, TopAbs_EDGE); ex.More(); ex.Next()) {
                const TopoDS_Edge e = TopoDS::Edge(ex.Current());
                gp_Pnt a, b;
                if (!straight(e, a, b)) continue;
                for (const TopoDS_Face& c : neighbours(e, p.face)) {
                    if (done.Contains(c)) continue;
                    gp_Dir m;
                    if (flat(c, &m)) {
                        if (m.Dot(n) > 0.99999) { done.Add(c); todo.push_back({c, p.at}); }
                        continue;
                    }
                    BRepAdaptor_Surface s(c, false);
                    if (s.GetType() != GeomAbs_Cylinder) continue;
                    const gp_Cylinder cyl = s.Cylinder();
                    const gp_Dir axis = cyl.Axis().Direction();
                    if (!axis.IsParallel(gp_Dir(gp_Vec(a, b)), 1e-6)) continue;
                    // Tangent bends only: a hole wall meets the plate square.
                    const gp_Vec radial = gp_Vec(cyl.Axis().Location(), a) - gp_Vec(axis) * gp_Vec(cyl.Axis().Location(), a).Dot(gp_Vec(axis));
                    if (std::fabs(std::fabs(radial.Normalized().Dot(gp_Vec(n))) - 1.0) > 1e-5) continue;
                    done.Add(c);
                    const bool towards = radial.Dot(gp_Vec(n)) < 0.0; // inner side: folds up
                    const double inner = towards ? cyl.Radius() : cyl.Radius() - t;
                    if (inner < -1e-6) { set_err(out_error, "A bend is tighter than the sheet is thick"); return nullptr; }
                    const double neutral = std::max(inner, 0.0) + k_factor * t;

                    double u0, u1, v0, v1;
                    BRepTools::UVBounds(c, u0, u1, v0, v1);
                    double ue, ve;
                    ElSLib::Parameters(cyl, a, ue, ve);
                    const double two_pi = 6.283185307179586;
                    while (ue < u0 - 1e-6) ue += two_pi;
                    while (ue > u1 + 1e-6) ue -= two_pi;
                    const double turn = std::fabs(ue - u0) < std::fabs(ue - u1) ? 1.0 : -1.0;
                    const double angle = u1 - u0;

                    // Unrolled: `along` the edge and `across` it, away from this panel.
                    const gp_Pnt a2 = a.Transformed(p.at);
                    const gp_Vec across = gp_Vec(outward(p.face, e, n)).Transformed(p.at);
                    const gp_Vec along = gp_Vec(axis).Transformed(p.at);
                    auto unroll = [&](const gp_Pnt& q) {
                        double u, v;
                        ElSLib::Parameters(cyl, q, u, v);
                        double phi = turn * (u - ue);
                        while (phi < -1e-6) phi += two_pi;
                        while (phi > two_pi - 1e-6) phi -= two_pi;
                        return a2.Translated(across * (phi * neutral) + along * (v - ve));
                    };
                    std::vector<TopoDS_Wire> outlines;
                    TopoDS_Wire outer = BRepTools::OuterWire(c);
                    auto unroll_wire = [&](const TopoDS_Wire& w) {
                        std::vector<gp_Pnt> pts;
                        for (BRepTools_WireExplorer we(w, c); we.More(); we.Next()) {
                            const TopoDS_Edge& ce = we.Current();
                            BRepAdaptor_Curve cc(ce);
                            const double f0 = cc.FirstParameter(), f1 = cc.LastParameter();
                            const bool rev = ce.Orientation() == TopAbs_REVERSED;
                            bool even = cc.GetType() == GeomAbs_Line;
                            if (cc.GetType() == GeomAbs_Circle) even = cc.Circle().Axis().Direction().IsParallel(axis, 1e-6);
                            const int k = even ? 1 : 24;
                            for (int i = 0; i < k; ++i) {
                                const double x = static_cast<double>(i) / k;
                                pts.push_back(unroll(cc.Value(rev ? f1 + (f0 - f1) * x : f0 + (f1 - f0) * x)));
                            }
                        }
                        BRepBuilderAPI_MakeWire mk;
                        for (size_t i = 0; i < pts.size(); ++i) {
                            const gp_Pnt& q = pts[(i + 1) % pts.size()];
                            if (pts[i].Distance(q) > 1e-6) mk.Add(BRepBuilderAPI_MakeEdge(pts[i], q).Edge());
                        }
                        if (mk.IsDone()) outlines.push_back(mk.Wire());
                    };
                    unroll_wire(outer);
                    for (TopExp_Explorer wx(c, TopAbs_WIRE); wx.More(); wx.Next()) {
                        if (!wx.Current().IsSame(outer)) unroll_wire(TopoDS::Wire(wx.Current()));
                    }
                    if (outlines.empty()) { set_err(out_error, "A bend could not be unrolled"); return nullptr; }
                    BRepBuilderAPI_MakeFace strip(xy, outlines[0], true);
                    for (size_t i = 1; i < outlines.size(); ++i) strip.Add(outlines[i]);
                    ShapeFix_Face fix(strip.Face());
                    fix.FixOrientation();
                    pieces.push_back(fix.Face());

                    OcctBendC bend{};
                    const gp_Vec half = across * (0.5 * angle * neutral);
                    const double va = ve, vb = ve + gp_Vec(a, b).Dot(gp_Vec(axis));
                    put3(bend.p0, a2.Translated(half + along * (va - ve)).XYZ());
                    put3(bend.p1, a2.Translated(half + along * (vb - ve)).XYZ());
                    bend.angle_rad = towards ? angle : -angle;
                    bend.radius_mm = std::max(inner, 0.0);
                    bends.push_back(bend);

                    // The panel on the far side of the bend.
                    for (TopExp_Explorer cx(c, TopAbs_EDGE); cx.More(); cx.Next()) {
                        const TopoDS_Edge far = TopoDS::Edge(cx.Current());
                        gp_Pnt fa, fb;
                        if (far.IsSame(e) || !straight(far, fa, fb)) continue;
                        const gp_Pnt fa2 = unroll(fa);
                        if (std::fabs(gp_Vec(a2, fa2).Dot(across) - angle * neutral) > 1e-4) continue;
                        for (const TopoDS_Face& next : neighbours(far, c)) {
                            gp_Dir nn;
                            if (done.Contains(next) || !flat(next, &nn)) continue;
                            const gp_Dir on = outward(next, far, nn).Reversed();
                            // Only the wall that carries on from the bend, not the sheet's side.
                            const gp_Vec r2 = gp_Vec(cyl.Axis().Location(), fa) - gp_Vec(axis) * gp_Vec(cyl.Axis().Location(), fa).Dot(gp_Vec(axis));
                            if (std::fabs(std::fabs(r2.Normalized().Dot(gp_Vec(nn))) - 1.0) > 1e-5) continue;
                            done.Add(next);
                            todo.push_back({next, frame_to_frame(fa, nn, on, fa2, up, gp_Dir(across))});
                        }
                    }
                }
            }
        }

        TopoDS_Shape plate = pieces[0];
        if (pieces.size() > 1) {
            TopTools_ListOfShape args, tools;
            args.Append(pieces[0]);
            for (size_t i = 1; i < pieces.size(); ++i) tools.Append(pieces[i]);
            BRepAlgoAPI_Fuse fuse;
            fuse.SetArguments(args);
            fuse.SetTools(tools);
            fuse.SetFuzzyValue(1e-4);
            fuse.Build();
            if (!fuse.IsDone()) { set_err(out_error, "The unfolded panels could not be joined"); return nullptr; }
            plate = unify_same_domain(fuse.Shape());
        }
        double sum = 0.0;
        for (const auto& s : pieces) { GProp_GProps m; BRepGProp::SurfaceProperties(s, m); sum += std::fabs(m.Mass()); }
        GProp_GProps whole;
        BRepGProp::SurfaceProperties(plate, whole);
        if (std::fabs(whole.Mass()) < sum * (1.0 - 1e-3)) { set_err(out_error, "The unfolded walls overlap: this part cannot be cut from one sheet"); return nullptr; }

        BRepPrimAPI_MakePrism mk(plate, gp_Vec(0, 0, -t), true);
        TopoDS_Shape res = mk.Shape();
        const SubName feat = naming::feature_name(feature_id);
        NameMap names;
        naming::name_faces_of(names, mk.FirstShape(), naming::derive(feat, naming::ROLE_CAP_START, 0), res);
        naming::name_faces_of(names, mk.LastShape(), naming::derive(feat, naming::ROLE_CAP_END, 0), res);
        naming::name_rest(names, res, feat);
        fix_volume_orientation(res);
        copy_buf(bends, *out_bends);
        *out_n = bends.size();
        return naming::make_handle(res, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("Unfolding failed: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unfolding failed.");
        return nullptr;
    }
}
