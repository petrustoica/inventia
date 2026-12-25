#![forbid(unsafe_code)]

pub mod cloud;
pub mod datum;
pub mod drawing;
pub mod features;
pub mod gateway;
pub mod mate_anchor;
pub mod material;
pub mod messages;
pub mod modelling;
pub mod scene;
pub mod shared_mesh;
pub mod simulation;
#[cfg(feature = "net")]
pub mod transport;
pub mod validate;
pub mod var_refs;

/// Release version of this build (`[workspace.package] version`).
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The version as people see it (settings, `--version`, sign-in page).
/// Start of the error for a server whose TLS certificate changed since it was first trusted.
pub const PIN_MISMATCH_PREFIX: &str = "TLS CERTIFICATE MISMATCH";
pub const APP_VERSION_LABEL: &str = concat!("v", env!("CARGO_PKG_VERSION"), " alpha");
/// What to do when a server speaks another protocol version than this program.
pub fn other_version(server: u32, mine: u32) -> String {
    if server > mine {
        format!("The server runs a newer Inventia: update this one (Settings, Check for Updates). Protocol {server}, here {mine}")
    } else {
        format!("The server runs an older Inventia: update the server, then connect again. Protocol {server}, here {mine}")
    }
}

/// Where the source code is: the AGPL asks to offer it to users of a network service.
pub const SOURCE_URL: &str = "https://github.com/petrustoica/inventia";

