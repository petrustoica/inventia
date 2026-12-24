//! Hub administration on the server machine: `inventia-server admin ...`
//! one-shot commands and the interactive `inventia-server admin shell`, like Gitea `admin` or
//! Nextcloud `occ`. They open the hub data folder's `hub.sqlite3` directly (a second SQLite
//! handle in WAL mode, safe while the hub runs) and are never reachable over the network: whoever
//! can run them can already read the database file.
//!
//! * Password hashes are never read or printed; temporary passwords are printed once.
//! * Destructive commands (`user delete`, `team delete`, `doc purge`) need `--yes` or an
//!   interactive confirmation.
//! * A running hub learns about the changes through `hub_notices` ([`super::notices`]): signed-out
//!   accounts get `SignedOut`, team and document changes are announced like the hub's own
//!   handlers do. Sessions are re-checked on every request anyway, so a reset,
//!   disabled or deleted account is refused on its next request.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use inventia_protocol::cloud::{
    DocId, DocOwner, DocumentPatch, MAX_AVATAR_UPLOAD_BYTES, Permissions, Principal, ShareRole, TeamInfo,
    TeamRole, UserId, UserInfo, display_name_problem,
};
use inventia_vault::{DocRecord, Vault, VaultError, auth};

use super::handlers::{MAX_NAME_LEN, MAX_TEXT_LEN};
use super::notices::{self, HubNotice};

/// Who the vault records as the author of admin-tool changes (`modified_by`, `granted_by`).
pub const ADMIN_ACTOR: &str = "inventia-server admin";

/// Commands of `inventia-server admin` and of the shell.
pub const ADMIN_HELP: &str = "\
inventia-server admin - manage a hub's accounts, teams and documents on the hub machine

USAGE:
    inventia-server admin [--data <DIR>] [--config <FILE>] <COMMAND> [ARGS] [--yes]
    inventia-server admin [--data <DIR>] shell        interactive shell (same commands)

The hub data folder (--data, [storage] data_dir, INVENTIA_DATA_DIR) holds hub.sqlite3. The hub may
be running: changes reach live connections within a second. <USER> = email or user id,
<TEAM> = team id or exact name, <DOC> = document id or exact name.

ACCOUNTS:
    user list                              all accounts (flags, live sessions; never passwords)
    user show <USER>                       details, teams, owned documents
    user create <EMAIL> [--name <NAME>] [--admin]
                                           new account; prints a temporary password once
    user reset-password <USER>             new temporary password; signs out every session
    user signout <USER>                    deletes every session of the account
    user rename <USER> <NAME>              display name
    user picture set <USER> <FILE>         PNG / JPEG, re-encoded to a 128 px PNG
    user picture remove <USER>
    user admin grant|revoke <USER>         server admin rights (the last admin stays)
    user disable|enable <USER>             disabled accounts cannot sign in
    user delete <USER> [--to <USER>]       documents move to --to (default: a server admin)

TEAMS:
    team list
    team show <TEAM>
    team create <NAME> <ADMIN-USER> [--description <TEXT>]
    team rename <TEAM> <NAME>
    team delete <TEAM> [--to <USER>]       team documents move to --to (default: a team admin)
    team member add <TEAM> <USER> [--role admin|member|guest]
    team member remove <TEAM> <USER>
    team member role <TEAM> <USER> admin|member|guest

DOCUMENTS:
    doc list [--search <TEXT>] [--trash]
    doc show <DOC>                         owner, flags, branches, versions, shares
    doc rename <DOC> <NAME>
    doc owner <DOC> user:<USER>|team:<TEAM>
    doc share <DOC> user:<USER>|team:<TEAM>|public <ROLE>
                                           ROLE: viewer, viewer-import, commenter, editor,
                                           co-owner, none (remove) or a bit mask (0x21)
    doc trash|restore <DOC>
    doc purge <DOC>                        deletes a trashed document permanently

Destructive commands (user delete, team delete, doc purge) ask for confirmation, or take --yes.
Shell only: help, exit.
";

/// The admin tools on one hub data folder.
pub struct AdminTool {
    vault: Vault,
    data_dir: PathBuf,
}

/// Parsed command arguments: positional words and `--flag [value]` options.
struct Args {
    pos: Vec<String>,
    values: HashMap<&'static str, String>,
    flags: HashSet<&'static str>,
}

const VALUE_OPTIONS: &[&str] = &["--name", "--to", "--role", "--search", "--description"];
const FLAG_OPTIONS: &[&str] = &["--admin", "--yes", "--trash"];

impl Args {
    fn parse(words: &[String]) -> Result<Self, String> {
        let mut a = Args { pos: Vec::new(), values: HashMap::new(), flags: HashSet::new() };
        let mut i = 0;
        while i < words.len() {
            let w = words[i].as_str();
            if let Some(opt) = VALUE_OPTIONS.iter().find(|o| **o == w) {
                i += 1;
                let v = words.get(i).ok_or_else(|| format!("{w} needs a value"))?;
                a.values.insert(opt, v.clone());
            } else if let Some(opt) = FLAG_OPTIONS.iter().find(|o| **o == w) {
                a.flags.insert(opt);
            } else if w.starts_with("--") {
                return Err(format!("unknown option \"{w}\""));
            } else {
                a.pos.push(words[i].clone());
            }
            i += 1;
        }
        Ok(a)
    }

    fn pos(&self, i: usize, what: &str) -> Result<&str, String> {
        self.pos.get(i).map(String::as_str).ok_or_else(|| format!("missing {what}"))
    }

