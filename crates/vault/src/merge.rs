//! Three-way, item-level document merge (CONTRACT – signatures are used by inventia-server).
//!
//! Items are keyed by [`MergeItemKey`]; equality is by canonical JSON of the item.
//! Rules per key (base B, target T, source S):
//!   T==B -> take S;  S==B -> take T;  T==S -> take T;  otherwise CONFLICT
//!   (add/add with different content, modify/modify, modify/delete, delete/modify).
//! Conflicts resolve to the chosen side (default: Source).
//! Feature order: 3-way merge of id sequences (target order kept; source-only insertions are
//! placed after their nearest preceding id that exists in the result; reorders that conflict
//! with a target reorder produce a `FeatureOrder` conflict).
//! `base = None` (unrelated histories) treats base as empty.
use inventia_protocol::cloud::{DocumentState, MergeChange, MergeConflict, MergeItemKey, MergePreview, MergeSide};

#[derive(Clone, Debug)]
pub struct MergeResult {
    pub state: DocumentState,
    /// Conflicts encountered with the side actually applied.
    pub resolved_conflicts: Vec<(MergeConflict, MergeSide)>,
    /// Changes applied from source (clean + conflicts resolved to Source).
    pub applied: Vec<MergeChange>,
}

/// Changes from `base` to `other` (for previews / history details).
pub fn diff_states(base: &DocumentState, other: &DocumentState) -> Vec<MergeChange> {
    crate::merge_impl::diff_states(base, other)
}

/// Preview merging `source` into `target`. Does not compute fast-forward/up-to-date flags
/// (caller sets them from the commit graph).
pub fn preview_merge(
    base: Option<&DocumentState>,
    target: &DocumentState,
    source: &DocumentState,
    source_branch: &str,
    target_branch: &str,
) -> MergePreview {
    crate::merge_impl::preview_merge(base, target, source, source_branch, target_branch)
}

/// Perform the merge. Keys absent from `resolutions` use the conflict's `default_side`.
pub fn merge_states(
    base: Option<&DocumentState>,
    target: &DocumentState,
    source: &DocumentState,
    resolutions: &[(MergeItemKey, MergeSide)],
) -> MergeResult {
    crate::merge_impl::merge_states(base, target, source, resolutions)
}
