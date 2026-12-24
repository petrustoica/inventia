use inventia_protocol::cloud::*;

use super::*;
use crate::{DocRecord, Vault, VaultError};

fn v() -> Vault {
    Vault::open_in_memory().unwrap()
}

fn s1() -> DocumentState {
    state(vec![tab(1, "Part Studio 1", vec![fillet(10, "Fillet 1", 2.5), chamfer(11, "Chamfer 1", 1.0)])])
}

fn commit(v: &Vault, branch: &str, st: &DocumentState, msg: &str) -> crate::CommitInfo {
    let head = v.branch_head("d", branch).unwrap();
    v.commit_state("d", branch, head.as_deref(), st, meta("u1", msg), false).unwrap()
}

fn with_radius(r: f64) -> DocumentState {
    state(vec![tab(1, "Part Studio 1", vec![fillet(10, "Fillet 1", r), chamfer(11, "Chamfer 1", 1.0)])])
}

fn branch_from(v: &Vault, name: &str, at: &str) {
    v.apply_ref_ops("d", &[RefOp::SetBranch { name: name.into(), expected: None, new: at.into() }])
        .unwrap()
        .unwrap();
}

fn doc(id: &str, owner: DocOwner) -> DocRecord {
    DocRecord {
        doc_id: id.into(),
        name: format!("Doc {id}"),
        description: String::new(),
        owner,
        remote_id: LOCAL_REMOTE_ID.into(),
        created_at_ms: 1,
        modified_at_ms: 1,
        modified_by: String::new(),
        is_public: false,
        is_library: false,
        trashed: false,
        default_branch: "main".into(),
        available_offline: false,
    }
}

// ---- objects ---------------------------------------------------------------------------------

#[test]
fn object_roundtrip_and_hash_stability() {
    let v = v();
    let mut a = s1();
    a.tabs.push(tab(2, "Assembly 1", vec![]));
    a.tabs[0].part_colors = vec![(2, [1.0, 0.0, 0.0, 1.0]), (1, [0.1, 0.2, 0.3, 1.0])];
    a.tabs[0].part_materials = vec![(1, inventia_protocol::PartMaterial::steel()), (3, inventia_protocol::PartMaterial::aluminum_6061())];
    let mut b = a.clone();
    b.tabs.reverse();
    b.tabs[1].part_colors.reverse();
    b.tabs[1].part_materials.reverse();
    let ha = v.write_state(&a).unwrap();
    let hb = v.write_state(&b).unwrap();
    assert_eq!(ha, hb, "map order must not influence the tree hash");
    let back = v.read_tree(&ha).unwrap();
    assert_eq!(canon_json(&back), canon_json(&a));
    // Re-writing the read state is stable (float round-trip exact).
    assert_eq!(v.write_state(&back).unwrap(), ha);
    // Objects are typed and verifiable.
    let (kind, bytes) = v.get_object(&ha).unwrap().unwrap();
    assert_eq!(kind, ObjectKind::Tree);
    assert_eq!(crate::hash_bytes(&bytes), ha);
    assert!(v.read_tree("0".repeat(64).as_str()).is_err());
}

#[test]
fn non_finite_numbers_are_rejected() {
    let v = v();
    let bad = with_radius(f64::NAN);
    assert!(matches!(v.write_state(&bad), Err(VaultError::Invalid(_))));
}

#[test]
fn put_object_validates_kind() {
    let v = v();
    let f = serde_json::to_vec(&fillet(1, "F", 1.0)).unwrap();
    let h = v.put_object(ObjectKind::Feature, &f).unwrap();
    assert!(v.has_object(&h).unwrap());
    assert!(matches!(v.put_object(ObjectKind::Commit, &f), Err(VaultError::Invalid(_))));
    assert!(matches!(v.put_object(ObjectKind::Tree, b"not json"), Err(VaultError::Invalid(_))));
    assert_eq!(v.missing_objects(&[h.clone(), "ab".repeat(32)]).unwrap(), vec!["ab".repeat(32)]);
}

// ---- commits ---------------------------------------------------------------------------------

#[test]
fn commit_cas_noop_and_amend() {
    let v = v();
    let c1 = v.commit_state("d", "main", None, &s1(), meta("u1", "Initial"), false).unwrap();
    assert!(c1.commit.parents.is_empty());
    assert_eq!(v.branch_head("d", "main").unwrap(), Some(c1.hash.clone()));

    // Creating again with expected None -> conflict.
    let e = v.commit_state("d", "main", None, &with_radius(3.0), meta("u1", "x"), false).unwrap_err();
    assert!(matches!(e, VaultError::Conflict { expected: None, actual: Some(ref a) } if *a == c1.hash));
    // Wrong expected head -> conflict.
    let wrong = "ff".repeat(32);
    assert!(matches!(
        v.commit_state("d", "main", Some(&wrong), &with_radius(3.0), meta("u1", "x"), false),
        Err(VaultError::Conflict { .. })
    ));

    // No-op: same state returns the head unchanged.
    let same = v.commit_state("d", "main", Some(&c1.hash), &s1(), meta("u1", "noop"), false).unwrap();
    assert_eq!(same.hash, c1.hash);

    // Edit + amend coalescing.
    let c2 = v.commit_state("d", "main", Some(&c1.hash), &with_radius(3.0), meta("u1", "Drag"), true).unwrap();
    assert_eq!(c2.commit.parents, vec![c1.hash.clone()]);
    let c3 = v.commit_state("d", "main", Some(&c2.hash), &with_radius(4.0), meta("u1", "Drag"), true).unwrap();
    assert_eq!(c3.commit.parents, vec![c1.hash.clone()], "amended commit keeps the head's parents");
    assert!(c3.seq > c2.seq);
    // Different author -> no amend.
    let c4 = v.commit_state("d", "main", Some(&c3.hash), &with_radius(5.0), meta("u2", "Drag"), true).unwrap();
    assert_eq!(c4.commit.parents, vec![c3.hash.clone()]);
    // amend=false -> no amend.
    let c5 = v.commit_state("d", "main", Some(&c4.hash), &with_radius(6.0), meta("u2", "Drag"), false).unwrap();
    assert_eq!(c5.commit.parents, vec![c4.hash.clone()]);

    assert_eq!(canon_json(&v.state_at(&c5.hash).unwrap()), canon_json(&with_radius(6.0)));
    assert_eq!(v.read_commit(&c5.hash).unwrap(), c5);
    assert_eq!(v.commit_by_seq(c5.seq).unwrap().unwrap().hash, c5.hash);
    assert!(v.commit_by_seq(999_999).unwrap().is_none());
    let log = v.log(&c5.hash, None, 100).unwrap();
    assert_eq!(log.iter().map(|c| c.hash.clone()).collect::<Vec<_>>(), vec![c5.hash, c4.hash, c3.hash, c1.hash]);
}

