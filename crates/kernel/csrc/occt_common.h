#pragma once

#include <TopoDS_Shape.hxx>
#include <BRepGProp.hxx>
#include <GProp_GProps.hxx>
#include <ShapeUpgrade_UnifySameDomain.hxx>
#include <TopTools_ShapeMapHasher.hxx>
#include <Message_ProgressIndicator.hxx>
#include <Message_ProgressScope.hxx>
#include <Message_ProgressRange.hxx>
#include <memory>
#include <mutex>
#include <string>
#include <cstdint>
#include <cstring>
#include <unordered_map>
#include <vector>

/// Persistent face name: `key` identifies the face across rebuilds (derived from the
/// creating feature id, the generating sketch entity / sub-shape and a role, then carried through
/// OCCT's own operation history). `age` orders names oldest-first when local ids are allocated
/// (the creating feature id's counter), so newer geometry never takes an older face's id.
struct SubName {
    uint64_t key;
    uint32_t age;
    /// The creating feature (all 64 bits: `age` is not unique across sessions); 0 = unknown.
    uint64_t maker = 0;
    /// The name before pieces that shared it were told apart; 0 = `key`.
    uint64_t whole = 0;

    uint64_t whole_key() const { return whole ? whole : key; }
};

inline bool sub_name_older(const SubName& a, const SubName& b) {
    return a.age != b.age ? a.age < b.age : a.key < b.key;
}

/// Face -> persistent name, keyed by `IsSame` (TShape + location, orientation ignored).
using NameMap = std::unordered_map<TopoDS_Shape, SubName, TopTools_ShapeMapHasher, TopTools_ShapeMapHasher>;

/// Inserts `n` for `s`; when two names land on one face the older name wins (order-independent).
inline void put_name(NameMap& m, const TopoDS_Shape& s, const SubName& n) {
    auto it = m.find(s);
    if (it == m.end()) m.emplace(s, n);
    else if (sub_name_older(n, it->second)) it->second = n;
}

/// Not 0 = the caller of this thread wants the computation to stop (see `work.rs`).
extern thread_local const volatile uint8_t* g_cancel;

inline bool is_cancelled() { return g_cancel && *g_cancel; }

/// Lets OpenCASCADE ask whether to stop, also from its own worker threads.
class StopWhenCancelled : public Message_ProgressIndicator {
public:
    static Message_ProgressRange range(occ::handle<StopWhenCancelled>& keep) {
        keep = new StopWhenCancelled(g_cancel);
        return keep->Start();
    }
    bool UserBreak() override { return flag_ && *flag_; }

protected:
    void Show(const Message_ProgressScope&, const bool) override {}

private:
    explicit StopWhenCancelled(const volatile uint8_t* flag) : flag_(flag) {}
    const volatile uint8_t* flag_;
};

struct OcctShapeHandle {
    TopoDS_Shape shape;
    /// Persistent names of every face of `shape` (see occt_naming.h; always complete for handles
    /// built by `naming::make_handle`). Null = never named: ids then use geometric fallback names.
    std::shared_ptr<const NameMap> names;
    /// What was measured of `shape` so far, shared by every handle of the same shape.
    struct Known {
        std::mutex lock;
        double volume = -1.0; // < 0 = not measured
        int valid = -1;       // -1 = not checked
    };
    std::shared_ptr<Known> known = std::make_shared<Known>();
};

inline char* dup_cstr(const std::string& s) {
    char* out = new char[s.size() + 1];
    std::memcpy(out, s.c_str(), s.size() + 1);
    return out;
}

inline void set_err(char** out_error, const std::string& msg) {
    if (out_error) *out_error = dup_cstr(msg);
}

template<typename T>
inline void copy_buf(const std::vector<T>& v, T*& out) {
    out = new T[v.size()];
    std::memcpy(out, v.data(), v.size() * sizeof(T));
}

inline void fix_volume_orientation(TopoDS_Shape& solid) {
    GProp_GProps vprops;
    BRepGProp::VolumeProperties(solid, vprops);
    if (vprops.Mass() < 0.0) solid.Reverse();
}

inline TopoDS_Shape unify_same_domain(const TopoDS_Shape& s) {
    if (s.IsNull()) return s;
    try {
        ShapeUpgrade_UnifySameDomain up(s, Standard_True, Standard_True, Standard_True);
        up.Build();
        if (!up.Shape().IsNull()) return up.Shape();
    } catch (...) {}
    return s;
}
