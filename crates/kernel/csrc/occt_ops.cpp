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
#include <BRepAlgoAPI_BooleanOperation.hxx>
#include <BRepAlgoAPI_Section.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Common.hxx>
#include <BRepCheck_Analyzer.hxx>
#include <BRepGProp.hxx>
#include <GProp_GProps.hxx>
#include <TopExp_Explorer.hxx>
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

#include <BinTools.hxx>
#include <BinTools_FormatVersion.hxx>

#include <sstream>
#include <algorithm>
#include <cmath>
#include <future>
#include <memory>
#include <unordered_map>
#include <unordered_set>
#include <vector>

namespace {

double solid_volume(const TopoDS_Shape& s) {
    GProp_GProps p;
    BRepGProp::VolumeProperties(s, p);
    return std::fabs(p.Mass());
}

double solid_volume(const OcctShapeHandle* h) {
    std::lock_guard<std::mutex> hold(h->known->lock);
    if (h->known->volume < 0.0) h->known->volume = solid_volume(h->shape);
    return h->known->volume;
}

bool is_valid(const OcctShapeHandle* h) {
    std::lock_guard<std::mutex> hold(h->known->lock);
    if (h->known->valid < 0) h->known->valid = BRepCheck_Analyzer(h->shape, true, true).IsValid() ? 1 : 0;
    return h->known->valid == 1;
}

bool has_solid(const TopoDS_Shape& s) { return TopExp_Explorer(s, TopAbs_SOLID).More(); }

bool boxes_meet(const TopoDS_Shape& a, const TopoDS_Shape& b) {
    Bnd_Box x, y;
    BRepBndLib::Add(a, x);
    BRepBndLib::Add(b, y);
    return !x.IsVoid() && !y.IsVoid() && !x.IsOut(y);
}

using Tools = std::vector<const OcctShapeHandle*>;

enum { OP_FUSE = 1, OP_CUT = 2, OP_COMMON = 3 };

/// One boolean of `base` with all tools at once; null when OpenCASCADE gives up. The inputs are
/// never changed (they are shared with other results). `fuzzy` = extra tolerance in mm.
TopoDS_Shape run_boolean(const TopoDS_Shape& base, const Tools& tools, int op, double fuzzy, NameMap* names) {
    TopTools_ListOfShape args, others;
    args.Append(base);
    for (const auto* t : tools) others.Append(t->shape);
    BRepAlgoAPI_BooleanOperation b;
    b.SetArguments(args);
    b.SetTools(others);
    b.SetOperation(op == OP_FUSE ? BOPAlgo_FUSE : op == OP_CUT ? BOPAlgo_CUT : BOPAlgo_COMMON);
    b.SetRunParallel(true);
    b.SetNonDestructive(true);
    if (fuzzy > 0.0) b.SetFuzzyValue(fuzzy);
    occ::handle<StopWhenCancelled> stop;
    b.Build(StopWhenCancelled::range(stop));
    if (is_cancelled() || !b.IsDone() || b.HasErrors()) return TopoDS_Shape();
    if (names) *names = naming::propagate(*names, b, b.Shape());
    return b.Shape();
}

/// Whether the result can be right, judged by volumes: a boolean that went wrong usually loses
/// or keeps a whole body without reporting anything. `got` = the volume of the result, measured
/// when all operands are solids.
bool volume_fits(const OcctShapeHandle* base, const Tools& tools, int op, double got) {
    const double own = solid_volume(base);
    double all = 0.0, most = own;
    for (const auto* t : tools) {
        const double v = solid_volume(t);
        all += v;
        most = std::max(most, v);
    }
    const double slack = 1e-3 * own + 1e-6;
    if (op == OP_FUSE) return got >= most * (1.0 - 1e-3) && got <= (own + all) * 1.001 + 1e-6;
    if (op == OP_COMMON) return got <= own + slack && got <= all * 1.001 + 1e-6;
    if (got > own + slack || got < own - all * 1.001 - slack) return false;
    // Nothing or a lot gone: what the tools share with the part must account for it.
    const bool nothing = own - got <= 1e-9 * own + 1e-9, much = got < 0.5 * own;
    if (!nothing && !much) return true;
    bool near = false;
    for (const auto* t : tools) near = near || boxes_meet(base->shape, t->shape);
    if (!near) return nothing;
    const TopoDS_Shape shared = run_boolean(base->shape, tools, OP_COMMON, 0.0, nullptr);
    if (shared.IsNull()) return false;
    const double due = solid_volume(shared);
    return nothing ? due <= 1e-6 * own + 1e-6 : std::fabs(own - due - got) <= slack;
}

/// `s` with the solids that have a face named in `own` before the others: what a join left
/// apart from the part it was meant for comes after the part itself.
TopoDS_Shape base_first(const TopoDS_Shape& s, const NameMap& names, const std::unordered_set<uint64_t>& own) {
    std::vector<TopoDS_Shape> mine, others;
    for (TopExp_Explorer solid(s, TopAbs_SOLID); solid.More(); solid.Next()) {
        bool found = false;
        for (TopExp_Explorer f(solid.Current(), TopAbs_FACE); f.More() && !found; f.Next()) {
            const auto n = names.find(f.Current());
            found = n != names.end() && own.count(n->second.key) > 0;
        }
        (found ? mine : others).push_back(solid.Current());
    }
    if (mine.empty() || others.empty()) return s;
    TopoDS_Compound all;
    BRep_Builder builder;
    builder.MakeCompound(all);
    for (const auto& x : mine) builder.Add(all, x);
    for (const auto& x : others) builder.Add(all, x);
    return all;
}

/// The boolean with checked result: tried again with a small tolerance, then tool by tool.
/// Null when no attempt gives a result that can be right.
OcctShapeHandle* checked_boolean(const OcctShapeHandle* base, const Tools& tools, int op) {
    // Face names of all operands, carried through the boolean and unify histories.
    NameMap before = naming::names_of(base);
    for (const auto* t : tools) naming::merge_into(before, naming::names_of(t));
    std::unordered_set<uint64_t> own;
    if (op == OP_FUSE) for (const auto& n : naming::names_of(base)) own.insert(n.second.key);
    const auto finish = [&own](const TopoDS_Shape& r, NameMap names, double volume, bool valid) {
        const TopoDS_Shape whole = base_first(naming::unify_named(r, names), names, own);
        OcctShapeHandle* h = naming::make_handle(whole, std::move(names));
        h->known->volume = volume;
        // Joining faces may have changed that.
        if (!valid) h->known->valid = 0;
        return h;
    };
    // Flaws a part already has (imported ones often do) come back in every result. Looked at only
    // when a result has one: it takes as long as the check of the result.
    const auto sound = [&] { return is_valid(base) && std::all_of(tools.begin(), tools.end(), [](const auto* t) { return is_valid(t); }); };
    const bool solids = has_solid(base->shape) && std::all_of(tools.begin(), tools.end(), [](const auto* t) { return has_solid(t->shape); });
    TopoDS_Shape usable;
    NameMap usable_names;
    double usable_volume = -1.0;
    for (const double fuzzy : {0.0, 1e-5, 1e-4}) {
        if (is_cancelled()) return nullptr;
        NameMap names = before;
        TopoDS_Shape r;
        double got = -1.0;
        bool valid = false;
        try {
            r = run_boolean(base->shape, tools, op, fuzzy, &names);
            if (r.IsNull()) continue;
            // Both take long on a large part and only read it.
            std::future<double> measured;
            if (solids) measured = std::async(std::launch::async, [&r] { return solid_volume(r); });
            valid = BRepCheck_Analyzer(r, true, true).IsValid();
            if (solids) {
                got = measured.get();
                if (!volume_fits(base, tools, op, got)) continue;
            }
        } catch (const Standard_Failure&) {
            continue;
        }
        if (valid || !sound()) return finish(r, std::move(names), got, valid);
        if (usable.IsNull()) { usable = r; usable_names = std::move(names); usable_volume = got; }
    }
    if (tools.size() > 1 && op != OP_COMMON) {
        std::unique_ptr<OcctShapeHandle> r;
        for (const auto* t : tools) {
            r.reset(checked_boolean(r ? r.get() : base, Tools{t}, op));
            if (!r) break;
        }
        if (r) return r.release();
    }
    return usable.IsNull() ? nullptr : finish(usable, std::move(usable_names), usable_volume, false);
}

} // namespace