#[test]
fn commit_touches_document_and_rejects_unknown_merge_parent() {
    let v = v();
    v.create_document(&doc("d", DocOwner::User { user_id: "u1".into(), email: "u1@x".into() })).unwrap();
    let c = commit(&v, "main", &s1(), "Initial");
    let rec = v.get_document("d").unwrap().unwrap();
    assert!(rec.modified_at_ms > 1);
    assert_eq!(rec.modified_by, "u1@example.com");
    let mut m = meta("u1", "Merge");
    m.extra_parents = vec!["12".repeat(32)];
    assert!(matches!(
        v.commit_state("d", "main", Some(&c.hash), &with_radius(9.0), m, false),
        Err(VaultError::MissingObject(_))
    ));
}

#[test]
fn log_ordering_pagination_and_merges() {
    let v = v();
    let mut hashes = vec![];
    for i in 0..6 {
        hashes.push(commit(&v, "main", &with_radius(i as f64 + 1.0), &format!("edit {i}")).hash);
    }
    let page1 = v.log(&hashes[5], None, 2).unwrap();
    assert_eq!(page1.iter().map(|c| &c.hash).collect::<Vec<_>>(), vec![&hashes[5], &hashes[4]]);
    let page2 = v.log(&hashes[5], Some(page1[1].seq), 2).unwrap();
    assert_eq!(page2.iter().map(|c| &c.hash).collect::<Vec<_>>(), vec![&hashes[3], &hashes[2]]);
    let rest = v.log(&hashes[5], Some(page2[1].seq), 10).unwrap();
    assert_eq!(rest.len(), 2);
    assert!(v.log(&hashes[5], None, 0).unwrap().is_empty());

    // Merge includes both parents' history.
    branch_from(&v, "feat", &hashes[2]);
    let f1 = commit(&v, "feat", &with_radius(42.0), "feature work");
    let mut m = meta("u1", "Merge feat");
    m.kind = CommitKind::Merge;
    m.extra_parents = vec![f1.hash.clone()];
    let merged = v.commit_state("d", "main", Some(&hashes[5]), &with_radius(43.0), m, false).unwrap();
    assert_eq!(merged.commit.parents, vec![hashes[5].clone(), f1.hash.clone()]);
    let all = v.log(&merged.hash, None, 100).unwrap();
    assert_eq!(all.len(), 8);
    assert!(all.iter().any(|c| c.hash == f1.hash));
    // Newest first.
    assert!(all.windows(2).all(|w| (w[0].commit.timestamp_ms, w[0].seq) >= (w[1].commit.timestamp_ms, w[1].seq)));
}

#[test]
fn merge_base_and_ancestry() {
    let v = v();
    let a = commit(&v, "main", &with_radius(1.0), "a").hash;
    let b = commit(&v, "main", &with_radius(2.0), "b").hash;
    branch_from(&v, "feat", &b);
    let c = commit(&v, "feat", &with_radius(3.0), "c").hash;
    let d = commit(&v, "main", &with_radius(4.0), "d").hash;
    assert_eq!(v.merge_base(&d, &c).unwrap(), Some(b.clone()));
    assert_eq!(v.merge_base(&c, &d).unwrap(), Some(b.clone()));
    assert_eq!(v.merge_base(&d, &b).unwrap(), Some(b.clone()), "ancestor is its own base");
    assert_eq!(v.merge_base(&d, &d).unwrap(), Some(d.clone()));
    assert!(v.is_ancestor(&a, &d).unwrap());
    assert!(v.is_ancestor(&d, &d).unwrap());
    assert!(!v.is_ancestor(&c, &d).unwrap());

    // Merge feat into main, keep working on both.
    let mut m = meta("u1", "merge");
    m.kind = CommitKind::Merge;
    m.extra_parents = vec![c.clone()];
    let mc = v.commit_state("d", "main", Some(&d), &with_radius(5.0), m, false).unwrap().hash;
    let e = commit(&v, "main", &with_radius(6.0), "e").hash;
    let f = commit(&v, "feat", &with_radius(7.0), "f").hash;
    assert_eq!(v.merge_base(&e, &f).unwrap(), Some(c.clone()));
    assert!(v.is_ancestor(&c, &e).unwrap());
    assert!(v.is_ancestor(&mc, &e).unwrap());

    // Criss-cross: merge main into feat and feat into main crosswise.
    let mut m1 = meta("u1", "x1");
    m1.kind = CommitKind::Merge;
    m1.extra_parents = vec![f.clone()];
    let x1 = v.commit_state("d", "main", Some(&e), &with_radius(8.0), m1, false).unwrap().hash;
    let mut m2 = meta("u1", "y1");
    m2.kind = CommitKind::Merge;
    m2.extra_parents = vec![e.clone()];
    let y1 = v.commit_state("d", "feat", Some(&f), &with_radius(9.0), m2, false).unwrap().hash;
    let base = v.merge_base(&x1, &y1).unwrap().unwrap();
    assert!(base == e || base == f, "criss-cross base must be one of the best common ancestors");

    // Unrelated histories.
    let other = v.commit_state("d", "orphan", None, &with_radius(10.0), meta("u1", "o"), false).unwrap().hash;
    assert_eq!(v.merge_base(&other, &x1).unwrap(), None);
    assert!(v.merge_base(&"ee".repeat(32), &x1).is_err());
}

