#![forbid(unsafe_code)]
//! Typed selection identity.
//!
//! Faces and edges are identified by their OWNER (assembly instance or Part Studio part) plus
//! the owner-local B-rep id. No id bits are ever packed into a `u32`: the only place a GPU
//! highlight key is produced is `scene_sync` (apps/desktop), from these typed keys.
//!
//! Click semantics are shared by every pick path ([`ClickMode`]): a plain click REPLACES the
//! selection, Ctrl / Shift TOGGLE the clicked item. Exception: Part Studio VIEWPORT clicks on
//! geometry (vertices, edges, faces, sketch curves, datums, planes) always toggle, so a plain
//! click adds to the selection; an empty-space click clears it (`viewport_input::PART_STUDIO_CLICK`).

use inventia_protocol::PartId;

/// Owner of a face / edge: the assembly instance that shows it, or the Part Studio part.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum GeomOwner {
    Instance(u64),
    Part(PartId),
}

impl GeomOwner {
    pub fn instance_id(self) -> Option<u64> {
        match self {
            GeomOwner::Instance(id) => Some(id),
            GeomOwner::Part(_) => None,
        }
    }

    pub fn part_id(self) -> Option<PartId> {
        match self {
            GeomOwner::Part(id) => Some(id),
            GeomOwner::Instance(_) => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FaceKey {
    pub owner: GeomOwner,
    pub face_id: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgeKey {
    pub owner: GeomOwner,
    pub edge_id: u32,
}

impl FaceKey {
    pub fn instance(instance_id: u64, face_id: u32) -> Self {
        Self { owner: GeomOwner::Instance(instance_id), face_id }
    }
    pub fn part(part_id: PartId, face_id: u32) -> Self {
        Self { owner: GeomOwner::Part(part_id), face_id }
    }
}

impl EdgeKey {
    pub fn instance(instance_id: u64, edge_id: u32) -> Self {
        Self { owner: GeomOwner::Instance(instance_id), edge_id }
    }
    pub fn part(part_id: PartId, edge_id: u32) -> Self {
        Self { owner: GeomOwner::Part(part_id), edge_id }
    }
}

/// A default datum of the active tab (Top / Front / Right plane, origin, X / Y / Z axis).
/// Datums exist in every tab, so they are never stale; they share [`click`] with every other key.
pub type DatumKey = inventia_protocol::DatumKind;

/// Something clicked on an assembly instance.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ClickTarget {
    Instance(u64),
    Face(FaceKey),
    Edge(EdgeKey),
    /// A B-rep vertex of an instance (world position).
    Vertex(u64, [f32; 3]),
}

impl ClickTarget {
    /// The instance the target belongs to (Part Studio owners are never click targets here).
    pub fn instance_id(self) -> u64 {
        match self {
            ClickTarget::Instance(id) | ClickTarget::Vertex(id, _) => id,
            ClickTarget::Face(k) => k.owner.instance_id().unwrap_or(0),
            ClickTarget::Edge(k) => k.owner.instance_id().unwrap_or(0),
        }
    }
}

/// How a click combines with the current selection.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClickMode {
    /// Plain click: the clicked item becomes the whole selection.
    Replace,
    /// Ctrl / Shift click: the clicked item is added or removed.
    Toggle,
}

impl ClickMode {
    pub fn from_modifiers(ctrl: bool, shift: bool) -> Self {
        if ctrl || shift { ClickMode::Toggle } else { ClickMode::Replace }
    }
}

/// Applies a click on `key` to `set`. Returns `true` if `key` is selected afterwards.
pub fn click<T: PartialEq>(set: &mut Vec<T>, key: T, mode: ClickMode) -> bool {
    match mode {
        ClickMode::Replace => {
            set.clear();
            set.push(key);
            true
        }
        ClickMode::Toggle => {
            if let Some(pos) = set.iter().position(|k| *k == key) {
                set.remove(pos);
                false
            } else {
                set.push(key);
                true
            }
        }
    }
}

/// Removes duplicates keeping the first occurrence (selection order matters).
pub fn dedup_in_order<T: PartialEq + Copy>(v: &mut Vec<T>) {
    let mut out: Vec<T> = Vec::with_capacity(v.len());
    for x in v.iter().copied() {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    *v = out;
}

/// Assembly instances that a drag grabbed on `grabbed` moves: the whole instance selection
/// (instances selected directly plus owners of selected faces / edges) when `grabbed` is part
/// of it, else `grabbed` alone. `grabbed` comes first.
pub fn drag_instance_set(
    selected_instances: &[u64],
    selected_faces: &[FaceKey],
    selected_edges: &[EdgeKey],
    grabbed: u64,
) -> Vec<u64> {
    let mut all: Vec<u64> = selected_instances.to_vec();
    all.extend(selected_faces.iter().filter_map(|f| f.owner.instance_id()));
    all.extend(selected_edges.iter().filter_map(|e| e.owner.instance_id()));
    if !all.contains(&grabbed) {
        return vec![grabbed];
    }
    let mut out = vec![grabbed];
    for id in all {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_click_replaces_and_modifier_click_toggles() {
        let mut s = vec![FaceKey::instance(1, 3)];
        click(&mut s, FaceKey::instance(1, 4), ClickMode::Replace);
        assert_eq!(s, vec![FaceKey::instance(1, 4)], "plain click replaces");
        click(&mut s, FaceKey::instance(2, 4), ClickMode::Toggle);
        assert_eq!(s.len(), 2);
        assert!(!click(&mut s, FaceKey::instance(2, 4), ClickMode::Toggle));
        assert_eq!(s, vec![FaceKey::instance(1, 4)]);
    }

    #[test]
    fn colliding_low_bits_are_distinct_keys() {
        let a = FaceKey::instance((1 << 32) | 5, 2);
        let b = FaceKey::instance((2 << 32) | 5, 2);
        assert_ne!(a, b);
    }

    #[test]
    fn drag_set_follows_selection_only_when_grabbed_is_in_it() {
        let faces = [FaceKey::instance(7, 1), FaceKey::instance(8, 1)];
        assert_eq!(drag_instance_set(&[], &faces, &[], 8), vec![8, 7]);
        assert_eq!(drag_instance_set(&[], &faces, &[], 9), vec![9]);
        assert_eq!(drag_instance_set(&[3], &[], &[EdgeKey::instance(4, 1)], 4), vec![4, 3]);
    }
}
