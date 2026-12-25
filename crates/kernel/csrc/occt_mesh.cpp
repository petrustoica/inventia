#include "occt_common.h"
#include "occt_c_api.h"
#include "occt_naming.h"

#include <Standard_Version.hxx>
#include <Standard_Failure.hxx>
#include <gp_Pnt.hxx>
#include <gp_Dir.hxx>
#include <gp_Vec.hxx>
#include <gp_Pln.hxx>
#include <gp_Cylinder.hxx>
#include <gp_Trsf.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Edge.hxx>
#include <TopAbs_Orientation.hxx>
#include <TopExp.hxx>
#include <TopLoc_Location.hxx>
#include <TopTools_ShapeMapHasher.hxx>
#include <TopTools_IndexedDataMapOfShapeListOfShape.hxx>
#include <TopTools_ListOfShape.hxx>
#include <NCollection_IndexedMap.hxx>
#include <BRep_Tool.hxx>
#include <BRepMesh_IncrementalMesh.hxx>
#include <BRepAdaptor_Surface.hxx>
#include <BRepAdaptor_Curve.hxx>
#include <GCPnts_UniformDeflection.hxx>
#include <Poly_Triangulation.hxx>
#include <NCollection_IndexedDataMap.hxx>
#include <NCollection_List.hxx>
#include <gp_Pnt2d.hxx>
#include <Geom2d_Curve.hxx>
#include <BRepGProp.hxx>
#include <GProp_GProps.hxx>
#include <STEPControl_Reader.hxx>
#include <STEPCAFControl_Writer.hxx>
#include <STEPCAFControl_Reader.hxx>
#include <XCAFApp_Application.hxx>
#include <XCAFDoc.hxx>
#include <XCAFDoc_DocumentTool.hxx>
#include <XCAFDoc_ShapeTool.hxx>
#include <XCAFDoc_ColorTool.hxx>
#include <XCAFDoc_MaterialTool.hxx>
#include <XCAFDoc_Material.hxx>
#include <TDocStd_Document.hxx>
#include <TDataStd_Name.hxx>
#include <TDataStd_TreeNode.hxx>
#include <TDF_Label.hxx>
#include <TCollection_ExtendedString.hxx>
#include <TCollection_HAsciiString.hxx>
#include <Quantity_Color.hxx>
#include <Quantity_ColorRGBA.hxx>
#include <NCollection_Sequence.hxx>
#include <IFSelect_ReturnStatus.hxx>

#include <algorithm>
#include <cmath>
#include <cstring>
#include <mutex>
#include <vector>

extern "C" const char* occt_get_version(void) { return OCC_VERSION_COMPLETE; }

namespace {

/// Unit normal of the surface (not turned with the face) at `uv`; false where it has none (a pole).
bool surface_normal(const BRepAdaptor_Surface& s, const gp_Pnt2d& uv, gp_Vec& n) {
    gp_Pnt p;
    gp_Vec du, dv;
    s.D1(uv.X(), uv.Y(), p, du, dv);
    n = du.Crossed(dv);
    const double len = n.Magnitude();
    if (len < 1e-9 * (du.Magnitude() * dv.Magnitude() + 1e-12) || len < 1e-14) return false;
    n /= len;
    return true;
}

/// Whether the two faces beside `edge` go on into each other (less than about 1 degree) all along.
bool is_smooth(const TopoDS_Edge& edge,
               const NCollection_IndexedDataMap<TopoDS_Shape, NCollection_List<TopoDS_Shape>, TopTools_ShapeMapHasher>& faces_of) {
    const int at = faces_of.FindIndex(edge);
    if (at == 0) return false;
    TopoDS_Face f[2];
    int n = 0;
    for (const TopoDS_Shape& s : faces_of(at)) {
        if (n == 2 || (n == 1 && s.IsSame(f[0]))) return false;
        f[n++] = TopoDS::Face(s);
    }
    if (n != 2) return false;
    double a[2], b[2];
    occ::handle<Geom2d_Curve> c[2];
    for (int i = 0; i < 2; ++i) {
        c[i] = BRep_Tool::CurveOnSurface(edge, f[i], a[i], b[i]);
        if (c[i].IsNull()) return false;
    }
    const BRepAdaptor_Surface s0(f[0], false), s1(f[1], false);
    const bool turned = (f[0].Orientation() == TopAbs_REVERSED) != (f[1].Orientation() == TopAbs_REVERSED);
    for (double t : {0.1, 0.35, 0.6, 0.85}) {
        gp_Vec n0, n1;
        if (!surface_normal(s0, c[0]->Value(a[0] + (b[0] - a[0]) * t), n0)) continue;
        if (!surface_normal(s1, c[1]->Value(a[1] + (b[1] - a[1]) * t), n1)) continue;
        if ((turned ? -n0.Dot(n1) : n0.Dot(n1)) < 0.99985) return false;
    }
    return true;
}

} // namespace