#[test]
fn long_history_walks_are_iterative() {
    let v = v();
    let mut head = None::<String>;
    let mut first = String::new();
    for i in 0..3000 {
        let c = v
            .commit_state("d", "main", head.as_deref(), &with_radius(i as f64 + 0.5), meta("u1", &format!("{i}")), false)
            .unwrap();
        if i == 0 {
            first = c.hash.clone();
        }
        head = Some(c.hash);
    }
    let head = head.unwrap();
    assert!(v.is_ancestor(&first, &head).unwrap());
    assert_eq!(v.merge_base(&first, &head).unwrap(), Some(first.clone()));
    assert_eq!(v.log(&head, None, 5000).unwrap().len(), 3000);
    assert!(v.missing_closure(&head).unwrap().is_empty());
}

// ---- sync between two vaults -----------------------------------------------------------------

/// Pull `head` from `hub` into `node` like the sync protocol does.
fn pull(hub: &Vault, node: &Vault, head: &str, have: &[String]) -> usize {
    let (commits, more) = hub.commits_between(&[head.to_string()], have, 10_000).unwrap();
    assert!(!more);
    let fetched = commits.len();
    node.put_wire_objects(&commits).unwrap();
    for _ in 0..10 {
        let missing = node.missing_closure(head).unwrap();
        if missing.is_empty() {
            return fetched;
        }
        let objs = hub.export_objects(&missing).unwrap();
        assert!(!objs.is_empty());
        node.put_wire_objects(&objs).unwrap();
    }
    panic!("closure never completed");
}

#[test]
fn sync_between_vaults() {
    let hub = v();
    let node = v();
    let c1 = commit(&hub, "main", &s1(), "Initial");
    let c2 = commit(&hub, "main", &with_radius(3.0), "r3");
    let mut st = with_radius(3.0);
    st.tabs.push(tab(2, "Part Studio 2", vec![chamfer(20, "Chamfer 2", 0.5)]));
    let c3 = commit(&hub, "main", &st, "tab2");

    // Truncation flag.
    let (page, more) = hub.commits_between(std::slice::from_ref(&c3.hash), &[], 2).unwrap();
    assert_eq!(page.len(), 2);
    assert!(more);
    assert_eq!(page[0].hash, c3.hash);

    assert_eq!(pull(&hub, &node, &c3.hash, &[]), 3);
    assert_eq!(canon_json(&node.state_at(&c3.hash).unwrap()), canon_json(&st));
    assert_eq!(node.log(&c3.hash, None, 10).unwrap().len(), 3);
    assert!(node.has_object(&c1.hash).unwrap());

    // Push from node: new commit, hub checks closure, applies ref op.
    node.apply_ref_ops("d", &[RefOp::SetBranch { name: "main".into(), expected: None, new: c3.hash.clone() }])
        .unwrap()
        .unwrap();
    let c4 = commit(&node, "main", &with_radius(9.0), "offline edit");
    let (new_commits, more) = node.commits_between(std::slice::from_ref(&c4.hash), std::slice::from_ref(&c3.hash), 100).unwrap();
    assert!(!more);
    assert_eq!(new_commits.len(), 1);
    // Ref update before objects -> MissingObject.
    let op = RefOp::SetBranch { name: "main".into(), expected: Some(c3.hash.clone()), new: c4.hash.clone() };
    hub.put_wire_objects(&new_commits).unwrap();
    assert!(matches!(hub.apply_ref_ops("d", std::slice::from_ref(&op)), Err(VaultError::MissingObject(_))));
    let missing = hub.missing_closure(&c4.hash).unwrap();
    assert!(!missing.is_empty());
    let objs = node.export_objects(&missing).unwrap();
    hub.put_wire_objects(&objs).unwrap();
    // Content of c4 includes only the changed objects plus tree/tab.
    let content = node.commit_content_hashes(&c4.hash).unwrap();
    assert!(content.len() >= 3);
    for _ in 0..5 {
        let m = hub.missing_closure(&c4.hash).unwrap();
        if m.is_empty() {
            break;
        }
        hub.put_wire_objects(&node.export_objects(&m).unwrap()).unwrap();
    }
    assert!(hub.missing_closure(&c4.hash).unwrap().is_empty());
    assert_eq!(hub.apply_ref_ops("d", &[op]).unwrap(), Ok(()));
    assert_eq!(hub.branch_head("d", "main").unwrap(), Some(c4.hash.clone()));
    let _ = c2;
}

#[test]
fn tampered_objects_are_rejected_atomically() {
    let hub = v();
    let node = v();
    let c1 = commit(&hub, "main", &s1(), "Initial");
    let mut objs = hub.export_objects(&hub.commit_content_hashes(&c1.hash).unwrap()).unwrap();
    let good_hash = objs[0].hash.clone();
    let last = objs.len() - 1;
    objs[last].bytes.push(b' ');
    assert!(matches!(node.put_wire_objects(&objs), Err(VaultError::HashMismatch { .. })));
    assert!(!node.has_object(&good_hash).unwrap(), "all-or-nothing");
    // Correct hash but wrong declared kind.
    let mut wrong_kind = hub.export_objects(std::slice::from_ref(&c1.hash)).unwrap();
    wrong_kind[0].kind = ObjectKind::Feature;
    assert!(matches!(node.put_wire_objects(&wrong_kind), Err(VaultError::Invalid(_))));
    // Garbage with a matching hash.
    let garbage = b"\xff\x00garbage".to_vec();
    let w = WireObject { hash: crate::hash_bytes(&garbage), kind: ObjectKind::Tab, bytes: garbage };
    assert!(matches!(node.put_wire_objects(&[w]), Err(VaultError::Invalid(_))));
}

