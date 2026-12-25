//! Object (de)serialization: Feature / Tab / Tree / Commit JSON encodings.
//!
//! * `Feature` = `serde_json` bytes of a `FeatureNode`.
//! * `Tab`     = `{"meta": SavedStudioTab with features emptied, "feature_hashes": [..]}`.
//! * `Tree`    = `{"tabs": [tab hashes in tab-id order], "active_tab_id", "custom_scripts"}`.
//! * `Commit`  = `serde_json` bytes of a `CommitObject`.
//!
//! The hash of an object is the blake3 hex of its exact stored bytes. Encodings are
//! deterministic (struct fields serialize in declaration order and the document state is
//! canonicalized first), so equal states always produce equal hashes.
use inventia_protocol::cloud::{CommitObject, ObjectHash, ObjectKind};
use inventia_protocol::features::{FeatureNode, CustomScriptManifest};
use inventia_protocol::scene::{SavedStudioTab, StudioTabId};
use serde::{Deserialize, Serialize};

use crate::{VaultError, VaultResult};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TabObject {
    pub meta: SavedStudioTab,
    pub feature_hashes: Vec<ObjectHash>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TreeObject {
    pub tabs: Vec<ObjectHash>,
    pub active_tab_id: StudioTabId,
    #[serde(default)]
    pub custom_scripts: Vec<CustomScriptManifest>,
}

pub(crate) fn kind_to_i64(kind: ObjectKind) -> i64 {
    match kind {
        ObjectKind::Feature => 0,
        ObjectKind::Tab => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Commit => 3,
    }
}

pub(crate) fn kind_from_i64(v: i64) -> VaultResult<ObjectKind> {
    Ok(match v {
        0 => ObjectKind::Feature,
        1 => ObjectKind::Tab,
        2 => ObjectKind::Tree,
        3 => ObjectKind::Commit,
        other => return Err(VaultError::Invalid(format!("unknown object kind {other}"))),
    })
}

pub(crate) fn to_json<T: Serialize>(v: &T) -> VaultResult<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| VaultError::Serde(e.to_string()))
}

pub(crate) fn from_json<'a, T: Deserialize<'a>>(bytes: &'a [u8], what: &str) -> VaultResult<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        // A kind of feature, tab or value this version does not know.
        let newer = e.is_data() && e.to_string().starts_with("unknown variant");
        VaultError::Serde(if newer {
            format!("This document was made with a newer Inventia. Update Inventia to open it ({what}: {e})")
        } else {
            format!("malformed {what} object: {e}")
        })
    })
}

pub(crate) fn parse_feature(bytes: &[u8]) -> VaultResult<FeatureNode> {
    from_json(bytes, "feature")
}
pub(crate) fn parse_tab(bytes: &[u8]) -> VaultResult<TabObject> {
    from_json(bytes, "tab")
}
pub(crate) fn parse_tree(bytes: &[u8]) -> VaultResult<TreeObject> {
    from_json(bytes, "tree")
}
pub(crate) fn parse_commit(bytes: &[u8]) -> VaultResult<CommitObject> {
    from_json(bytes, "commit")
}

/// Check that `bytes` parse as `kind` and that embedded hashes look like blake3 hex.
/// Used for every object arriving from the network or through `put_object`.
pub(crate) fn validate(kind: ObjectKind, bytes: &[u8]) -> VaultResult<Option<CommitObject>> {
    let invalid = |e: VaultError| VaultError::Invalid(e.to_string());
    match kind {
        ObjectKind::Feature => {
            parse_feature(bytes).map_err(invalid)?;
        }
        ObjectKind::Tab => {
            let t = parse_tab(bytes).map_err(invalid)?;
            check_hashes(&t.feature_hashes)?;
        }
        ObjectKind::Tree => {
            let t = parse_tree(bytes).map_err(invalid)?;
            check_hashes(&t.tabs)?;
        }
        ObjectKind::Commit => {
            let c = parse_commit(bytes).map_err(invalid)?;
            check_hashes(std::slice::from_ref(&c.tree))?;
            check_hashes(&c.parents)?;
            return Ok(Some(c));
        }
    }
    Ok(None)
}

pub(crate) fn is_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_hashes(hs: &[ObjectHash]) -> VaultResult<()> {
    match hs.iter().find(|h| !is_hash(h)) {
        Some(bad) => Err(VaultError::Invalid(format!("malformed object hash '{bad}'"))),
        None => Ok(()),
    }
}

/// Tab meta = the tab with its features removed.
pub(crate) fn tab_meta(tab: &SavedStudioTab) -> SavedStudioTab {
    SavedStudioTab {
        id: tab.id,
        name: tab.name.clone(),
        kind: tab.kind,
        drawing: tab.drawing.clone(),
        simulation: tab.simulation.clone(),
        features: Vec::new(),
        part_visibility: tab.part_visibility.clone(),
        part_colors: tab.part_colors.clone(),
        part_materials: tab.part_materials.clone(),
        assembly_instances: tab.assembly_instances.clone(),
        variables: tab.variables.clone(),
        assembly_mates: tab.assembly_mates.clone(),
        folders: tab.folders.clone(),
        mate_references: tab.mate_references.clone(),
        part_transparencies: tab.part_transparencies.clone(),
        part_names: tab.part_names.clone(),
        datum_display: tab.datum_display.clone(),
        hidden_connectors: tab.hidden_connectors.clone(),
        part_ids: tab.part_ids.clone(),
    }
}