extern "C" OcctShapeHandle* occt_copy_shape(const OcctShapeHandle* handle) {
    if (!handle) return nullptr;
    return new OcctShapeHandle{handle->shape, handle->names};
}

extern "C" void occt_free_shape(OcctShapeHandle* handle) { delete handle; }
extern "C" void occt_free_error(char* err_str) { delete[] err_str; }

extern "C" void occt_free_mesh(OcctMeshBufferC* m) {
    if (!m) return;
    delete[] m->positions_xyz; delete[] m->normals_xyz; delete[] m->vertex_face_ids;
    delete[] m->indices; delete[] m->faces; delete[] m->edge_ids; delete[] m->edge_makers;
    delete[] m->edge_smooth;
    delete[] m->edge_offsets; delete[] m->edge_points_xyz;
    std::memset(m, 0, sizeof(OcctMeshBufferC));
}

extern "C" int occt_tessellate_shape(
    const OcctShapeHandle* handle, double linear_deflection_mm,
    double angular_deflection_rad, OcctMeshBufferC* out_mesh, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!handle || !out_mesh) { set_err(out_error, "Null pointer passed to occt_tessellate_shape."); return 0; }
    std::memset(out_mesh, 0, sizeof(OcctMeshBufferC));

    try {
        occ::handle<StopWhenCancelled> stop;
        IMeshTools_Parameters how;
        how.Deflection = linear_deflection_mm;
        how.Angle = angular_deflection_rad;
        how.InParallel = true;
        BRepMesh_IncrementalMesh mesher(handle->shape, how, StopWhenCancelled::range(stop));
        // Stable local face / edge ids from the persistent names.
        const naming::SubIds ids = naming::compute_ids(handle);
        const naming::ShapeIndex& face_map = ids.faces;

        std::vector<float> pos, nrm;
        std::vector<uint32_t> v_fids, idx;
        std::vector<OcctFaceInfoC> finfos;
        finfos.reserve(face_map.Extent());

        for (int f_i = 1; f_i <= face_map.Extent(); ++f_i) {
            const TopoDS_Face& face = TopoDS::Face(face_map(f_i));
            uint32_t face_id = ids.face_ids[f_i - 1];
            bool rev = (face.Orientation() == TopAbs_REVERSED);

            OcctFaceInfoC finfo{};
            finfo.face_id = face_id;
            finfo.maker = ids.face_names[f_i - 1].maker;
            finfo.surface_kind = 2;
            GProp_GProps sprops;
            BRepGProp::SurfaceProperties(face, sprops);
            finfo.area_mm2 = std::fabs(sprops.Mass());

            BRepAdaptor_Surface surf(face, false);
            if (surf.GetType() == GeomAbs_Plane) {
                gp_Pln pln = surf.Plane();
                gp_Pnt loc_pt = sprops.CentreOfMass();
                gp_Dir dir = pln.Axis().Direction();
                if (rev) dir.Reverse();
                finfo.surface_kind = 0;
                finfo.param0[0] = loc_pt.X(); finfo.param0[1] = loc_pt.Y(); finfo.param0[2] = loc_pt.Z();
                finfo.param1[0] = dir.X(); finfo.param1[1] = dir.Y(); finfo.param1[2] = dir.Z();
            } else if (surf.GetType() == GeomAbs_Cylinder) {
                gp_Cylinder cyl = surf.Cylinder();
                gp_Pnt ax_o = cyl.Axis().Location();
                gp_Dir ax_d = cyl.Axis().Direction();
                finfo.surface_kind = 1;
                finfo.param0[0] = ax_o.X(); finfo.param0[1] = ax_o.Y(); finfo.param0[2] = ax_o.Z();
                finfo.param1[0] = ax_d.X(); finfo.param1[1] = ax_d.Y(); finfo.param1[2] = ax_d.Z();
                finfo.radius_mm = cyl.Radius();
            }
            finfos.push_back(finfo);

            TopLoc_Location loc;
            const occ::handle<Poly_Triangulation>& tri = BRep_Tool::Triangulation(face, loc);
            if (tri.IsNull()) continue;

            const gp_Trsf& trsf = loc.Transformation();
            int nb_nodes = tri->NbNodes(), nb_tris = tri->NbTriangles();
            uint32_t base_v = static_cast<uint32_t>(pos.size() / 3);

            std::vector<gp_Vec> local_normals(nb_nodes, gp_Vec(0, 0, 0));
            for (int n_i = 1; n_i <= nb_nodes; ++n_i) {
                gp_Pnt p = tri->Node(n_i).Transformed(trsf);
                pos.push_back((float)p.X()); pos.push_back((float)p.Y()); pos.push_back((float)p.Z());
                v_fids.push_back(face_id);
            }
            for (int t_i = 1; t_i <= nb_tris; ++t_i) {
                int i1 = 0, i2 = 0, i3 = 0;
                tri->Triangle(t_i).Get(i1, i2, i3);
                if (rev) std::swap(i2, i3);
                uint32_t u1 = base_v + i1 - 1, u2 = base_v + i2 - 1, u3 = base_v + i3 - 1;
                idx.push_back(u1); idx.push_back(u2); idx.push_back(u3);

                gp_Vec p1(pos[3*u1], pos[3*u1+1], pos[3*u1+2]), p2(pos[3*u2], pos[3*u2+1], pos[3*u2+2]), p3(pos[3*u3], pos[3*u3+1], pos[3*u3+2]);
                gp_Vec fn = (p2 - p1).Crossed(p3 - p1);
                local_normals[i1 - 1] += fn; local_normals[i2 - 1] += fn; local_normals[i3 - 1] += fn;
            }
            const bool exact = tri->HasUVNodes();
            for (int n_i = 0; n_i < nb_nodes; ++n_i) {
                gp_Vec vn = local_normals[n_i];
                gp_Vec true_n;
                if (exact && surface_normal(surf, tri->UVNode(n_i + 1), true_n)) {
                    if (rev) true_n.Reverse();
                    // The triangles know on which side the material is.
                    if (true_n.Dot(vn) > 0.0) vn = true_n;
                }
                double mag = vn.Magnitude();
                if (mag > 1e-12) vn /= mag; else vn = gp_Vec(0, 0, 1);
                nrm.push_back((float)vn.X()); nrm.push_back((float)vn.Y()); nrm.push_back((float)vn.Z());
            }
        }

        const naming::ShapeIndex& edge_map = ids.edges;

        std::vector<uint32_t> e_ids, e_offsets;
        std::vector<uint64_t> e_makers;
        std::vector<uint8_t> e_smooth;
        NCollection_IndexedDataMap<TopoDS_Shape, NCollection_List<TopoDS_Shape>, TopTools_ShapeMapHasher> faces_of;
        TopExp::MapShapesAndAncestors(handle->shape, TopAbs_EDGE, TopAbs_FACE, faces_of);
        std::vector<float> e_pts;
        e_offsets.push_back(0);

        for (int e_i = 1; e_i <= edge_map.Extent(); ++e_i) {
            const TopoDS_Edge& edge = TopoDS::Edge(edge_map(e_i));
            // Degenerated and seam edges have no id and are never drawn.
            if (ids.edge_ids[e_i - 1] == 0) continue;

            BRepAdaptor_Curve curve(edge);
            uint32_t before = static_cast<uint32_t>(e_pts.size() / 3);
            if (curve.GetType() == GeomAbs_Line) {
                gp_Pnt p0 = curve.Value(curve.FirstParameter()), p1 = curve.Value(curve.LastParameter());
                for (const auto& p : {p0, p1}) { e_pts.push_back((float)p.X()); e_pts.push_back((float)p.Y()); e_pts.push_back((float)p.Z()); }
            } else if (curve.GetType() == GeomAbs_Circle) {
                // Circular edges are sampled from the exact circle, independent of the (possibly
                // coarse, adaptive) linear deflection: >= 24 segments per full turn, finer when the
                // angular deflection asks for it. Small holes must never degrade to polygons, since
                // downstream circle fits (mate references, sketch references) rely on these points.
                const double two_pi = 6.283185307179586;
                double u1 = curve.FirstParameter(), u2 = curve.LastParameter();
                double span = std::fabs(u2 - u1);
                int by_min = static_cast<int>(std::ceil(24.0 * span / two_pi - 1e-9));
                int by_angle = static_cast<int>(std::ceil(span / std::max(angular_deflection_rad, 0.05)));
                int segs = std::max(std::max(by_min, by_angle), 4);
                // Multiple of 12: samples land on the circle's 0/90/120/180/... degree points, so
                // 3-point circle fits over thirds / quarters of the polyline are symmetric and
                // stable to f32 rounding (consumers fit centres from p[0], p[n/3], p[2n/3]).
                segs = ((segs + 11) / 12) * 12;
                for (int k = 0; k <= segs; ++k) {
                    gp_Pnt pk = curve.Value(u1 + (u2 - u1) * (static_cast<double>(k) / segs));
                    e_pts.push_back((float)pk.X()); e_pts.push_back((float)pk.Y()); e_pts.push_back((float)pk.Z());
                }
            } else {
                GCPnts_UniformDeflection disc(curve, linear_deflection_mm * 0.5, true);
                if (disc.IsDone() && disc.NbPoints() >= 2) {
                    for (int k = 1; k <= disc.NbPoints(); ++k) {
                        gp_Pnt pk = disc.Value(k);
                        e_pts.push_back((float)pk.X()); e_pts.push_back((float)pk.Y()); e_pts.push_back((float)pk.Z());
                    }
                }
            }
            uint32_t after = static_cast<uint32_t>(e_pts.size() / 3);
            if (after - before >= 2) {
                e_ids.push_back(ids.edge_ids[e_i - 1]);
                e_makers.insert(e_makers.end(), ids.edge_makers[e_i - 1].begin(), ids.edge_makers[e_i - 1].end());
                e_smooth.push_back(is_smooth(edge, faces_of) ? 1 : 0);
                e_offsets.push_back(after);
            } else {
                e_pts.resize(before * 3);
            }
        }

        size_t nv = v_fids.size();
        out_mesh->num_vertices = nv;
        copy_buf(pos, out_mesh->positions_xyz);
        copy_buf(nrm, out_mesh->normals_xyz);
        copy_buf(v_fids, out_mesh->vertex_face_ids);
        out_mesh->num_indices = idx.size();
        copy_buf(idx, out_mesh->indices);
        out_mesh->num_faces = finfos.size();
        copy_buf(finfos, out_mesh->faces);
        out_mesh->num_edges = e_ids.size();
        out_mesh->total_edge_points = e_pts.size() / 3;
        copy_buf(e_ids, out_mesh->edge_ids);
        copy_buf(e_makers, out_mesh->edge_makers);
        copy_buf(e_smooth, out_mesh->edge_smooth);
        copy_buf(e_offsets, out_mesh->edge_offsets);
        copy_buf(e_pts, out_mesh->edge_points_xyz);
        return 1;
    } catch (const Standard_Failure& ex) {
        occt_free_mesh(out_mesh);
        set_err(out_error, std::string("OCCT tessellation exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        occt_free_mesh(out_mesh);
        set_err(out_error, "Unknown C++ exception in occt_tessellate_shape.");
        return 0;
    }
}

namespace {

/// Serialises use of the process-wide (not thread-safe) XCAF application's document list.
std::mutex& xcaf_mutex() {
    static std::mutex m;
    return m;
}

/// New XCAF document, closed again on every exit path (the application lists open documents).
struct XcafDoc {
    occ::handle<TDocStd_Document> doc;
    XcafDoc() { XCAFApp_Application::GetApplication()->NewDocument("MDTV-XCAF", doc); }
    ~XcafDoc() {
        try {
            if (!doc.IsNull() && doc->IsOpened()) XCAFApp_Application::GetApplication()->Close(doc);
        } catch (...) {}
    }
};

char* ext_to_utf8(const TCollection_ExtendedString& s) {
    std::vector<char> buf(static_cast<size_t>(s.LengthOfCString()) + 1, '\0');
    char* p = buf.data();
    s.ToUTF8CString(p);
    return dup_cstr(std::string(buf.data()));
}

/// Material attached to a shape label (XCAFDoc::MaterialRefGUID tree node -> XCAFDoc_Material).
occ::handle<XCAFDoc_Material> label_material(const TDF_Label& label) {
    occ::handle<TDataStd_TreeNode> node;
    if (!label.FindAttribute(XCAFDoc::MaterialRefGUID(), node) || !node->HasFather()) return {};
    occ::handle<XCAFDoc_Material> mat;
    node->Father()->Label().FindAttribute(XCAFDoc_Material::GetID(), mat);
    return mat;
}

void free_metas(std::vector<OcctStepPartMetaC>& metas) {
    for (auto& m : metas) { delete[] m.name_utf8; delete[] m.material_name_utf8; }
    metas.clear();
}

} // namespace

extern "C" int occt_export_step_parts(
    const OcctStepPartC* parts, size_t num_parts, const char* utf8_path, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!parts || num_parts == 0 || !utf8_path) { set_err(out_error, "Nothing to export to STEP (null or empty part list)."); return 0; }
    try {
        std::lock_guard<std::mutex> lock(xcaf_mutex());
        XcafDoc x;
        const TDF_Label main = x.doc->Main();
        occ::handle<XCAFDoc_ShapeTool> shapes = XCAFDoc_DocumentTool::ShapeTool(main);
        occ::handle<XCAFDoc_ColorTool> colors = XCAFDoc_DocumentTool::ColorTool(main);
        occ::handle<XCAFDoc_MaterialTool> materials = XCAFDoc_DocumentTool::MaterialTool(main);
        for (size_t i = 0; i < num_parts; ++i) {
            const OcctStepPartC& part = parts[i];
            if (!part.shape) { set_err(out_error, "Null shape in STEP part list."); return 0; }
            // One free (top-level) shape per part: the writer emits one STEP product per label
            // (parts are distinct shapes; the same shape passed twice becomes one product).
            const TDF_Label label = shapes->AddShape(part.shape->shape, false);
            if (part.name_utf8 && *part.name_utf8) {
                TDataStd_Name::Set(label, TCollection_ExtendedString(part.name_utf8, true));
            }
            if (part.has_color) {
                const Quantity_Color rgb(part.color_rgba[0], part.color_rgba[1], part.color_rgba[2], Quantity_TOC_sRGB);
                colors->SetColor(label, Quantity_ColorRGBA(rgb, part.color_rgba[3]), XCAFDoc_ColorGen);
            }
            if (part.material_name_utf8 && *part.material_name_utf8) {
                // XCAF material density is g/cm^3 (the STEP writer emits gram / centimetre^3).
                materials->SetMaterial(
                    label,
                    new TCollection_HAsciiString(part.material_name_utf8),
                    new TCollection_HAsciiString("Inventia part material"),
                    part.density_g_cm3,
                    new TCollection_HAsciiString("density"),
                    new TCollection_HAsciiString("POSITIVE_RATIO_MEASURE"));
            }
        }
        STEPCAFControl_Writer writer;
        writer.SetNameMode(true);
        writer.SetColorMode(true);
        writer.SetMaterialMode(true);
        if (!writer.Transfer(x.doc, STEPControl_AsIs)) {
            set_err(out_error, "STEPCAFControl_Writer::Transfer failed.");
            return 0;
        }
        if (writer.Write(utf8_path) != IFSelect_RetDone) {
            set_err(out_error, "STEPCAFControl_Writer::Write failed.");
            return 0;
        }
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT STEP export exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_export_step_parts.");
        return 0;
    }
}