    /// Positional words from `i` on, joined by spaces (names may be given unquoted).
    fn rest(&self, i: usize, what: &str) -> Result<String, String> {
        if self.pos.len() <= i {
            return Err(format!("missing {what}"));
        }
        Ok(self.pos[i..].join(" "))
    }

    fn exact(&self, n: usize) -> Result<(), String> {
        if self.pos.len() > n {
            return Err(format!("unexpected argument \"{}\"", self.pos[n]));
        }
        Ok(())
    }

    fn value(&self, opt: &str) -> Option<&str> {
        self.values.get(opt).map(String::as_str)
    }

    fn flag(&self, opt: &str) -> bool {
        self.flags.contains(opt)
    }
}

fn verr(e: VaultError) -> String {
    match e {
        VaultError::Invalid(m) => m,
        VaultError::NotFound(m) => format!("{m} not found"),
        VaultError::AlreadyExists(m) => format!("{m} already exists"),
        other => other.to_string(),
    }
}

fn date(ms: i64) -> String {
    // Days since the UNIX epoch -> civil date (proleptic Gregorian, UTC).
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", tod / 3600, tod % 3600 / 60)
}

fn parse_role(s: &str) -> Result<TeamRole, String> {
    match s.to_ascii_lowercase().as_str() {
        "admin" => Ok(TeamRole::Admin),
        "member" => Ok(TeamRole::Member),
        "guest" => Ok(TeamRole::Guest),
        other => Err(format!("unknown team role \"{other}\" (admin, member or guest)")),
    }
}

/// Share role name, `none` or a bit mask (decimal or `0x..`).
fn parse_permissions(s: &str) -> Result<Permissions, String> {
    let l = s.to_ascii_lowercase();
    let role = match l.as_str() {
        "none" => return Ok(Permissions::NONE),
        "viewer" | "view" => Some(ShareRole::Viewer),
        "viewer-import" | "import" => Some(ShareRole::ViewerImport),
        "commenter" | "comment" => Some(ShareRole::Commenter),
        "editor" | "edit" => Some(ShareRole::Editor),
        "co-owner" | "coowner" => Some(ShareRole::CoOwner),
        _ => None,
    };
    if let Some(r) = role {
        return Ok(r.base_permissions());
    }
    let bits = match l.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => l.parse(),
    }
    .map_err(|_| format!("unknown permission \"{s}\" (viewer, viewer-import, commenter, editor, co-owner, none or a bit mask)"))?;
    if bits & !Permissions::ALL.0 != 0 {
        return Err(format!("unknown permission bits {:#x}", bits & !Permissions::ALL.0));
    }
    Ok(Permissions(bits))
}

/// `VIEW, EDIT, ...` or the matching share role.
fn describe_permissions(p: Permissions) -> String {
    for r in [ShareRole::Viewer, ShareRole::ViewerImport, ShareRole::Commenter, ShareRole::Editor, ShareRole::CoOwner] {
        if r.base_permissions() == p {
            return format!("{} ({:#04x})", r.label(), p.0);
        }
    }
    let names = [
        (Permissions::VIEW, "view"),
        (Permissions::COMMENT, "comment"),
        (Permissions::COPY, "copy"),
        (Permissions::EXPORT, "export"),
        (Permissions::LINK, "link"),
        (Permissions::EDIT, "edit"),
        (Permissions::SHARE, "share"),
        (Permissions::MANAGE, "manage"),
    ];
    let set: Vec<&str> = names.iter().filter(|(b, _)| p.contains(*b)).map(|(_, n)| *n).collect();
    format!("{} ({:#04x})", set.join("+"), p.0)
}

fn check_name(name: &str, what: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    if n.len() > MAX_NAME_LEN || n.chars().any(char::is_control) {
        return Err(format!("invalid {what}"));
    }
    Ok(n.to_string())
}

fn owner_text(o: &DocOwner) -> String {
    match o {
        DocOwner::User { email, .. } => format!("user {email}"),
        DocOwner::Team { name, team_id } => format!("team {name} ({team_id})"),
    }
}

