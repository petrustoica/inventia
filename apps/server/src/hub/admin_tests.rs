//! `inventia-server admin` commands against a temp hub vault while the hub runs
//! (live connections over TCP, through the parent module's helpers).

use super::*;
use crate::hub::admin::{AdminTool, run_shell, split_words};

fn words(w: &[&str]) -> Vec<String> {
    w.iter().map(|s| s.to_string()).collect()
}

/// Runs a command; panics on failure. Destructive commands are confirmed.
fn admin(tool: &AdminTool, w: &[&str]) -> String {
    tool.run(&words(w), &mut |_| true).unwrap_or_else(|e| panic!("admin {w:?}: {e}"))
}

fn admin_err(tool: &AdminTool, w: &[&str]) -> String {
    tool.run(&words(w), &mut |_| false).expect_err("command should fail")
}

/// Waits for a `DocumentChanged` of `doc_id` whose info satisfies `pred` (earlier events of the
/// document are skipped: notices arrive asynchronously).
fn doc_event(c: &mut Client, doc_id: &str, pred: impl Fn(&Option<DocumentInfo>) -> bool) -> bool {
    let d = doc_id.to_string();
    c.wait_event(Duration::from_secs(5), move |e| matches!(e, SyncEvent::DocumentChanged { doc_id, info } if *doc_id == d && pred(info)))
        .is_some()
}

fn temporary_password(out: &str) -> String {
    out.lines().find_map(|l| l.strip_prefix("Temporary password: ")).expect("temporary password printed").to_string()
}

/// A hub, its admin tools on the data folder and the server admin (made with
/// `admin user create --admin`, signed in with "correct horse").
fn hub_with_admin() -> (SocketAddr, std::path::PathBuf, AdminTool, Client) {
    let (addr, dir) = start_with(|_| {});
    let tool = AdminTool::open(&dir).expect("admin tools on the hub folder");
    let out = admin(&tool, &["user", "create", "root@example.com", "--admin"]);
    let temporary = temporary_password(&out);
    let (mut root, reply) = login_with(addr, "root@example.com", &temporary);
    assert!(matches!(reply, SyncReplyBody::AuthOk { ref user, .. } if user.is_server_admin && user.must_change_password));
    match change_password(&mut root, &temporary, "correct horse") {
        SyncReplyBody::AuthOk { token, user } => {
            root.token = token;
            root.user = Some(user);
        }
        other => panic!("password change: {other:?}"),
    }
    (addr, dir, tool, root)
}

