use bytemuck::{Pod, Zeroable};

/// WGSL-aligned shaded B-Rep mesh vertex (48 bytes = 3 * 16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct GpuMeshVertex {
    /// xyz: world position (mm), w: scalar overlay field (0.0 in CAD mode).
    pub pos_field: [f32; 4],
    /// xyz: outward unit normal, w: f32::from_bits(face_id).
    pub normal_face: [f32; 4],
    /// rgba linear base color.
    pub color: [f32; 4],
}

/// WGSL-aligned 3D line/edge/sketch vertex (32 bytes = 2 * 16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct GpuLineVertex {
    /// xyz: world position (mm), w: f32::from_bits(entity_id).
    pub pos_id: [f32; 4],
    /// rgba linear color.
    pub color: [f32; 4],
}

/// WGSL-aligned camera & lighting uniform block (128 bytes = 8 * 16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct GpuCameraUniform {
    pub view_proj: [[f32; 4]; 4],
    /// xyz: eye world position (mm), w: hovered_face_id bits.
    pub eye_hover: [f32; 4],
    /// x: selected_face_id bits (overlay meshes), y: relative line depth bias (reversed-Z:
    /// `z' = z * (1 + bias)`), z: section_enabled (1.0 or 0.0), w: hovered_edge_id bits.
    pub selection_params: [f32; 4],
    /// xyz: section plane unit normal (pointing toward clipped half-space), w: signed plane offset d (clip where dot(pos, n) > d).
    pub section_plane: [f32; 4],
    /// xy: viewport size in physical px, zw: reciprocal (screen-space point sprites).
    pub viewport: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuMeshVertex>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuLineVertex>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuCameraUniform>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuCameraUniform>() == 128);

/// Screen-space point marker (constant pixel size, filled disc with outline), drawn as an
/// instanced quad (48 bytes = 3 * 16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuPointSprite {
    /// xyz: world position (mm), w: disc radius in physical px.
    pub pos_radius: [f32; 4],
    /// rgba fill color.
    pub fill: [f32; 4],
    /// rgb outline color, w: outline width in px.
    pub outline: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuPointSprite>() == 48);
