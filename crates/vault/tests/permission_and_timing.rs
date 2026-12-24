//! A user id with no `users` row gets no permissions, not even the Public share.
use inventia_protocol::cloud::{DocOwner, Permissions};
use inventia_vault::Vault;

#[test]
fn unknown_user_id_gets_no_public_permissions() {
    let v = Vault::open_in_memory().unwrap();
    let owner = v.create_user("owner@example.com", "Owner", "password123").unwrap();
    let d = inventia_vault::DocRecord {
        doc_id: "pub".into(),
        name: "Public".into(),
        description: String::new(),
        owner: DocOwner::User { user_id: owner.user_id.clone(), email: owner.email.clone() },
        remote_id: String::new(),
        created_at_ms: 1,
        modified_at_ms: 1,
        modified_by: String::new(),
        is_public: true,
        is_library: false,
        trashed: false,
        default_branch: "main".into(),
        available_offline: false,
    };
    v.create_document(&d).unwrap();
    assert!(v.effective_permissions("pub", Some(&owner.user_id)).unwrap() == Permissions::ALL);
    let real = v.create_user("real@example.com", "Real", "password123").unwrap();
    assert!(v.effective_permissions("pub", Some(&real.user_id)).unwrap().can_view(), "a real user sees the public doc");
    let p = v.effective_permissions("pub", Some("no-such-user-id")).unwrap();
    assert_eq!(p, Permissions::NONE, "unknown user id must get NONE");
}
