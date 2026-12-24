// Retained, instanced B-rep scene: one mesh upload, many instances.
// Host layouts: `GpuCameraUniform` (inventia-math), `GpuSelectionUniform`, `GpuHighlightUniform`,
// `GpuSceneVertex`, `GpuEdgeVertex`, `GpuInstanceRecord` (crates/render/src/scene_cache.rs).
// +Z up; positions in mm; reversed-Z depth (near = 1, far = 0, compare GreaterEqual).
// Instance model matrices are rigid (rotation + translation, optionally mirrored), so the
// normal is transformed with the model's upper 3x3 and renormalized.
// Identity: every face / edge is the pair (slot + 1, full local id); never bit-packed.

struct CameraUniform {
    view_proj: mat4x4<f32>,
    eye_hover: vec4<f32>,        // xyz eye, w: overlay-only hovered id (unused here)
    selection_params: vec4<f32>, // x overlay-only, y relative line depth bias, z section on, w overlay-only
    section_plane: vec4<f32>,    // xyz world normal, w offset (clip where dot(p, n) > w)
    viewport: vec4<f32>,         // xy viewport px, zw 1/px
};

struct SelectionUniform {
    counts: vec4<u32>,           // x face pairs, y edge pairs (stored after the face pairs)
    keys: array<vec4<u32>, 128>, // 256 (slot + 1, local) pairs, two per vec4
};

struct HighlightUniform {
    hover: vec4<u32>,  // xy hovered face pair, zw hovered edge pair
    selected: vec4<u32>, // xy active (last selected) face pair
};

@group(0) @binding(0)
var<uniform> camera: CameraUniform;
@group(0) @binding(1)
var<uniform> selection: SelectionUniform;
@group(0) @binding(2)
var<uniform> highlight: HighlightUniform;

const FLAG_EDGE_HIGHLIGHT: u32 = 1u;
const FLAG_HAS_SELECTED_FACES: u32 = 2u;
const FLAG_HAS_SELECTED_EDGES: u32 = 4u;

struct InstanceIn {
    @location(2) m0: vec4<f32>,
    @location(3) m1: vec4<f32>,
    @location(4) m2: vec4<f32>,
    @location(5) m3: vec4<f32>,
    @location(6) color: vec4<f32>,
    @location(7) ids: vec4<u32>, // x slot + 1, y flags, z slot, w mirrored (det < 0)
};

struct MeshIn {
    @location(0) pos_face: vec4<f32>,
    @location(1) normal: vec4<f32>,
};

struct MeshOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) @interpolate(flat) face_local: u32,
    @location(4) @interpolate(flat) slot_key: u32,
    @location(5) @interpolate(flat) flags: u32,
    @location(6) @interpolate(flat) mirrored: u32,
};

fn pair_at(i: u32) -> vec2<u32> {
    let j = min(i, 255u);
    let v = selection.keys[j >> 1u];
    return select(v.xy, v.zw, (j & 1u) == 1u);
}

fn pair_selected(start: u32, count: u32, slot_key: u32, local_id: u32) -> bool {
    let n = min(count, 256u);
    for (var i = 0u; i < n; i = i + 1u) {
        let k = pair_at(start + i);
        if (k.x == slot_key && k.y == local_id) {
            return true;
        }
    }
    return false;
}

fn same(k: vec2<u32>, slot_key: u32, local_id: u32) -> bool {
    return k.x != 0u && k.x == slot_key && k.y == local_id;
}

fn instance_model(inst: InstanceIn) -> mat4x4<f32> {
    return mat4x4<f32>(inst.m0, inst.m1, inst.m2, inst.m3);
}

@vertex
fn vs_inst_mesh(v: MeshIn, inst: InstanceIn) -> MeshOut {
    var out: MeshOut;
    let model = instance_model(inst);
    let world = model * vec4<f32>(v.pos_face.xyz, 1.0);
    out.clip_pos = camera.view_proj * world;
    out.world_pos = world.xyz;
    out.world_normal = (model * vec4<f32>(v.normal.xyz, 0.0)).xyz;
    out.color = inst.color;
    out.face_local = bitcast<u32>(v.pos_face.w);
    out.slot_key = inst.ids.x;
    out.flags = inst.ids.y;
    out.mirrored = inst.ids.w;
    return out;
}