impl AdminTool {
    /// The admin tools on the existing hub vault in `data_dir`.
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join("hub.sqlite3");
        if !path.is_file() {
            return Err(format!(
                "no hub vault at {} (start the hub once, or create its first admin with `inventia-server admin --data {} user create <email> --admin`)",
                path.display(),
                data_dir.display()
            ));
        }
        Self::open_or_create(data_dir)
    }

    /// Like [`AdminTool::open`], creating the folder and an empty hub vault when missing (first
    /// admin of a new hub).
    pub fn open_or_create(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| format!("cannot create {}: {e}", data_dir.display()))?;
        let path = data_dir.join("hub.sqlite3");
        let vault = Vault::open(&path).map_err(|e| format!("cannot open the hub vault {}: {e}", path.display()))?;
        Ok(Self { vault, data_dir: data_dir.to_path_buf() })
    }

    /// Runs one command (`args` = the words after `admin`); returns what to print.
    /// `confirm(question)` is asked before destructive commands given without `--yes`.
    pub fn run(&self, args: &[String], confirm: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let (group, cmd) = match words.as_slice() {
            [] | ["help" | "--help" | "-h", ..] => return Ok(ADMIN_HELP.to_string()),
            [g] => (*g, ""),
            [g, c, ..] => (*g, *c),
        };
        let skip = |n: usize| Args::parse(&args[n.min(args.len())..]);
        match (group, cmd) {
            ("user", "list") => self.user_list(skip(2)?),
            ("user", "show") => self.user_show(skip(2)?),
            ("user", "create") => self.user_create(skip(2)?),
            ("user", "reset-password") => self.user_reset_password(skip(2)?),
            ("user", "signout") => self.user_signout(skip(2)?),
            ("user", "rename") => self.user_rename(skip(2)?),
            ("user", "picture") => match words.get(2) {
                Some(&"set") => self.user_picture(skip(3)?, true),
                Some(&"remove") => self.user_picture(skip(3)?, false),
                _ => Err("usage: user picture set <USER> <FILE> | user picture remove <USER>".into()),
            },
            ("user", "admin") => match words.get(2) {
                Some(&"grant") => self.user_admin(skip(3)?, true),
                Some(&"revoke") => self.user_admin(skip(3)?, false),
                _ => Err("usage: user admin grant|revoke <USER>".into()),
            },
            ("user", "disable") => self.user_disable(skip(2)?, true),
            ("user", "enable") => self.user_disable(skip(2)?, false),
            ("user", "delete") => self.user_delete(skip(2)?, confirm),
            ("team", "list") => self.team_list(skip(2)?),
            ("team", "show") => self.team_show(skip(2)?),
            ("team", "create") => self.team_create(skip(2)?),
            ("team", "rename") => self.team_rename(skip(2)?),
            ("team", "delete") => self.team_delete(skip(2)?, confirm),
            ("team", "member") => match words.get(2) {
                Some(&"add") => self.member_add(skip(3)?),
                Some(&"remove") => self.member_remove(skip(3)?),
                Some(&"role") => self.member_role(skip(3)?),
                _ => Err("usage: team member add|remove|role ...".into()),
            },
            ("doc", "list") => self.doc_list(skip(2)?),
            ("doc", "show") => self.doc_show(skip(2)?),
            ("doc", "rename") => self.doc_rename(skip(2)?),
            ("doc", "owner") => self.doc_owner(skip(2)?),
            ("doc", "share") => self.doc_share(skip(2)?),
            ("doc", "trash") => self.doc_trash(skip(2)?, true),
            ("doc", "restore") => self.doc_trash(skip(2)?, false),
            ("doc", "purge") => self.doc_purge(skip(2)?, confirm),
            _ => Err(format!("unknown command \"{}\"; run `help`", words.join(" "))),
        }
    }

    // ---- lookups ------------------------------------------------------------------------------

    fn user(&self, spec: &str) -> Result<UserInfo, String> {
        if spec.contains('@') {
            self.vault.find_user_by_email(spec).map_err(verr)?
        } else {
            self.vault.get_user(spec).map_err(verr)?
        }
        .ok_or_else(|| format!("no account \"{spec}\""))
    }

    fn team(&self, spec: &str) -> Result<TeamInfo, String> {
        if let Some(t) = self.vault.get_team(spec, "").map_err(verr)? {
            return Ok(t);
        }
        let mut found: Vec<TeamInfo> =
            self.vault.list_teams().map_err(verr)?.into_iter().filter(|t| t.name.eq_ignore_ascii_case(spec.trim())).collect();
        match found.len() {
            0 => Err(format!("no team \"{spec}\"")),
            1 => Ok(found.remove(0)),
            _ => Err(format!(
                "several teams are named \"{spec}\"; use an id: {}",
                found.iter().map(|t| t.team_id.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    fn doc(&self, spec: &str) -> Result<DocRecord, String> {
        if let Some(d) = self.vault.get_document(spec).map_err(verr)? {
            return Ok(d);
        }
        let mut found: Vec<DocRecord> = self
            .vault
            .list_documents()
            .map_err(verr)?
            .into_iter()
            .filter(|d| d.name.eq_ignore_ascii_case(spec.trim()))
            .collect();
        match found.len() {
            0 => Err(format!("no document \"{spec}\"")),
            1 => Ok(found.remove(0)),
            _ => Err(format!(
                "several documents are named \"{spec}\"; use an id: {}",
                found.iter().map(|d| d.doc_id.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    fn notify(&self, n: HubNotice) -> Result<(), String> {
        notices::push(&self.vault, &n)
    }

    /// Everyone who can VIEW `doc_id` now, with their permissions (the `before` of a document
    /// change; the hub tells those who lose access).
    fn viewers(&self, doc_id: &str) -> Result<HashMap<UserId, Permissions>, String> {
        let mut out = HashMap::new();
        for a in self.vault.list_accounts().map_err(verr)? {
            let p = self.vault.effective_permissions(doc_id, Some(&a.user.user_id)).map_err(verr)?;
            if p.can_view() {
                out.insert(a.user.user_id, p);
            }
        }
        Ok(out)
    }

    fn doc_changed(&self, doc_id: &str, before: HashMap<UserId, Permissions>, purged: bool) -> Result<(), String> {
        self.notify(HubNotice::DocChanged { doc_id: doc_id.to_string(), before, purged })
    }

    /// Access of `users` to the team's documents (owned by or shared with it), before a change.
    fn team_access(&self, team_id: &str, users: &[UserId]) -> Result<Vec<(DocId, HashMap<UserId, Permissions>)>, String> {
        let mut out = Vec::new();
        for d in self.vault.team_document_ids(team_id).map_err(verr)? {
            let mut m = HashMap::new();
            for u in users {
                m.insert(u.clone(), self.vault.effective_permissions(&d, Some(u)).map_err(verr)?);
            }
            out.push((d, m));
        }
        Ok(out)
    }

    fn team_member_ids(&self, team_id: &str) -> Result<Vec<UserId>, String> {
        Ok(self.team(team_id)?.members.into_iter().map(|m| m.user_id).collect())
    }

    /// The user and everyone sharing a team with them (who see their name / picture).
    fn user_and_mates(&self, user_id: &str) -> Result<Vec<UserId>, String> {
        let mut out = vec![user_id.to_string()];
        for t in self.vault.list_teams().map_err(verr)? {
            if t.members.iter().any(|m| m.user_id == user_id) {
                out.extend(t.members.into_iter().map(|m| m.user_id));
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn confirm(a: &Args, confirm: &mut dyn FnMut(&str) -> bool, question: &str) -> Result<(), String> {
        if a.flag("--yes") || confirm(question) {
            Ok(())
        } else {
            Err("cancelled (nothing changed); pass --yes to confirm".into())
        }
    }

    // ---- accounts ----------------------------------------------------------------------

    fn user_list(&self, a: Args) -> Result<String, String> {
        a.exact(0)?;
        let accounts = self.vault.list_accounts().map_err(verr)?;
        let mut out = format!("{:<32} {:<24} {:<34} {:>8}  {}\n", "EMAIL", "NAME", "FLAGS", "SESSIONS", "ID");
        for acc in &accounts {
            let u = &acc.user;
            let mut flags = Vec::new();
            if u.is_server_admin {
                flags.push("admin");
            }
            if acc.disabled {
                flags.push("disabled");
            }
            if u.must_change_password {
                flags.push("temporary-password");
            }
            if u.avatar_png.is_some() {
                flags.push("picture");
            }
            out += &format!(
                "{:<32} {:<24} {:<34} {:>8}  {}\n",
                u.email,
                u.display_name,
                flags.join(","),
                acc.live_sessions,
                u.user_id
            );
        }
        out += &format!("{} account(s)\n", accounts.len());
        Ok(out)
    }

    fn user_show(&self, a: Args) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        let acc = self
            .vault
            .list_accounts()
            .map_err(verr)?
            .into_iter()
            .find(|x| x.user.user_id == u.user_id)
            .ok_or_else(|| "account vanished".to_string())?;
        let mut out = String::new();
        out += &format!("Email:            {}\n", u.email);
        out += &format!("Display name:     {}\n", u.display_name);
        out += &format!("User id:          {}\n", u.user_id);
        out += &format!("Created:          {}\n", date(acc.created_at_ms));
        out += &format!("Server admin:     {}\n", if u.is_server_admin { "yes" } else { "no" });
        out += &format!("Disabled:         {}\n", if acc.disabled { "yes" } else { "no" });
        out += &format!("Must change password: {}\n", if u.must_change_password { "yes" } else { "no" });
        out += &format!(
            "Picture:          {}\n",
            u.avatar_png.as_ref().map_or("none".to_string(), |p| format!("PNG, {} bytes", p.len()))
        );
        out += &format!("Live sessions:    {}\n", acc.live_sessions);
        let teams: Vec<String> = self
            .vault
            .list_teams()
            .map_err(verr)?
            .into_iter()
            .filter_map(|t| t.members.iter().find(|m| m.user_id == u.user_id).map(|m| format!("{} ({})", t.name, m.role.label())))
            .collect();
        out += &format!("Teams:            {}\n", if teams.is_empty() { "-".into() } else { teams.join(", ") });
        let owned = self
            .vault
            .list_documents()
            .map_err(verr)?
            .into_iter()
            .filter(|d| matches!(&d.owner, DocOwner::User { user_id, .. } if *user_id == u.user_id))
            .count();
        out += &format!("Owned documents:  {owned}\n");
        Ok(out)
    }

    fn user_create(&self, a: Args) -> Result<String, String> {
        let email = a.pos(0, "<EMAIL>")?;
        a.exact(1)?;
        let name = a.value("--name").unwrap_or("").trim().to_string();
        if !name.is_empty()
            && let Some(p) = display_name_problem(&name)
        {
            return Err(p);
        }
        auth::validate_email(&auth::normalize_email(email)).map_err(verr)?;
        let admin = a.flag("--admin");
        let (user, temporary) = if admin && self.vault.server_admin_count().map_err(verr)? == 0 {
            // A new hub's first admin (formerly `--create-admin`).
            super::create_first_admin(&self.vault, email, &name)?
        } else {
            let temporary = inventia_vault::random_id();
            let mut user = self.vault.create_user_with_temporary_password(email, &name, &temporary).map_err(verr)?;
            if admin {
                user = self.vault.set_server_admin(&user.user_id, true).map_err(verr)?;
            }
            (user, temporary)
        };
        Ok(format!(
            "Created {}account {} ({}) in {}\nTemporary password: {temporary}\nIt is shown only now and must be changed at the first sign-in.\n",
            if user.is_server_admin { "server admin " } else { "" },
            user.email,
            user.user_id,
            self.data_dir.display()
        ))
    }

    fn user_reset_password(&self, a: Args) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        let temporary = inventia_vault::random_id();
        self.vault.reset_password(&u.user_id, &temporary).map_err(verr)?;
        self.notify(HubNotice::SignOut {
            user_id: u.user_id.clone(),
            reason: "an administrator reset your password; sign in with the new one".into(),
        })?;
        Ok(format!(
            "Reset the password of {}; every session was signed out.\nTemporary password: {temporary}\nIt is shown only now and must be changed at the next sign-in.\n",
            u.email
        ))
    }

    fn user_signout(&self, a: Args) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        let n = self.vault.revoke_sessions(&u.user_id, None).map_err(verr)?;
        self.notify(HubNotice::SignOut { user_id: u.user_id.clone(), reason: "your session was revoked; sign in again".into() })?;
        Ok(format!("Signed out {} ({n} session(s) deleted).\n", u.email))
    }

    fn user_rename(&self, a: Args) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        let name = a.rest(1, "<NAME>")?;
        let fresh = self.vault.update_profile(&u.user_id, Some(&name), None).map_err(verr)?;
        self.notify(HubNotice::TeamsChanged { users: self.user_and_mates(&u.user_id)? })?;
        Ok(format!("Renamed {} to \"{}\".\n", fresh.email, fresh.display_name))
    }

    fn user_picture(&self, a: Args, set: bool) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        let png = if set {
            let path = PathBuf::from(a.pos(1, "<FILE>")?);
            a.exact(2)?;
            let len = std::fs::metadata(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?.len();
            if len > MAX_AVATAR_UPLOAD_BYTES as u64 {
                return Err(format!("{} is larger than {} KiB", path.display(), MAX_AVATAR_UPLOAD_BYTES / 1024));
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            Some(super::avatar::normalize_avatar(&bytes)?)
        } else {
            a.exact(1)?;
            None
        };
        self.vault.update_profile(&u.user_id, None, Some(png.as_deref())).map_err(verr)?;
        self.notify(HubNotice::TeamsChanged { users: self.user_and_mates(&u.user_id)? })?;
        Ok(if set { format!("Set the picture of {}.\n", u.email) } else { format!("Removed the picture of {}.\n", u.email) })
    }

    fn user_admin(&self, a: Args, grant: bool) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        self.vault.set_server_admin(&u.user_id, grant).map_err(verr)?;
        // Server admins list every team; the flag itself is re-read on the account's next request.
        self.notify(HubNotice::TeamsChanged { users: vec![u.user_id.clone()] })?;
        Ok(if grant {
            format!("{} is now a server admin.\n", u.email)
        } else {
            format!("{} is no longer a server admin.\n", u.email)
        })
    }

    fn user_disable(&self, a: Args, disable: bool) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        self.vault.set_user_disabled(&u.user_id, disable).map_err(verr)?;
        if disable {
            self.notify(HubNotice::SignOut { user_id: u.user_id.clone(), reason: "an administrator disabled your account".into() })?;
            Ok(format!("Disabled {}; every session was signed out.\n", u.email))
        } else {
            Ok(format!("Enabled {}.\n", u.email))
        }
    }

    fn user_delete(&self, a: Args, confirm: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        let u = self.user(a.pos(0, "<USER>")?)?;
        a.exact(1)?;
        let heir = match a.value("--to") {
            Some(spec) => self.user(spec)?,
            None => self
                .vault
                .list_accounts()
                .map_err(verr)?
                .into_iter()
                .find(|x| x.user.is_server_admin && !x.disabled && x.user.user_id != u.user_id)
                .map(|x| x.user)
                .ok_or_else(|| "no other server admin to receive the documents; pass --to <USER>".to_string())?,
        };
        if heir.user_id == u.user_id {
            return Err("an account cannot inherit its own documents".into());
        }
        let owned: Vec<DocId> = self
            .vault
            .list_documents()
            .map_err(verr)?
            .into_iter()
            .filter(|d| matches!(&d.owner, DocOwner::User { user_id, .. } if *user_id == u.user_id))
            .map(|d| d.doc_id)
            .collect();
        Self::confirm(
            &a,
            confirm,
            &format!("Delete the account {} permanently ({} document(s) move to {})?", u.email, owned.len(), heir.email),
        )?;
        let mut before = Vec::new();
        for d in &owned {
            before.push((d.clone(), self.viewers(d)?));
        }
        let mates = self.user_and_mates(&u.user_id)?;
        self.vault.delete_user(&u.user_id, &heir.user_id).map_err(verr)?;
        self.notify(HubNotice::SignOut { user_id: u.user_id.clone(), reason: "your account was deleted".into() })?;
        for (d, b) in before {
            self.doc_changed(&d, b, false)?;
        }
        let mates: Vec<UserId> = mates.into_iter().filter(|m| *m != u.user_id).collect();
        self.notify(HubNotice::TeamsChanged { users: mates })?;
        Ok(format!("Deleted the account {}; {} document(s) moved to {}.\n", u.email, owned.len(), heir.email))
    }

    // ---- teams -------------------------------------------------------------------------

    fn team_list(&self, a: Args) -> Result<String, String> {
        a.exact(0)?;
        let teams = self.vault.list_teams().map_err(verr)?;
        let mut out = format!("{:<32} {:>7} {:>9}  {:<32}  {}\n", "NAME", "MEMBERS", "DOCUMENTS", "ADMINS", "ID");
        for t in &teams {
            let docs = self.vault.team_document_ids(&t.team_id).map_err(verr)?.len();
            let admins: Vec<&str> =
                t.members.iter().filter(|m| m.role == TeamRole::Admin).map(|m| m.email.as_str()).collect();
            out += &format!("{:<32} {:>7} {:>9}  {:<32}  {}\n", t.name, t.members.len(), docs, admins.join(","), t.team_id);
        }
        out += &format!("{} team(s)\n", teams.len());
        Ok(out)
    }

    fn team_show(&self, a: Args) -> Result<String, String> {
        let t = self.team(&a.rest(0, "<TEAM>")?)?;
        let mut out = String::new();
        out += &format!("Team:        {}\n", t.name);
        out += &format!("Team id:     {}\n", t.team_id);
        out += &format!("Description: {}\n", if t.description.is_empty() { "-" } else { &t.description });
        out += &format!("Created:     {}\n", date(t.created_at_ms));
        out += &format!("Members ({}):\n", t.members.len());
        for m in &t.members {
            out += &format!("  {:<7} {} ({})\n", m.role.label(), m.email, m.display_name);
        }
        let docs = self.vault.team_document_ids(&t.team_id).map_err(verr)?;
        out += &format!("Documents ({}):\n", docs.len());
        for d in docs {
            if let Some(rec) = self.vault.get_document(&d).map_err(verr)? {
                let how = if matches!(&rec.owner, DocOwner::Team { team_id, .. } if *team_id == t.team_id) {
                    "owned"
                } else {
                    "shared"
                };
                out += &format!("  {how:<6} {} ({})\n", rec.name, rec.doc_id);
            }
        }
        Ok(out)
    }

    fn team_create(&self, a: Args) -> Result<String, String> {
        let name = check_name(a.pos(0, "<NAME>")?, "team name")?;
        let admin = self.user(a.pos(1, "<ADMIN-USER>")?)?;
        a.exact(2)?;
        let description = a.value("--description").unwrap_or("").trim().to_string();
        if description.len() > MAX_TEXT_LEN {
            return Err("description is too long".into());
        }
        let team = self.vault.create_team(&admin.user_id, &name, &description).map_err(verr)?;
        self.notify(HubNotice::TeamsChanged { users: vec![admin.user_id.clone()] })?;
        Ok(format!("Created team {} ({}) with admin {}.\n", team.name, team.team_id, admin.email))
    }

    fn team_rename(&self, a: Args) -> Result<String, String> {
        let t = self.team(a.pos(0, "<TEAM>")?)?;
        let name = check_name(&a.rest(1, "<NAME>")?, "team name")?;
        self.vault.update_team(&t.team_id, &name, &t.description).map_err(verr)?;
        self.notify(HubNotice::TeamsChanged { users: t.members.iter().map(|m| m.user_id.clone()).collect() })?;
        Ok(format!("Renamed team {} to {name}.\n", t.name))
    }

    fn team_delete(&self, a: Args, confirm: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        let t = self.team(a.pos(0, "<TEAM>")?)?;
        a.exact(1)?;
        let heir = match a.value("--to") {
            Some(spec) => self.user(spec)?,
            None => {
                let m = t.members.iter().find(|m| m.role == TeamRole::Admin).ok_or("the team has no admin; pass --to <USER>")?;
                self.user(&m.user_id)?
            }
        };
        let members: Vec<UserId> = t.members.iter().map(|m| m.user_id.clone()).collect();
        let mut owned = Vec::new();
        let mut shared = Vec::new();
        for (doc_id, before) in self.team_access(&t.team_id, &members)? {
            let team_owned = self
                .vault
                .get_document(&doc_id)
                .map_err(verr)?
                .is_some_and(|d| matches!(&d.owner, DocOwner::Team { team_id, .. } if *team_id == t.team_id));
            if team_owned {
                owned.push(doc_id);
            } else {
                shared.push((doc_id, before));
            }
        }
        Self::confirm(
            &a,
            confirm,
            &format!(
                "Delete team {} ({} member(s)); {} team document(s) move to {}, {} share(s) end?",
                t.name,
                members.len(),
                owned.len(),
                heir.email,
                shared.len()
            ),
        )?;
        let mut owned_before = Vec::new();
        for d in &owned {
            owned_before.push((d.clone(), self.viewers(d)?));
        }
        self.vault.delete_team(&t.team_id, &heir.user_id).map_err(verr)?;
        self.notify(HubNotice::TeamsChanged { users: members.clone() })?;
        for (d, b) in owned_before {
            self.doc_changed(&d, b, false)?;
        }
        self.notify(HubNotice::TeamAccess { users: members, before: shared })?;
        Ok(format!("Deleted team {}; {} document(s) moved to {}.\n", t.name, owned.len(), heir.email))
    }

    fn member_add(&self, a: Args) -> Result<String, String> {
        let t = self.team(a.pos(0, "<TEAM>")?)?;
        let u = self.user(a.pos(1, "<USER>")?)?;
        a.exact(2)?;
        let role = parse_role(a.value("--role").unwrap_or("member"))?;
        if t.members.iter().any(|m| m.user_id == u.user_id) {
            return Err(format!("{} is already a member of {}", u.email, t.name));
        }
        self.change_membership(&t, &u, Some(role))?;
        Ok(format!("Added {} to {} as {}.\n", u.email, t.name, role.label()))
    }

    fn member_remove(&self, a: Args) -> Result<String, String> {
        let t = self.team(a.pos(0, "<TEAM>")?)?;
        let u = self.user(a.pos(1, "<USER>")?)?;
        a.exact(2)?;
        if !t.members.iter().any(|m| m.user_id == u.user_id) {
            return Err(format!("{} is not a member of {}", u.email, t.name));
        }
        self.change_membership(&t, &u, None)?;
        Ok(format!("Removed {} from {}.\n", u.email, t.name))
    }

    fn member_role(&self, a: Args) -> Result<String, String> {
        let t = self.team(a.pos(0, "<TEAM>")?)?;
        let u = self.user(a.pos(1, "<USER>")?)?;
        let role = parse_role(a.pos(2, "<ROLE>")?)?;
        a.exact(3)?;
        if !t.members.iter().any(|m| m.user_id == u.user_id) {
            return Err(format!("{} is not a member of {}", u.email, t.name));
        }
        self.change_membership(&t, &u, Some(role))?;
        Ok(format!("{} is now {} of {}.\n", u.email, role.label(), t.name))
    }

    /// Sets (`Some`) or removes (`None`) a membership and announces it like the hub's handlers:
    /// `TeamsChanged` to the members (and the removed user), `DocumentChanged` to the user for
    /// every team document whose access changed.
    fn change_membership(&self, t: &TeamInfo, u: &UserInfo, role: Option<TeamRole>) -> Result<(), String> {
        let affected = vec![u.user_id.clone()];
        let before = self.team_access(&t.team_id, &affected)?;
        match role {
            Some(r) => self.vault.set_team_member(&t.team_id, &u.user_id, r).map_err(verr)?,
            None => self.vault.remove_team_member(&t.team_id, &u.user_id).map_err(verr)?,
        }
        let mut members = self.team_member_ids(&t.team_id)?;
        if !members.contains(&u.user_id) {
            members.push(u.user_id.clone());
        }
        self.notify(HubNotice::TeamsChanged { users: members })?;
        self.notify(HubNotice::TeamAccess { users: affected, before })
    }

    // ---- documents ---------------------------------------------------------------------

    fn doc_list(&self, a: Args) -> Result<String, String> {
        a.exact(0)?;
        let search = a.value("--search").unwrap_or("").trim().to_lowercase();
        let trash = a.flag("--trash");
        let docs: Vec<DocRecord> = self
            .vault
            .list_documents()
            .map_err(verr)?
            .into_iter()
            .filter(|d| d.trashed == trash)
            .filter(|d| {
                search.is_empty()
                    || d.name.to_lowercase().contains(&search)
                    || d.doc_id.to_lowercase().contains(&search)
                    || owner_text(&d.owner).to_lowercase().contains(&search)
            })
            .collect();
        let mut out = format!("{:<32} {:<36} {:<16} {:<20}  {}\n", "NAME", "OWNER", "FLAGS", "MODIFIED", "ID");
        for d in &docs {
            let mut flags = Vec::new();
            if d.is_public {
                flags.push("public");
            }
            if d.is_library {
                flags.push("library");
            }
            if d.trashed {
                flags.push("trashed");
            }
            out += &format!(
                "{:<32} {:<36} {:<16} {:<20}  {}\n",
                d.name,
                owner_text(&d.owner),
                flags.join(","),
                date(d.modified_at_ms),
                d.doc_id
            );
        }
        out += &format!("{} document(s)\n", docs.len());
        Ok(out)
    }

    fn doc_show(&self, a: Args) -> Result<String, String> {
        let d = self.doc(&a.rest(0, "<DOC>")?)?;
        let mut out = String::new();
        out += &format!("Document:       {}\n", d.name);
        out += &format!("Document id:    {}\n", d.doc_id);
        out += &format!("Description:    {}\n", if d.description.is_empty() { "-" } else { &d.description });
        out += &format!("Owner:          {}\n", owner_text(&d.owner));
        out += &format!("Created:        {}\n", date(d.created_at_ms));
        out += &format!("Modified:       {} by {}\n", date(d.modified_at_ms), d.modified_by);
        out += &format!(
            "Flags:          public={} library={} trashed={}\n",
            d.is_public, d.is_library, d.trashed
        );
        out += &format!("Default branch: {}\n", d.default_branch);
        let refs = self.vault.refs(&d.doc_id).map_err(verr)?;
        out += &format!("Branches ({}):\n", refs.branches.len());
        for (name, head) in &refs.branches {
            out += &format!("  {name} -> {}\n", &head[..head.len().min(12)]);
        }
        out += &format!("Versions: {}\n", refs.versions.len());
        let shares = self.vault.shares(&d.doc_id).map_err(verr)?;
        out += &format!("Shares ({}):\n", shares.len());
        for s in shares {
            let who = match &s.principal {
                Principal::User { email, .. } => format!("user {email}"),
                Principal::Team { name, team_id } => format!("team {name} ({team_id})"),
                Principal::Public => "public".to_string(),
            };
            out += &format!("  {who:<40} {}\n", describe_permissions(s.permissions));
        }
        Ok(out)
    }

    fn patch_doc(&self, d: &DocRecord, patch: DocumentPatch) -> Result<(), String> {
        let before = self.viewers(&d.doc_id)?;
        self.vault.update_document(&d.doc_id, &patch, ADMIN_ACTOR).map_err(verr)?;
        self.doc_changed(&d.doc_id, before, false)
    }

    fn doc_rename(&self, a: Args) -> Result<String, String> {
        let d = self.doc(a.pos(0, "<DOC>")?)?;
        let name = check_name(&a.rest(1, "<NAME>")?, "document name")?;
        self.patch_doc(&d, DocumentPatch { name: Some(name.clone()), ..DocumentPatch::default() })?;
        Ok(format!("Renamed {} to {name}.\n", d.name))
    }

    /// `user:<USER>` / `team:<TEAM>` / `public`.
    fn principal(&self, spec: &str) -> Result<Principal, String> {
        if spec.eq_ignore_ascii_case("public") {
            return Ok(Principal::Public);
        }
        if let Some(u) = spec.strip_prefix("user:") {
            let u = self.user(u)?;
            return Ok(Principal::User { user_id: u.user_id, email: u.email });
        }
        if let Some(t) = spec.strip_prefix("team:") {
            let t = self.team(t)?;
            return Ok(Principal::Team { team_id: t.team_id, name: t.name });
        }
        Err(format!("\"{spec}\" is not user:<USER>, team:<TEAM> or public"))
    }

    fn doc_owner(&self, a: Args) -> Result<String, String> {
        let d = self.doc(a.pos(0, "<DOC>")?)?;
        let owner = match self.principal(a.pos(1, "user:<USER>|team:<TEAM>")?)? {
            Principal::User { user_id, email } => DocOwner::User { user_id, email },
            Principal::Team { team_id, name } => DocOwner::Team { team_id, name },
            Principal::Public => return Err("a document is owned by a user or a team".into()),
        };
        a.exact(2)?;
        let text = owner_text(&owner);
        self.patch_doc(&d, DocumentPatch { owner: Some(owner), ..DocumentPatch::default() })?;
        Ok(format!("{} is now owned by {text}.\n", d.name))
    }

    fn doc_share(&self, a: Args) -> Result<String, String> {
        let d = self.doc(a.pos(0, "<DOC>")?)?;
        let principal = self.principal(a.pos(1, "user:<USER>|team:<TEAM>|public")?)?;
        let mut perms = parse_permissions(a.pos(2, "<ROLE>")?)?;
        a.exact(3)?;
        let owner_entry = match (&principal, &d.owner) {
            (Principal::User { user_id, .. }, DocOwner::User { user_id: o, .. }) => user_id == o,
            (Principal::Team { team_id, .. }, DocOwner::Team { team_id: o, .. }) => team_id == o,
            _ => false,
        };
        if owner_entry {
            return Err("the owner's access cannot be changed; transfer the document instead".into());
        }
        if perms != Permissions::NONE {
            perms = perms | Permissions::VIEW;
        }
        let before = self.viewers(&d.doc_id)?;
        self.vault.set_share(&d.doc_id, &principal, perms, ADMIN_ACTOR).map_err(verr)?;
        self.doc_changed(&d.doc_id, before, false)?;
        Ok(if perms == Permissions::NONE {
            format!("Removed the share of {}.\n", d.name)
        } else {
            format!("Shared {}: {}.\n", d.name, describe_permissions(perms))
        })
    }

    fn doc_trash(&self, a: Args, trash: bool) -> Result<String, String> {
        let d = self.doc(&a.rest(0, "<DOC>")?)?;
        if d.trashed == trash {
            return Err(format!("{} is {}in the trash", d.name, if trash { "already " } else { "not " }));
        }
        self.patch_doc(&d, DocumentPatch { trashed: Some(trash), ..DocumentPatch::default() })?;
        Ok(if trash { format!("Moved {} to the trash.\n", d.name) } else { format!("Restored {}.\n", d.name) })
    }

    fn doc_purge(&self, a: Args, confirm: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        let d = self.doc(a.pos(0, "<DOC>")?)?;
        a.exact(1)?;
        if !d.trashed {
            return Err(format!("move {} to the trash first (`doc trash`)", d.name));
        }
        Self::confirm(&a, confirm, &format!("Delete the document {} ({}) and its history permanently?", d.name, d.doc_id))?;
        let before = self.viewers(&d.doc_id)?;
        self.vault.delete_document(&d.doc_id).map_err(verr)?;
        self.doc_changed(&d.doc_id, before, true)?;
        Ok(format!("Deleted {} permanently.\n", d.name))
    }
}

/// Splits a shell line into words: whitespace-separated, `"..."` or `'...'` quote a word.
pub fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_word = true;
            }
            None if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            None => {
                cur.push(ch);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote".into());
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// The interactive shell: reads commands from `input` until `exit` / end of input. A destructive
/// command without `--yes` asks on `out` and reads the answer (`yes`) from `input`.
pub fn run_shell(tool: &AdminTool, input: &mut dyn BufRead, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(out, "Inventia hub admin shell on {} (type help, or exit)", tool.data_dir.display())?;
    loop {
        write!(out, "admin> ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(());
        }
        let words = match split_words(&line) {
            Ok(w) => w,
            Err(e) => {
                writeln!(out, "error: {e}")?;
                continue;
            }
        };
        match words.first().map(String::as_str) {
            None => continue,
            Some("exit" | "quit") => return Ok(()),
            Some("shell") => {
                writeln!(out, "error: already in the shell")?;
                continue;
            }
            _ => {}
        }
        let mut io_err = None;
        let result = {
            let mut ask = |q: &str| -> bool {
                let asked = (|| -> std::io::Result<bool> {
                    write!(out, "{q} Type yes to confirm: ")?;
                    out.flush()?;
                    let mut answer = String::new();
                    input.read_line(&mut answer)?;
                    Ok(answer.trim().eq_ignore_ascii_case("yes"))
                })();
                asked.unwrap_or_else(|e| {
                    io_err = Some(e);
                    false
                })
            };
            tool.run(&words, &mut ask)
        };
        if let Some(e) = io_err {
            return Err(e);
        }
        match result {
            Ok(text) => write!(out, "{text}")?,
            Err(e) => writeln!(out, "error: {e}")?,
        }
    }
}

/// `inventia-server admin ...` (`args` = the words after `admin` and its `--data` / `--config`
/// options): runs one command, or the shell for `shell`. Exit code 0, 1 (command failed) or 2
/// (cannot open the hub vault).
pub fn run_cli(data_dir: &Path, args: &[String]) -> ExitCode {
    let first = args.first().map(String::as_str);
    if matches!(first, None | Some("help" | "--help" | "-h")) {
        print!("{ADMIN_HELP}");
        return ExitCode::SUCCESS;
    }
    // `user create` may start a new hub's vault (its first admin); everything else needs one.
    let creating = args.len() >= 2 && args[0] == "user" && args[1] == "create";
    let tool = match if creating { AdminTool::open_or_create(data_dir) } else { AdminTool::open(data_dir) } {
        Ok(t) => t,
        Err(e) => {
            eprintln!("inventia-server admin: {e}");
            return ExitCode::from(2);
        }
    };
    if first == Some("shell") {
        if args.len() > 1 {
            eprintln!("inventia-server admin: `shell` takes no arguments");
            return ExitCode::from(2);
        }
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut out = std::io::stdout();
        return match run_shell(&tool, &mut input, &mut out) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("inventia-server admin: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let mut ask = |q: &str| -> bool {
        if !std::io::stdin().is_terminal() {
            eprintln!("{q}");
            return false;
        }
        eprint!("{q} Type yes to confirm: ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).is_ok() && answer.trim().eq_ignore_ascii_case("yes")
    };
    match tool.run(args, &mut ask) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("inventia-server admin: {e}");
            ExitCode::FAILURE
        }
    }
}
