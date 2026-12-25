#pragma once
// Persistent face/edge naming.
//
// Every face of a kernel shape carries a `SubName` (see occt_common.h). Names are created where
// geometry is created and are carried through every later operation by OCCT's own history
// (`Generated()` / `Modified()` / `IsDeleted()` of the BRepPrimAPI / BRepOffsetAPI /
// BRepAlgoAPI / BRepFilletAPI makers, `BRepTools_History` of ShapeUpgrade_UnifySameDomain,
// `ModifiedShape()` of BRepBuilderAPI_Transform):
//   * sweep side face  = (feature, ROLE_SIDE,  sketch entity tag of the profile edge)
//   * sweep caps       = (feature, ROLE_CAP_*, region tag = smallest entity tag of the outer loop)
//   * fillet / chamfer = (feature, ROLE_FILLET / ROLE_CHAMFER, name of the input edge)
//   * face extrude     = (feature, ROLE_FACE_SIDE / ROLE_CAP_*, input edge / face name)
//   * mirror copy      = (input name, ROLE_MIRROR); STEP import = (ROLE_IMPORT, face index)
// Faces with no history (custom scheme only where OCCT has none) get a deterministic geometric
// name. Faces that share a name (a face split by a boolean) are told apart by geometric order.
// Edge names derive from the names of their two adjacent faces. Local ids (1..=9999) are
// hashed from names with linear probing in oldest-first order, so ids are a pure function of
// the feature graph: rebuilding twice gives the same ids, moving geometry keeps them, and adding
// geometry never renumbers older faces/edges (except on a rare hash collision with a newer name).

#include <array>
#include "occt_common.h"
#include "occt_c_api.h"

#include <BRep_Tool.hxx>
#include <BRepAdaptor_Curve.hxx>
#include <BRepAdaptor_Surface.hxx>
#include <BRepBuilderAPI_Transform.hxx>
#include <BRepGProp.hxx>
#include <BRepTools_History.hxx>
#include <GProp_GProps.hxx>
#include <NCollection_IndexedMap.hxx>
#include <TopExp.hxx>
#include <TopExp_Explorer.hxx>
#include <TopTools_IndexedDataMapOfShapeListOfShape.hxx>
#include <TopTools_ListOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <gp_Pnt.hxx>
#include <gp_Vec.hxx>

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <numeric>
#include <tuple>
#include <utility>
#include <vector>

