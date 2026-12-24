struct CameraUniform {
    view_proj: mat4x4<f32>,
    eye_hover: vec4<f32>,
    selection_params: vec4<f32>,
    section_plane: vec4<f32>,
    viewport: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> camera: CameraUniform;

struct MeshVsIn {
    @location(0) pos_field: vec4<f32>,
    @location(1) normal_face: vec4<f32>,
    @location(2) color: vec4<f32>,
};

struct MeshVsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) @interpolate(flat) face_id: u32,
};

@vertex
fn vs_mesh(in: MeshVsIn) -> MeshVsOut {
    var out: MeshVsOut;
    out.clip_pos = camera.view_proj * vec4<f32>(in.pos_field.xyz, 1.0);
    out.world_pos = in.pos_field.xyz;
    out.world_normal = in.normal_face.xyz;
    out.color = in.color;
    out.face_id = bitcast<u32>(in.normal_face.w);
    return out;
}

@fragment
fn fs_mesh(in: MeshVsOut, @builtin(front_facing) is_front: bool) -> @location(0) vec4<f32> {
    let is_section_active = (camera.selection_params.z > 0.5) && (in.face_id > 0u && in.face_id < 900000u);
    if is_section_active {
        if dot(in.world_pos, camera.section_plane.xyz) > camera.section_plane.w {
            discard;
        }
    }

    // Transparent datum planes & sketch profile overlays bypass solid face lighting.
    if (in.face_id == 0u && in.color.a < 0.999) {
        return in.color;
    }

    let hovered_id = bitcast<u32>(camera.eye_hover.w);
    let selected_id = bitcast<u32>(camera.selection_params.x);

    var base_rgb = in.color.rgb;
    if (in.face_id != 0u && in.face_id == selected_id) {
        base_rgb = vec3<f32>(0.98, 0.68, 0.20);
    } else if (in.face_id != 0u && in.face_id == hovered_id) {
        base_rgb = mix(base_rgb, vec3<f32>(0.55, 0.78, 1.0), 0.38);
    }

    if is_section_active && !is_front {
        let sec_n = normalize(camera.section_plane.xyz);
        let tangent = normalize( select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(sec_n.x) > 0.9) - sec_n * dot(select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(sec_n.x) > 0.9), sec_n) );
        let bitangent = cross(sec_n, tangent);
        let u_sec = dot(in.world_pos, tangent);
        let v_sec = dot(in.world_pos, bitangent);
        let stripe = fract((u_sec + v_sec) * 0.35);
        let hatch = step(0.22, stripe);
        let cap_col = mix(base_rgb * 0.42, base_rgb * 0.78, hatch);
        return vec4<f32>(cap_col, in.color.a);
    }

    var pos = in.world_pos;
    var n = normalize(in.world_normal);
    if (!is_front) {
        n = -n;
    }
    var view_dir = normalize(camera.eye_hover.xyz - pos);

    // +Z-up studio lighting: sun key + cool sky hemisphere + subtle camera fill.
    let key_dir = normalize(vec3<f32>(0.45, -0.55, 0.70));
    let rim_dir = normalize(vec3<f32>(-0.65, 0.45, 0.25));

    let ndotl_key = max(dot(n, key_dir), 0.0);
    let ndotl_rim = max(dot(n, rim_dir), 0.0);
    let ndotv = max(dot(n, view_dir), 0.0);
    let hemi = 0.5 * n.z + 0.5;

    let ambient = mix(vec3<f32>(0.24, 0.26, 0.30), vec3<f32>(0.40, 0.43, 0.48), hemi);
    let half_vec = normalize(key_dir + view_dir);
    let spec = pow(max(dot(n, half_vec), 0.0), 40.0) * 0.18;

    let lit = base_rgb * (ambient + 0.52 * ndotl_key + 0.16 * ndotl_rim + 0.18 * ndotv) + vec3<f32>(spec);
    return vec4<f32>(clamp(lit, vec3<f32>(0.0), vec3<f32>(1.0)), in.color.a);
}

struct LineVsIn {
    @location(0) pos_id: vec4<f32>,
    @location(1) color: vec4<f32>,
};

struct LineVsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) world_pos: vec3<f32>,
    @location(2) @interpolate(flat) entity_id: u32,
};

@vertex
fn vs_line(in: LineVsIn) -> LineVsOut {
    var out: LineVsOut;
    var clip = camera.view_proj * vec4<f32>(in.pos_id.xyz, 1.0);
    // Relative depth bias toward the camera (reversed-Z: larger = nearer) keeps edges & planar
    // sketch segments in front of their faces at every distance.
    clip.z = min(clip.z * (1.0 + camera.selection_params.y), clip.w);
    out.clip_pos = clip;
    out.color = in.color;
    out.world_pos = in.pos_id.xyz;
    out.entity_id = bitcast<u32>(in.pos_id.w);
    return out;
}

@fragment
fn fs_line(in: LineVsOut) -> @location(0) vec4<f32> {
    if (camera.selection_params.z > 0.5 && in.entity_id != 0u && dot(in.world_pos, camera.section_plane.xyz) > camera.section_plane.w) {
        discard;
    }
    if (in.entity_id != 0u && in.entity_id == bitcast<u32>(camera.selection_params.w)) {
        return vec4<f32>(0.12, 0.80, 1.0, 1.0);
    }
    return in.color;
}

// Screen-space point markers: one instanced quad per point, constant pixel size.
struct PointIn {
    @location(0) pos_radius: vec4<f32>,
    @location(1) fill: vec4<f32>,
    @location(2) outline: vec4<f32>,
};

struct PointOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) offset_px: vec2<f32>,
    @location(1) @interpolate(flat) fill: vec4<f32>,
    @location(2) @interpolate(flat) outline: vec4<f32>,
    @location(3) @interpolate(flat) radius_px: f32,
};

@vertex
fn vs_point(@builtin(vertex_index) vi: u32, p: PointIn) -> PointOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0),
    );
    let c = corners[vi % 6u];
    let r = max(p.pos_radius.w, 0.5);
    let half = r + 1.5; // room for antialiasing
    var clip = camera.view_proj * vec4<f32>(p.pos_radius.xyz, 1.0);
    // Points sit on (or slightly in front of) their surface / sketch plane.
    clip.z = min(clip.z * (1.0 + 8.0 * camera.selection_params.y), clip.w);
    let ndc_off = c * half * 2.0 * camera.viewport.zw;
    clip = vec4<f32>(clip.xy + ndc_off * clip.w, clip.z, clip.w);
    var out: PointOut;
    out.clip_pos = clip;
    out.offset_px = c * half;
    out.fill = p.fill;
    out.outline = p.outline;
    out.radius_px = r;
    return out;
}

@fragment
fn fs_point(in: PointOut) -> @location(0) vec4<f32> {
    let d = length(in.offset_px);
    let r = in.radius_px;
    let coverage = clamp(r + 0.5 - d, 0.0, 1.0);
    if coverage <= 0.0 {
        discard;
    }
    let ow = in.outline.w;
    let t = clamp(d - (r - ow) + 0.5, 0.0, 1.0);
    let rgb = mix(in.fill.rgb, in.outline.rgb, select(0.0, t, ow > 0.0));
    return vec4<f32>(rgb, in.fill.a * coverage);
}