extern "C" void occt_free_step_part_meta(OcctStepPartMetaC* parts, size_t count) {
    if (!parts) return;
    for (size_t i = 0; i < count; ++i) {
        delete[] parts[i].name_utf8;
        delete[] parts[i].material_name_utf8;
    }
    delete[] parts;
}

extern "C" int occt_read_step_part_meta(
    const char* utf8_path, OcctStepPartMetaC** out_parts, size_t* out_count, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!utf8_path || !out_parts || !out_count) { set_err(out_error, "Null pointer passed to occt_read_step_part_meta."); return 0; }
    *out_parts = nullptr;
    *out_count = 0;
    std::vector<OcctStepPartMetaC> metas;
    try {
        std::lock_guard<std::mutex> lock(xcaf_mutex());
        XcafDoc x;
        STEPCAFControl_Reader reader;
        reader.SetNameMode(true);
        reader.SetColorMode(true);
        reader.SetMatMode(true);
        if (reader.ReadFile(utf8_path) != IFSelect_RetDone) { set_err(out_error, "Failed to read STEP file."); return 0; }
        if (!reader.Transfer(x.doc)) { set_err(out_error, "STEPCAFControl_Reader::Transfer failed."); return 0; }
        occ::handle<XCAFDoc_ShapeTool> shapes = XCAFDoc_DocumentTool::ShapeTool(x.doc->Main());
        NCollection_Sequence<TDF_Label> free_labels;
        shapes->GetFreeShapes(free_labels);
        for (int i = 1; i <= free_labels.Length(); ++i) {
            const TDF_Label& label = free_labels.Value(i);
            OcctStepPartMetaC m;
            std::memset(&m, 0, sizeof(m));
            occ::handle<TDataStd_Name> name;
            if (label.FindAttribute(TDataStd_Name::GetID(), name)) m.name_utf8 = ext_to_utf8(name->Get());
            Quantity_ColorRGBA rgba;
            if (XCAFDoc_ColorTool::GetColor(label, XCAFDoc_ColorGen, rgba)
                || XCAFDoc_ColorTool::GetColor(label, XCAFDoc_ColorSurf, rgba)
                || XCAFDoc_ColorTool::GetColor(label, XCAFDoc_ColorCurv, rgba)) {
                double r = 0.0, g = 0.0, b = 0.0;
                rgba.GetRGB().Values(r, g, b, Quantity_TOC_sRGB);
                m.has_color = 1;
                m.color_rgba[0] = static_cast<float>(r);
                m.color_rgba[1] = static_cast<float>(g);
                m.color_rgba[2] = static_cast<float>(b);
                m.color_rgba[3] = rgba.Alpha();
            }
            occ::handle<XCAFDoc_Material> mat = label_material(label);
            if (!mat.IsNull()) {
                occ::handle<TCollection_HAsciiString> mat_name = mat->GetName();
                m.material_name_utf8 = dup_cstr(mat_name.IsNull() ? std::string() : std::string(mat_name->ToCString()));
                m.density_g_cm3 = mat->GetDensity();
            }
            metas.push_back(m);
        }
    } catch (const Standard_Failure& ex) {
        free_metas(metas);
        set_err(out_error, std::string("OCCT STEP read exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        free_metas(metas);
        set_err(out_error, "Unknown C++ exception in occt_read_step_part_meta.");
        return 0;
    }
    if (!metas.empty()) copy_buf(metas, *out_parts);
    *out_count = metas.size();
    return 1;
}

extern "C" int occt_compute_mass_props(
    const OcctShapeHandle* handle, OcctMassPropsC* out_props, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!handle || !out_props) { set_err(out_error, "Null pointer passed to occt_compute_mass_props."); return 0; }
    std::memset(out_props, 0, sizeof(OcctMassPropsC));
    try {
        GProp_GProps vprops;
        BRepGProp::VolumeProperties(handle->shape, vprops);
        GProp_GProps sprops;
        BRepGProp::SurfaceProperties(handle->shape, sprops);

        out_props->volume_mm3 = std::fabs(vprops.Mass());
        out_props->surface_area_mm2 = std::fabs(sprops.Mass());
        const bool solid = TopExp_Explorer(handle->shape, TopAbs_SOLID).More();
        // An open surface encloses nothing.
        if (!solid) out_props->volume_mm3 = 0.0;
        gp_Pnt com = solid ? vprops.CentreOfMass() : sprops.CentreOfMass();
        out_props->center_of_mass_mm[0] = com.X();
        out_props->center_of_mass_mm[1] = com.Y();
        out_props->center_of_mass_mm[2] = com.Z();
        gp_Mat mat = solid ? vprops.MatrixOfInertia() : gp_Mat(0, 0, 0, 0, 0, 0, 0, 0, 0);
        for (int r = 0; r < 3; ++r) {
            for (int c = 0; c < 3; ++c) {
                out_props->inertia_at_com_mm5[r][c] = mat.Value(r + 1, c + 1);
            }
        }
        return 1;
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT mass props exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_compute_mass_props.");
        return 0;
    }
}

