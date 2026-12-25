#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <Standard_Failure.hxx>
#include <gp_Pnt.hxx>
#include <gp_Dir.hxx>
#include <gp_Vec.hxx>
#include <gp_Ax1.hxx>
#include <gp_Ax2.hxx>
#include <gp_Ax3.hxx>
#include <gp_Pln.hxx>
#include <gp_Circ.hxx>
#include <gp_Trsf.hxx>
#include <GC_MakeArcOfCircle.hxx>
#include <Geom_BezierCurve.hxx>
#include <TColgp_Array1OfPnt.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_Wire.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Compound.hxx>
#include <BRep_Builder.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepBuilderAPI_MakeWire.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepBuilderAPI_Transform.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepPrimAPI_MakeRevol.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepOffsetAPI_MakePipe.hxx>
#include <BRepOffsetAPI_MakePipeShell.hxx>
#include <BRepBuilderAPI_TransitionMode.hxx>
#include <Bnd_Box.hxx>
#include <BRepBndLib.hxx>
#include <BRepExtrema_DistShapeShape.hxx>

#include <algorithm>
#include <cmath>
#include <vector>

static TopoDS_Edge bezier_edge(const gp_Pnt& org, const gp_Vec& u, const gp_Vec& v, const OcctWireSegC& s) {
    TColgp_Array1OfPnt poles(1, 4);
    poles(1) = org.Translated(s.p0[0] * u + s.p0[1] * v);
    poles(2) = org.Translated(s.pmid[0] * u + s.pmid[1] * v);
    poles(3) = org.Translated(s.c2[0] * u + s.c2[1] * v);
    poles(4) = org.Translated(s.p1[0] * u + s.p1[1] * v);
    return BRepBuilderAPI_MakeEdge(occ::handle<Geom_Curve>(new Geom_BezierCurve(poles))).Edge();
}

static TopoDS_Wire build_closed_wire(
    const gp_Pnt& org, const gp_Dir& n_dir, const gp_Dir& u_dir,
    const gp_Vec& u_vec, const gp_Vec& v_vec,
    const OcctWireSegC* segs, uint32_t s, uint32_t e
) {
    if (e - s == 1 && segs[s].kind == 2) {
        const OcctWireSegC& seg = segs[s];
        bool cw = (seg.pmid[1] > 0.5);
        gp_Pnt center_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
        gp_Dir circ_norm = cw ? n_dir.Reversed() : n_dir;
        gp_Circ circ(gp_Ax2(center_3d, circ_norm, u_dir), seg.pmid[0]);
        BRepBuilderAPI_MakeWire wm(BRepBuilderAPI_MakeEdge(circ).Edge());
        if (wm.IsDone()) return wm.Wire();
        return TopoDS_Wire();
    }

    BRepBuilderAPI_MakeWire wm;
    for (uint32_t i = s; i < e; ++i) {
        const OcctWireSegC& seg = segs[i];
        if (seg.kind == 2) {
            bool cw = (seg.pmid[1] > 0.5);
            gp_Pnt center_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Dir circ_norm = cw ? n_dir.Reversed() : n_dir;
            gp_Circ circ(gp_Ax2(center_3d, circ_norm, u_dir), seg.pmid[0]);
            wm.Add(BRepBuilderAPI_MakeEdge(circ).Edge());
        } else if (seg.kind == 1) {
            gp_Pnt p0_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Pnt pmid_3d = org.Translated(seg.pmid[0] * u_vec + seg.pmid[1] * v_vec);
            gp_Pnt p1_3d = org.Translated(seg.p1[0] * u_vec + seg.p1[1] * v_vec);
            GC_MakeArcOfCircle arc(p0_3d, pmid_3d, p1_3d);
            if (arc.IsDone()) {
                wm.Add(BRepBuilderAPI_MakeEdge(arc.Value()).Edge());
            } else if (p0_3d.Distance(p1_3d) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0_3d, p1_3d).Edge());
            }
        } else if (seg.kind == 3) {
            wm.Add(bezier_edge(org, u_vec, v_vec, seg));
        } else {
            gp_Pnt p0_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Pnt p1_3d = org.Translated(seg.p1[0] * u_vec + seg.p1[1] * v_vec);
            if (p0_3d.Distance(p1_3d) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0_3d, p1_3d).Edge());
            }
        }
    }
    if (wm.IsDone()) return wm.Wire();
    return TopoDS_Wire();
}