namespace naming {

using ShapeIndex = NCollection_IndexedMap<TopoDS_Shape, TopTools_ShapeMapHasher>;

enum : uint64_t {
    ROLE_FEATURE = 0xFEA7,
    ROLE_SIDE = 0x51DE,
    ROLE_CAP_START = 0xCA50,
    ROLE_CAP_END = 0xCA5E,
    ROLE_EDGE = 0xED6E,
    ROLE_DUP = 0xD0B1,
    ROLE_GEOM = 0x6E0,
    ROLE_FILLET = 0xF111,
    ROLE_CHAMFER = 0xC4A3,
    ROLE_MIRROR = 0x3133,
    ROLE_FACE_SIDE = 0xFA5D,
    ROLE_IMPORT = 0x1A90,
    ROLE_REGION = 0x2E61,
    ROLE_INDEX = 0x1DE5,
    ROLE_OFFSET = 0x0FF5,
    ROLE_COPY = 0xC09F,
};

constexpr uint32_t AGE_UNNAMED = 0xFFFFFFFFu;
constexpr uint32_t LOCAL_ID_SLOTS = 9999;

inline uint64_t splitmix(uint64_t x) {
    x += 0x9E3779B97F4A7C15ull;
    x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ull;
    x = (x ^ (x >> 27)) * 0x94D049BB133111EBull;
    return x ^ (x >> 31);
}

inline uint64_t mix(uint64_t a, uint64_t b) {
    return splitmix(splitmix(a) ^ (b * 0xD6E8FEB86659FD93ull + 0x632BE59BD9B4E019ull));
}

/// Name of the feature that creates geometry. `feature_id == 0` = unnamed (custom scripts,
/// tests): its faces are youngest in id allocation.
inline SubName feature_name(uint64_t feature_id) {
    return SubName{mix(ROLE_FEATURE, feature_id),
                   feature_id ? static_cast<uint32_t>(feature_id & 0xFFFFFFFFull) : AGE_UNNAMED, feature_id};
}

inline SubName derive(const SubName& base, uint64_t role, uint64_t tag) {
    return SubName{mix(base.key, mix(role, tag)), base.age, base.maker};
}

inline int64_t quant(double v, double scale) { return static_cast<int64_t>(std::llround(v * scale)); }

/// Geometric sort key / fallback identity of a face: surface type, centroid (1 um), area.
struct FaceGeom {
    int kind;
    int64_t cx, cy, cz, area;
    bool operator<(const FaceGeom& o) const {
        return std::tie(cx, cy, cz, area, kind) < std::tie(o.cx, o.cy, o.cz, o.area, o.kind);
    }
};

inline FaceGeom face_geom(const TopoDS_Face& f) {
    FaceGeom g{0, 0, 0, 0, 0};
    try {
        GProp_GProps p;
        BRepGProp::SurfaceProperties(f, p);
        gp_Pnt c = p.CentreOfMass();
        BRepAdaptor_Surface s(f, false);
        g = FaceGeom{static_cast<int>(s.GetType()), quant(c.X(), 1e3), quant(c.Y(), 1e3), quant(c.Z(), 1e3),
                     quant(std::fabs(p.Mass()), 1e2)};
    } catch (...) {}
    return g;
}

inline uint64_t geom_key(uint64_t role, const FaceGeom& g) {
    uint64_t k = mix(role, static_cast<uint64_t>(g.kind));
    k = mix(k, static_cast<uint64_t>(g.cx));
    k = mix(k, static_cast<uint64_t>(g.cy));
    k = mix(k, static_cast<uint64_t>(g.cz));
    return mix(k, static_cast<uint64_t>(g.area));
}

/// Edge midpoint (1 um), the geometric sort key of edges that share a name.
inline std::tuple<int64_t, int64_t, int64_t> edge_mid_key(const TopoDS_Edge& e) {
    try {
        BRepAdaptor_Curve c(e);
        gp_Pnt m = c.Value(0.5 * (c.FirstParameter() + c.LastParameter()));
        return {quant(m.X(), 1e3), quant(m.Y(), 1e3), quant(m.Z(), 1e3)};
    } catch (...) {
        return {0, 0, 0};
    }
}

/// Makes `names` a complete, duplicate-free name map of the faces of `shape`: unnamed faces get a
/// geometric name, faces sharing a name are told apart by geometric order (first keeps it).
inline void resolve_faces(const TopoDS_Shape& shape, NameMap& names) {
    ShapeIndex faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);
    const int n = faces.Extent();
    std::vector<SubName> nm(n);
    std::vector<FaceGeom> geom(n);
    std::vector<char> has_geom(n, 0);
    auto g = [&](int i) -> const FaceGeom& {
        if (!has_geom[i]) {
            geom[i] = face_geom(TopoDS::Face(faces(i + 1)));
            has_geom[i] = 1;
        }
        return geom[i];
    };
    for (int i = 0; i < n; ++i) {
        auto it = names.find(faces(i + 1));
        if (it != names.end()) nm[i] = it->second;
        else nm[i] = SubName{geom_key(ROLE_GEOM, g(i)), AGE_UNNAMED};
    }
    std::vector<int> order(n);
    std::iota(order.begin(), order.end(), 0);
    std::sort(order.begin(), order.end(), [&](int a, int b) {
        return nm[a].key != nm[b].key ? nm[a].key < nm[b].key : a < b;
    });
    for (int s = 0; s < n;) {
        int e = s + 1;
        while (e < n && nm[order[e]].key == nm[order[s]].key) ++e;
        if (e - s > 1) {
            std::vector<int> grp(order.begin() + s, order.begin() + e);
            std::sort(grp.begin(), grp.end(), [&](int a, int b) {
                const FaceGeom& ga = g(a);
                const FaceGeom& gb = g(b);
                if (ga < gb) return true;
                if (gb < ga) return false;
                return a < b;
            });
            for (size_t j = 1; j < grp.size(); ++j) {
                nm[grp[j]].whole = nm[grp[j]].whole_key();
                nm[grp[j]].key = mix(nm[grp[j]].key, mix(ROLE_DUP, j));
            }
        }
        s = e;
    }
    NameMap out;
    out.reserve(static_cast<size_t>(n));
    for (int i = 0; i < n; ++i) out.emplace(faces(i + 1), nm[i]);
    names.swap(out);
}

