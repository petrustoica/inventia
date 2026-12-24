# Feature Dialogs, Variables, Configurations & Launcher (`inventia-client` Part 4)

## Purpose
Floating feature / assembly dialogs (extrude, revolve, sweep, fillet, chamfer, mirror,
boolean, derived, insert, mate, movement relation, custom script, sketch plane), the active
sketch / plane / section-view dialogs, assembly Replicate, the `#variable` table and its pure
evaluation logic, configuration overrides, the launcher (Home shell, Settings, file pickers),
and small reusable `egui` widgets.

## Entry points by module file
- `feature_dialogs.rs`: `draw_feature_dialogs` (extrude, revolve, sweep, fillet, chamfer, mirror, boolean, derived, insert part, assembly mate), `draw_movement_relation_dialog`, `draw_sketch_plane_selector_dialog`, `draw_custom_script_dialog`, `open_custom_script_dialog`, `open_custom_script_dialog_on_plane`, `close_custom_script_dialog`, `selection_box` (focusable pick box with `[X]` chips, filled by viewport / tree clicks), `split_param_label`, `CustomScriptDialogState`.
- `dialogs.rs`: `draw_floating_dialogs` (active sketch dialog with dimension callouts, plane dialog, section-view dialog), `format_dim_value`, `dimension_preview_text`, `merge_constraint_selection`.
- `replicate.rs`: `ReplicateDialogState` (`from_selection`, `set_seed_mate`, `seed`, `valid_targets`, `valid_edge_targets`, `skip_reason`, `edge_skip_reason`, `request`, `prune`), `ReplicateSeed`, `EdgeTarget`, `ReplicateReportView`, `resolve_seed`, `seed_mates`, `hover_allowed` / `click_target`, `hover_edge_allowed` / `click_edge_target`, `hole_face_for_edge`, `is_circular_edge`, `on_report`, `draw_dialog`, `draw_report`.
- `variables_logic` (egui-free; in `inventia-client-core`, `crates/client/src/variables_logic.rs`, imported as `crate::variables_logic`): `validate_identifier` (`MAX_NAME_LEN = 48`), `VarKind` / `var_kind`, `parse_choices`, `format_choices`, `base_expression`, `with_base`, `convert_kind`, `feature_expression_sites`, `usage_of`, `evaluate_table` -> `VarEval` / `VarError`, `eval_with_table`, `format_value`, `ConfigRow`, `build_config_rows`, `rows_to_overrides`, `merge_override`, `effective_overrides`; re-exports `inventia_protocol::var_refs` (`clean_name`, `find_references`, `rename_in_features`, `rename_in_variables`, ...).
- `variables_panel.rs`: `draw_variables_panel`, `VariablesUiState`, `PanelTab` (variables / configuration views).
- `config_panel.rs`: `draw_instance_config_popup`, `draw_config_rows`, `resolve_and_request`, `instance_may_have_config`, `source_vars` -> `SourceVars`, `RowsCache`, `ConfigUiState`.
- `launcher.rs`: `LauncherState` (`load`, `save_config`, `record_recent`, `draw_launcher_screen`, `draw_settings_modal`; `update_status` / `update_pending`; `start_startup_update_check` / `poll_startup_update` / `startup_update_pending`), `UpdateCheck` (`message`), `check_for_updates`, `spawn_update_check`, `fetch_release` / `ReleaseInfo`, `startup_update_notice` / `UpdateNotice` (`text`), `RELEASES_PAGE_URL`, `AppSettings`, `AppTheme`, `ControlSchema`, `GpuStatus`, `LauncherAction`, `RecentProjectEntry`, `apply_theme`, `cache_dir`, `pick_save_step_dialog`, `pick_open_step_dialog`, `pick_save_dxf_dialog`, `pick_save_drawing_dialog`.
- `widgets.rs`: `expr_field` (`ExprFieldOpts` / `ExprFieldOut`: expression while focused, evaluated value when idle, red outline + reason when invalid), `plain_field`, `idle_value_text`, `ColumnSpec`, `Columns`, `column_header`, `cell`, `elided_label`, `ERROR_RED` / `ACCENT` / `MUTED`; windows: `DIALOG_MIN_SIZE`, `WindowPlacement` (`open_at`, `show_dialog`), `fill_resized`, `anchor_pos`.