struct ProfileFace {
    TopoDS_Face face;
    size_t outer; // index of the outer loop the face was built from
};

/// A shape with the persistent names of its faces.
struct Named {
    TopoDS_Shape shape;
    NameMap names;
};

using EdgeTags = std::vector<std::pair<TopoDS_Shape, uint64_t>>;

static bool build_planar_faces(
    const double origin[3], const double u_axis[3], const double v_axis[3], const double normal[3],
    const OcctWireSegC* segs, const uint32_t* wire_seg_offsets, const int32_t* parent_loop,
    size_t num_loops, std::vector<ProfileFace>& out_faces, char** out_error
) {
    gp_Pnt org(origin[0], origin[1], origin[2]);
    gp_Dir n_dir(normal[0], normal[1], normal[2]), u_dir(u_axis[0], u_axis[1], u_axis[2]);
    gp_Vec u_vec(u_axis[0], u_axis[1], u_axis[2]), v_vec(v_axis[0], v_axis[1], v_axis[2]);
    gp_Pln plane(gp_Ax3(org, n_dir, u_dir));

    for (size_t i = 0; i < num_loops; ++i) {
        if (parent_loop[i] != -1) continue;
        uint32_t s = wire_seg_offsets[i], e = wire_seg_offsets[i + 1];
        if (e <= s) continue;

        TopoDS_Wire outer_wire = build_closed_wire(org, n_dir, u_dir, u_vec, v_vec, segs, s, e);
        if (outer_wire.IsNull()) continue;
        BRepBuilderAPI_MakeFace face_maker(plane, outer_wire, true);

        for (size_t j = 0; j < num_loops; ++j) {
            if (parent_loop[j] == static_cast<int32_t>(i)) {
                uint32_t hs = wire_seg_offsets[j], he = wire_seg_offsets[j + 1];
                if (he > hs) {
                    TopoDS_Wire hole_wire = build_closed_wire(org, n_dir, u_dir, u_vec, v_vec, segs, hs, he);
                    if (!hole_wire.IsNull()) {
                        face_maker.Add(hole_wire);
                    }
                }
            }
        }
        if (!face_maker.IsDone()) {
            set_err(out_error, "OpenCASCADE failed to build planar sketch face.");
            return false;
        }
        out_faces.push_back(ProfileFace{face_maker.Face(), i});
    }
    if (out_faces.empty()) {
        set_err(out_error, "No valid outer closed loops found in sketch.");
        return false;
    }
    return true;
}