extern "C" OcctShapeHandle* occt_import_step(const char* utf8_path, char** out_error) {
    if (out_error) *out_error = nullptr;
    if (!utf8_path) { set_err(out_error, "Null path passed to occt_import_step."); return nullptr; }
    try {
        STEPControl_Reader reader;
        if (reader.ReadFile(utf8_path) != IFSelect_RetDone) {
            set_err(out_error, "Failed to read STEP file.");
            return nullptr;
        }
        reader.TransferRoots();
        TopoDS_Shape sh = reader.OneShape();
        if (sh.IsNull()) {
            set_err(out_error, "STEP file contained no valid shapes.");
            return nullptr;
        }
        // Imported faces have no feature history: they are named by their (deterministic) order
        // in the file, so edits upstream of nothing never renumber them.
        NameMap names;
        naming::ShapeIndex faces;
        TopExp::MapShapes(sh, TopAbs_FACE, faces);
        names.reserve(static_cast<size_t>(faces.Extent()));
        for (int i = 1; i <= faces.Extent(); ++i) {
            names.emplace(faces(i), SubName{naming::mix(naming::ROLE_IMPORT, static_cast<uint64_t>(i)), 0});
        }
        return naming::make_handle(sh, std::move(names));
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT STEP import exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return nullptr;
    } catch (...) {
        set_err(out_error, "Unknown C++ exception in occt_import_step.");
        return nullptr;
    }
}


