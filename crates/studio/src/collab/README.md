# Collaboration & Cloud UI (`inventia-studio` Part 5)

## Purpose
Client-side document management and collaboration UI in `src/collab/`: Home document
browser, servers & accounts, teams, per-document sharing and links, versions / branches /
history / merge, the "insert from another document" picker, sync / presence widgets and
toasts. The local node is the only peer: everything goes out as `ClientRequest::Cloud`
(`CloudRequest`) over `RpcClientHandle`, and all state lives in `CloudState`
(`ClientUiState::cloud`).

## Entry points by module file
- `mod.rs`: `draw_global` (once per frame after the screen content: `CloudState::tick`, accounts window, share dialog, merge dialog, new-doc dialog, cloud dialogs, node sign-in, toasts); re-exports `CloudState`, `CloudEffect`.
- `node_sign_in.rs`: `draw_node_sign_in` (modal "Sign in to the node at <addr>": hub email + password, or "Use a hub session token"; shows the hub's refusal; hands credentials to `RpcClientHandle::gateway_sign_in` and clears the password).
- `state.rs`: re-exports `inventia_client_core::collab::state::*` (`crates/client/src/collab/`, shared with the web app). The core also holds `NodeSignInForm` (`auth`) and `CloudState::on_node_sign_in_required` / `on_node_signed_in` (called by `app.rs` for `NetEvent::SignInRequired` / `NodeSignedIn`). `CloudState` (`new`, `on_connected`, `on_disconnected`, `on_snapshot`, `on_server_error`, `apply_cloud_response`, `tick`, `send`, `send_then`, `toast`, `toast_link` (toast with a "Download" link), `request_remotes`, `request_teams`, `search_users`, `request_home_docs`, `request_picker_docs`, `request_outline`, `request_outline_quiet`, `cached_outline`, `document_link`, `open_link`, `open_document`, `create_and_open`, `update_document`, `trash_document`, `request_history`, `sync_now`, `open_share_dialog`, `open_merge_dialog`, `doc_permissions`, `account_remotes` (signed-in remotes only), `cached_accounts` (any cached profile, display only)); `CloudEffect` (`EnterWorkspace`, `DocumentClosed`, `FollowCamera`); `Toast` / `ToastKind`; UI sub-states `HomeUi`, `HomeNav`, `DocView`, `DocLocation`, `NewDocDialog`, `CloudDialog`, `NamePromptKind`, `ShareDialog`, `AccountsUi`, `SignInForm`, `VersionUi`, `MergeDialog`, `HistoryState`; `HISTORY_PAGE = 60`, `SEARCH_DEBOUNCE = 300 ms`.
- `home.rs`: `draw_home` -> `HomeAction` (`None` / `ReturnToDocument`), called from `LauncherState::draw_launcher_screen`; `CARD_SIZE` (250 x 118 grid cards). The card menu's "Share..." needs SHARE (local documents: always, the dialog explains moving to a server).
- `accounts.rs`: `draw_forced_password_change` (a temporary password asks for a new one on any page), `draw_servers_page` (hubs, sign in / register; `signin_problem` gates the form: Create account shows "At least 8 characters" and refuses a password failing the shared `inventia_protocol::cloud::password_problem` before sending, "Open a document link" with "Open link without signing in"; a signed-in account shows "Account..." = `draw_account_form`: profile section (display name with `display_name_problem`, "Choose picture..." via `rfd` checked by `util::avatar_upload_problem` and sent at once, "Remove picture") and password change gated by `account_form_problem`; the form opens by itself, without Cancel, while the remote is `PasswordChangeRequired`), `draw_teams_page` (members with Admin / Member / Guest roles).
- `share.rs`: `draw_share_dialog` (presets from `util::SHARE_ROLES`, permission toggles, user search, "Copy link"). Hubs show the access list only to SHARE holders: `open_share_dialog` asks for it only then; without SHARE the dialog says so and takes "public" from `DocumentInfo::is_public`.
- `versions.rs`: `draw_version_panel`, `draw_merge_dialog`, `draw_sync_pill`, `draw_presence_chips`, `draw_read_only_banner` (all drawn by `ui_panels::draw_ui` inside a document).
- `doc_picker.rs`: `DocPickerState` (`from_existing`, `is_external`, `outline`, `current_tab`, `resolve`, `take_insert_request`, `override_values`), `PickerScope`, `PickTarget`, `PickedDoc`, `ResolvedSource`, `draw_scope_tabs`, `draw_external_picker`, `draw_parts_checklist`; owned by the Derived and Insert dialogs (Part 4).
- `dialogs.rs`: `draw_new_doc_dialog`, `draw_cloud_dialog` (rename, copy, move, confirms, open version, name prompts), `draw_accounts_window` (workspace "Servers & teams").
- `toasts.rs`: `draw_toasts`. `util.rs`: `relative_time`, `iso_date`, `initials`, `short_hash`, `owner_label`, `principal_label`, `sync_badge`, `remote_state_label(state, address)`, `unreachable_message` / `is_connection_refused` (a refused hub address reads "Nothing is listening at <address>" + start `inventia-server --hub` or tick "Visible on local network"; matched by OS error code 10061 / 111 / 61 because the text is localized), `permission_hint`, `normalize_hub_address`, `badge`, `avatar`, `user_avatar` (profile picture or initials), `avatar_texture` (PNG -> cached egui texture, `image` crate), `avatar_upload_problem`, `empty_state`, `enter_pressed`, colours `ACCENT` / `SUCCESS` / `WARN` / `DANGER` / `MUTED`.

## Invariants & rules
- **Never block the UI**: send with `CloudState::send` / `send_then`, change state only in `apply_cloud_response`, and leave workspace / camera switches to `app.rs::process_cloud_effects` via queued `CloudEffect`s.
- **Reconnect re-binds**: `on_connected` re-requests remotes and re-opens the open document (`silent_rebind`), since workspace bindings are per connection; `on_disconnected` clears pending loads, trash, presence and follow state.
- **Permissions**: edit gating is `ClientUiState::is_read_only()` (`snapshot.read_only || !doc_permissions().can_edit()`); a viewer / public-link session is view-only and nothing mutating is sent (Part 1, `view_only.rs`).
- **Links**: `document_link` returns `None` for local-only documents; `open_link` parses a `DocumentLink` and sends `OpenDocumentLink` (public documents open read-only without signing in).
- **Pinned versions**: inserting from another document pins a named version, or a branch head when following a branch (`PickTarget`).
- **Trash**: "Moved ... to the trash" is toasted only on the node's confirming reply; a `CloudResponse::Error` drops the pending trash and re-requests the Home list.
- **Toasts**: non-error toasts expire after 5 s (`TOAST_TTL`); `ToastKind::Error` toasts and toasts with a `link` stay until clicked.
- **Accounts**: a cached profile of an offline / signed-out hub is not an account to act with: "Move to server", new-document locations and the teams page use `account_remotes()` (state `SignedIn`). Passwords live in `AccountForm` / `SignInForm` / `NodeSignInForm` only until sent; the hub is the authority for every account rule (the client shows the shared rules from `inventia_protocol::cloud` first). Presence chips stay initials: `PresenceInfo` carries no picture.
- **Labels**: ASCII / supported symbols only (no emoji tofu); reuse `util.rs` helpers and colours.

## Gotchas
- `doc_picker::draw_overrides` has no caller; configuration inputs are drawn by `config_panel` (Part 4).
- `DocPickerState::from_existing` only understands `inventia://` references (`ExternalDocRef::parse`) and always starts in `PickerScope::Mine`.
- `draw_version_panel` falls back to `snapshot.history_log` (with `SwitchBranch` / `CheckoutHistoryEntry`) when no cloud history is loaded for the branch.
- The share dialog shows the first 6 `user_results` for the document's remote without further filtering. Non-admin accounts find people by exact email only, hence the "Exact email" hints; team names still match by substring.
- The Home title draws `logo::egui_texture` next to the "INVENTIA" block (`home::draw_title`).

## Tests
Unit tests in `home`, `accounts`, `share`, `doc_picker`, `node_sign_in`, `util` (egui ones via `test_ui::UiHarness`). `CloudState` unit tests live with the code in `crates/client/src/collab/state.rs` (`cargo test -p inventia-client-core`).
```powershell
cargo test -p inventia-client collab
```