/// Fuses touching solids into clusters (names carried by the fuse and unify histories) and
/// returns one handle (a compound when several clusters remain).
static OcctShapeHandle* fuse_touching_named(std::vector<Named>& solids, bool strict, const char* op_name, char** out_error) {
    if (solids.empty()) {
        set_err(out_error, "No solids generated.");
        return nullptr;
    }
    if (solids.size() == 1) {
        return naming::make_handle(solids[0].shape, std::move(solids[0].names));
    }

    size_t n = solids.size();
    std::vector<int> comp_id(n);
    for (size_t i = 0; i < n; ++i) comp_id[i] = static_cast<int>(i);

    for (size_t i = 0; i < n; ++i) {
        for (size_t j = i + 1; j < n; ++j) {
            Bnd_Box b1, b2;
            BRepBndLib::Add(solids[i].shape, b1);
            BRepBndLib::Add(solids[j].shape, b2);
            if (!b1.IsVoid() && !b2.IsVoid() && !b1.IsOut(b2)) {
                BRepExtrema_DistShapeShape dist(solids[i].shape, solids[j].shape);
                dist.Perform();
                if (dist.IsDone() && dist.Value() <= 1e-4) {
                    int old_id = comp_id[j];
                    int new_id = comp_id[i];
                    for (size_t k = 0; k < n; ++k) {
                        if (comp_id[k] == old_id) comp_id[k] = new_id;
                    }
                }
            }
        }
    }

    std::vector<Named> clusters;
    std::vector<bool> visited(n, false);
    for (size_t i = 0; i < n; ++i) {
        if (visited[i]) continue;
        int cid = comp_id[i];
        std::vector<size_t> cluster_indices;
        for (size_t j = 0; j < n; ++j) {
            if (comp_id[j] == cid) {
                visited[j] = true;
                cluster_indices.push_back(j);
            }
        }
        Named fused = solids[cluster_indices[0]];
        for (size_t k = 1; k < cluster_indices.size(); ++k) {
            const Named& other = solids[cluster_indices[k]];
            BRepAlgoAPI_Fuse fuser(fused.shape, other.shape);
            fuser.SetRunParallel(true);
            fuser.Build();
            if (!fuser.IsDone()) {
                if (strict) {
                    set_err(out_error, std::string("OpenCASCADE failed to fuse multi-loop ") + op_name + ".");
                    return nullptr;
                }
                continue;
            }
            NameMap in = fused.names;
            naming::merge_into(in, other.names);
            fused.names = naming::propagate(in, fuser, fuser.Shape());
            fused.shape = naming::unify_named(fuser.Shape(), fused.names);
        }
        clusters.push_back(std::move(fused));
    }

    if (clusters.size() == 1) {
        return naming::make_handle(clusters[0].shape, std::move(clusters[0].names));
    }

    TopoDS_Compound comp;
    BRep_Builder builder;
    builder.MakeCompound(comp);
    NameMap names;
    for (const auto& c : clusters) {
        builder.Add(comp, c.shape);
        naming::merge_into(names, c.names);
    }
    return naming::make_handle(comp, std::move(names));
}

/// Sweeps every profile face (extrude / revolve) and names the result: side faces from the
/// sketch entity tags of their profile edges, caps from the region tag (see occt_naming.h).
template<typename MakeSolidFn>
static OcctShapeHandle* sweep_planar_loops(
    const double origin[3], const double u_axis[3], const double v_axis[3], const double normal[3],
    const OcctWireSegC* segs, const uint32_t* wire_seg_offsets, const int32_t* parent_loop,
    size_t num_loops, const uint64_t* seg_tags, uint64_t feature_id,
    const gp_Trsf* sym_trsf, MakeSolidFn make_solid,
    const char* op_name, char** out_error
) {
    std::vector<ProfileFace> faces;
    if (!build_planar_faces(origin, u_axis, v_axis, normal, segs, wire_seg_offsets, parent_loop, num_loops, faces, out_error)) {
        return nullptr;
    }
    naming::Profile prof{
        gp_Pnt(origin[0], origin[1], origin[2]), gp_Vec(u_axis[0], u_axis[1], u_axis[2]),
        gp_Vec(v_axis[0], v_axis[1], v_axis[2]), segs, wire_seg_offsets, parent_loop, num_loops, seg_tags,
    };
    const SubName feat = naming::feature_name(feature_id);
    std::vector<Named> solids;
    solids.reserve(faces.size());
    for (auto& pf : faces) {
        TopoDS_Shape base_face = pf.face;
        EdgeTags etags = naming::match_profile_edges(pf.face, prof, pf.outer);
        if (sym_trsf) {
            BRepBuilderAPI_Transform xform(base_face, *sym_trsf, true);
            base_face = xform.Shape();
            etags = naming::remap_edge_tags(etags, xform);
        }
        Named solid = make_solid(base_face, etags, feat, prof.region_tag(pf.outer));
        if (solid.shape.IsNull()) return nullptr;
        fix_volume_orientation(solid.shape);
        solid.shape = naming::unify_named(solid.shape, solid.names);
        solids.push_back(std::move(solid));
    }
    return fuse_touching_named(solids, true, op_name, out_error);
}