inline OcctShapeHandle* make_handle(const TopoDS_Shape& s, NameMap names) {
    resolve_faces(s, names);
    return new OcctShapeHandle{s, std::make_shared<const NameMap>(std::move(names))};
}

/// Complete face names of `h` (resolved on the fly for an unnamed handle).
inline NameMap names_of(const OcctShapeHandle* h) {
    NameMap m;
    if (h && h->names) m = *h->names;
    if (h) resolve_faces(h->shape, m);
    return m;
}

inline void merge_into(NameMap& dst, const NameMap& src) {
    for (const auto& kv : src) put_name(dst, kv.first, kv.second);
}

/// Hash-probe allocation of local ids 1..=LOCAL_ID_SLOTS, oldest names first. Inactive entries
/// get 0. Overflow (more than LOCAL_ID_SLOTS entries) continues at 10000.
inline void assign_local_ids(const std::vector<SubName>& names, const std::vector<char>& active, std::vector<uint32_t>& out) {
    out.assign(names.size(), 0);
    std::vector<int> order;
    order.reserve(names.size());
    for (size_t i = 0; i < names.size(); ++i) if (active[i]) order.push_back(static_cast<int>(i));
    std::sort(order.begin(), order.end(), [&](int a, int b) {
        const SubName& x = names[a];
        const SubName& y = names[b];
        if (x.age != y.age) return x.age < y.age;
        if (x.key != y.key) return x.key < y.key;
        return a < b;
    });
    std::vector<char> taken(LOCAL_ID_SLOTS + 1, 0);
    uint32_t used = 0, overflow = 10000;
    for (int i : order) {
        if (used >= LOCAL_ID_SLOTS) { out[i] = overflow++; continue; }
        uint32_t slot = 1 + static_cast<uint32_t>(names[i].key % LOCAL_ID_SLOTS);
        while (taken[slot]) slot = slot % LOCAL_ID_SLOTS + 1;
        taken[slot] = 1;
        out[i] = slot;
        ++used;
    }
}

/// Stable local ids of the faces and edges of one shape. `edge_ids[i] == 0` for degenerated and
/// seam edges (never shown, never referenced).
struct SubIds {
    ShapeIndex faces;
    std::vector<SubName> face_names;
    std::vector<uint32_t> face_ids;
    ShapeIndex edges;
    std::vector<SubName> edge_names;
    /// Features of the (first two) faces of each edge.
    std::vector<std::array<uint64_t, 2>> edge_makers;
    /// Lowest and highest name of the faces around each edge ({0, 0} = no face).
    std::vector<std::array<uint64_t, 2>> edge_faces;
    std::vector<uint32_t> edge_ids;

    int edge_index_of_id(uint32_t local_id) const {
        if (local_id == 0) return 0;
        for (size_t i = 0; i < edge_ids.size(); ++i) if (edge_ids[i] == local_id) return static_cast<int>(i) + 1;
        return 0;
    }
    int face_index_of_id(uint32_t local_id) const {
        if (local_id == 0) return 0;
        for (size_t i = 0; i < face_ids.size(); ++i) if (face_ids[i] == local_id) return static_cast<int>(i) + 1;
        return 0;
    }
    const SubName* edge_name(const TopoDS_Shape& e) const {
        int i = edges.FindIndex(e);
        return i > 0 ? &edge_names[i - 1] : nullptr;
    }
};

inline bool is_seam(const TopoDS_Edge& edge, const TopTools_IndexedDataMapOfShapeListOfShape& ef) {
    int i = ef.FindIndex(edge);
    if (i == 0) return false;
    const TopTools_ListOfShape& fl = ef(i);
    if (fl.IsEmpty()) return false;
    const TopoDS_Face& f0 = TopoDS::Face(fl.First());
    for (TopTools_ListOfShape::Iterator it(fl); it.More(); it.Next()) {
        if (!it.Value().IsSame(f0)) return false;
    }
    return BRep_Tool::IsClosed(edge, f0);
}