/// accounts: list / show (never hashes), create with a temporary password, reset (signs
/// out), sign out, rename, picture, admin grant / revoke, disable / enable, delete (confirmed,
/// documents move). A connected session of a reset or deleted user is refused on its next request.
#[test]
fn admin_account_commands_on_a_live_hub() {
    let (addr, dir, tool, mut root) = hub_with_admin();
    assert!(AdminTool::open(&dir.join("missing")).is_err(), "no vault is created by accident");
    let mut bob = Client::register(addr, "bob@example.com");

    let list = admin(&tool, &["user", "list"]);
    assert!(list.contains("root@example.com") && list.contains("bob@example.com"), "{list}");
    assert!(list.lines().any(|l| l.starts_with("root@example.com") && l.contains("admin")), "{list}");
    assert!(!list.contains("argon2") && !list.contains("$"), "never a password hash: {list}");
    let show = admin(&tool, &["user", "show", "bob@example.com"]);
    assert!(show.contains("Live sessions:    1") && show.contains("Server admin:     no"), "{show}");
    assert!(!show.contains("argon2"), "{show}");
    assert!(admin_err(&tool, &["user", "show", "nobody@example.com"]).contains("no account"));

    // Create: temporary password printed once, must be changed at the first sign-in.
    let out = admin(&tool, &["user", "create", "carol@example.com", "--name", "Carol C"]);
    let temporary = temporary_password(&out);
    assert_eq!(temporary.len(), 32);
    let (mut carol, reply) = login_with(addr, "carol@example.com", &temporary);
    assert!(matches!(reply, SyncReplyBody::AuthOk { ref user, .. } if user.must_change_password && user.display_name == "Carol C"));
    assert!(admin_err(&tool, &["user", "create", "carol@example.com"]).contains("exists"));
    assert!(admin_err(&tool, &["user", "create", "not-an-email"]).contains("email"));

    // Rename and picture: stored, team-mates told through TeamsChanged.
    root.ok(SyncRequestBody::CreateTeam { name: "Crew".into(), description: String::new() });
    admin(&tool, &["team", "member", "add", "Crew", "bob@example.com"]);
    root.events.clear();
    admin(&tool, &["user", "rename", "bob@example.com", "Bobby", "B"]);
    assert!(teams_changed(&mut root), "team-mates see the new name");
    let vault = hub_vault(&dir);
    assert_eq!(vault.find_user_by_email("bob@example.com").unwrap().unwrap().display_name, "Bobby B");
    let picture = dir.join("bob.jpg");
    std::fs::write(&picture, encode_test_image(300, 200, image::ImageFormat::Jpeg)).unwrap();
    admin(&tool, &["user", "picture", "set", "bob@example.com", picture.to_str().unwrap()]);
    let png = vault.find_user_by_email("bob@example.com").unwrap().unwrap().avatar_png.expect("picture stored");
    assert!(png.starts_with(&[0x89, b'P', b'N', b'G']), "re-encoded as PNG");
    std::fs::write(&picture, b"not an image").unwrap();
    assert!(tool.run(&words(&["user", "picture", "set", "bob@example.com", picture.to_str().unwrap()]), &mut |_| true).is_err());
    admin(&tool, &["user", "picture", "remove", "bob@example.com"]);
    assert!(vault.find_user_by_email("bob@example.com").unwrap().unwrap().avatar_png.is_none());

    // Server admin rights: effective on the next request; the last admin stays.
    assert_eq!(bob.err(SyncRequestBody::RevokeSessions { user_id: carol.uid() }), SyncErrorCode::Forbidden);
    admin(&tool, &["user", "admin", "grant", "bob@example.com"]);
    bob.ok(SyncRequestBody::RevokeSessions { user_id: carol.uid() });
    assert!(signed_out(&mut carol).is_some());
    admin(&tool, &["user", "admin", "revoke", "bob@example.com"]);
    assert_eq!(bob.err(SyncRequestBody::RevokeSessions { user_id: root.uid() }), SyncErrorCode::Forbidden);
    assert!(admin_err(&tool, &["user", "admin", "revoke", "root@example.com"]).contains("at least one"));

    // Reset: bob's live connection is signed out and refused; the new temporary password works.
    let mut bob2 = Client::login(addr, "bob@example.com");
    let out = admin(&tool, &["user", "reset-password", "bob@example.com"]);
    let temporary = temporary_password(&out);
    assert!(signed_out(&mut bob).is_some(), "the running hub pushes SignedOut");
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert_eq!(bob2.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    let (_, reply) = login_with(addr, "bob@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    let (mut bob, reply) = login_with(addr, "bob@example.com", &temporary);
    assert!(matches!(reply, SyncReplyBody::AuthOk { ref user, .. } if user.must_change_password));
    assert!(matches!(change_password(&mut bob, &temporary, "correct horse"), SyncReplyBody::AuthOk { .. }));

    // Sign out: every session goes.
    let out = admin(&tool, &["user", "signout", "bob@example.com"]);
    assert!(out.contains("1 session"), "{out}");
    assert!(signed_out(&mut bob).is_some());
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);

    // Disable / enable.
    let mut bob = Client::login(addr, "bob@example.com");
    admin(&tool, &["user", "disable", "bob@example.com"]);
    assert!(signed_out(&mut bob).is_some());
    let (_, reply) = login_with(addr, "bob@example.com", "correct horse");
    assert!(matches!(reply, SyncReplyBody::Error { code: SyncErrorCode::InvalidCredentials, .. }));
    assert!(admin(&tool, &["user", "list"]).lines().any(|l| l.starts_with("bob@example.com") && l.contains("disabled")));
    admin(&tool, &["user", "enable", "bob@example.com"]);
    let mut bob = Client::login(addr, "bob@example.com");
    assert!(admin_err(&tool, &["user", "disable", "root@example.com"]).contains("last server admin"));

    // Delete: needs confirmation; documents move to a server admin; the live session is refused.
    let doc = bob.create_doc("Bob's part");
    let err = admin_err(&tool, &["user", "delete", "bob@example.com"]);
    assert!(err.contains("cancelled"), "{err}");
    assert!(vault.find_user_by_email("bob@example.com").unwrap().is_some(), "nothing deleted without confirmation");
    root.events.clear();
    let out = tool.run(&words(&["user", "delete", "bob@example.com", "--yes"]), &mut |_| false).expect("--yes deletes");
    assert!(out.contains("1 document(s) moved to root@example.com"), "{out}");
    let reason = signed_out(&mut bob).expect("bob is signed out");
    assert!(reason.contains("deleted"), "{reason}");
    assert_eq!(bob.err(SyncRequestBody::ListTeams), SyncErrorCode::NotAuthenticated);
    assert!(vault.find_user_by_email("bob@example.com").unwrap().is_none());
    let root_id = root.uid();
    assert!(
        doc_event(&mut root, &doc, |i| matches!(i, Some(i) if matches!(&i.owner, DocOwner::User { user_id, .. } if *user_id == root_id))),
        "new owner announced"
    );
}

/// teams: list / show, create / rename / delete (confirmed), member add / remove / role;
/// members are told like the hub's own team requests do.
#[test]
fn admin_team_commands_notify_members() {
    let (addr, _dir, tool, _root) = hub_with_admin();
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");

    let out = admin(&tool, &["team", "create", "Design", "alice@example.com", "--description", "Product design"]);
    assert!(out.contains("Created team Design"), "{out}");
    assert!(teams_changed(&mut alice));
    let team_id = match alice.req(SyncRequestBody::ListTeams) {
        SyncReplyBody::Teams(t) => {
            assert_eq!(t[0].my_role, Some(TeamRole::Admin));
            t[0].team_id.clone()
        }
        other => panic!("teams: {other:?}"),
    };
    assert!(admin_err(&tool, &["team", "create", "  ", "alice@example.com"]).contains("empty"));
    let owned = new_random_id();
    assert!(matches!(
        alice.req(SyncRequestBody::CreateDocument {
            doc_id: owned.clone(),
            name: "Team part".into(),
            description: String::new(),
            owner: DocOwner::Team { team_id: team_id.clone(), name: String::new() },
        }),
        SyncReplyBody::Document(_)
    ));
    let list = admin(&tool, &["team", "list"]);
    assert!(list.lines().any(|l| l.starts_with("Design") && l.contains("alice@example.com") && l.contains(&team_id)), "{list}");

    // Add: bob sees the team and its document.
    admin(&tool, &["team", "member", "add", "Design", "bob@example.com"]);
    assert!(teams_changed(&mut bob));
    assert!(doc_event(&mut bob, &owned, |i| matches!(i, Some(i) if i.my_permissions.can_edit())), "added member told");
    assert!(admin_err(&tool, &["team", "member", "add", "Design", "bob@example.com"]).contains("already"));
    let show = admin(&tool, &["team", "show", &team_id]);
    assert!(show.contains("Member  bob@example.com") && show.contains("owned  Team part"), "{show}");

    // Role: guest loses edit rights at once.
    admin(&tool, &["team", "member", "role", "Design", "bob@example.com", "guest"]);
    assert!(teams_changed(&mut bob));
    assert!(
        doc_event(&mut bob, &owned, |i| matches!(i, Some(i) if i.my_permissions.can_view() && !i.my_permissions.can_edit())),
        "role change told"
    );
    assert!(admin_err(&tool, &["team", "member", "role", "Design", "alice@example.com", "member"]).contains("Admin"));

    // Remove: bob loses the document.
    admin(&tool, &["team", "member", "remove", "Design", "bob@example.com"]);
    assert!(teams_changed(&mut bob));
    assert!(doc_event(&mut bob, &owned, Option::is_none), "removed member loses the document");

    // Rename, then delete (confirmed): the document goes to the team admin.
    alice.events.clear();
    admin(&tool, &["team", "rename", "Design", "Studio"]);
    assert!(teams_changed(&mut alice));
    assert!(admin_err(&tool, &["team", "delete", "Studio"]).contains("cancelled"));
    alice.events.clear();
    let out = admin(&tool, &["team", "delete", "Studio"]);
    assert!(out.contains("1 document(s) moved to alice@example.com"), "{out}");
    assert!(teams_changed(&mut alice));
    assert!(
        doc_event(&mut alice, &owned, |i| matches!(i, Some(i) if matches!(&i.owner, DocOwner::User { email, .. } if email == "alice@example.com"))),
        "new owner told"
    );
    assert!(admin(&tool, &["team", "list"]).contains("0 team(s)"));
}

/// documents: list / search, show (owner, shares), rename, transfer owner, share / unshare,
/// trash / restore / purge (confirmed, trashed first); viewers are told.
#[test]
fn admin_document_commands_notify_viewers() {
    let (addr, _dir, tool, _root) = hub_with_admin();
    let mut alice = Client::register(addr, "alice@example.com");
    let mut bob = Client::register(addr, "bob@example.com");
    let doc = alice.create_doc("Bracket");
    alice.create_doc("Housing");

    let list = admin(&tool, &["doc", "list"]);
    assert!(list.contains("Bracket") && list.contains("Housing") && list.contains("2 document(s)"), "{list}");
    let found = admin(&tool, &["doc", "list", "--search", "brack"]);
    assert!(found.contains(&doc) && found.contains("1 document(s)"), "{found}");

    admin(&tool, &["doc", "share", "Bracket", "user:bob@example.com", "editor"]);
    assert!(doc_event(&mut bob, &doc, |i| matches!(i, Some(i) if i.my_permissions.can_edit())), "share told");
    let show = admin(&tool, &["doc", "show", &doc]);
    assert!(show.contains("Owner:          user alice@example.com"), "{show}");
    assert!(show.contains("user bob@example.com") && show.contains("Can edit"), "{show}");
    assert!(admin_err(&tool, &["doc", "share", "Bracket", "user:alice@example.com", "viewer"]).contains("owner"));
    assert!(admin_err(&tool, &["doc", "share", "Bracket", "user:bob@example.com", "0x100"]).contains("unknown"));

    alice.events.clear();
    admin(&tool, &["doc", "rename", "Bracket", "Bracket", "v2"]);
    assert!(doc_event(&mut alice, &doc, |i| matches!(i, Some(i) if i.name == "Bracket v2")), "rename told");

    // Transfer: bob owns it, alice (no share) loses it.
    admin(&tool, &["doc", "owner", &doc, "user:bob@example.com"]);
    assert!(doc_event(&mut alice, &doc, Option::is_none), "former owner without a share loses the document");
    assert!(doc_event(&mut bob, &doc, |i| matches!(i, Some(i) if matches!(&i.owner, DocOwner::User { email, .. } if email == "bob@example.com"))));
    admin(&tool, &["doc", "share", &doc, "public", "viewer"]);
    assert!(doc_event(&mut alice, &doc, |i| matches!(i, Some(i) if i.is_public && !i.my_permissions.can_edit())), "public told");
    admin(&tool, &["doc", "share", &doc, "public", "none"]);
    assert!(doc_event(&mut alice, &doc, Option::is_none), "unpublished");

    // Trash / restore / purge.
    assert!(admin_err(&tool, &["doc", "purge", &doc]).contains("trash first"));
    admin(&tool, &["doc", "trash", &doc]);
    assert!(!admin(&tool, &["doc", "list"]).contains(&doc));
    assert!(admin(&tool, &["doc", "list", "--trash"]).contains(&doc));
    admin(&tool, &["doc", "restore", &doc]);
    admin(&tool, &["doc", "trash", &doc]);
    assert!(admin_err(&tool, &["doc", "purge", &doc]).contains("cancelled"));
    bob.ok(SyncRequestBody::Subscribe { doc_ids: vec![doc.clone()] });
    bob.events.clear();
    admin(&tool, &["doc", "purge", &doc]);
    assert!(doc_event(&mut bob, &doc, Option::is_none), "purge told");
    assert!(admin_err(&tool, &["doc", "show", &doc]).contains("no document"));
}

/// The interactive shell runs the same commands, asks before destructive ones and keeps going
/// after errors; the CLI help names every group.
#[test]
fn admin_shell_reads_commands_and_confirmations() {
    let (_addr, dir, tool, _root) = hub_with_admin();
    assert_eq!(split_words(r#"user rename a@b.c "Ann Lee" 'x y'"#).unwrap(), words(&["user", "rename", "a@b.c", "Ann Lee", "x y"]));
    assert!(split_words("user \"open").is_err());
    admin(&tool, &["user", "create", "dave@example.com"]);
    let script = "user list\n\nbogus command\nuser delete dave@example.com\nno\nuser delete dave@example.com\nyes\nexit\nuser list\n";
    let mut input = std::io::Cursor::new(script.as_bytes().to_vec());
    let mut out = Vec::new();
    run_shell(&tool, &mut input, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("dave@example.com"), "{out}");
    assert!(out.contains("error: unknown command"), "{out}");
    assert!(out.contains("cancelled") && out.contains("Type yes to confirm"), "{out}");
    assert!(out.contains("Deleted the account dave@example.com"), "{out}");
    assert_eq!(out.matches("account(s)").count(), 1, "nothing runs after exit: {out}");
    assert!(hub_vault(&dir).find_user_by_email("dave@example.com").unwrap().is_none());
    let help = admin(&tool, &["help"]);
    assert!(help.contains("user list") && help.contains("team member add") && help.contains("doc purge"));
}
