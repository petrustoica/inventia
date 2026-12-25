// Finds the edges and faces that features refer to, by persistent name first (occt_naming.h).
#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <BRepClass3d_SolidClassifier.hxx>
#include <BRepBndLib.hxx>
#include <BRepBuilderAPI_MakeVertex.hxx>
#include <Bnd_Box.hxx>
#include <BRepExtrema_DistShapeShape.hxx>
#include <Standard_Failure.hxx>
#include <gp_Circ.hxx>
#include <gp_Lin.hxx>
#include <gp_Pln.hxx>

namespace {

gp_Pnt edge_mid(const TopoDS_Edge& e) {
    BRepAdaptor_Curve c(e);
    return c.Value(0.5 * (c.FirstParameter() + c.LastParameter()));
}

/// Pieces of one straight or round edge.
bool in_line(const TopoDS_Edge& a, const TopoDS_Edge& b) {
    BRepAdaptor_Curve ca(a), cb(b);
    if (ca.GetType() != cb.GetType()) return false;
    if (ca.GetType() == GeomAbs_Line) {
        return ca.Line().Direction().IsParallel(cb.Line().Direction(), 1e-6) && ca.Line().Distance(cb.Line().Location()) < 1e-4;
    }
    if (ca.GetType() == GeomAbs_Circle) {
        const gp_Circ x = ca.Circle(), y = cb.Circle();
        return x.Location().Distance(y.Location()) < 1e-4 && std::fabs(x.Radius() - y.Radius()) < 1e-4
            && x.Axis().Direction().IsParallel(y.Axis().Direction(), 1e-6);
    }
    return false;
}

/// How far an edge may be from the recorded midpoint and still be the same edge (the midpoint
/// comes from the display mesh, which cuts corners on curves).
constexpr double SAME_PLACE_MM = 0.2;

int edge_at(const naming::SubIds& ids, const double p[3]) {
    const TopoDS_Shape target = BRepBuilderAPI_MakeVertex(gp_Pnt(p[0], p[1], p[2])).Shape();
    double best_d = SAME_PLACE_MM;
    int best = -1;
    for (int i = 0; i < ids.edges.Extent(); ++i) {
        if (ids.edge_ids[i] == 0) continue;
        BRepExtrema_DistShapeShape d(target, ids.edges(i + 1));
        if (d.IsDone() && d.Value() <= best_d) { best_d = d.Value(); best = i; }
    }
    return best;
}

} // namespace

extern "C" int occt_resolve_edges(const OcctShapeHandle* shape, const OcctEdgePinC* in, size_t n, int only_key,
                                  OcctEdgePinC** out, size_t* out_n, char** out_error) {
    if (out_error) *out_error = nullptr;
    *out = nullptr;
    *out_n = 0;
    try {
        const naming::SubIds ids = naming::compute_ids(shape);
        const int ne = ids.edges.Extent();
        auto edge = [&](int i) -> const TopoDS_Edge& { return TopoDS::Edge(ids.edges(i + 1)); };
        std::vector<OcctEdgePinC> found;
        for (size_t s = 0; s < n; ++s) {
            const OcctEdgePinC& r = in[s];
            const gp_Pnt mid(r.midpoint_mm[0], r.midpoint_mm[1], r.midpoint_mm[2]);
            std::vector<int> hits, group;
            auto siblings_of = [&](const uint64_t f[2]) {
                std::vector<int> g;
                for (int i = 0; i < ne; ++i) {
                    if (ids.edge_ids[i] && f[0] && ids.edge_faces[i][0] == f[0] && ids.edge_faces[i][1] == f[1]) g.push_back(i);
                }
                return g;
            };
            if (r.key == 0) {
                int i = ids.edge_index_of_id(r.local_id) - 1;
                if (i < 0) i = edge_at(ids, r.midpoint_mm);
                if (i >= 0) hits.push_back(i);
            } else {
                int by_key = -1;
                for (int i = 0; i < ne && by_key < 0; ++i) if (ids.edge_ids[i] && ids.edge_names[i].key == r.key) by_key = i;
                group = siblings_of(r.faces);
                int nearest = -1;
                for (int i : group) if (nearest < 0 || edge_mid(edge(i)).Distance(mid) < edge_mid(edge(nearest)).Distance(mid)) nearest = i;
                if (r.siblings == 1 && !group.empty()) {
                    const int base = by_key >= 0 ? by_key : nearest;
                    hits.push_back(base);
                    for (int i : group) if (i != base && in_line(edge(base), edge(i))) hits.push_back(i);
                } else if (by_key >= 0 && (group.empty() || group.size() == r.siblings)) {
                    hits.push_back(by_key);
                } else if (nearest >= 0) {
                    hits.push_back(nearest);
                } else if (!only_key) {
                    if (int i = edge_at(ids, r.midpoint_mm); i >= 0) hits.push_back(i);
                }
            }
            for (int i : hits) {
                OcctEdgePinC p{};
                p.src = static_cast<uint32_t>(s);
                p.local_id = ids.edge_ids[i];
                const gp_Pnt m = edge_mid(edge(i));
                p.midpoint_mm[0] = m.X(); p.midpoint_mm[1] = m.Y(); p.midpoint_mm[2] = m.Z();
                p.key = ids.edge_names[i].key;
                p.faces[0] = ids.edge_faces[i][0];
                p.faces[1] = ids.edge_faces[i][1];
                p.siblings = static_cast<uint32_t>(siblings_of(p.faces).size());
                found.push_back(p);
            }
        }
        copy_buf(found, *out);
        *out_n = found.size();
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("Looking up edges failed: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Looking up edges failed.");
        return 0;
    }
}