extern "C" OcctShapeHandle* occt_extrude_planar_loops(
    const double origin[3], const double u_axis[3], const double v_axis[3], const double normal[3],
    const OcctWireSegC* segs, const uint32_t* wire_seg_offsets, const int32_t* parent_loop,
    size_t num_loops, double depth_mm, int symmetric, uint64_t feature_id, const uint64_t* seg_tags,
    char** out_error
) {
    if (out_error) *out_error = nullptr;
    try {
        if (num_loops == 0) { set_err(out_error, "Sketch has no closed profile loops to extrude."); return nullptr; }
        if (std::fabs(depth_mm) < 1e-6) { set_err(out_error, "Extrude depth must be non-zero."); return nullptr; }
        // Always sweep along +normal: a reversed extrude starts from the far plane. The
        // side surfaces then share their orientation (a cylinder's axis follows the sweep
        // direction) with every other extrude of the sketch, so ShapeUpgrade_UnifySameDomain can
        // merge them after a fuse; opposite-axis cylinders are never unified.
        gp_Dir n_dir(normal[0], normal[1], normal[2]);
        const bool reversed = depth_mm < 0.0;
        const double len = std::fabs(depth_mm);
        gp_Vec prism_vec(n_dir.X() * len, n_dir.Y() * len, n_dir.Z() * len);
        gp_Trsf start_trsf;
        if (symmetric) start_trsf.SetTranslation(prism_vec * -0.5);
        else if (reversed) start_trsf.SetTranslation(prism_vec * -1.0);
        const bool moved = symmetric || reversed;
        return sweep_planar_loops(origin, u_axis, v_axis, normal, segs, wire_seg_offsets, parent_loop, num_loops,
            seg_tags, feature_id, moved ? &start_trsf : nullptr,
            [&](const TopoDS_Shape& face, const EdgeTags& etags, const SubName& feat, uint64_t region) -> Named {
                BRepPrimAPI_MakePrism m(face, prism_vec, true);
                m.Build();
                if (!m.IsDone()) { set_err(out_error, "OpenCASCADE failed to extrude prism."); return Named{}; }
                TopoDS_Shape res = m.Shape();
                return Named{res, naming::name_sweep(m, etags, feat, region, res, reversed)};
            }, "prism", out_error);
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT exception in extrude: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_extrude_planar_loops.");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_revolve_planar_loops(
    const double origin[3], const double u_axis[3], const double v_axis[3], const double normal[3],
    const OcctWireSegC* segs, const uint32_t* wire_seg_offsets, const int32_t* parent_loop,
    size_t num_loops, const double axis_origin[3], const double axis_dir[3],
    double angle_rad, int symmetric, uint64_t feature_id, const uint64_t* seg_tags, char** out_error
) {
    if (out_error) *out_error = nullptr;
    try {
        if (num_loops == 0) { set_err(out_error, "Sketch has no closed profile loops to revolve."); return nullptr; }
        if (std::fabs(angle_rad) < 1e-5) { set_err(out_error, "Revolve angle must be at least 1e-5 radians."); return nullptr; }
        double ang = std::min(std::fabs(angle_rad), 6.283185307179586);
        gp_Pnt ax_org(axis_origin[0], axis_origin[1], axis_origin[2]);
        double dir_sign = (angle_rad < 0.0) ? -1.0 : 1.0;
        gp_Dir ax_d(axis_dir[0] * dir_sign, axis_dir[1] * dir_sign, axis_dir[2] * dir_sign);
        gp_Ax1 rev_axis(ax_org, ax_d);
        gp_Trsf sym_trsf;
        if (symmetric) sym_trsf.SetRotation(rev_axis, -0.5 * ang);
        return sweep_planar_loops(origin, u_axis, v_axis, normal, segs, wire_seg_offsets, parent_loop, num_loops,
            seg_tags, feature_id, symmetric ? &sym_trsf : nullptr,
            [&](const TopoDS_Shape& face, const EdgeTags& etags, const SubName& feat, uint64_t region) -> Named {
                BRepPrimAPI_MakeRevol m(face, rev_axis, ang, true);
                m.Build();
                if (!m.IsDone()) { set_err(out_error, "OpenCASCADE failed to revolve shape."); return Named{}; }
                TopoDS_Shape res = m.Shape();
                return Named{res, naming::name_sweep(m, etags, feat, region, res)};
            }, "revolve", out_error);
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT exception in revolve: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_revolve_planar_loops.");
        return nullptr;
    }
}

static void copy_err_to_buf(char* out_error, size_t err_cap, const char* msg) {
    if (out_error && err_cap > 0 && msg) {
        size_t len = std::strlen(msg);
        size_t to_copy = std::min(len, err_cap - 1);
        std::memcpy(out_error, msg, to_copy);
        out_error[to_copy] = '\0';
    }
}

static TopoDS_Wire build_spine_from_2d_segs(
    const double path_origin[3],
    const double path_u[3],
    const double path_v[3],
    const OcctWireSeg2DC* path_segs,
    size_t num_path_segs
) {
    if (!path_segs || num_path_segs == 0) return TopoDS_Wire();
    gp_Pnt org(path_origin[0], path_origin[1], path_origin[2]);
    gp_Vec u_vec(path_u[0], path_u[1], path_u[2]);
    gp_Vec v_vec(path_v[0], path_v[1], path_v[2]);
    gp_Vec n_vec = u_vec.Crossed(v_vec);
    gp_Dir n_dir(n_vec);
    gp_Dir u_dir(u_vec);

    BRepBuilderAPI_MakeWire wm;
    for (size_t i = 0; i < num_path_segs; ++i) {
        const OcctWireSeg2DC& seg = path_segs[i];
        if (seg.kind == 2) {
            bool cw = (seg.pmid[1] > 0.5);
            gp_Pnt center_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Dir circ_norm = cw ? n_dir.Reversed() : n_dir;
            gp_Circ circ(gp_Ax2(center_3d, circ_norm, u_dir), seg.pmid[0]);
            wm.Add(BRepBuilderAPI_MakeEdge(circ).Edge());
        } else if (seg.kind == 1) {
            gp_Pnt p0_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Pnt pmid_3d = org.Translated(seg.pmid[0] * u_vec + seg.pmid[1] * v_vec);
            gp_Pnt p1_3d = org.Translated(seg.p1[0] * u_vec + seg.p1[1] * v_vec);
            GC_MakeArcOfCircle arc(p0_3d, pmid_3d, p1_3d);
            if (arc.IsDone()) {
                wm.Add(BRepBuilderAPI_MakeEdge(arc.Value()).Edge());
            } else if (p0_3d.Distance(p1_3d) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0_3d, p1_3d).Edge());
            }
        } else if (seg.kind == 3) {
            wm.Add(bezier_edge(org, u_vec, v_vec, seg));
        } else {
            gp_Pnt p0_3d = org.Translated(seg.p0[0] * u_vec + seg.p0[1] * v_vec);
            gp_Pnt p1_3d = org.Translated(seg.p1[0] * u_vec + seg.p1[1] * v_vec);
            if (p0_3d.Distance(p1_3d) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0_3d, p1_3d).Edge());
            }
        }
    }
    if (wm.IsDone()) return wm.Wire();
    return TopoDS_Wire();
}