pub use features::{
    AssemblySketchData, BooleanData, BooleanOp, ChamferData, ChamferMode, DerivedData, EdgeId, EdgeRef,
    ExternalRefBinding, ExternalRefSource, ExtrudeData, ExtrudeMode, FaceId, FaceRef, FeatureId,
    FeatureNode, CustomScriptData, CustomScriptManifest, CustomScriptParamDef, FilletData,
    ImportStepData, MirrorData, PartId, PlaneCreationMode, PlaneData, RegionRef, RevolveAxis,
    RevolveData, SketchData, SketchPlaneRef, SketchSegment, SweepData,
};
pub use modelling::{
    BodyData, BodyOp, MAX_PATTERN,
    BeamInfo, BendLine, CurveSet, CutKeep, CutListRow, CutTool, EdgePin, FRAME_PROFILES, FacePin, FrameCorner, FrameData, FrameProfile,
    HoleData, HoleDepth, HoleFit, HolePlacement, HoleStyle, HoleThread, LoftData, LoftSection, PartInfo, RegionPin, SCREW_SIZES, ScrewSize,
    SheetMetalData, SheetMetalOp, SheetParams, SurfaceData, SurfaceOp, cut_list,
};
pub use messages::{
    BodyPair, ClientRequest, DEFAULT_SERVER_ADDR, InstancePose, MAX_FRAME_BYTES, PartAppearance, PRE_AUTH_MAX_FRAME_BYTES, ProtocolError, ServerResponse,
    MaterialRequest, WIRE_PROTOCOL_VERSION, WireError, WorkProgress, decode_message, encode_message, read_frame, read_frame_limited, write_frame,
};
pub use inventia_math::{
    DimensionKind, ExactWireSeg2D, RebuildMetrics, SketchConstraint, SketchCurve, SketchRegion,
    StageMetric, is_curve_fixed, is_point_fixed,
};
pub use scene::{
    default_main_branch, default_user_email, AssemblyInstance,
    BRepSceneMesh, BranchInfo, CatalogPartEntry, ConnectedPeerInfo, DocumentSnapshot, EdgePolyline,
    FaceDescriptor, FaceSurfaceKind, HistoryEntry,
    MateReferenceDef, SubMember, PartBody, PartMassProps, PartIdEntry, SavedStudioTab, StudioTabId,
    StudioTabSummary, TreeFolder,
};
pub use material::PartMaterial;
pub use datum::{DatumDisplay, DatumDisplayTable, DatumKind};
pub use drawing::{
    DrawingAnchor, DrawingAnnotation, DrawingAnnotationGeometry, DrawingAnnotationKind, DrawingMeasure, DrawingSnap,
    DrawingCurve, DrawingDef, DrawingDimension, DrawingDimensionKind, DrawingExportFormat, DrawingSheet, DrawingView,
    DrawingViewDirection, DrawingViewGeometry, DrawingViewSource, SheetOrientation, SheetSize, StudioTabKind,
};
pub use simulation::{
    STANDARD_GRAVITY_MM_S2, SimBody, SimBodyRef, SimBodyResult, SimContact, SimContactDetection, SimContactKind, SimFaceRef,
    SimBodyMesh, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind, SimMaterial, SimMeshPreview, SimMeshRefinement,
    SimMeshSettings,
    SimulationDef, SimulationResults, SimulationRun, SimulationSource, SimulationStatus, safety_factor,
};
pub use shared_mesh::{MeshHash, MeshStubInfo, SharedMesh, WeakMesh, compute_mesh_hash};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_feature_list_json_roundtrip() {
        let features = vec![
                FeatureNode::Fillet(FilletData {
                    id: 10,
                    name: "Fillet 1".to_string(),
                    edges: vec![EdgeRef {
                        part_id: 1,
                        edge_id: 2,
                        local_edge_index: 0,
                        midpoint_mm: [1.0, 2.0, 3.0],
                        pin: Default::default(),
                    }],
                    radius_mm: 2.5,
                }),
                FeatureNode::Chamfer(ChamferData {
                    id: 11,
                    name: "Chamfer 1".to_string(),
                    edges: vec![],
                    mode: ChamferMode::EqualDistance,
                    dist1_mm: 1.0,
                    dist2_mm: 1.0,
                    flip_direction: false,
                }),
                FeatureNode::Mirror(MirrorData {
                    id: 12,
                    name: "Mirror 1".to_string(),
                    target_parts: vec![1],
                    mirror_plane: SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
                    merge: true,
                }),
                FeatureNode::Boolean(BooleanData {
                    id: 13,
                    name: "Boolean 1".to_string(),
                    op: BooleanOp::Union,
                    targets: vec![1],
                    tools: vec![2],
                    keep_tools: false,
                }),
                FeatureNode::Derived(DerivedData {
                    id: 14,
                    name: "Derived 1".to_string(),
                    external_doc_path: None,
                    source_tab_id: 100,
                    selected_part_ids: vec![1],
                    config_overrides: vec![("width".to_string(), 42.0)],
                    source_version_tag: None,
                }),
            ];

        let json = serde_json::to_string(&features).expect("json serialize");
        let deserialized: Vec<FeatureNode> = serde_json::from_str(&json).expect("json deserialize");
        assert_eq!(deserialized.len(), 5);

        if let FeatureNode::Derived(ref d) = deserialized[4] {
            assert_eq!(d.name, "Derived 1");
            assert_eq!(d.source_tab_id, 100);
            assert_eq!(d.config_overrides[0].1, 42.0);
        } else {
            panic!("Expected Derived feature node");
        }
    }

    #[test]
    fn test_plane_creation_modes() {
        let mut plane = PlaneData {
            id: 1,
            name: "OffsetPlane".to_string(),
            base: SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
            offset_mm: 25.0,
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            frame: inventia_math::PlaneFrame3::default(),
            visible: true,
            mode: PlaneCreationMode::OffsetFromPlane,
            offset_expr: Some("25mm".to_string()),
            display_size_mm: None,
        };
        plane.recompute_frame();
        assert!((plane.frame.origin.z - 25.0).abs() < 1e-6);

        // Three points mode
        plane.mode = PlaneCreationMode::ThreePoints {
            pts_mm: [
                [0.0, 0.0, 10.0],
                [10.0, 0.0, 10.0],
                [0.0, 10.0, 10.0],
            ],
        };
        plane.recompute_frame();
        assert!((plane.frame.origin.z - 10.0).abs() < 1e-6);
        assert!((plane.frame.normal.z - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_custom_revolve_axis_and_sweep_roundtrip() {
        let axis = RevolveAxis::Custom {
            origin_mm: [10.0, 20.0, 30.0],
            dir: [0.0, 0.0, 1.0],
        };
        assert_eq!(axis.label(), "Custom Axis");
        let serialized_axis = serde_json::to_string(&axis).unwrap();
        let deserialized_axis: RevolveAxis = serde_json::from_str(&serialized_axis).unwrap();
        assert_eq!(axis, deserialized_axis);

        let sweep = SweepData {
            id: 42,
            name: "Sweep 1".to_string(),
            profile_sketch_id: 1,
            selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
            selected_faces: vec![],
            path_sketch_id: 2,
            path_curve_ids: vec![1, 2],
            path_edges: vec![],
            mode: ExtrudeMode::New,
            target_parts: vec![],
            merge_all: true,
        };
        let mut feat = FeatureNode::Sweep(sweep.clone());
        assert_eq!(feat.id(), 42);
        assert_eq!(feat.name(), "Sweep 1");
        *feat.name_mut() = "Renamed Sweep".to_string();
        assert_eq!(feat.name(), "Renamed Sweep");

        let serialized_feat = serde_json::to_string(&feat).unwrap();
        let deserialized_feat: FeatureNode = serde_json::from_str(&serialized_feat).unwrap();
        assert_eq!(feat, deserialized_feat);
    }

    #[test]
    fn test_new_client_requests_roundtrip() {
        let req2 = ClientRequest::UpsertAssemblyInstances {
            instances: vec![AssemblyInstance {
                instance_id: 1000,
                name: "Part <1>".to_string(),
                source_tab_id: 1,
                source_part_id: 1,
                translation_mm: [0.0, 0.0, 0.0],
                rotation_deg: [0.0, 0.0, 0.0],
                visible: true,
                external_doc_path: None,
                config_overrides: vec![],
                grounded: false,
                source_version_tag: None,
                sub: None,
            }],
            fixed_instance_id: Some(1000),
        };
        let ser2 = serde_json::to_string(&req2).unwrap();
        let de2: ClientRequest = serde_json::from_str(&ser2).unwrap();
        match de2 {
            ClientRequest::UpsertAssemblyInstances { instances, fixed_instance_id } => {
                assert_eq!(instances.len(), 1);
                assert_eq!(instances[0].name, "Part <1>");
                assert_eq!(fixed_instance_id, Some(1000));
            }
            _ => panic!("Expected UpsertAssemblyInstances"),
        }

        let req_peers = ClientRequest::RequestPeersList;
        let ser_peers = bincode::serialize(&req_peers).unwrap();
        let de_peers: ClientRequest = bincode::deserialize(&ser_peers).unwrap();
        assert!(matches!(de_peers, ClientRequest::RequestPeersList));

        let req_spectate = ClientRequest::SpectatePeer { target_client_id: Some(42) };
        let ser_spectate = bincode::serialize(&req_spectate).unwrap();
        let de_spectate: ClientRequest = bincode::deserialize(&ser_spectate).unwrap();
        match de_spectate {
            ClientRequest::SpectatePeer { target_client_id } => assert_eq!(target_client_id, Some(42)),
            _ => panic!("Expected SpectatePeer"),
        }

        let req_vp = ClientRequest::SendViewportState {
            tab_id: 2,
            eye_mm: [100.0, 200.0, 300.0],
            target_mm: [0.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            ortho_scale: 1.5,
            is_ortho: false,
            cursor_world_mm: Some([10.0, 20.0, 30.0]),
        };
        let ser_vp = bincode::serialize(&req_vp).unwrap();
        let de_vp: ClientRequest = bincode::deserialize(&ser_vp).unwrap();
        match de_vp {
            ClientRequest::SendViewportState { tab_id, eye_mm, is_ortho, cursor_world_mm, .. } => {
                assert_eq!(tab_id, 2);
                assert_eq!(eye_mm, [100.0, 200.0, 300.0]);
                assert!(!is_ortho);
                assert_eq!(cursor_world_mm, Some([10.0, 20.0, 30.0]));
            }
            _ => panic!("Expected SendViewportState"),
        }

        let resp_peers = ServerResponse::PeersListUpdated {
            peers: vec![ConnectedPeerInfo {
                client_id: 1,
                email: "engineer@inventia.cad".to_string(),
                active_tab_id: 1,
                active_tab_name: "Part Studio 1".to_string(),
                agent: true,
            }],
            your_client_id: 42,
            spectator_count_for_you: 3,
        };
        let ser_resp = bincode::serialize(&resp_peers).unwrap();
        let de_resp: ServerResponse = bincode::deserialize(&ser_resp).unwrap();
        match de_resp {
            ServerResponse::PeersListUpdated { peers, your_client_id: 42, spectator_count_for_you } => {
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0].email, "engineer@inventia.cad");
                assert_eq!(spectator_count_for_you, 3);
            }
            _ => panic!("Expected PeersListUpdated"),
        }

        let resp_frame = ServerResponse::SpectateFrame {
            source_client_id: 7,
            source_email: "collab@inventia.cad".to_string(),
            tab_id: 1,
            eye_mm: [1.0, 2.0, 3.0],
            target_mm: [0.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            ortho_scale: 1.0,
            is_ortho: true,
            cursor_world_mm: None,
        };
        let ser_frame = bincode::serialize(&resp_frame).unwrap();
        let de_frame: ServerResponse = bincode::deserialize(&ser_frame).unwrap();
        match de_frame {
            ServerResponse::SpectateFrame { source_client_id, source_email, is_ortho, .. } => {
                assert_eq!(source_client_id, 7);
                assert_eq!(source_email, "collab@inventia.cad");
                assert!(is_ortho);
            }
            _ => panic!("Expected SpectateFrame"),
        }
    }
}