extern "C" void occt_free_edge_pins(OcctEdgePinC* pins) { delete[] pins; }

extern "C" int occt_resolve_face(const OcctShapeHandle* shape, OcctFacePinC* pin, int only_key) {
    try {
        const naming::SubIds ids = naming::compute_ids(shape);
        const int nf = ids.faces.Extent();
        int hit = -1;
        if (pin->key != 0) {
            for (int i = 0; i < nf && hit < 0; ++i) if (ids.face_names[i].key == pin->key) hit = i;
        } else {
            hit = ids.face_index_of_id(pin->local_id) - 1;
        }
        auto plane_of = [&](int i, gp_Pnt& c, gp_Dir& n) {
            const TopoDS_Face& f = TopoDS::Face(ids.faces(i + 1));
            GProp_GProps g;
            BRepGProp::SurfaceProperties(f, g);
            c = g.CentreOfMass();
            BRepAdaptor_Surface s(f, false);
            if (s.GetType() != GeomAbs_Plane) return false;
            n = s.Plane().Axis().Direction();
            if (f.Orientation() == TopAbs_REVERSED) n.Reverse();
            return true;
        };
        const gp_Vec want(pin->normal[0], pin->normal[1], pin->normal[2]);
        if (hit < 0 && !only_key && want.Magnitude() > 0.5) {
            // A new reference may be loose about the place; a known one that lost its name may not.
            double best = pin->key ? SAME_PLACE_MM : 5.0;
            const gp_Pnt at(pin->centroid_mm[0], pin->centroid_mm[1], pin->centroid_mm[2]);
            for (int i = 0; i < nf; ++i) {
                gp_Pnt c;
                gp_Dir d;
                if (plane_of(i, c, d) && gp_Vec(d).Dot(want) > 0.9 && c.Distance(at) < best) { best = c.Distance(at); hit = i; }
            }
        }
        if (hit < 0) return 0;
        gp_Pnt c;
        gp_Dir d;
        pin->planar = plane_of(hit, c, d) ? 1 : 0;
        pin->local_id = ids.face_ids[hit];
        pin->key = ids.face_names[hit].key;
        pin->centroid_mm[0] = c.X(); pin->centroid_mm[1] = c.Y(); pin->centroid_mm[2] = c.Z();
        pin->normal[0] = pin->planar ? d.X() : 0.0;
        pin->normal[1] = pin->planar ? d.Y() : 0.0;
        pin->normal[2] = pin->planar ? d.Z() : 0.0;
        return 1;
    } catch (...) {
        return 0;
    }
}

extern "C" int occt_has_solid(const OcctShapeHandle* shape) {
    return shape && TopExp_Explorer(shape->shape, TopAbs_SOLID).More() ? 1 : 0;
}

/// Whether `p` is inside a solid of the shape, more than `tolerance` from its surface.
extern "C" int occt_contains(const OcctShapeHandle* h, const double* p, double tolerance) {
    if (!h) return 0;
    try {
        const gp_Pnt at(p[0], p[1], p[2]);
        for (TopExp_Explorer solid(h->shape, TopAbs_SOLID); solid.More(); solid.Next()) {
            BRepClass3d_SolidClassifier in(solid.Current(), at, tolerance);
            if (in.State() == TopAbs_IN) return 1;
        }
    } catch (...) {
    }
    return 0;
}

extern "C" int occt_bounds(const OcctShapeHandle* shape, double out[6]) {
    try {
        Bnd_Box b;
        BRepBndLib::Add(shape->shape, b, false);
        if (b.IsVoid()) return 0;
        b.Get(out[0], out[1], out[2], out[3], out[4], out[5]);
        return 1;
    } catch (...) {
        return 0;
    }
}