#include <Bnd_Box.hxx>
#include <BRepBndLib.hxx>
#include <algorithm>

extern "C" int occt_tessellate_shape_adaptive(
    const OcctShapeHandle* handle, size_t num_parts_hint,
    OcctMeshBufferC* out_mesh, char** out_error
) {
    if (out_error) *out_error = nullptr;
    if (!handle || !out_mesh) {
        set_err(out_error, "Null pointer passed to occt_tessellate_shape_adaptive.");
        return 0;
    }
    try {
        Bnd_Box bbox;
        BRepBndLib::Add(handle->shape, bbox);
        double diag = 50.0;
        if (!bbox.IsVoid()) {
            Standard_Real xmin, ymin, zmin, xmax, ymax, zmax;
            bbox.Get(xmin, ymin, zmin, xmax, ymax, zmax);
            double dx = xmax - xmin;
            double dy = ymax - ymin;
            double dz = zmax - zmin;
            diag = std::sqrt(dx * dx + dy * dy + dz * dz);
        }
        double lin_defl = std::clamp(diag * 0.0025, 0.05, 1.5);
        double ang_defl = (lin_defl > 0.08) ? 0.35 : 0.25;
        if (num_parts_hint > 20 && lin_defl < 0.15) {
            lin_defl = 0.15;
        }
        return occt_tessellate_shape(handle, lin_defl, ang_defl, out_mesh, out_error);
    } catch (const Standard_Failure& ex) {
        set_err(out_error, std::string("OCCT adaptive tessellation exception: ") + (ex.GetMessageString() ? ex.GetMessageString() : "unknown"));
        return 0;
    } catch (...) {
        set_err(out_error, "Unknown exception in occt_tessellate_shape_adaptive.");
        return 0;
    }
}