#[test]
fn missing_closure_reports_unknown_parents() {
    let v = v();
    let tree = v.write_state(&s1()).unwrap();
    let ghost = "ab".repeat(32);
    let c = CommitObject {
        parents: vec![ghost.clone()],
        tree,
        author_id: "u".into(),
        author_email: "u@x".into(),
        timestamp_ms: 5,
        message: "m".into(),
        kind: CommitKind::Edit,
        active_tab_id: 1,
    };
    let bytes = serde_json::to_vec(&c).unwrap();
    let h = v.put_object(ObjectKind::Commit, &bytes).unwrap();
    assert_eq!(v.missing_closure(&h).unwrap(), vec![ghost.clone()]);
    assert_eq!(v.missing_closure(&ghost).unwrap(), vec![ghost.clone()]);
    // Log tolerates the unknown parent.
    assert_eq!(v.log(&h, None, 10).unwrap().len(), 1);
}

// ---- refs ------------------------------------------------------------------------------------

#[test]
fn ref_ops_cas() {
    let v = v();
    let c1 = commit(&v, "main", &s1(), "1").hash;
    let c2 = commit(&v, "main", &with_radius(7.0), "2").hash;
    let ok = v.apply_ref_ops("d", &[RefOp::SetBranch { name: "dev".into(), expected: None, new: c1.clone() }]).unwrap();
    assert_eq!(ok, Ok(()));
    // Second create fails and returns current refs.
    let cur = v
        .apply_ref_ops("d", &[RefOp::SetBranch { name: "dev".into(), expected: None, new: c2.clone() }])
        .unwrap()
        .unwrap_err();
    assert!(cur.branches.contains(&("dev".to_string(), c1.clone())));
    // Atomicity: valid op followed by failing op -> nothing applied.
    let r = v
        .apply_ref_ops(
            "d",
            &[
                RefOp::SetBranch { name: "dev".into(), expected: Some(c1.clone()), new: c2.clone() },
                RefOp::DeleteBranch { name: "main".into(), expected: c1.clone() },
            ],
        )
        .unwrap();
    assert!(r.is_err());
    assert_eq!(v.branch_head("d", "dev").unwrap(), Some(c1.clone()));
    // Versions.
    let ver = VersionRef {
        name: "V1".into(),
        description: "first".into(),
        commit: c1.clone(),
        created_by: "u1".into(),
        created_at_ms: 10,
        branch: "main".into(),
    };
    assert_eq!(v.apply_ref_ops("d", &[RefOp::CreateVersion { version: ver.clone() }]).unwrap(), Ok(()));
    assert_eq!(v.apply_ref_ops("d", &[RefOp::CreateVersion { version: ver.clone() }]).unwrap(), Ok(()), "idempotent");
    let clash = VersionRef { commit: c2.clone(), ..ver.clone() };
    assert!(v.apply_ref_ops("d", &[RefOp::CreateVersion { version: clash }]).unwrap().is_err());
    // Delete branch with correct expectation.
    assert_eq!(v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "dev".into(), expected: c1.clone() }]).unwrap(), Ok(()));
    let refs = v.refs("d").unwrap();
    assert_eq!(refs.branches, vec![("main".to_string(), c2.clone())]);
    assert_eq!(refs.versions, vec![ver]);
    // Unknown target commit.
    let ghost = "cd".repeat(32);
    assert!(matches!(
        v.apply_ref_ops("d", &[RefOp::SetBranch { name: "x".into(), expected: None, new: ghost }]),
        Err(VaultError::MissingObject(_))
    ));
    // Remote-tracking refs.
    assert!(v.remote_refs("d").unwrap().is_none());
    v.set_remote_refs(&refs).unwrap();
    assert_eq!(v.remote_refs("d").unwrap(), Some(refs));
}

// ---- gc --------------------------------------------------------------------------------------

#[test]
fn gc_removes_unreachable_only() {
    let v = v();
    let c1 = commit(&v, "main", &s1(), "1").hash;
    branch_from(&v, "tmp", &c1);
    let mut st = s1();
    st.tabs.push(tab(5, "Scratch", vec![fillet(50, "Scratch fillet", 9.0)]));
    let t1 = commit(&v, "tmp", &st, "scratch").hash;
    let pinned = commit(&v, "pinned", &with_radius(77.0), "remote only").hash;
    v.set_remote_refs(&RefsSnapshot { doc_id: "r".into(), branches: vec![("main".into(), pinned.clone())], versions: vec![] })
        .unwrap();
    v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "pinned".into(), expected: pinned.clone() }])
        .unwrap()
        .unwrap();
    // Grace period protects fresh objects.
    v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "tmp".into(), expected: t1.clone() }]).unwrap().unwrap();
    assert_eq!(v.gc().unwrap(), 0);
    let removed = v.inner.gc_with_grace(0).unwrap();
    // commit + tree + new tab + feature.
    assert_eq!(removed, 4);
    assert!(!v.has_object(&t1).unwrap());
    assert!(v.state_at(&c1).is_ok());
    assert!(v.state_at(&pinned).is_ok(), "remote-tracking refs are roots");
    assert!(v.missing_closure(&c1).unwrap().is_empty());
    assert_eq!(v.inner.gc_with_grace(0).unwrap(), 0);
}