## Invariants & rules
- **Previews and rollback**: feature dialogs drive the preview through `rpc.set_preview` (coalesced, Part 1) and on OK / Cancel send `set_preview(None)` and `SetRollback { before_feature_id: None }`; a preview without its dialog is cleared by `ClientUiState::reconcile_feature_preview` (Part 3).
- **Sketch dialog**: "[V] Finish" commits the sketch; "Extrude..." (`finish_sketch_and_open_extrude`) commits and opens an empty Extrude dialog that previews nothing until a region is picked.
- **Mate preview**: once both mate references are picked, `draw_assembly_mate_dialog` solves the mate locally (`sync_mate_preview`, `ClientUiState::mate_preview`) and shows the solved poses; Cancel restores them. Nothing is sent while previewing.
- **Replicate** filters seeds / targets with the node's own rules (`inventia_protocol` `mate_anchor::replicate_seed_face`, `replicate_seed_edge`, `replicate_target_matches`, `replicate_edge_target`) so hover only lights accepted targets; OK sends one `ClientRequest::ReplicateInstance` (faces + `target_edges`) and is disabled while read-only.
- **Variables**: `evaluate_table` evaluates in `#` dependency order and reports unknown names, cycles and parse errors per row. Renaming a variable that features reference is blocked while a sketch is open; otherwise one `RenameVariable` is sent.
- **Units**: fields named `*_deg` and angle variables are degrees; lengths are mm (AGENTS.md §2).
- **Labels** are ASCII or supported symbols only (`[V]`, `[X]`, `±`, `Ø`): no emoji in egui.
- **Windows**: every `egui::Window` is `.resizable(true).min_size(DIALOG_MIN_SIZE)` and shown with `show_dialog` (content + `fill_resized`: once the user drags a resize handle the content claims that size; egui otherwise snaps a window back to its content). Never `.anchor(..)` (pins the window), `.fixed_pos` or `.resizable(false)`: a window that opens at a screen corner / centre uses `open_at(ctx, id, align, offset)` (`id` = `.id(..)` or `Id::new(title)`), which switches it to a top-left pivot after the first frame so resizing grows it one way. `widgets::tests::no_window_is_pinned_or_fixed_size` checks the sources. egui `Modal`s (Part 5) stay fixed. Settings scrolls.
- **Update check**: "Check for Updates" runs `check_for_updates` (ureq GET of `AppSettings::update_manifest_url`, default the latest GitHub release's `version.json` written by `deploy/build_installer.py`) on an `update-check` thread; Settings polls it. `fetch_release` reads the manifest's `version` (compared numerically with `CARGO_PKG_VERSION`) and its `installer_url` (else `portable_url`); non-2xx, network errors and bad JSON say "Could not check for updates (...)". Nothing is downloaded or installed.
- **Startup update check**: `main.rs` `InventiaClientApp::new` calls `start_startup_update_check` once per start; it runs `startup_update_notice` on a `startup-update-check` thread and starts nothing when the URL is unset. Offline / bad answers / not newer are silent (logged at info). `about_to_wait` polls `poll_startup_update` and shows a newer release as a `CloudState::toast_link` toast ("Inventia X is available (you have Y)." + "Download" link, the manifest's installer URL or `RELEASES_PAGE_URL`), which stays until clicked. The decision is tested through `startup_update_notice` with a fake fetch.
- **Launcher config** persists to `<config dir>/inventia/launcher_config.json`; `cache_dir` is `%APPDATA%/inventia/cache` on Windows, `<cache dir>/inventia` elsewhere. `user_dir(UserDirKind)` gives the base dirs: Windows `%APPDATA%`, macOS `~/Library/{Application Support,Caches}`, Linux XDG (`$XDG_CONFIG_HOME` / `$XDG_CACHE_HOME` / `$XDG_DATA_HOME`, else `~/.config`, `~/.cache`, `~/.local/share`). `get_inventia_data_dir` (pins, cached scripts) is `%APPDATA%/Inventia` on Windows, `<data dir>/inventia` elsewhere. `draw_launcher_screen` delegates Home to `collab::home::draw_home` (Part 5).

## Gotchas
- Read-only: the `ClientUiState` dialog openers (`open_extrude_dialog`, ...) refuse (`refuse_edit`) and `sync_view_only` closes any editing dialog, so feature dialogs never draw for a viewer. `draw_custom_script_dialog` stays open but greys its inputs and commit; Derived / Insert / Replicate / variables / config also check `is_read_only()`.
- Extrude / Revolve still send `AddExtrude` / `UpdateExtrude` / `AddRevolve` / `UpdateRevolve` instead of `UpsertFeature`; other new features take `ClientUiState::next_feature_id()` (max id + 1) on the client.
- `SourceVars::Legacy` remains for project-file references that cannot list variables.
- The custom script dialog state is `ClientUiState::custom_script_dialog` (`open_custom_script_dialog(ui_state, ..)`), untouched by `ClientUiState::close_all_dialogs`.
- `rfd` file dialogs and config writes run on the UI thread. `fill_resized` recognises a user resize by egui's internal resize-handle ids (`Id::new(layer).with("edge_drag").with(side)`, egui 0.31): an egui upgrade must keep `studio_dialogs_move_and_resize` passing.

## Tests
Unit tests in `feature_dialogs`, `dialogs`, `replicate`, `config_panel`, `launcher`, `widgets` (egui ones via `test_ui::UiHarness`).
```powershell
cargo test -p inventia-client
```