inline SubIds compute_ids(const TopoDS_Shape& shape, const NameMap& resolved_or_partial) {
    SubIds ids;
    TopExp::MapShapes(shape, TopAbs_FACE, ids.faces);
    const int nf = ids.faces.Extent();
    ids.face_names.resize(nf);
    bool complete = true;
    for (int i = 0; i < nf && complete; ++i) {
        auto it = resolved_or_partial.find(ids.faces(i + 1));
        if (it == resolved_or_partial.end()) complete = false;
        else ids.face_names[i] = it->second;
    }
    if (!complete) {
        // Unnamed faces present (handle built without history): resolve a full copy.
        NameMap names = resolved_or_partial;
        resolve_faces(shape, names);
        for (int i = 0; i < nf; ++i) ids.face_names[i] = names.at(ids.faces(i + 1));
    }
    assign_local_ids(ids.face_names, std::vector<char>(nf, 1), ids.face_ids);

    TopExp::MapShapes(shape, TopAbs_EDGE, ids.edges);
    TopTools_IndexedDataMapOfShapeListOfShape ef;
    TopExp::MapShapesAndAncestors(shape, TopAbs_EDGE, TopAbs_FACE, ef);
    const int ne = ids.edges.Extent();
    ids.edge_names.resize(ne);
    ids.edge_makers.assign(ne, {0, 0});
    ids.edge_faces.assign(ne, {0, 0});
    std::vector<char> active(ne, 0);
    for (int i = 0; i < ne; ++i) {
        const TopoDS_Edge& e = TopoDS::Edge(ids.edges(i + 1));
        if (BRep_Tool::Degenerated(e) || is_seam(e, ef)) continue;
        active[i] = 1;
        uint64_t lo = UINT64_MAX, hi = 0;
        uint64_t whole_lo = UINT64_MAX, whole_hi = 0;
        uint32_t age = 0;
        bool any = false;
        int k = ef.FindIndex(e);
        if (k > 0) {
            for (TopTools_ListOfShape::Iterator it(ef(k)); it.More(); it.Next()) {
                int fi = ids.faces.FindIndex(it.Value());
                if (fi == 0) continue;
                const SubName& fn = ids.face_names[fi - 1];
                lo = std::min(lo, fn.key);
                hi = std::max(hi, fn.key);
                whole_lo = std::min(whole_lo, fn.whole_key());
                whole_hi = std::max(whole_hi, fn.whole_key());
                age = std::max(age, fn.age);
                auto& by = ids.edge_makers[i];
                if (by[0] == 0) by[0] = fn.maker;
                else if (by[1] == 0 && by[0] != fn.maker) by[1] = fn.maker;
                any = true;
            }
        }
        if (any) {
            ids.edge_names[i] = SubName{mix(ROLE_EDGE, mix(lo, hi)), age};
            ids.edge_faces[i] = {whole_lo, whole_hi};
        } else {
            auto m = edge_mid_key(e);
            uint64_t key = mix(mix(ROLE_EDGE, static_cast<uint64_t>(std::get<0>(m))), mix(static_cast<uint64_t>(std::get<1>(m)), static_cast<uint64_t>(std::get<2>(m))));
            ids.edge_names[i] = SubName{key, AGE_UNNAMED};
        }
    }
    // Edges between the same two faces (e.g. both straight edges of a slot end) are told apart
    // by geometric order of their midpoints.
    std::vector<int> order;
    for (int i = 0; i < ne; ++i) if (active[i]) order.push_back(i);
    std::sort(order.begin(), order.end(), [&](int a, int b) {
        return ids.edge_names[a].key != ids.edge_names[b].key ? ids.edge_names[a].key < ids.edge_names[b].key : a < b;
    });
    for (size_t s = 0; s < order.size();) {
        size_t e = s + 1;
        while (e < order.size() && ids.edge_names[order[e]].key == ids.edge_names[order[s]].key) ++e;
        if (e - s > 1) {
            std::vector<std::pair<std::tuple<int64_t, int64_t, int64_t>, int>> grp;
            for (size_t j = s; j < e; ++j) grp.push_back({edge_mid_key(TopoDS::Edge(ids.edges(order[j] + 1))), order[j]});
            std::sort(grp.begin(), grp.end());
            for (size_t j = 1; j < grp.size(); ++j) {
                ids.edge_names[grp[j].second].key = mix(ids.edge_names[grp[j].second].key, mix(ROLE_DUP, j));
            }
        }
        s = e;
    }
    assign_local_ids(ids.edge_names, active, ids.edge_ids);
    return ids;
}