/// Content-addressed objects are shared. An old object that became unreachable and is
/// needed again (re-delivered, or found present before the ref that uses it is set in a later
/// transaction) must survive a GC pass in between, or the new ref points at a missing object.
#[test]
fn gc_keeps_reused_objects_while_their_ref_is_being_set() {
    let v = v();
    let c1 = commit(&v, "main", &s1(), "1").hash;
    let mut closure = v.commit_content_hashes(&c1).unwrap();
    closure.push(c1.clone());
    v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "main".into(), expected: c1.clone() }]).unwrap().unwrap();

    // Found present by a transfer (nothing to fetch), then GC, then the ref update.
    v.inner.age_objects_for_test(2 * crate::store::GC_GRACE_MS);
    assert!(v.missing_objects(&closure).unwrap().is_empty());
    assert_eq!(v.gc().unwrap(), 0, "reused objects are protected by the grace period");
    branch_from(&v, "main", &c1);
    assert!(v.state_at(&c1).is_ok());

    // Re-delivered over the wire, then GC, then the ref update.
    v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "main".into(), expected: c1.clone() }]).unwrap().unwrap();
    let wire = v.export_objects(&closure).unwrap();
    v.inner.age_objects_for_test(2 * crate::store::GC_GRACE_MS);
    v.put_wire_objects(&wire).unwrap();
    assert_eq!(v.gc().unwrap(), 0);
    branch_from(&v, "main", &c1);
    assert!(v.state_at(&c1).is_ok());

    // Rewritten by a local commit of the same content on another document.
    v.apply_ref_ops("d", &[RefOp::DeleteBranch { name: "main".into(), expected: c1.clone() }]).unwrap().unwrap();
    v.inner.age_objects_for_test(2 * crate::store::GC_GRACE_MS);
    let tree = v.write_state(&s1()).unwrap();
    assert_eq!(v.gc().unwrap(), 1, "only the unreachable old commit object goes");
    assert!(v.read_tree(&tree).is_ok());

    // Untouched unreachable objects past the grace period are still collected.
    v.inner.age_objects_for_test(2 * crate::store::GC_GRACE_MS);
    assert!(v.gc().unwrap() > 0);
}

// ---- users & sessions ------------------------------------------------------------------------

#[test]
fn users_and_sessions() {
    let v = v();
    let admin = v.create_user("  Admin@Example.com ", "Admin", "password123").unwrap();
    assert!(!admin.is_server_admin, "self-registration never makes a server admin");
    assert_eq!(admin.email, "admin@example.com");
    let bob = v.create_user("bob@example.com", "Bob", "password123").unwrap();
    assert!(!bob.is_server_admin);
    assert!(matches!(v.create_user("BOB@example.com", "B", "password123"), Err(VaultError::AlreadyExists(_))));
    assert!(matches!(v.create_user("nope", "B", "password123"), Err(VaultError::Invalid(_))));
    assert!(matches!(v.create_user("c@x.io", "C", "short"), Err(VaultError::Invalid(_))));
    assert_eq!(v.user_count().unwrap(), 2);

    assert_eq!(v.verify_password("ADMIN@example.com", "password123").unwrap(), Some(admin.clone()));
    assert_eq!(v.verify_password("admin@example.com", "wrong-password").unwrap(), None);
    assert_eq!(v.verify_password("ghost@example.com", "password123").unwrap(), None);

    let token = v.create_session(&bob.user_id, 30).unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(v.session_user(&token).unwrap(), Some(bob.clone()));
    assert_eq!(v.session_user("bogus").unwrap(), None);
    v.delete_session(&token).unwrap();
    assert_eq!(v.session_user(&token).unwrap(), None);
    let expired = v.create_session(&bob.user_id, 0).unwrap();
    assert_eq!(v.session_user(&expired).unwrap(), None);
    assert!(matches!(v.create_session("nobody", 1), Err(VaultError::NotFound(_))));

    assert_eq!(v.find_user_by_email(" Bob@Example.com").unwrap(), Some(bob.clone()));
    assert_eq!(v.get_user(&bob.user_id).unwrap(), Some(bob.clone()));
    assert_eq!(v.search_users("BO", 20).unwrap(), vec![bob.clone()]);
    assert_eq!(v.search_users("adm", 20).unwrap(), vec![admin]);
    assert!(v.search_users("%", 20).unwrap().is_empty(), "LIKE wildcards are escaped");
    assert!(v.search_users("", 20).unwrap().is_empty());
}

// ---- teams -----------------------------------------------------------------------------------

#[test]
fn teams_and_last_admin() {
    let v = v();
    let a = v.create_first_admin("a@x.io", "A", "password123").unwrap();
    let b = v.create_user("b@x.io", "B", "password123").unwrap();
    let c = v.create_user("c@x.io", "C", "password123").unwrap();
    let t = v.create_team(&b.user_id, "Design", "desc").unwrap();
    assert_eq!(t.my_role, Some(TeamRole::Admin));
    assert_eq!(t.members.len(), 1);
    v.set_team_member(&t.team_id, &c.user_id, TeamRole::Member).unwrap();
    assert_eq!(v.team_role(&t.team_id, &c.user_id).unwrap(), Some(TeamRole::Member));
    assert!(matches!(v.remove_team_member(&t.team_id, &b.user_id), Err(VaultError::Invalid(_))));
    assert!(matches!(v.set_team_member(&t.team_id, &b.user_id, TeamRole::Guest), Err(VaultError::Invalid(_))));
    v.set_team_member(&t.team_id, &c.user_id, TeamRole::Admin).unwrap();
    v.remove_team_member(&t.team_id, &b.user_id).unwrap();
    assert!(matches!(v.remove_team_member(&t.team_id, &b.user_id), Err(VaultError::NotFound(_))));
    v.update_team(&t.team_id, "Design 2", "d2").unwrap();
    let info = v.get_team(&t.team_id, &c.user_id).unwrap().unwrap();
    assert_eq!(info.name, "Design 2");
    assert_eq!(info.my_role, Some(TeamRole::Admin));
    assert_eq!(v.teams_for_user(&c.user_id).unwrap().len(), 1);
    assert!(v.teams_for_user(&b.user_id).unwrap().is_empty());
    assert_eq!(v.teams_for_user(&a.user_id).unwrap().len(), 1, "server admin sees all teams");
    assert_eq!(v.team_ids_for_user(&c.user_id).unwrap(), vec![t.team_id.clone()]);

    // Delete transfers team docs.
    v.create_document(&doc("td", DocOwner::Team { team_id: t.team_id.clone(), name: "x".into() })).unwrap();
    assert!(matches!(v.get_document("td").unwrap().unwrap().owner, DocOwner::Team { ref name, .. } if name == "Design 2"));
    v.delete_team(&t.team_id, &c.user_id).unwrap();
    assert_eq!(
        v.get_document("td").unwrap().unwrap().owner,
        DocOwner::User { user_id: c.user_id.clone(), email: "c@x.io".into() }
    );
    assert!(v.get_team(&t.team_id, &c.user_id).unwrap().is_none());
    assert!(matches!(v.delete_team(&t.team_id, &c.user_id), Err(VaultError::NotFound(_))));
}

