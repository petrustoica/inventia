// Hidden-line projection of solids for drawing views, with OCCT's exact HLR
// (HLRBRep_Algo): projected edges keep their exact type, so circles seen face-on stay circles /
// arcs and straight edges stay lines. Everything else is returned as a polyline.
#include "occt_common.h"
#include "occt_c_api.h"

#include <Standard_Failure.hxx>
#include <BRepAdaptor_Curve.hxx>
#include <BRep_Tool.hxx>
#include <GCPnts_QuasiUniformDeflection.hxx>
#include <HLRAlgo_Projector.hxx>
#include <HLRBRep_Algo.hxx>
#include <HLRBRep_HLRToShape.hxx>
#include <TopExp_Explorer.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <gp_Ax2.hxx>
#include <gp_Circ.hxx>
#include <gp_Dir.hxx>
#include <gp_Pnt.hxx>

#include <cmath>
#include <cstring>
#include <vector>

namespace {

constexpr double kTwoPi = 6.283185307179586;

struct Collector {
    std::vector<OcctProjCurveC> curves;
    std::vector<double> pts;

    void add_edges(const TopoDS_Shape& compound, bool visible, double deflection) {
        if (compound.IsNull()) return;
        for (TopExp_Explorer ex(compound, TopAbs_EDGE); ex.More(); ex.Next()) {
            add_edge(TopoDS::Edge(ex.Current()), visible, deflection);
        }
    }

    void add_edge(const TopoDS_Edge& e, bool visible, double deflection) {
        if (BRep_Tool::Degenerated(e)) return;
        try {
            BRepAdaptor_Curve c(e);
            const double u1 = c.FirstParameter(), u2 = c.LastParameter();
            OcctProjCurveC rec;
            std::memset(&rec, 0, sizeof(rec));
            rec.visible = visible ? 1u : 0u;
            if (c.GetType() == GeomAbs_Line) {
                gp_Pnt a = c.Value(u1), b = c.Value(u2);
                if (a.Distance(b) < 1e-9) return;
                rec.kind = 0;
                rec.p0[0] = a.X(); rec.p0[1] = a.Y();
                rec.p1[0] = b.X(); rec.p1[1] = b.Y();
                curves.push_back(rec);
                return;
            }
            if (c.GetType() == GeomAbs_Circle) {
                gp_Circ circ = c.Circle();
                // Face-on circles only: an edge-on or tilted circle is an ellipse (polyline below).
                if (std::fabs(std::fabs(circ.Axis().Direction().Z()) - 1.0) < 1e-9) {
                    gp_Pnt ctr = circ.Location();
                    rec.center[0] = ctr.X(); rec.center[1] = ctr.Y();
                    rec.radius = circ.Radius();
                    if (std::fabs(u2 - u1) >= kTwoPi - 1e-9) {
                        rec.kind = 1;
                    } else {
                        gp_Pnt a = c.Value(u1), b = c.Value(u2);
                        double a0 = std::atan2(a.Y() - ctr.Y(), a.X() - ctr.X());
                        double a1 = std::atan2(b.Y() - ctr.Y(), b.X() - ctr.X());
                        // Parameter increases counter-clockwise when the axis points to +Z.
                        // (Edge orientation does not change the traced point set.)
                        bool ccw = circ.Axis().Direction().Z() > 0.0;
                        rec.kind = 2;
                        rec.a0 = ccw ? a0 : a1;
                        rec.a1 = ccw ? a1 : a0;
                        gp_Pnt s = ccw ? a : b, t = ccw ? b : a;
                        rec.p0[0] = s.X(); rec.p0[1] = s.Y();
                        rec.p1[0] = t.X(); rec.p1[1] = t.Y();
                    }
                    curves.push_back(rec);
                    return;
                }
            }
            GCPnts_QuasiUniformDeflection disc(c, deflection);
            if (!disc.IsDone() || disc.NbPoints() < 2) return;
            rec.kind = 3;
            rec.pts_offset = static_cast<uint32_t>(pts.size() / 2);
            rec.pts_count = static_cast<uint32_t>(disc.NbPoints());
            for (int k = 1; k <= disc.NbPoints(); ++k) {
                gp_Pnt p = disc.Value(k);
                pts.push_back(p.X());
                pts.push_back(p.Y());
            }
            curves.push_back(rec);
        } catch (...) {}
    }
};

} // namespace

extern "C" int occt_project_hlr(
    const OcctShapeHandle* const* shapes, size_t num_shapes,
    const double toward_viewer[3], const double up[3], double deflection_mm,
    OcctProjResultC* out, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!out || (!shapes && num_shapes > 0)) { set_err(out_error, "Null pointer passed to occt_project_hlr."); return 0; }
    std::memset(out, 0, sizeof(OcctProjResultC));
    try {
        gp_Dir n(toward_viewer[0], toward_viewer[1], toward_viewer[2]);
        gp_Dir u(up[0], up[1], up[2]);
        // Sheet x = up x toward_viewer, sheet y = up (the projector's X / Y directions).
        gp_Dir right = u.Crossed(n);
        gp_Ax2 ax(gp_Pnt(0.0, 0.0, 0.0), n, right);

        occ::handle<HLRBRep_Algo> algo = new HLRBRep_Algo();
        size_t added = 0;
        for (size_t i = 0; i < num_shapes; ++i) {
            if (shapes[i] && !shapes[i]->shape.IsNull()) {
                algo->Add(shapes[i]->shape);
                ++added;
            }
        }
        if (added == 0) { set_err(out_error, "Nothing to project."); return 0; }
        algo->Projector(HLRAlgo_Projector(ax));
        algo->Update();
        algo->Hide();

        HLRBRep_HLRToShape hlr(algo);
        Collector col;
        const double defl = deflection_mm > 1e-6 ? deflection_mm : 0.05;
        // Sharp edges and silhouettes; smooth (tangent) edges are not drawn.
        col.add_edges(hlr.VCompound(), true, defl);
        col.add_edges(hlr.OutLineVCompound(), true, defl);
        col.add_edges(hlr.HCompound(), false, defl);
        col.add_edges(hlr.OutLineHCompound(), false, defl);

        out->num_curves = col.curves.size();
        copy_buf(col.curves, out->curves);
        out->num_points = col.pts.size() / 2;
        copy_buf(col.pts, out->points_xy);
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT HLR exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_project_hlr.");
        return 0;
    }
}

extern "C" void occt_free_projection(OcctProjResultC* r) {
    if (!r) return;
    delete[] r->curves;
    delete[] r->points_xy;
    std::memset(r, 0, sizeof(OcctProjResultC));
}