static TopoDS_Wire build_spine_from_3d_segs(
    const OcctSpineSeg3DC* spine_segs,
    size_t num_spine_segs
) {
    if (!spine_segs || num_spine_segs == 0) return TopoDS_Wire();
    BRepBuilderAPI_MakeWire wm;
    for (size_t i = 0; i < num_spine_segs; ++i) {
        const OcctSpineSeg3DC& seg = spine_segs[i];
        gp_Pnt p0(seg.p0[0], seg.p0[1], seg.p0[2]);
        gp_Pnt p1(seg.p1[0], seg.p1[1], seg.p1[2]);
        if (seg.is_arc) {
            gp_Pnt mid(seg.mid[0], seg.mid[1], seg.mid[2]);
            GC_MakeArcOfCircle arc(p0, mid, p1);
            if (arc.IsDone()) {
                wm.Add(BRepBuilderAPI_MakeEdge(arc.Value()).Edge());
            } else if (p0.Distance(p1) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0, p1).Edge());
            }
        } else {
            if (p0.Distance(p1) > 1e-6) {
                wm.Add(BRepBuilderAPI_MakeEdge(p0, p1).Edge());
            }
        }
    }
    if (wm.IsDone()) return wm.Wire();
    return TopoDS_Wire();
}

static Named sweep_face(const TopoDS_Shape& face, const TopoDS_Wire& spine_wire,
                        const EdgeTags& etags, const SubName& feat, uint64_t region) {
    Named res;
    // 1. Try BRepOffsetAPI_MakePipe
    try {
        BRepOffsetAPI_MakePipe pipe(spine_wire, face);
        pipe.Build();
        if (pipe.IsDone() && !pipe.Shape().IsNull()) {
            TopoDS_Shape s = pipe.Shape();
            if (s.ShapeType() == TopAbs_SOLID || s.ShapeType() == TopAbs_COMPOUND) {
                res = Named{s, naming::name_sweep(pipe, etags, feat, region, s)};
            }
        }
    } catch (...) {
        res = Named{};
    }

    // 2. Fallback to BRepOffsetAPI_MakePipeShell with RoundCorner
    if (res.shape.IsNull()) {
        try {
            BRepOffsetAPI_MakePipeShell pipe_shell(spine_wire);
            pipe_shell.SetTransitionMode(BRepBuilderAPI_RoundCorner);
            pipe_shell.Add(face, false, false);
            pipe_shell.Build();
            if (pipe_shell.IsDone()) {
                pipe_shell.MakeSolid();
                if (!pipe_shell.Shape().IsNull()) {
                    TopoDS_Shape s = pipe_shell.Shape();
                    res = Named{s, naming::name_sweep(pipe_shell, etags, feat, region, s)};
                }
            }
        } catch (...) {
            res = Named{};
        }
    }

    if (!res.shape.IsNull()) {
        fix_volume_orientation(res.shape);
        res.shape = naming::unify_named(res.shape, res.names);
    }
    return res;
}