// ---- documents, permissions, scopes ----------------------------------------------------------

fn filter(scope: DocScope) -> DocFilter {
    DocFilter { scope, search: String::new(), remote_id: None }
}

fn ids(list: &[(DocRecord, Permissions)]) -> Vec<String> {
    let mut v: Vec<String> = list.iter().map(|(d, _)| d.doc_id.clone()).collect();
    v.sort();
    v
}

#[test]
fn permissions_and_scopes() {
    let v = v();
    let admin = v.create_first_admin("root@x.io", "Root", "password123").unwrap();
    let owner = v.create_user("owner@x.io", "Owner", "password123").unwrap();
    let alice = v.create_user("alice@x.io", "Alice", "password123").unwrap();
    let bob = v.create_user("bob@x.io", "Bob", "password123").unwrap();
    let carol = v.create_user("carol@x.io", "Carol", "password123").unwrap();
    let team = v.create_team(&owner.user_id, "Team", "").unwrap();
    v.set_team_member(&team.team_id, &alice.user_id, TeamRole::Member).unwrap();
    v.set_team_member(&team.team_id, &bob.user_id, TeamRole::Guest).unwrap();
    let me = |u: &crate::UserInfo| DocOwner::User { user_id: u.user_id.clone(), email: u.email.clone() };

    v.create_document(&doc("d1", me(&owner))).unwrap();
    v.set_share("d1", &Principal::User { user_id: alice.user_id.clone(), email: alice.email.clone() }, ShareRole::Viewer.base_permissions(), &owner.user_id).unwrap();
    v.create_document(&doc("d2", DocOwner::Team { team_id: team.team_id.clone(), name: "Team".into() })).unwrap();
    let mut d3 = doc("d3", me(&owner));
    d3.name = "Bracket Library".into();
    d3.is_library = true;
    v.create_document(&d3).unwrap();
    v.update_document("d3", &DocumentPatch { is_public: Some(true), ..Default::default() }, &owner.user_id).unwrap();
    v.create_document(&doc("d4", me(&owner))).unwrap();
    v.update_document("d4", &DocumentPatch { trashed: Some(true), ..Default::default() }, &owner.user_id).unwrap();
    v.create_document(&doc("d5", me(&carol))).unwrap();
    v.set_share("d5", &Principal::Team { team_id: team.team_id.clone(), name: "Team".into() }, ShareRole::Commenter.base_permissions(), &carol.user_id).unwrap();
    assert!(matches!(v.create_document(&doc("d5", me(&carol))), Err(VaultError::AlreadyExists(_))));

    let p = |d: &str, u: &crate::UserInfo| v.effective_permissions(d, Some(&u.user_id)).unwrap();
    assert_eq!(p("d1", &owner), Permissions::ALL);
    assert_eq!(p("d1", &alice), Permissions::VIEW);
    assert_eq!(p("d1", &bob), Permissions::NONE);
    assert_eq!(p("d1", &admin), Permissions::ALL);
    assert_eq!(v.effective_permissions("d1", None).unwrap(), Permissions::NONE);
    assert_eq!(p("d2", &owner), Permissions::ALL, "team admin");
    assert_eq!(p("d2", &alice), ShareRole::Editor.base_permissions(), "team member");
    assert_eq!(p("d2", &bob), Permissions::VIEW, "team guest");
    assert_eq!(p("d2", &carol), Permissions::NONE);
    assert!(p("d3", &carol).contains(Permissions::VIEW | Permissions::LINK), "public");
    assert!(!p("d3", &carol).can_edit());
    assert_eq!(p("d5", &alice), ShareRole::Commenter.base_permissions(), "team share");
    assert_eq!(p("nope", &alice), Permissions::NONE);
    assert!(v.get_document("d3").unwrap().unwrap().is_public);
    assert!(v.shares("d3").unwrap().iter().any(|s| s.principal == Principal::Public));

    let l = |u: &crate::UserInfo, s: DocScope| ids(&v.list_documents_for(&u.user_id, &filter(s)).unwrap());
    assert_eq!(l(&owner, DocScope::Mine), vec!["d1", "d3"]);
    assert_eq!(l(&owner, DocScope::Trash), vec!["d4"]);
    assert_eq!(l(&alice, DocScope::Trash), Vec::<String>::new());
    assert_eq!(l(&alice, DocScope::SharedWithMe), vec!["d1", "d5"]);
    assert_eq!(l(&alice, DocScope::Team(team.team_id.clone())), vec!["d2", "d5"]);
    assert_eq!(l(&carol, DocScope::Team(team.team_id.clone())), vec!["d5"], "only what carol can view");
    assert_eq!(l(&carol, DocScope::Public), vec!["d3"]);
    assert_eq!(l(&carol, DocScope::Libraries), vec!["d3"]);
    assert_eq!(l(&bob, DocScope::All), vec!["d2", "d3", "d5"]);
    assert_eq!(l(&admin, DocScope::All), vec!["d1", "d2", "d3", "d5"]);
    let found = v
        .list_documents_for(&carol.user_id, &DocFilter { scope: DocScope::All, search: "bracket".into(), remote_id: None })
        .unwrap();
    assert_eq!(ids(&found), vec!["d3"]);

    // Recents: newest first, invisible docs filtered.
    v.touch_recent(&alice.user_id, "d1").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    v.touch_recent(&alice.user_id, "d2").unwrap();
    v.touch_recent(&alice.user_id, "d4").unwrap();
    let rec = v.list_documents_for(&alice.user_id, &filter(DocScope::Recent)).unwrap();
    assert_eq!(rec.iter().map(|(d, _)| d.doc_id.as_str()).collect::<Vec<_>>(), vec!["d2", "d1"]);
    assert!(v.touch_recent(&alice.user_id, "missing").is_err());

    // Removing shares / public.
    v.set_share("d1", &Principal::User { user_id: alice.user_id.clone(), email: String::new() }, Permissions::NONE, &owner.user_id).unwrap();
    assert_eq!(p("d1", &alice), Permissions::NONE);
    v.set_share("d3", &Principal::Public, Permissions::NONE, &owner.user_id).unwrap();
    assert!(!v.get_document("d3").unwrap().unwrap().is_public);
    assert_eq!(p("d3", &carol), Permissions::NONE);
    assert!(matches!(v.set_share("zz", &Principal::Public, Permissions::VIEW, "x"), Err(VaultError::NotFound(_))));

    // Patches, deletion.
    let r = v.update_document("d1", &DocumentPatch { name: Some("Renamed".into()), ..Default::default() }, "owner@x.io").unwrap();
    assert_eq!(r.name, "Renamed");
    assert_eq!(r.modified_by, "owner@x.io");
    assert!(matches!(v.update_document("zz", &DocumentPatch::default(), "x"), Err(VaultError::NotFound(_))));
    v.delete_document("d1").unwrap();
    assert!(v.get_document("d1").unwrap().is_none());
    assert_eq!(v.list_documents().unwrap().len(), 4);
}

