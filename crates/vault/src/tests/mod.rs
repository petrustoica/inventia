//! In-crate tests: store (objects, commits, DAG, sync, refs, auth, teams, ACL, gc) and merge.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod material_tests;
mod merge_tests;
mod simulation_tests;
mod store_tests;

use inventia_math::StudioVariable;
use inventia_protocol::cloud::{CommitKind, DocumentState};
use inventia_protocol::features::{ChamferData, ChamferMode, EdgeRef, FeatureNode, FilletData};
use inventia_protocol::scene::{AssemblyInstance, SavedStudioTab};

use crate::CommitMeta;

pub(crate) fn fillet(id: u64, name: &str, r: f64) -> FeatureNode {
    FeatureNode::Fillet(FilletData {
        id,
        name: name.to_string(),
        edges: vec![EdgeRef { part_id: 1, edge_id: 2, local_edge_index: 0, midpoint_mm: [1.0, 2.0, 3.0], pin: Default::default() }],
        radius_mm: r,
    })
}

pub(crate) fn chamfer(id: u64, name: &str, d: f64) -> FeatureNode {
    FeatureNode::Chamfer(ChamferData {
        id,
        name: name.to_string(),
        edges: vec![],
        mode: ChamferMode::EqualDistance,
        dist1_mm: d,
        dist2_mm: d,
        flip_direction: false,
    })
}

pub(crate) fn variable(name: &str, expr: &str, v: f64) -> StudioVariable {
    StudioVariable { name: name.to_string(), expression: expr.to_string(), value_mm: v, is_angle: false, configurable: false }
}

pub(crate) fn instance(id: u64, name: &str, x: f64) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: name.to_string(),
        source_tab_id: 1,
        source_part_id: 1,
        translation_mm: [x, 0.0, 0.0],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: false,
        source_version_tag: None,
        sub: None,
    }
}

pub(crate) fn tab(id: u64, name: &str, features: Vec<FeatureNode>) -> SavedStudioTab {
    SavedStudioTab {
        id,
        name: name.to_string(),
        kind: inventia_protocol::StudioTabKind::PartStudio,
        drawing: None,
        simulation: None,
        features,
        part_visibility: vec![],
        part_colors: vec![],
        part_materials: vec![],
        assembly_instances: vec![],
        variables: vec![],
        assembly_mates: vec![],
        folders: vec![],
        mate_references: vec![],
        part_transparencies: vec![],
        part_names: vec![],
        datum_display: vec![],
        hidden_connectors: vec![],
        part_ids: Vec::new(),
    }
}

pub(crate) fn state(tabs: Vec<SavedStudioTab>) -> DocumentState {
    let active = tabs.first().map_or(0, |t| t.id);
    DocumentState { tabs, active_tab_id: active, custom_scripts: vec![] }
}

pub(crate) fn meta(author: &str, msg: &str) -> CommitMeta {
    CommitMeta {
        author_id: author.to_string(),
        author_email: format!("{author}@example.com"),
        message: msg.to_string(),
        kind: CommitKind::Edit,
        active_tab_id: 1,
        extra_parents: vec![],
    }
}

/// Canonical JSON for comparing states (DocumentState has no PartialEq).
pub(crate) fn canon_json(s: &DocumentState) -> String {
    let mut c = s.clone();
    c.canonicalize();
    serde_json::to_string(&c).unwrap()
}

pub(crate) fn feature_ids(s: &DocumentState, tab_id: u64) -> Vec<u64> {
    s.tabs.iter().find(|t| t.id == tab_id).map(|t| t.features.iter().map(|f| f.id()).collect()).unwrap_or_default()
}