inline SubIds compute_ids(const OcctShapeHandle* h) {
    static const NameMap empty;
    return compute_ids(h->shape, h->names ? *h->names : empty);
}

/// Carries face names through an operation's history. Works with any OCCT maker exposing
/// `Modified()` (BRepBuilderAPI_MakeShape, BRepAlgoAPI_*, BRepTools_History). Unchanged faces
/// (present in `result`) keep their name; deleted faces drop out.
template <class Hist>
inline NameMap propagate(const NameMap& in, Hist& hist, const TopoDS_Shape& result) {
    ShapeIndex rf;
    TopExp::MapShapes(result, TopAbs_FACE, rf);
    NameMap out;
    for (const auto& kv : in) {
        const TopoDS_Shape& s = kv.first;
        if (s.ShapeType() != TopAbs_FACE) continue;
        bool mapped = false;
        try {
            const TopTools_ListOfShape& mods = hist.Modified(s);
            for (TopTools_ListOfShape::Iterator it(mods); it.More(); it.Next()) {
                if (it.Value().ShapeType() == TopAbs_FACE && rf.Contains(it.Value())) {
                    put_name(out, it.Value(), kv.second);
                    mapped = true;
                }
            }
        } catch (...) {}
        if (!mapped && rf.Contains(s)) put_name(out, s, kv.second);
    }
    return out;
}

/// Names the faces `hist` generated from the given sub-shapes (edges -> side / blend faces).
template <class Hist>
inline void name_generated(NameMap& out, Hist& hist, const std::vector<std::pair<TopoDS_Shape, SubName>>& from, const TopoDS_Shape& result) {
    ShapeIndex rf;
    TopExp::MapShapes(result, TopAbs_FACE, rf);
    for (const auto& p : from) {
        try {
            const TopTools_ListOfShape& gen = hist.Generated(p.first);
            for (TopTools_ListOfShape::Iterator it(gen); it.More(); it.Next()) {
                if (it.Value().ShapeType() == TopAbs_FACE && rf.Contains(it.Value())) put_name(out, it.Value(), p.second);
            }
        } catch (...) {}
    }
}

/// Names every face of `sub` (e.g. a maker's FirstShape()/LastShape()) that is in `result`.
inline void name_faces_of(NameMap& out, const TopoDS_Shape& sub, const SubName& n, const TopoDS_Shape& result) {
    if (sub.IsNull()) return;
    ShapeIndex rf;
    TopExp::MapShapes(result, TopAbs_FACE, rf);
    for (TopExp_Explorer ex(sub, TopAbs_FACE); ex.More(); ex.Next()) {
        if (rf.Contains(ex.Current())) put_name(out, ex.Current(), n);
    }
}

/// Names through a BRepBuilderAPI_Transform copy; `role != 0` derives new names (mirror copies).
inline NameMap remap_transform(const NameMap& in, BRepBuilderAPI_Transform& x, uint64_t role) {
    NameMap out;
    for (const auto& kv : in) {
        if (kv.first.ShapeType() != TopAbs_FACE) continue;
        try {
            TopoDS_Shape m = x.ModifiedShape(kv.first);
            if (!m.IsNull()) put_name(out, m, role ? derive(kv.second, role, 0) : kv.second);
        } catch (...) {}
    }
    return out;
}

/// Names of `moved` (= `orig.Moved(loc)`): same structure, so faces correspond by index.
inline NameMap remap_moved(const NameMap& in, const TopoDS_Shape& orig, const TopoDS_Shape& moved) {
    ShapeIndex a, b;
    TopExp::MapShapes(orig, TopAbs_FACE, a);
    TopExp::MapShapes(moved, TopAbs_FACE, b);
    NameMap out;
    for (int i = 1; i <= a.Extent() && i <= b.Extent(); ++i) {
        auto it = in.find(a(i));
        if (it != in.end()) put_name(out, b(i), it->second);
    }
    return out;
}