static OcctShapeHandle* sweep_faces_along_spine_internal(
    const std::vector<ProfileFace>& faces,
    const TopoDS_Wire& spine_wire,
    const naming::Profile& prof,
    uint64_t feature_id,
    char** out_error
) {
    const SubName feat = naming::feature_name(feature_id);
    std::vector<Named> solids;
    for (const auto& pf : faces) {
        Named s = sweep_face(pf.face, spine_wire, naming::match_profile_edges(pf.face, prof, pf.outer), feat, prof.region_tag(pf.outer));
        if (!s.shape.IsNull()) {
            solids.push_back(std::move(s));
        }
    }
    if (solids.empty()) {
        set_err(out_error, "Sweep failed to generate any valid solids.");
        return nullptr;
    }
    return fuse_touching_named(solids, false, "sweep", out_error);
}

extern "C" OcctShapeHandle* occt_sweep_wire_segments(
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
) {
    if (out_error && err_cap > 0) out_error[0] = '\0';
    try {
        if (!profile_loops || num_profile_loops == 0) {
            copy_err_to_buf(out_error, err_cap, "Profile loops cannot be empty.");
            return nullptr;
        }
        if (!path_segs || num_path_segs == 0) {
            copy_err_to_buf(out_error, err_cap, "Path segments cannot be empty.");
            return nullptr;
        }

        std::vector<OcctWireSegC> all_segs;
        std::vector<uint32_t> offsets;
        std::vector<int32_t> parents;
        for (size_t i = 0; i < num_profile_loops; ++i) {
            offsets.push_back(static_cast<uint32_t>(all_segs.size()));
            parents.push_back(profile_loops[i].parent_loop);
            if (profile_loops[i].segs && profile_loops[i].num_segs > 0) {
                all_segs.insert(all_segs.end(), profile_loops[i].segs, profile_loops[i].segs + profile_loops[i].num_segs);
            }
        }
        offsets.push_back(static_cast<uint32_t>(all_segs.size()));

        char* c_err = nullptr;
        std::vector<ProfileFace> faces;
        if (!build_planar_faces(profile_origin, profile_u, profile_v, profile_normal,
            all_segs.data(), offsets.data(), parents.data(), num_profile_loops, faces, &c_err)) {
            if (c_err) {
                copy_err_to_buf(out_error, err_cap, c_err);
                delete[] c_err;
            }
            return nullptr;
        }
        naming::Profile prof{
            gp_Pnt(profile_origin[0], profile_origin[1], profile_origin[2]),
            gp_Vec(profile_u[0], profile_u[1], profile_u[2]), gp_Vec(profile_v[0], profile_v[1], profile_v[2]),
            all_segs.data(), offsets.data(), parents.data(), num_profile_loops, seg_tags,
        };

        TopoDS_Wire spine_wire = build_spine_from_2d_segs(path_origin, path_u, path_v, path_segs, num_path_segs);
        if (spine_wire.IsNull()) {
            copy_err_to_buf(out_error, err_cap, "Failed to build 3D spine wire from path segments.");
            return nullptr;
        }

        char* sweep_err = nullptr;
        OcctShapeHandle* res = sweep_faces_along_spine_internal(faces, spine_wire, prof, feature_id, &sweep_err);
        if (!res && sweep_err) {
            copy_err_to_buf(out_error, err_cap, sweep_err);
            delete[] sweep_err;
        }
        return res;
    } catch (const Standard_Failure& ex) {
        copy_err_to_buf(out_error, err_cap, ex.GetMessageString() ? ex.GetMessageString() : "OCCT sweep exception");
        return nullptr;
    } catch (...) {
        copy_err_to_buf(out_error, err_cap, "Unknown exception in occt_sweep_wire_segments");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_sweep_wire_along_3d_points(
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
) {
    if (out_error && err_cap > 0) out_error[0] = '\0';
    try {
        if (!profile_loops || num_profile_loops == 0) {
            copy_err_to_buf(out_error, err_cap, "Profile loops cannot be empty.");
            return nullptr;
        }
        if (!spine_segs || num_spine_segs == 0) {
            copy_err_to_buf(out_error, err_cap, "Spine segments cannot be empty.");
            return nullptr;
        }

        std::vector<OcctWireSegC> all_segs;
        std::vector<uint32_t> offsets;
        std::vector<int32_t> parents;
        for (size_t i = 0; i < num_profile_loops; ++i) {
            offsets.push_back(static_cast<uint32_t>(all_segs.size()));
            parents.push_back(profile_loops[i].parent_loop);
            if (profile_loops[i].segs && profile_loops[i].num_segs > 0) {
                all_segs.insert(all_segs.end(), profile_loops[i].segs, profile_loops[i].segs + profile_loops[i].num_segs);
            }
        }
        offsets.push_back(static_cast<uint32_t>(all_segs.size()));

        char* c_err = nullptr;
        std::vector<ProfileFace> faces;
        if (!build_planar_faces(profile_origin, profile_u, profile_v, profile_normal,
            all_segs.data(), offsets.data(), parents.data(), num_profile_loops, faces, &c_err)) {
            if (c_err) {
                copy_err_to_buf(out_error, err_cap, c_err);
                delete[] c_err;
            }
            return nullptr;
        }
        naming::Profile prof{
            gp_Pnt(profile_origin[0], profile_origin[1], profile_origin[2]),
            gp_Vec(profile_u[0], profile_u[1], profile_u[2]), gp_Vec(profile_v[0], profile_v[1], profile_v[2]),
            all_segs.data(), offsets.data(), parents.data(), num_profile_loops, nullptr,
        };

        TopoDS_Wire spine_wire = build_spine_from_3d_segs(spine_segs, num_spine_segs);
        if (spine_wire.IsNull()) {
            copy_err_to_buf(out_error, err_cap, "Failed to build 3D spine wire from 3D spine segments.");
            return nullptr;
        }

        char* sweep_err = nullptr;
        OcctShapeHandle* res = sweep_faces_along_spine_internal(faces, spine_wire, prof, 0, &sweep_err);
        if (!res && sweep_err) {
            copy_err_to_buf(out_error, err_cap, sweep_err);
            delete[] sweep_err;
        }
        return res;
    } catch (const Standard_Failure& ex) {
        copy_err_to_buf(out_error, err_cap, ex.GetMessageString() ? ex.GetMessageString() : "OCCT sweep exception");
        return nullptr;
    } catch (...) {
        copy_err_to_buf(out_error, err_cap, "Unknown exception in occt_sweep_wire_along_3d_points");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_sweep_planar_loops(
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
) {
    if (out_error) *out_error = nullptr;
    try {
        if (num_profile_loops == 0) {
            set_err(out_error, "Profile sketch has no loops to sweep.");
            return nullptr;
        }
        if (!spine_segs || num_spine_segs == 0) {
            set_err(out_error, "Spine has no segments.");
            return nullptr;
        }

        std::vector<ProfileFace> faces;
        if (!build_planar_faces(profile_origin, profile_u_axis, profile_v_axis, profile_normal,
            profile_segs, profile_wire_seg_offsets, profile_parent_loop, num_profile_loops, faces, out_error)) {
            return nullptr;
        }
        naming::Profile prof{
            gp_Pnt(profile_origin[0], profile_origin[1], profile_origin[2]),
            gp_Vec(profile_u_axis[0], profile_u_axis[1], profile_u_axis[2]),
            gp_Vec(profile_v_axis[0], profile_v_axis[1], profile_v_axis[2]),
            profile_segs, profile_wire_seg_offsets, profile_parent_loop, num_profile_loops, seg_tags,
        };

        TopoDS_Wire spine_wire = build_spine_from_3d_segs(spine_segs, num_spine_segs);
        if (spine_wire.IsNull()) {
            set_err(out_error, "Failed to build 3D spine wire from spine segments.");
            return nullptr;
        }

        return sweep_faces_along_spine_internal(faces, spine_wire, prof, feature_id, out_error);
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT sweep exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_sweep_planar_loops.");
        return nullptr;
    }
}

extern "C" OcctShapeHandle* occt_revolve_shape(
    const OcctShapeHandle* shape,
    const double axis_origin[3],
    const double axis_dir[3],
    double angle_rad,
    char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!shape) { set_err(out_error, "Null shape passed to occt_revolve_shape."); return nullptr; }
    try {
        gp_Pnt ax_org(axis_origin[0], axis_origin[1], axis_origin[2]);
        gp_Dir ax_d(axis_dir[0], axis_dir[1], axis_dir[2]);
        gp_Ax1 rev_axis(ax_org, ax_d);

        TopoDS_Shape res;
        NameMap names;
        if (shape->shape.ShapeType() == TopAbs_SOLID || shape->shape.ShapeType() == TopAbs_COMPOUND) {
            gp_Trsf trsf;
            trsf.SetRotation(rev_axis, angle_rad);
            BRepBuilderAPI_Transform xform(shape->shape, trsf, true);
            res = xform.Shape();
            names = naming::remap_transform(naming::names_of(shape), xform, 0);
        } else {
            BRepPrimAPI_MakeRevol m(shape->shape, rev_axis, angle_rad, true);
            m.Build();
            if (!m.IsDone()) {
                set_err(out_error, "OpenCASCADE failed to revolve shape around custom axis.");
                return nullptr;
            }
            res = m.Shape();
        }
        fix_volume_orientation(res);
        res = naming::unify_named(res, names);
        return naming::make_handle(res, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT exception in revolve: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_revolve_shape.");
        return nullptr;
    }
}