/// Volume in mm3 (kept with the shape); negative when it cannot be measured.
extern "C" double occt_volume(const OcctShapeHandle* h) {
    if (!h) return -1.0;
    try { return solid_volume(h); } catch (...) { return -1.0; }
}

/// What is known of the volume without measuring it; negative = nothing.
extern "C" double occt_known_volume(const OcctShapeHandle* h) {
    if (!h) return -1.0;
    std::lock_guard<std::mutex> hold(h->known->lock);
    return h->known->volume;
}

thread_local const volatile uint8_t* g_cancel = nullptr;

/// `flag` is read until another one (or null) is set on this thread.
extern "C" void occt_watch_cancel(const uint8_t* flag) { g_cancel = flag; }

extern "C" OcctShapeHandle* occt_empty_shape() {
    TopoDS_Compound c;
    BRep_Builder().MakeCompound(c);
    return new OcctShapeHandle{c, nullptr};
}

// Bytes of a shape: volume, validity, the names of its faces in the order of the shape, then the
// shape itself in OpenCASCADE's binary format (which keeps that order), without triangles.

extern "C" int occt_shape_to_bytes(const OcctShapeHandle* h, uint8_t** data, size_t* len) {
    if (!h || !data || !len) return 0;
    try {
        std::ostringstream out(std::ios::binary);
        const auto put = [&out](const auto& v) { out.write(reinterpret_cast<const char*>(&v), sizeof v); };
        {
            std::lock_guard<std::mutex> hold(h->known->lock);
            put(h->known->volume);
            put(static_cast<int32_t>(h->known->valid));
        }
        const NameMap names = naming::names_of(h);
        naming::ShapeIndex faces;
        TopExp::MapShapes(h->shape, TopAbs_FACE, faces);
        put(static_cast<uint32_t>(faces.Extent()));
        for (int i = 1; i <= faces.Extent(); ++i) {
            const SubName& n = names.at(faces(i));
            put(n.key);
            put(n.age);
            put(n.maker);
            put(n.whole);
        }
        BinTools::Write(h->shape, out, false, false, BinTools_FormatVersion_CURRENT);
        if (!out) return 0;
        const std::string s = out.str();
        *data = new uint8_t[s.size()];
        std::memcpy(*data, s.data(), s.size());
        *len = s.size();
        return 1;
    } catch (...) {
        return 0;
    }
}