/// ShapeUpgrade_UnifySameDomain with names carried by its BRepTools_History.
inline TopoDS_Shape unify_named(const TopoDS_Shape& s, NameMap& names) {
    if (s.IsNull()) return s;
    try {
        ShapeUpgrade_UnifySameDomain up(s, Standard_True, Standard_True, Standard_True);
        up.Build();
        if (!up.Shape().IsNull()) {
            const occ::handle<BRepTools_History>& h = up.History();
            if (!h.IsNull()) names = propagate(names, *h, up.Shape());
            return up.Shape();
        }
    } catch (...) {}
    return s;
}

/// Sketch profile segments with per-segment entity tags (0 = untagged), in the sketch frame.
struct Profile {
    gp_Pnt org;
    gp_Vec u, v;
    const OcctWireSegC* segs;
    const uint32_t* offsets;
    const int32_t* parents;
    size_t num_loops;
    const uint64_t* seg_tags; // nullable

    uint64_t tag(size_t seg) const { return seg_tags ? seg_tags[seg] : 0; }

    /// Region identity of an outer loop: its smallest entity tag (stable when loops reorder).
    uint64_t region_tag(size_t outer) const {
        uint64_t best = 0;
        for (uint32_t s = offsets[outer]; s < offsets[outer + 1]; ++s) {
            uint64_t t = tag(s);
            if (t != 0 && (best == 0 || t < best)) best = t;
        }
        return best != 0 ? best : mix(ROLE_REGION, outer);
    }
};