@fragment
fn fs_inst_mesh(in: MeshOut, @builtin(front_facing) is_front: bool) -> @location(0) vec4<f32> {
    let local_id = in.face_local;
    // Mirrored instances flip the triangle winding: undo it so `front` means "outer side".
    let front = is_front != (in.mirrored != 0u);
    let is_section_active = camera.selection_params.z > 0.5 && local_id != 0u;
    if is_section_active {
        if dot(in.world_pos, camera.section_plane.xyz) > camera.section_plane.w {
            discard;
        }
    }

    if (local_id == 0u && in.color.a < 0.999) {
        return in.color;
    }

    var base_rgb = in.color.rgb;
    if ((in.flags & FLAG_HAS_SELECTED_FACES) != 0u && local_id != 0u
        && pair_selected(0u, selection.counts.x, in.slot_key, local_id)) {
        base_rgb = vec3<f32>(0.98, 0.68, 0.20);
    }
    if (local_id != 0u && same(highlight.selected.xy, in.slot_key, local_id)) {
        base_rgb = vec3<f32>(0.98, 0.68, 0.20);
    } else if (local_id != 0u && same(highlight.hover.xy, in.slot_key, local_id)) {
        base_rgb = mix(base_rgb, vec3<f32>(0.55, 0.78, 1.0), 0.38);
    }

    if is_section_active && !front {
        let sec_n = normalize(camera.section_plane.xyz);
        let ref_axis = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(sec_n.x) > 0.9);
        let tangent = normalize(ref_axis - sec_n * dot(ref_axis, sec_n));
        let bitangent = cross(sec_n, tangent);
        let stripe = fract((dot(in.world_pos, tangent) + dot(in.world_pos, bitangent)) * 0.35);
        let hatch = step(0.22, stripe);
        return vec4<f32>(mix(base_rgb * 0.42, base_rgb * 0.78, hatch), in.color.a);
    }

    var n = normalize(in.world_normal);
    if (!front) {
        n = -n;
    }
    let view_dir = normalize(camera.eye_hover.xyz - in.world_pos);

    // +Z-up studio lighting: sun key + cool sky hemisphere + subtle camera fill (same as shaders.wgsl).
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

struct EdgeIn {
    @location(0) pos_edge: vec4<f32>,
};

struct EdgeOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) @interpolate(flat) edge_local: u32,
    @location(2) @interpolate(flat) slot_key: u32,
    @location(3) @interpolate(flat) flags: u32,
};

@vertex
fn vs_inst_edge(v: EdgeIn, inst: InstanceIn) -> EdgeOut {
    var out: EdgeOut;
    let world = instance_model(inst) * vec4<f32>(v.pos_edge.xyz, 1.0);
    var clip = camera.view_proj * world;
    // Same relative depth bias as `vs_line` (reversed-Z: larger = nearer): edges win against
    // their own faces at every distance.
    clip.z = min(clip.z * (1.0 + camera.selection_params.y), clip.w);
    out.clip_pos = clip;
    out.world_pos = world.xyz;
    out.edge_local = bitcast<u32>(v.pos_edge.w);
    out.slot_key = inst.ids.x;
    out.flags = inst.ids.y;
    return out;
}

@fragment
fn fs_inst_edge(in: EdgeOut) -> @location(0) vec4<f32> {
    let local_id = in.edge_local;
    if (camera.selection_params.z > 0.5 && local_id != 0u
        && dot(in.world_pos, camera.section_plane.xyz) > camera.section_plane.w) {
        discard;
    }
    if (local_id != 0u && same(highlight.hover.zw, in.slot_key, local_id)) {
        return vec4<f32>(0.12, 0.80, 1.0, 1.0);
    }
    if ((in.flags & FLAG_HAS_SELECTED_EDGES) != 0u && local_id != 0u
        && pair_selected(selection.counts.x, selection.counts.y, in.slot_key, local_id)) {
        return vec4<f32>(1.0, 0.58, 0.10, 1.0);
    }
    if ((in.flags & FLAG_EDGE_HIGHLIGHT) != 0u) {
        return vec4<f32>(0.95, 0.60, 0.15, 1.0);
    }
    return vec4<f32>(0.11, 0.13, 0.17, 1.0);
}