extern "C" void occt_free_bytes(uint8_t* data) { delete[] data; }

extern "C" OcctShapeHandle* occt_shape_from_bytes(const uint8_t* data, size_t len) {
    if (!data) return nullptr;
    try {
        std::istringstream in(std::string(reinterpret_cast<const char*>(data), len), std::ios::binary);
        const auto get = [&in](auto& v) { in.read(reinterpret_cast<char*>(&v), sizeof v); };
        double volume = -1.0;
        int32_t valid = -1;
        uint32_t count = 0;
        get(volume);
        get(valid);
        get(count);
        if (!in || count > len / 28) return nullptr;
        std::vector<SubName> list(count);
        for (auto& n : list) {
            get(n.key);
            get(n.age);
            get(n.maker);
            get(n.whole);
        }
        TopoDS_Shape shape;
        BinTools::Read(shape, in);
        if (shape.IsNull()) return nullptr;
        naming::ShapeIndex faces;
        TopExp::MapShapes(shape, TopAbs_FACE, faces);
        if (static_cast<uint32_t>(faces.Extent()) != count) return nullptr;
        NameMap names;
        for (uint32_t i = 0; i < count; ++i) names.emplace(faces(static_cast<int>(i) + 1), list[i]);
        auto* h = new OcctShapeHandle{shape, std::make_shared<const NameMap>(std::move(names))};
        h->known->volume = volume;
        h->known->valid = valid;
        return h;
    } catch (...) {
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_combine_shapes(
    const OcctShapeHandle* base, const OcctShapeHandle* const* tools, size_t tool_count, int op_mode, char** out_error
) {
    if (out_error) *out_error = nullptr;
    const Tools list(tools, tools + (tools ? tool_count : 0));
    if (!base || list.empty() || std::find(list.begin(), list.end(), nullptr) != list.end()) {
        set_err(out_error, "Null shape handle passed to occt_combine_shapes.");
        return nullptr;
    }
    try {
        if (op_mode == 0) {
            NameMap names = naming::names_of(base);
            for (const auto* t : list) naming::merge_into(names, naming::names_of(t));
            TopoDS_Compound comp;
            BRep_Builder builder;
            builder.MakeCompound(comp);
            builder.Add(comp, base->shape);
            for (const auto* t : list) builder.Add(comp, t->shape);
            return naming::make_handle(comp, std::move(names));
        }
        if (op_mode < OP_FUSE || op_mode > OP_COMMON) { set_err(out_error, "Unknown op_mode in occt_combine_shapes."); return nullptr; }
        OcctShapeHandle* done = checked_boolean(base, list, op_mode);
        if (!done) {
            set_err(out_error, std::string(op_mode == OP_FUSE ? "these bodies could not be joined" : op_mode == OP_CUT ? "this cut could not be made" : "the shared volume could not be computed")
                + " correctly, so nothing was changed; move or resize it slightly (faces that almost touch are the usual cause)");
        }
        return done;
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
        if (count == 1) arr[0]->known = handle->known;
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

namespace {

constexpr double TOUCH_MM = 1e-4;

struct BoxedFace {
    TopoDS_Face face;
    Bnd_Box box;
};

std::vector<BoxedFace> faces_near(const TopoDS_Shape& s, const Bnd_Box& where) {
    std::vector<BoxedFace> out;
    for (TopExp_Explorer ex(s, TopAbs_FACE); ex.More(); ex.Next()) {
        BoxedFace f{TopoDS::Face(ex.Current()), {}};
        BRepBndLib::Add(f.face, f.box);
        f.box.Enlarge(TOUCH_MM);
        if (!f.box.IsVoid() && !f.box.IsOut(where)) out.push_back(std::move(f));
    }
    return out;
}

/// Whether some solid of `outer` contains `s` (known not to cross its faces).
bool contains(const TopoDS_Shape& outer, const TopoDS_Shape& s) {
    for (TopExp_Explorer part(s, TopAbs_SHELL); part.More(); part.Next()) {
        TopExp_Explorer v(part.Current(), TopAbs_VERTEX);
        if (!v.More()) continue;
        const gp_Pnt p = BRep_Tool::Pnt(TopoDS::Vertex(v.Current()));
        for (TopExp_Explorer solid(outer, TopAbs_SOLID); solid.More(); solid.Next()) {
            if (BRepClass3d_SolidClassifier(solid.Current(), p, TOUCH_MM).State() != TopAbs_OUT) return true;
        }
    }
    return false;
}

} // namespace

/// `exact` = 0: whether they may touch, judged by the boxes of their faces (quick; "no" is sure).
/// Else the faces near each other are intersected.
extern "C" int occt_shapes_touch(const OcctShapeHandle* a, const OcctShapeHandle* b, int exact) {
    if (!a || !b) return 0;
    try {
        Bnd_Box b1, b2;
        BRepBndLib::Add(a->shape, b1);
        BRepBndLib::Add(b->shape, b2);
        if (b1.IsVoid() || b2.IsVoid()) return 0;
        b1.Enlarge(TOUCH_MM);
        b2.Enlarge(TOUCH_MM);
        if (b1.IsOut(b2)) return 0;
        const auto fa = faces_near(a->shape, b2), fb = faces_near(b->shape, b1);
        TopoDS_Compound near_a, near_b;
        BRep_Builder builder;
        builder.MakeCompound(near_a);
        builder.MakeCompound(near_b);
        std::vector<char> used(fb.size(), 0);
        bool any = false;
        for (const auto& x : fa) {
            bool meets = false;
            for (size_t i = 0; i < fb.size(); ++i) {
                if (x.box.IsOut(fb[i].box)) continue;
                if (!exact) return 1;
                meets = true;
                if (!used[i]) builder.Add(near_b, fb[i].face);
                used[i] = 1;
            }
            if (meets) builder.Add(near_a, x.face);
            any = any || meets;
        }
        if (any) {
            BRepAlgoAPI_Section meet(near_a, near_b, false);
            meet.SetRunParallel(true);
            meet.SetNonDestructive(true);
            meet.SetFuzzyValue(TOUCH_MM);
            occ::handle<StopWhenCancelled> stop;
            meet.Build(StopWhenCancelled::range(stop));
            if (meet.IsDone() && TopExp_Explorer(meet.Shape(), TopAbs_VERTEX).More()) return 1;
        }
        return contains(a->shape, b->shape) || contains(b->shape, a->shape) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

/// Which of `others` touch or cross `a`, found with one intersection of everything that is near.
extern "C" int occt_touching(const OcctShapeHandle* a, const OcctShapeHandle* const* others, size_t count, uint8_t* out) {
    if (!a || !others || !out) return 0;
    std::fill(out, out + count, uint8_t{0});
    try {
        Bnd_Box box;
        BRepBndLib::Add(a->shape, box);
        box.Enlarge(TOUCH_MM);
        std::vector<std::vector<BoxedFace>> faces(count);
        Bnd_Box all;
        for (size_t i = 0; i < count; ++i) {
            if (!others[i]) return 0;
            faces[i] = faces_near(others[i]->shape, box);
            for (const auto& f : faces[i]) all.Add(f.box);
        }
        TopoDS_Compound mine, theirs;
        BRep_Builder builder;
        builder.MakeCompound(mine);
        builder.MakeCompound(theirs);
        std::unordered_map<TopoDS_Shape, size_t, TopTools_ShapeMapHasher, TopTools_ShapeMapHasher> owner;
        bool any = false;
        if (!all.IsVoid()) {
            for (const auto& x : faces_near(a->shape, all)) {
                bool meets = false;
                for (size_t i = 0; i < count; ++i) {
                    for (const auto& y : faces[i]) {
                        if (x.box.IsOut(y.box)) continue;
                        meets = true;
                        if (owner.emplace(y.face, i).second) builder.Add(theirs, y.face);
                    }
                }
                if (meets) builder.Add(mine, x.face);
                any = any || meets;
            }
        }
        std::vector<char> unsure(count, 0);
        if (any) {
            BRepAlgoAPI_Section meet(mine, theirs, false);
            meet.SetRunParallel(true);
            meet.SetNonDestructive(true);
            meet.SetFuzzyValue(TOUCH_MM);
            occ::handle<StopWhenCancelled> stop;
            meet.Build(StopWhenCancelled::range(stop));
            for (const auto& o : owner) unsure[o.second] = 1;
            if (meet.IsDone()) {
                for (TopExp_Explorer e(meet.Shape(), TopAbs_EDGE); e.More(); e.Next()) {
                    TopoDS_Shape face;
                    if (!meet.HasAncestorFaceOn2(e.Current(), face)) continue;
                    const auto of = owner.find(face);
                    if (of != owner.end()) out[of->second] = 1;
                }
            }
        }
        for (size_t i = 0; i < count; ++i) {
            // Contact in a point or along an existing edge leaves no edge of its own.
            if (!out[i] && unsure[i]) out[i] = static_cast<uint8_t>(occt_shapes_touch(a, others[i], 1));
            else if (!out[i]) out[i] = contains(a->shape, others[i]->shape) || contains(others[i]->shape, a->shape) ? 1 : 0;
        }
        return 1;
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

enum class Fit { Wrong, Flawed, Good };

/// Whether rounding or bevelling edges gave something that can be right. OpenCASCADE sometimes
/// says "done" and answers with a body that lost a side or crosses itself. `length` = of the
/// edges worked on, `size` = radius or larger distance. Flawed = the sizes are plausible, but
/// the body has errors the one before did not have.
static Fit judge_edges(const TopoDS_Shape& before, const TopoDS_Shape& after, double length, double size) {
    if (after.IsNull()) return Fit::Wrong;
    if (!has_solid(before)) return Fit::Good;
    if (!has_solid(after)) return Fit::Wrong;
    GProp_GProps a, b;
    BRepGProp::VolumeProperties(before, a);
    BRepGProp::VolumeProperties(after, b);
    const double v0 = std::fabs(a.Mass()), v1 = std::fabs(b.Mass());
    // What a radius takes from an edge as sharp as 25 degrees; blunter ones lose less.
    if (v1 <= 0.0 || std::fabs(v1 - v0) > 4.0 * size * size * (length + 2.0 * size) + 1e-6 * v0) return Fit::Wrong;
    if (BRepCheck_Analyzer(after, true, true).IsValid()) return Fit::Good;
    return BRepCheck_Analyzer(before, true, true).IsValid() ? Fit::Flawed : Fit::Good;
}

template <class Maker> static double worked_length(const Maker& mk) {
    double l = 0.0;
    for (int i = 1; i <= mk.NbContours(); ++i) l += mk.Length(i);
    return l;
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

        bool multi_ok = false, flawed = false;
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
                const Fit fit = mk.IsDone() ? judge_edges(shape->shape, mk.Shape(), worked_length(mk), radius_mm) : Fit::Wrong;
                if (fit != Fit::Wrong) {
                    result_shape = mk.Shape();
                    result_names = naming::propagate(in_names, mk, result_shape);
                    naming::name_generated(result_names, mk, blend_names, result_shape);
                    multi_ok = fit == Fit::Good;
                    flawed = !multi_ok;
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
                    if (mk.IsDone() && judge_edges(cur, mk.Shape(), worked_length(mk), radius_mm) == Fit::Good) {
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
            if (success_count == 0 && !flawed) {
                set_err(out_error, "The radius " + mm_text(radius_mm) + " does not fit these edges; use a smaller one");
                return nullptr;
            }
            // One by one gave less: all at once has a flaw, but every edge.
            if (flawed && refused > 0) {
                refused = 0;
            } else {
                result_shape = cur;
                result_names = std::move(cur_names);
            }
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

    // The first distance belongs to the larger face. Asked from the smaller one, the distances
    // change places: the same bevel, which OpenCASCADE sometimes builds only that way round.
    const auto attempt = [&](const auto& add) {
        try {
            BRepFilletAPI_MakeChamfer mk(in_shape);
            add(mk);
            mk.Build();
            if (!mk.IsDone() || judge_edges(in_shape, mk.Shape(), worked_length(mk), mode == 1 ? std::max(d1, d2) : d1) != Fit::Good) return false;
            finish(mk);
            return true;
        } catch (...) {
            return false;
        }
    };
    if (mode == 0 && attempt([&](auto& mk) { mk.Add(d1, edge); })) return true;
    for (size_t fi = 0; fi < candidate_faces.size(); ++fi) {
        const TopoDS_Face& face = candidate_faces[fi];
        const bool ok = mode == 0 ? attempt([&](auto& mk) { mk.Add(d1, d1, edge, face); })
                      : mode == 1 ? attempt([&](auto& mk) { fi == 0 ? mk.Add(d1, d2, edge, face) : mk.Add(d2, d1, edge, face); })
                      : fi == 0 && attempt([&](auto& mk) { mk.AddDA(d1, angle_rad, edge, face); });
        if (ok) return true;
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

        bool multi_ok = false, flawed = false;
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
                const double size = mode == 1 ? std::max(dist1_mm, dist2_mm) : dist1_mm;
                const Fit fit = mk.IsDone() ? judge_edges(shape->shape, mk.Shape(), worked_length(mk), size) : Fit::Wrong;
                if (fit != Fit::Wrong) {
                    result_shape = mk.Shape();
                    result_names = naming::propagate(in_names, mk, result_shape);
                    naming::name_generated(result_names, mk, chamfer_names, result_shape);
                    multi_ok = fit == Fit::Good;
                    flawed = !multi_ok;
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
            if (success_count == 0 && !flawed) {
                set_err(out_error, "The distance " + mm_text(dist1_mm) + " does not fit these edges; use a smaller one");
                return nullptr;
            }
            if (flawed && refused > 0) {
                refused = 0;
            } else {
                result_shape = cur;
                result_names = std::move(cur_names);
            }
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