inline double seg_distance_uv(const OcctWireSegC& s, double pu, double pv) {
    if (s.kind == 2) {
        double d = std::hypot(pu - s.p0[0], pv - s.p0[1]);
        return std::fabs(d - s.pmid[0]);
    }
    if (s.kind == 1) {
        // Circle through p0, pmid, p1; the arc is the part of it on pmid's side of the chord.
        double ax = s.p0[0], ay = s.p0[1], bx = s.pmid[0], by = s.pmid[1], cx = s.p1[0], cy = s.p1[1];
        double d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
        if (std::fabs(d) > 1e-12) {
            double a2 = ax * ax + ay * ay, b2 = bx * bx + by * by, c2 = cx * cx + cy * cy;
            double ux = (a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d;
            double uy = (a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d;
            double r = std::hypot(ax - ux, ay - uy);
            double dist = std::fabs(std::hypot(pu - ux, pv - uy) - r);
            double side_mid = (cx - ax) * (by - ay) - (cy - ay) * (bx - ax);
            double side_p = (cx - ax) * (pv - ay) - (cy - ay) * (pu - ax);
            if (side_mid * side_p < 0.0) dist += r; // other side of the chord: not on this arc
            return dist;
        }
    }
    if (s.kind == 3) {
        double best = 1e300, x0 = s.p0[0], y0 = s.p0[1];
        for (int i = 1; i <= 128; ++i) {
            double t = i / 128.0, w = 1.0 - t;
            double x1 = w * w * w * s.p0[0] + 3 * w * w * t * s.pmid[0] + 3 * w * t * t * s.c2[0] + t * t * t * s.p1[0];
            double y1 = w * w * w * s.p0[1] + 3 * w * w * t * s.pmid[1] + 3 * w * t * t * s.c2[1] + t * t * t * s.p1[1];
            double ex = x1 - x0, ey = y1 - y0, l = ex * ex + ey * ey;
            double k = l > 1e-24 ? std::clamp(((pu - x0) * ex + (pv - y0) * ey) / l, 0.0, 1.0) : 0.0;
            best = std::min(best, std::hypot(pu - (x0 + k * ex), pv - (y0 + k * ey)));
            x0 = x1;
            y0 = y1;
        }
        return best;
    }
    // Line (or degenerate arc): point-segment distance.
    double ax = s.p0[0], ay = s.p0[1], bx = s.p1[0], by = s.p1[1];
    double dx = bx - ax, dy = by - ay;
    double l2 = dx * dx + dy * dy;
    double t = l2 > 1e-24 ? std::clamp(((pu - ax) * dx + (pv - ay) * dy) / l2, 0.0, 1.0) : 0.0;
    return std::hypot(pu - (ax + t * dx), pv - (ay + t * dy));
}

/// Matches every edge of a planar profile face (built from loop `outer` and its holes) to the
/// sketch segment it came from, by the edge midpoint in the sketch frame.
inline std::vector<std::pair<TopoDS_Shape, uint64_t>> match_profile_edges(const TopoDS_Face& face, const Profile& p, size_t outer) {
    std::vector<std::pair<TopoDS_Shape, uint64_t>> out;
    if (!p.seg_tags) return out;
    ShapeIndex edges;
    TopExp::MapShapes(face, TopAbs_EDGE, edges);
    for (int i = 1; i <= edges.Extent(); ++i) {
        const TopoDS_Edge& e = TopoDS::Edge(edges(i));
        if (BRep_Tool::Degenerated(e)) continue;
        gp_Pnt m;
        try {
            BRepAdaptor_Curve c(e);
            m = c.Value(0.5 * (c.FirstParameter() + c.LastParameter()));
        } catch (...) { continue; }
        gp_Vec rel(p.org, m);
        double pu = rel.Dot(p.u) / p.u.SquareMagnitude();
        double pv = rel.Dot(p.v) / p.v.SquareMagnitude();
        double best = 1e-3;
        uint64_t tag = 0;
        for (size_t l = 0; l < p.num_loops; ++l) {
            if (l != outer && p.parents[l] != static_cast<int32_t>(outer)) continue;
            for (uint32_t s = p.offsets[l]; s < p.offsets[l + 1]; ++s) {
                double d = seg_distance_uv(p.segs[s], pu, pv);
                if (d < best) { best = d; tag = p.tag(s); }
            }
        }
        if (tag != 0) out.push_back({e, tag});
    }
    return out;
}

/// Side faces named from profile edge tags, caps from the region tag, through any sweep maker
/// with Generated()/FirstShape()/LastShape() (MakePrism, MakeRevol, MakePipe, MakePipeShell).
/// `caps_swapped`: the maker swept from the far end back to the profile (a reversed extrude), so
/// LastShape() is the cap on the profile plane and keeps the start-cap name.
template <class Maker>
inline NameMap name_sweep(Maker& mk, const std::vector<std::pair<TopoDS_Shape, uint64_t>>& edge_tags,
                          const SubName& feat, uint64_t region_tag, const TopoDS_Shape& result,
                          bool caps_swapped = false) {
    NameMap out;
    std::vector<std::pair<TopoDS_Shape, SubName>> from;
    from.reserve(edge_tags.size());
    for (const auto& et : edge_tags) from.push_back({et.first, derive(feat, ROLE_SIDE, et.second)});
    name_generated(out, mk, from, result);
    const uint64_t first_role = caps_swapped ? ROLE_CAP_END : ROLE_CAP_START;
    const uint64_t last_role = caps_swapped ? ROLE_CAP_START : ROLE_CAP_END;
    try { name_faces_of(out, mk.FirstShape(), derive(feat, first_role, region_tag), result); } catch (...) {}
    try { name_faces_of(out, mk.LastShape(), derive(feat, last_role, region_tag), result); } catch (...) {}
    return out;
}

/// Remaps profile edge tags through a transform of the profile face.
inline std::vector<std::pair<TopoDS_Shape, uint64_t>> remap_edge_tags(const std::vector<std::pair<TopoDS_Shape, uint64_t>>& in, BRepBuilderAPI_Transform& x) {
    std::vector<std::pair<TopoDS_Shape, uint64_t>> out;
    for (const auto& et : in) {
        try {
            TopoDS_Shape m = x.ModifiedShape(et.first);
            if (!m.IsNull()) out.push_back({m, et.second});
        } catch (...) {}
    }
    return out;
}

/// Names what is still unnamed by its position in `shape` (makers that list their faces in a
/// fixed order but record no history for some of them).
inline void name_rest(NameMap& out, const TopoDS_Shape& shape, const SubName& feat) {
    ShapeIndex faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);
    // Counted in size_t on purpose: with an int index, optimised MSVC 14.44 builds asked the map
    // for a negative one.
    const size_t n = faces.Size();
    for (size_t i = 1; i <= n; ++i) {
        const TopoDS_Shape& f = faces(i);
        if (out.find(f) == out.end()) out.emplace(f, derive(feat, ROLE_INDEX, i));
    }
}

} // namespace naming