#[test]
fn kv_and_file_backed_vault() {
    let dir = std::env::temp_dir().join(format!("inventia-vault-test-{}", crate::random_id()));
    let path = dir.join("sub").join("vault.sqlite");
    {
        let v = Vault::open(&path).unwrap();
        v.kv_set("node_id", Some("abc")).unwrap();
        commit(&v, "main", &s1(), "1");
    }
    let v = Vault::open(&path).unwrap();
    assert_eq!(v.kv_get("node_id").unwrap(), Some("abc".into()));
    v.kv_set("node_id", None).unwrap();
    assert_eq!(v.kv_get("node_id").unwrap(), None);
    assert!(v.branch_head("d", "main").unwrap().is_some());
    drop(v);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn library_view_copy_link_share_grants_import_but_no_edit() {
    let v = v();
    let _admin = v.create_user("root@x.io", "Root", "password123").unwrap();
    let owner = v.create_user("owner@x.io", "Owner", "password123").unwrap();
    let dave = v.create_user("dave@x.io", "Dave", "password123").unwrap();
    let mut lib = doc("lib", DocOwner::User { user_id: owner.user_id.clone(), email: owner.email.clone() });
    lib.is_library = true;
    v.create_document(&lib).unwrap();
    let import_only = Permissions::VIEW | Permissions::COPY | Permissions::LINK;
    v.set_share("lib", &Principal::User { user_id: dave.user_id.clone(), email: dave.email.clone() }, import_only, &owner.user_id)
        .unwrap();

    let p = v.effective_permissions("lib", Some(&dave.user_id)).unwrap();
    assert_eq!(p, import_only);
    assert!(p.contains(Permissions::COPY), "may copy the document");
    assert!(p.contains(Permissions::LINK), "may insert / derive its parts and assemblies");
    assert!(!p.can_edit());
    assert!(!p.contains(Permissions::SHARE) && !p.contains(Permissions::MANAGE));
    let libs = v.list_documents_for(&dave.user_id, &filter(DocScope::Libraries)).unwrap();
    assert_eq!(ids(&libs), vec!["lib"], "offered by the insert picker");
    assert_eq!(libs[0].1, import_only);
}

#[test]
fn team_library_members_view_and_import_only_admins_edit() {
    let v = v();
    let _root = v.create_user("root@x.io", "Root", "password123").unwrap();
    let boss = v.create_user("boss@x.io", "Boss", "password123").unwrap();
    let mia = v.create_user("mia@x.io", "Mia", "password123").unwrap();
    let gus = v.create_user("gus@x.io", "Gus", "password123").unwrap();
    let team = v.create_team(&boss.user_id, "Parts", "").unwrap();
    v.set_team_member(&team.team_id, &mia.user_id, TeamRole::Member).unwrap();
    v.set_team_member(&team.team_id, &gus.user_id, TeamRole::Guest).unwrap();
    let owner = || DocOwner::Team { team_id: team.team_id.clone(), name: "Parts".into() };
    let mut lib = doc("lib", owner());
    lib.is_library = true;
    v.create_document(&lib).unwrap();
    v.create_document(&doc("plain", owner())).unwrap();
    let p = |d: &str, u: &crate::UserInfo| v.effective_permissions(d, Some(&u.user_id)).unwrap();

    let view_import = Permissions::VIEW | Permissions::COPY | Permissions::LINK | Permissions::EXPORT;
    assert_eq!(p("lib", &mia), view_import, "library member: view, copy, import, export");
    assert!(!p("lib", &mia).can_edit());
    assert_eq!(p("lib", &boss), Permissions::ALL, "library admin keeps everything");
    assert_eq!(p("lib", &gus), Permissions::VIEW, "guest unchanged");
    assert_eq!(p("plain", &mia), ShareRole::Editor.base_permissions(), "non-library team docs unchanged");
    assert_eq!(p("plain", &boss), Permissions::ALL);
    let libs = v.list_documents_for(&mia.user_id, &filter(DocScope::Libraries)).unwrap();
    assert_eq!(ids(&libs), vec!["lib"]);
    assert_eq!(libs[0].1, view_import);

    // Turning the library flag off restores the member's edit role.
    v.update_document("lib", &DocumentPatch { is_library: Some(false), ..Default::default() }, "boss@x.io").unwrap();
    assert_eq!(p("lib", &mia), ShareRole::Editor.base_permissions());
}

#[test]
fn anonymous_permissions_come_only_from_the_capped_public_entry() {
    let v = v();
    let owner = v.create_user("owner@x.io", "Owner", "password123").unwrap();
    let me = || DocOwner::User { user_id: owner.user_id.clone(), email: owner.email.clone() };
    for id in ["open", "viewonly", "private", "shared", "trashed"] {
        v.create_document(&doc(id, me())).unwrap();
    }
    v.set_share("open", &Principal::Public, Permissions::ALL, &owner.user_id).unwrap();
    v.set_share("viewonly", &Principal::Public, Permissions::VIEW, &owner.user_id).unwrap();
    v.set_share("shared", &Principal::User { user_id: owner.user_id.clone(), email: String::new() }, Permissions::ALL, &owner.user_id)
        .unwrap();
    v.set_share("trashed", &Principal::Public, Permissions::VIEW, &owner.user_id).unwrap();
    v.update_document("trashed", &DocumentPatch { trashed: Some(true), ..Default::default() }, "owner@x.io").unwrap();

    let a = |d: &str| v.anonymous_permissions(d).unwrap();
    assert_eq!(a("open"), ANONYMOUS_PERMISSION_CAP, "public ALL is capped to view + import");
    assert!(!a("open").can_edit() && !a("open").contains(Permissions::COMMENT));
    assert_eq!(a("viewonly"), Permissions::VIEW, "nothing beyond what the public entry grants");
    assert_eq!(a("private"), Permissions::NONE);
    assert_eq!(a("shared"), Permissions::NONE, "user shares never reach anonymous sessions");
    assert_eq!(a("trashed"), Permissions::NONE);
    assert_eq!(a("missing"), Permissions::NONE);
    // A public entry without VIEW grants nothing.
    v.set_share("viewonly", &Principal::Public, Permissions::COPY, &owner.user_id).unwrap();
    assert_eq!(a("viewonly"), Permissions::NONE);
    // The owner's own rights are unaffected.
    assert_eq!(v.effective_permissions("open", Some(&owner.user_id)).unwrap(), Permissions::ALL);
}

/// The first server admin is made by `create_first_admin` only (temporary password); the
/// "no admin yet" check runs in the insert's transaction, so concurrent calls make exactly one.
#[test]
fn first_admin_is_created_once() {
    let dir = std::env::temp_dir().join(format!("inventia-vault-first-admin-{}", crate::random_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.sqlite3");
    let v = crate::Vault::open(&path).unwrap();
    assert_eq!(v.server_admin_count().unwrap(), 0);
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let path = path.clone();
            std::thread::spawn(move || {
                let v = crate::Vault::open(&path).unwrap();
                v.create_first_admin(&format!("root{i}@x.io"), "Root", "temporary-1")
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let made: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(made.len(), 1, "{results:?}");
    assert!(made[0].is_server_admin && made[0].must_change_password);
    assert!(results.iter().filter(|r| r.is_err()).all(|r| matches!(r, Err(VaultError::AlreadyExists(_)))));
    assert_eq!(v.server_admin_count().unwrap(), 1);
    assert!(matches!(v.create_first_admin("late@x.io", "Late", "temporary-1"), Err(VaultError::AlreadyExists(_))));
    let _ = std::fs::remove_dir_all(&dir);
}
/// The admin tools list every account (flags, live sessions, never a hash) and every
/// team; notices queued by another process are read in order above a given id.
#[test]
fn admin_listings_and_hub_notices() {
    let v = v();
    let root = v.create_first_admin("root@x.io", "Root", "temporary-1").unwrap();
    let bob = v.create_user("bob@x.io", "Bob", "password123").unwrap();
    v.create_session(&bob.user_id, 30).unwrap();
    v.create_session(&bob.user_id, 30).unwrap();
    v.set_user_disabled(&root.user_id, false).unwrap();
    let carol = v.create_user("carol@x.io", "Carol", "password123").unwrap();
    v.set_user_disabled(&carol.user_id, true).unwrap();
    let accounts = v.list_accounts().unwrap();
    let emails: Vec<_> = accounts.iter().map(|a| a.user.email.as_str()).collect();
    assert_eq!(emails, ["bob@x.io", "carol@x.io", "root@x.io"]);
    assert_eq!(accounts[0].live_sessions, 2);
    assert!(accounts[1].disabled && !accounts[0].disabled);
    assert!(accounts[2].user.is_server_admin && accounts[2].user.must_change_password);
    assert!(accounts.iter().all(|a| a.created_at_ms > 0));

    let t = v.create_team(&bob.user_id, "Zeta", "").unwrap();
    v.create_team(&root.user_id, "Alpha", "").unwrap();
    v.set_team_member(&t.team_id, &carol.user_id, TeamRole::Guest).unwrap();
    let teams = v.list_teams().unwrap();
    assert_eq!(teams.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Alpha", "Zeta"]);
    assert_eq!(teams[1].members.len(), 2);
    assert!(teams.iter().all(|t| t.my_role.is_none()));

    assert_eq!(v.last_hub_notice_id().unwrap(), 0);
    let a = v.push_hub_notice("one").unwrap();
    let b = v.push_hub_notice("two").unwrap();
    assert!(b > a);
    assert_eq!(v.last_hub_notice_id().unwrap(), b);
    assert_eq!(v.hub_notices_after(0, 10).unwrap(), vec![(a, "one".to_string()), (b, "two".to_string())]);
    assert_eq!(v.hub_notices_after(a, 10).unwrap(), vec![(b, "two".to_string())]);
    assert_eq!(v.hub_notices_after(0, 1).unwrap().len(), 1);
}

#[test]
fn a_new_database_names_the_inventia_version_that_created_it() {
    let v = Vault::open_in_memory().unwrap();
    assert_eq!(v.kv_get("created_by_version").unwrap().as_deref(), Some(inventia_protocol::APP_VERSION));
}
