//! Hub notices: changes the `inventia-server admin` tools make on `hub.sqlite3` from
//! another process, queued in the vault table `hub_notices` for the running hub to push to its
//! live connections. The hub polls the table every [`NOTICE_POLL`] and replays each notice with
//! the same helpers its own handlers use (`sign_out_user`, `notify_teams_changed`,
//! `broadcast_doc_changed`, `announce_access`), so admin-tool changes follow the same rules.
//! Sessions do not depend on this: every signed-in request re-reads its session anyway.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use inventia_protocol::cloud::{DocId, Permissions, UserId};
use inventia_vault::Vault;
use log::warn;
use serde::{Deserialize, Serialize};

use super::Hub;

/// How often a running hub reads new notices.
pub(crate) const NOTICE_POLL: Duration = Duration::from_millis(200);
/// Notices read per poll.
const NOTICE_BATCH: usize = 256;

/// One change for the running hub to announce.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HubNotice {
    /// The account's sessions were deleted (reset, revoke, disable, delete): `SignedOut` to its
    /// live connections.
    SignOut { user_id: UserId, reason: String },
    /// `TeamsChanged` to these users (team or member-profile changes).
    TeamsChanged { users: Vec<UserId> },
    /// A document changed (name, owner, shares, trash, purge, owner deleted): `DocumentChanged`
    /// as `Hub::broadcast_doc_changed` with `before` = every user who could VIEW it before.
    /// `purged`: subscriptions to it are dropped.
    DocChanged { doc_id: DocId, before: HashMap<UserId, Permissions>, purged: bool },
    /// A team change altered `users`' access to the team's documents (`before`: their access
    /// per document before it), replayed with `Hub::announce_access`.
    TeamAccess { users: Vec<UserId>, before: Vec<(DocId, HashMap<UserId, Permissions>)> },
}

/// Queues `notice` in the vault (the admin tools' side).
pub(crate) fn push(vault: &Vault, notice: &HubNotice) -> Result<(), String> {
    let body = serde_json::to_string(notice).map_err(|e| e.to_string())?;
    vault.push_hub_notice(&body).map(|_| ()).map_err(|e| format!("cannot queue the change for the running hub: {e}"))
}

impl Hub {
    /// Pushes one notice to the live connections.
    pub(crate) fn apply_notice(&self, notice: HubNotice) {
        match notice {
            HubNotice::SignOut { user_id, reason } => {
                self.sign_out_user(&user_id, None, &reason);
            }
            HubNotice::TeamsChanged { users } => self.notify_teams_changed(&users, None),
            HubNotice::DocChanged { doc_id, before, purged } => {
                self.broadcast_doc_changed(&doc_id, &before, None);
                if purged {
                    self.drop_subscriptions(&doc_id, None);
                }
            }
            HubNotice::TeamAccess { users, before } => {
                let users: HashSet<UserId> = users.into_iter().collect();
                self.announce_access(&before, &users, None);
            }
        }
    }
}

/// Starts the `hub-notices` thread: replays notices queued after `after` (the newest id when the
/// hub started, so older ones are skipped).
pub(crate) fn spawn_poller(hub: Arc<Hub>, mut after: i64) -> std::io::Result<()> {
    thread::Builder::new().name("hub-notices".into()).spawn(move || {
        loop {
            thread::sleep(NOTICE_POLL);
            let batch = match hub.vault.hub_notices_after(after, NOTICE_BATCH) {
                Ok(b) => b,
                Err(e) => {
                    warn!("Hub: cannot read admin notices: {e}");
                    continue;
                }
            };
            for (id, body) in batch {
                after = id;
                match serde_json::from_str::<HubNotice>(&body) {
                    Ok(n) => hub.apply_notice(n),
                    Err(e) => warn!("Hub: ignoring unreadable admin notice {id}: {e}"),
                }
            }
        }
    })?;
    Ok(())
}
