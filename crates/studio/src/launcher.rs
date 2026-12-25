#![forbid(unsafe_code)]

use std::env;

use crate::platform::{self, FileKind};
use std::fs;
use std::path::PathBuf;
use web_time::{Instant, SystemTime, UNIX_EPOCH};

use egui::{Align2, Color32, FontId, RichText, Vec2, Window, vec2};
use serde::{Deserialize, Serialize};
use crate::widgets::WindowPlacement as _;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppTheme {
    #[default]
    InventiaGrey,
    DarkSlate,
    LightCad,
    Custom,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlSchema {
    #[default]
    Onshape,
    SolidWorks,
    Fusion360,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecentProjectEntry {
    pub name: String,
    pub path: String,
    pub last_opened_epoch_s: u64,
}

pub fn default_true() -> bool {
    true
}

pub fn default_grid_snap() -> f64 {
    1.0
}

pub fn default_viewport_bg() -> [f32; 3] {
    [0.24, 0.26, 0.29]
}

pub fn default_max_fps() -> u32 {
    240
}

pub fn default_window_width() -> u32 {
    1440
}

pub fn default_window_height() -> u32 {
    860
}

/// The `version.json` of the latest GitHub release (`.github/workflows/release.yml` uploads it;
/// repository as `deploy/build_installer.py` `DEFAULT_REPOSITORY`).
pub fn default_update_url() -> String {
    "https://github.com/petrustoica/inventia/releases/latest/download/version.json".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_true")]
    pub default_orthographic: bool,
    #[serde(default = "default_grid_snap", alias = "default_grid_snap_mm")]
    pub grid_snap_mm: f64,
    #[serde(default)]
    pub vsync: bool,
    /// GPU to render with, by adapter name; `None` = automatic (discrete
    /// first). Applies on the next start.
    #[serde(default)]
    pub gpu_adapter: Option<String>,
    #[serde(default = "default_true")]
    pub autosave_enabled: bool,
    #[serde(default)]
    pub default_export_dir: String,
    #[serde(default)]
    pub theme: AppTheme,
    #[serde(default = "default_viewport_bg")]
    pub viewport_bg_rgb: [f32; 3],
    #[serde(default)]
    pub control_schema: ControlSchema,
    #[serde(default = "default_max_fps")]
    pub max_fps: u32,
    #[serde(default = "default_window_width")]
    pub window_width: u32,
    #[serde(default = "default_window_height")]
    pub window_height: u32,
    #[serde(default = "default_update_url")]
    pub update_manifest_url: String,
    /// Orbit about (and zoom toward) the model point under the cursor instead of the
    /// camera target.
    #[serde(default = "default_true")]
    pub orbit_about_cursor: bool,
    /// Model connected in the "AI chat" panel (its key is in the system's credential store).
    #[cfg(not(target_arch = "wasm32"))]
    #[serde(default)]
    pub assistant: Option<crate::assistant_panel::SavedAssistant>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_orthographic: true,
            grid_snap_mm: 1.0,
            vsync: false, // Default to low-latency unlocked VSync for 240 Hz monitors
            gpu_adapter: None,
            autosave_enabled: true,
            default_export_dir: String::new(),
            theme: AppTheme::InventiaGrey,
            viewport_bg_rgb: default_viewport_bg(),
            control_schema: ControlSchema::Onshape,
            max_fps: default_max_fps(),
            window_width: default_window_width(),
            window_height: default_window_height(),
            update_manifest_url: default_update_url(),
            orbit_about_cursor: true,
            #[cfg(not(target_arch = "wasm32"))]
            assistant: None,
        }
    }
}

/// Applies the selected theme plus the shared spacing / rounding style. Call only when the
/// theme changes (it rebuilds egui's style).
pub fn apply_theme(ctx: &egui::Context, settings: &AppSettings) {
    let accent = Color32::from_rgb(64, 156, 230);
    let mut visuals = match settings.theme {
        AppTheme::InventiaGrey => {
            let mut v = egui::Visuals::dark();
            v.panel_fill = Color32::from_rgb(36, 39, 44);
            v.window_fill = Color32::from_rgb(40, 44, 50);
            v.extreme_bg_color = Color32::from_rgb(28, 30, 35);
            v.faint_bg_color = Color32::from_rgb(42, 46, 52);
            v.window_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(60, 65, 75));
            v.widgets.noninteractive.bg_fill = Color32::from_rgb(36, 39, 44);
            v.widgets.inactive.bg_fill = Color32::from_rgb(48, 52, 60);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(48, 52, 60);
            v.widgets.hovered.bg_fill = Color32::from_rgb(62, 68, 78);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(62, 68, 78);
            v.widgets.active.bg_fill = Color32::from_rgb(76, 84, 98);
            v
        }
        AppTheme::DarkSlate => {
            let mut v = egui::Visuals::dark();
            v.panel_fill = Color32::from_rgb(20, 23, 29);
            v.window_fill = Color32::from_rgb(26, 30, 38);
            v.extreme_bg_color = Color32::from_rgb(14, 16, 21);
            v.faint_bg_color = Color32::from_rgb(28, 32, 40);
            v.window_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(45, 52, 64));
            v.widgets.noninteractive.bg_fill = Color32::from_rgb(20, 23, 29);
            v.widgets.inactive.bg_fill = Color32::from_rgb(32, 37, 47);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(32, 37, 47);
            v.widgets.hovered.bg_fill = Color32::from_rgb(44, 52, 66);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 52, 66);
            v.widgets.active.bg_fill = Color32::from_rgb(56, 66, 84);
            v
        }
        AppTheme::LightCad => {
            let mut v = egui::Visuals::light();
            v.panel_fill = Color32::from_rgb(245, 246, 248);
            v.window_fill = Color32::from_rgb(255, 255, 255);
            v.faint_bg_color = Color32::from_rgb(236, 239, 243);
            v.window_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(200, 205, 215));
            v.widgets.noninteractive.bg_fill = Color32::from_rgb(240, 242, 246);
            v.widgets.inactive.bg_fill = Color32::from_rgb(228, 232, 238);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(228, 232, 238);
            v.widgets.hovered.bg_fill = Color32::from_rgb(216, 222, 230);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(216, 222, 230);
            v.widgets.active.bg_fill = Color32::from_rgb(200, 208, 220);
            v
        }
        AppTheme::Custom => {
            let mut v = egui::Visuals::dark();
            v.panel_fill = Color32::from_rgb(32, 34, 38);
            v.window_fill = Color32::from_rgb(38, 40, 46);
            v.window_stroke = egui::Stroke::new(1.0_f32, Color32::from_rgb(55, 58, 66));
            v
        }
    };
    visuals.selection.bg_fill = accent.gamma_multiply(if visuals.dark_mode { 0.55 } else { 0.35 });
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, accent);
    visuals.hyperlink_color = accent;
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    visuals.menu_corner_radius = egui::CornerRadius::same(6);
    for w in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(4);
    }
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = vec2(8.0, 4.0);
        style.spacing.button_padding = vec2(6.0, 2.0);
        style.spacing.window_margin = egui::Margin::same(10);
        style.spacing.menu_margin = egui::Margin::same(6);
        style.spacing.interact_size.y = 20.0;
    });
}

pub enum LauncherAction {
    None,
    /// Leave the home screen and return to the document that is already open.
    ReturnToDocument,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct LauncherConfig {
    recents: Vec<RecentProjectEntry>,
    settings: AppSettings,
}

/// The GPU the running app uses (filled by `main.rs` after the GPU host starts).
#[derive(Clone, Debug, Default)]
pub struct GpuStatus {
    /// Name and backend of the adapter in use.
    pub active: String,
    pub backend: String,
    /// Every GPU that can present to the window, by name.
    pub available: Vec<String>,
    /// `settings.gpu_adapter` when the app started (a different choice needs a restart).
    pub started_with: Option<String>,
    /// Why the chosen GPU is not the one in use, if so.
    pub note: Option<String>,
}

pub struct LauncherState {
    pub in_launcher: bool,
    pub gpu: GpuStatus,
    pub project_name: String,
    pub current_project_path: Option<String>,
    pub recents: Vec<RecentProjectEntry>,
    pub settings: AppSettings,
    pub settings_open: bool,
    pub live_feature_count: usize,
    pub live_tab_count: usize,
    pub live_clients: u32,
    pub last_autosave: Instant,
    /// Last update-check answer shown in Settings.
    pub update_status: Option<UpdateCheck>,
    /// Update check running on its worker thread.
    pub update_pending: Option<std::sync::mpsc::Receiver<UpdateCheck>>,
    /// The performance window was asked for.
    pub open_profiler: bool,
    /// Startup update check running on its worker thread; `None` once answered.
    pub startup_update_pending: Option<std::sync::mpsc::Receiver<Option<UpdateNotice>>>,
}

impl LauncherState {
    pub fn load() -> Self {
        let mut recents = Vec::new();
        let mut settings = AppSettings::default();

        if let Some(content) = platform::load_settings()
            && let Ok(cfg) = serde_json::from_str::<LauncherConfig>(&content)
        {
            recents = cfg.recents;
            settings = cfg.settings;
        }

        Self {
            in_launcher: true,
            gpu: GpuStatus::default(),
            project_name: "Untitled Part Studio".into(),
            current_project_path: None,
            recents,
            settings,
            settings_open: false,
            live_feature_count: 0,
            live_tab_count: 0,
            live_clients: 0,
            last_autosave: Instant::now(),
            update_status: None,
            update_pending: None,
            open_profiler: false,
            startup_update_pending: None,
        }
    }

    pub fn save_config(&self) {
        let cfg = LauncherConfig {
            recents: self.recents.clone(),
            settings: self.settings.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            platform::store_settings(&json);
        }
    }

    /// Starts the once-per-start update check on a worker thread. Nothing starts when
    /// the manifest URL is unset; a failed check (offline) is silent.
    pub fn start_startup_update_check(&mut self, current: &str) {
        let url = self.settings.update_manifest_url.trim().to_string();
        if url.is_empty() || platform::IS_WEB {
            self.startup_update_pending = None;
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let current = current.to_string();
        let spawned = std::thread::Builder::new().name("startup-update-check".into()).spawn(move || {
            let _ = tx.send(startup_update_notice(&url, &current, fetch_release));
        });
        self.startup_update_pending = spawned.is_ok().then_some(rx);
    }

    /// The startup check's notice, once, when it found a newer release (poll every frame).
    pub fn poll_startup_update(&mut self) -> Option<UpdateNotice> {
        let rx = self.startup_update_pending.as_ref()?;
        match rx.try_recv() {
            Ok(notice) => {
                self.startup_update_pending = None;
                notice
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.startup_update_pending = None;
                None
            }
        }
    }

    pub fn record_recent(&mut self, name: &str, path: &str) {
        self.recents.retain(|r| r.path != path);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.recents.insert(
            0,
            RecentProjectEntry {
                name: name.to_string(),
                path: path.to_string(),
                last_opened_epoch_s: now,
            },
        );
        self.recents.truncate(12);
        self.save_config();
    }

    /// Home screen: document manager, servers & accounts, teams (see `collab::home`).
    pub fn draw_launcher_screen(
        &mut self,
        ctx: &egui::Context,
        cloud: &mut crate::collab::CloudState,
        rpc: &crate::rpc_client::RpcClientHandle,
    ) -> LauncherAction {
        match crate::collab::home::draw_home(ctx, cloud, rpc, &mut self.settings_open) {
            crate::collab::home::HomeAction::None => LauncherAction::None,
            crate::collab::home::HomeAction::ReturnToDocument => LauncherAction::ReturnToDocument,
        }
    }

    pub fn draw_settings_modal(&mut self, ctx: &egui::Context) -> Option<AppSettings> {
        if !self.settings_open {
            return None;
        }

        let mut applied = None;
        let mut open = self.settings_open;

        Window::new("Settings — INVENTIA")
            .open(&mut open)
            .open_at(ctx, egui::Id::new("Settings — INVENTIA"), Align2::CENTER_CENTER, Vec2::ZERO)
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .default_width(420.0)
            .default_height(720.0)
            .show_dialog(ctx, |ui| {
                // Movable and resizable: the content scrolls when the window is smaller.
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    // --- Theme & Viewport Appearance ---
                    ui.heading(RichText::new("Theme & 3D Viewport").strong().font(FontId::proportional(14.0)));
                    ui.horizontal(|ui| {
                        ui.label("Theme Preset:");
                        let prev_theme = self.settings.theme;
                        egui::ComboBox::from_id_salt("theme_preset_combo")
                            .selected_text(match self.settings.theme {
                                AppTheme::InventiaGrey => "Inventia Grey",
                                AppTheme::DarkSlate => "Dark Slate",
                                AppTheme::LightCad => "Light CAD",
                                AppTheme::Custom => "Custom",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.settings.theme, AppTheme::InventiaGrey, "Inventia Grey");
                                ui.selectable_value(&mut self.settings.theme, AppTheme::DarkSlate, "Dark Slate");
                                ui.selectable_value(&mut self.settings.theme, AppTheme::LightCad, "Light CAD");
                                ui.selectable_value(&mut self.settings.theme, AppTheme::Custom, "Custom");
                            });

                        if self.settings.theme != prev_theme {
                            match self.settings.theme {
                                AppTheme::InventiaGrey => self.settings.viewport_bg_rgb = [0.24, 0.26, 0.29],
                                AppTheme::DarkSlate => self.settings.viewport_bg_rgb = [0.12, 0.14, 0.17],
                                AppTheme::LightCad => self.settings.viewport_bg_rgb = [0.82, 0.85, 0.88],
                                AppTheme::Custom => {}
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("3D Viewport Background:");
                        ui.color_edit_button_rgb(&mut self.settings.viewport_bg_rgb);
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // --- Camera & Mouse Controls ---
                    ui.heading(RichText::new("Controls & Navigation").strong().font(FontId::proportional(14.0)));
                    ui.horizontal(|ui| {
                        ui.label("Mouse Control Schema:");
                        egui::ComboBox::from_id_salt("control_schema_combo")
                            .selected_text(match self.settings.control_schema {
                                ControlSchema::Onshape => "Onshape (RMB=Orbit, MMB=Pan)",
                                ControlSchema::SolidWorks => "SolidWorks (MMB=Orbit, Ctrl+MMB=Pan)",
                                ControlSchema::Fusion360 => "Fusion 360 (Shift+MMB=Orbit, MMB=Pan)",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.settings.control_schema,
                                    ControlSchema::Onshape,
                                    "Onshape (RMB=Orbit, MMB=Pan, Scroll=Zoom)",
                                );
                                ui.selectable_value(
                                    &mut self.settings.control_schema,
                                    ControlSchema::SolidWorks,
                                    "SolidWorks (MMB=Orbit, Ctrl+MMB=Pan, Scroll=Zoom)",
                                );
                                ui.selectable_value(
                                    &mut self.settings.control_schema,
                                    ControlSchema::Fusion360,
                                    "Fusion 360 (Shift+MMB=Orbit, MMB=Pan, Scroll=Zoom)",
                                );
                            });
                    });

                    ui.checkbox(
                        &mut self.settings.default_orthographic,
                        "Default Orthographic Camera",
                    );
                    ui.checkbox(
                        &mut self.settings.orbit_about_cursor,
                        "Orbit / zoom about the point under the cursor",
                    );

                    ui.horizontal(|ui| {
                        ui.label("Grid Snap (mm):");
                        ui.add(
                            egui::DragValue::new(&mut self.settings.grid_snap_mm)
                                .range(0.1..=100.0)
                                .speed(0.1),
                        );
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // --- Framerate & Display Pacing ---
                    ui.heading(RichText::new("Framerate & Performance").strong().font(FontId::proportional(14.0)));
                    ui.horizontal(|ui| {
                        ui.label("Max Framerate:");
                        for (fps, label) in [(60, "60 FPS"), (120, "120 FPS"), (144, "144 FPS"), (240, "240 FPS"), (0, "Unlimited")] {
                            let selected = self.settings.max_fps == fps;
                            if ui.selectable_label(selected, label).clicked() {
                                self.settings.max_fps = fps;
                            }
                        }
                    });

                    if !platform::IS_WEB {
                        ui.checkbox(&mut self.settings.vsync, "Enable VSync (Fifo / Mailbox)");
                    }

                    self.draw_gpu_choice(ui);

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // A page has neither a window size nor an installer.
                    if !platform::IS_WEB {
                    // --- Window Resolution Presets ---
                    ui.heading(RichText::new("Window Resolution Preset").strong().font(FontId::proportional(14.0)));
                    ui.horizontal(|ui| {
                        for (w, h, label) in [
                            (1280, 720, "1280x720"),
                            (1440, 860, "1440x860"),
                            (1920, 1080, "1920x1080"),
                            (2560, 1440, "2560x1440"),
                        ] {
                            let selected = self.settings.window_width == w && self.settings.window_height == h;
                            if ui.selectable_label(selected, label).clicked() {
                                self.settings.window_width = w;
                                self.settings.window_height = h;
                            }
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // --- Updates & Local Cache ---
                    ui.heading(RichText::new("Updates & Local Cache").strong().font(FontId::proportional(14.0)));
                    let about = format!("Inventia {}, AGPL-3.0-or-later, source code", inventia_protocol::APP_VERSION_LABEL);
                    ui.hyperlink_to(about, inventia_protocol::SOURCE_URL);
                    ui.horizontal(|ui| {
                        ui.label("Update Endpoint URL:");
                        ui.text_edit_singleline(&mut self.settings.update_manifest_url);
                    });

                    ui.horizontal(|ui| {
                        let checking = self.update_pending.is_some();
                        if ui.add_enabled(!checking, egui::Button::new("Check for Updates")).clicked() {
                            self.update_status = None;
                            self.update_pending =
                                Some(spawn_update_check(self.settings.update_manifest_url.trim().to_string(), env!("CARGO_PKG_VERSION").to_string()));
                        }
                        if let Some(c_dir) = cache_dir() {
                            ui.label(RichText::new(format!("Cache: {}", c_dir.display())).font(FontId::monospace(10.0)).color(Color32::GRAY));
                        }
                    });

                    if let Some(rx) = &self.update_pending {
                        match rx.try_recv() {
                            Ok(result) => {
                                self.update_status = Some(result);
                                self.update_pending = None;
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                ui.label(RichText::new("Checking for updates...").color(Color32::GRAY));
                                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                self.update_status = Some(UpdateCheck::Failed("the check stopped".into()));
                                self.update_pending = None;
                            }
                        }
                    }
                    if let Some(result) = &self.update_status {
                        let color = match result {
                            UpdateCheck::UpToDate { .. } => Color32::from_rgb(140, 220, 160),
                            UpdateCheck::Available { .. } => Color32::from_rgb(100, 180, 255),
                            UpdateCheck::Failed(_) => Color32::from_rgb(255, 180, 80),
                        };
                        ui.label(RichText::new(result.message()).color(color));
                    }

                    ui.add_space(8.0);
                    ui.heading(RichText::new("When Something Goes Wrong").strong().font(FontId::proportional(14.0)));
                    ui.horizontal(|ui| {
                        if ui.button("Open log folder").on_hover_text("What the app and its server did, with times and crash reports. No passwords, no model contents.").clicked()
                            && let Err(e) = platform::open_logs()
                        {
                            log::error!("{e}");
                        }
                        if ui.button("Copy diagnostics").on_hover_text("The end of every log, to paste into a problem report").clicked() {
                            ui.ctx().copy_text(platform::diagnostics());
                        }
                        if ui.button("Performance window").on_hover_text("Times of every frame while you work").clicked() {
                            self.open_profiler = true;
                        }
                    });
                    ui.add_space(8.0);

                    }

                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("Apply & Save").strong()).clicked() {
                            self.save_config();
                            apply_theme(ctx, &self.settings);
                            applied = Some(self.settings.clone());
                            self.settings_open = false;
                        }
                        if ui.button("Close").clicked() {
                            self.settings_open = false;
                        }
                    });
                });
            });

        if !open {
            self.settings_open = false;
        }

        applied
    }
}

impl LauncherState {
    /// Settings GPU row: every GPU by name, the one in use, and "restart required" once
    /// the choice differs from the one the app started with.
    fn draw_gpu_choice(&mut self, ui: &mut egui::Ui) {
        const AUTO: &str = "Automatic (discrete GPU first)";
        // The browser chooses the GPU.
        if !platform::IS_WEB {
            ui.horizontal(|ui| {
            ui.label("GPU:");
            egui::ComboBox::from_id_salt("gpu_adapter_combo")
                .selected_text(self.settings.gpu_adapter.as_deref().unwrap_or(AUTO))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.settings.gpu_adapter, None, AUTO);
                    for name in &self.gpu.available {
                        ui.selectable_value(&mut self.settings.gpu_adapter, Some(name.clone()), name);
                    }
                });
            });
        }
        if !self.gpu.active.is_empty() {
            ui.label(format!("In use: {} ({})", self.gpu.active, self.gpu.backend));
        }
        if let Some(note) = &self.gpu.note {
            ui.colored_label(Color32::from_rgb(255, 180, 80), note);
        }
        if self.settings.gpu_adapter != self.gpu.started_with {
            ui.colored_label(Color32::from_rgb(255, 180, 80), "GPU change: restart required (Apply & Save, then restart)");
        }
    }
}

/// Kind of per-user directory (see `user_dir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserDirKind {
    Config,
    Cache,
    Data,
}

/// Per-user base directory for `kind`, before the app folder is appended. Windows:
/// `%APPDATA%` for all three. macOS: `~/Library/Application Support` (`~/Library/Caches` for
/// the cache). Linux and other Unix: `$XDG_CONFIG_HOME` / `$XDG_CACHE_HOME` / `$XDG_DATA_HOME`,
/// else `~/.config` / `~/.cache` / `~/.local/share`. Empty or relative XDG values are ignored,
/// as the XDG spec requires.
pub fn user_dir(kind: UserDirKind) -> Option<PathBuf> {
    let home = || env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        env::var_os("APPDATA").filter(|v| !v.is_empty()).map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        let lib = home()?.join("Library");
        Some(match kind {
            UserDirKind::Cache => lib.join("Caches"),
            UserDirKind::Config | UserDirKind::Data => lib.join("Application Support"),
        })
    } else {
        let (var, fallback): (&str, &[&str]) = match kind {
            UserDirKind::Config => ("XDG_CONFIG_HOME", &[".config"]),
            UserDirKind::Cache => ("XDG_CACHE_HOME", &[".cache"]),
            UserDirKind::Data => ("XDG_DATA_HOME", &[".local", "share"]),
        };
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home().map(|h| fallback.iter().fold(h, |p, part| p.join(part))))
    }
}

/// Launcher download cache: `%APPDATA%/inventia/cache` on Windows, `<cache dir>/inventia`
/// elsewhere (`~/.cache/inventia` on Linux). Created on demand.
pub fn cache_dir() -> Option<PathBuf> {
    let base = user_dir(UserDirKind::Cache)?;
    let dir = if cfg!(windows) { base.join("inventia").join("cache") } else { base.join("inventia") };
    let _ = fs::create_dir_all(&dir);
    Some(dir)
}

/// `<config dir>/inventia/launcher_config.json` (`%APPDATA%` on Windows, `~/.config` on Linux).
pub(crate) fn config_path() -> Option<PathBuf> {
    Some(user_dir(UserDirKind::Config)?.join("inventia").join("launcher_config.json"))
}

pub fn pick_save_step_dialog(default_name: &str) -> Option<String> {
    let fname = if default_name.is_empty() {
        "inventia_part.step".to_string()
    } else if default_name.ends_with(".step") || default_name.ends_with(".stp") {
        default_name.to_string()
    } else {
        format!("{default_name}.step")
    };
    platform::save_dialog(&FileKind { title: "Export STEP", name: "STEP Model", extensions: &["step", "stp", "STEP", "STP"] }, &fname)
}

pub use platform::open_step_dialog as pick_open_step_dialog;

pub fn pick_save_dxf_dialog(default_name: &str) -> Option<String> {
    let fname = if default_name.is_empty() {
        "face_drawing.dxf".to_string()
    } else if default_name.ends_with(".dxf") || default_name.ends_with(".dwg") {
        default_name.to_string()
    } else {
        format!("{default_name}.dxf")
    };
    platform::save_dialog(&FileKind { title: "Export Planar Face to DXF / DWG", name: "CAD Drawing (*.dxf, *.dwg)", extensions: &["dxf", "dwg"] }, &fname)
}



/// Save dialog for `ClientRequest::ExportDrawing`: `<default_name>.dxf` / `.pdf`.
pub fn pick_save_drawing_dialog(default_name: &str, format: inventia_protocol::DrawingExportFormat) -> Option<String> {
    let (ext, filter) = match format {
        inventia_protocol::DrawingExportFormat::Dxf => ("dxf", "DXF drawing"),
        inventia_protocol::DrawingExportFormat::Pdf => ("pdf", "PDF document"),
    };
    let base = if default_name.trim().is_empty() { "drawing" } else { default_name.trim() };
    platform::save_dialog(&FileKind { title: "Export Drawing", name: filter, extensions: &[ext] }, &format!("{base}.{ext}"))
}

/// Outcome of an update check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate { current: String },
    Available { latest: String },
    Failed(String),
}

impl UpdateCheck {
    pub fn message(&self) -> String {
        match self {
            UpdateCheck::UpToDate { current } => format!("Inventia v{current} is up to date"),
            UpdateCheck::Available { latest } => format!("Update available {latest}"),
            UpdateCheck::Failed(why) => format!("Could not check for updates ({why})"),
        }
    }
}

/// Release manifest (`version.json`, written by `deploy/build_installer.py`): `version` and
/// the download links are read.
#[derive(Deserialize)]
struct ReleaseManifest {
    version: String,
    #[serde(default)]
    installer_url: Option<String>,
    #[serde(default)]
    portable_url: Option<String>,
}

/// Where a release can be downloaded when the manifest names no file.
pub const RELEASES_PAGE_URL: &str = "https://github.com/petrustoica/inventia/releases/latest";

/// The latest release as the manifest describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    /// `installer_url`, else `portable_url`.
    pub download_url: Option<String>,
}

/// A newer release found by the startup check, shown as a toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateNotice {
    pub latest: String,
    pub current: String,
    pub download_url: String,
}

impl UpdateNotice {
    pub fn text(&self) -> String {
        format!("Inventia {} is available (you have {}).", self.latest, self.current)
    }
}

/// Startup decision: `None` when the URL is unset (`fetch` is not called), the
/// fetch fails (offline: silent) or the release is not newer than `current`.
pub fn startup_update_notice(
    url: &str,
    current: &str,
    fetch: impl FnOnce(&str) -> Result<ReleaseInfo, String>,
) -> Option<UpdateNotice> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let release = match fetch(url) {
        Ok(r) => r,
        Err(e) => {
            log::info!("startup update check skipped: {e}");
            return None;
        }
    };
    let (latest, installed) = (parse_version(&release.version)?, parse_version(current)?);
    (latest > installed).then(|| UpdateNotice {
        latest: release.version.trim().trim_start_matches('v').to_string(),
        current: current.to_string(),
        download_url: release.download_url.unwrap_or_else(|| RELEASES_PAGE_URL.to_string()),
    })
}

/// `"1.2.3"`, `"v1.2.3"`, `"1.2.3-rc1"` -> `[1, 2, 3]` (pre-release / build suffixes are ignored).
fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// Fetches the release manifest at `url` and compares its version with `current`.
/// Blocking (network): call it off the UI thread ([`spawn_update_check`]).
pub fn check_for_updates(url: &str, current: &str) -> UpdateCheck {
    let release = match fetch_release(url) {
        Ok(r) => r,
        Err(e) => return UpdateCheck::Failed(e),
    };
    let (Some(latest), Some(installed)) = (parse_version(&release.version), parse_version(current)) else {
        return UpdateCheck::Failed(format!("invalid manifest: version {:?}", release.version));
    };
    if latest > installed {
        UpdateCheck::Available { latest: release.version.trim().trim_start_matches('v').to_string() }
    } else {
        UpdateCheck::UpToDate { current: current.to_string() }
    }
}

/// A browser always loads the version its server has.
#[cfg(target_arch = "wasm32")]
pub fn fetch_release(_url: &str) -> Result<ReleaseInfo, String> {
    Err("the web app updates with its server".into())
}

/// Fetches and parses the release manifest at `url`. Blocking (network).
#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_release(url: &str) -> Result<ReleaseInfo, String> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    let body = resp.body_mut().with_config().limit(64 * 1024).read_to_string().map_err(|e| e.to_string())?;
    let manifest: ReleaseManifest = serde_json::from_str(&body).map_err(|e| format!("invalid manifest: {e}"))?;
    let non_empty = |u: Option<String>| u.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    Ok(ReleaseInfo {
        version: manifest.version,
        download_url: non_empty(manifest.installer_url).or_else(|| non_empty(manifest.portable_url)),
    })
}

/// Runs [`check_for_updates`] on a worker thread; the Settings window polls the receiver.
pub fn spawn_update_check(url: String, current: String) -> std::sync::mpsc::Receiver<UpdateCheck> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
        let _ = tx.send(check_for_updates(&url, &current));
    });
    if let Err(e) = spawned {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(UpdateCheck::Failed(e.to_string()));
        return rx;
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;

    /// Windows keeps `%APPDATA%`; Linux follows the XDG base directories.
    #[test]
    fn user_dirs_follow_the_platform_convention() {
        #[cfg(windows)]
        {
            let appdata = env::var_os("APPDATA").map(PathBuf::from);
            assert_eq!(user_dir(UserDirKind::Config), appdata);
            assert_eq!(user_dir(UserDirKind::Data), appdata);
            assert_eq!(user_dir(UserDirKind::Cache), appdata);
        }
        #[cfg(target_os = "linux")]
        {
            let xdg = |var: &str, fallback: &str| {
                env::var_os(var)
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
            };
            assert_eq!(user_dir(UserDirKind::Config), xdg("XDG_CONFIG_HOME", ".config"));
            assert_eq!(user_dir(UserDirKind::Cache), xdg("XDG_CACHE_HOME", ".cache"));
            assert_eq!(user_dir(UserDirKind::Data), xdg("XDG_DATA_HOME", ".local/share"));
        }
    }

    /// A local HTTP server answering every request with `status` and `body`; returns its URL.
    fn serve(status: &'static str, body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 4096];
                let mut req = Vec::new();
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}/version.json")
    }

    /// The check reports what the endpoint really says.
    #[test]
    fn update_check_reports_the_endpoint_answer() {
        let missing = serve("404 Not Found", "Not Found");
        assert_eq!(check_for_updates(&missing, "1.0.0").message(), "Could not check for updates (HTTP 404)");

        let newer = serve("200 OK", r#"{"version": "1.2.0", "release_date": "2026-11-30T10:00:00Z"}"#);
        assert_eq!(check_for_updates(&newer, "1.0.0"), UpdateCheck::Available { latest: "1.2.0".into() });
        assert_eq!(check_for_updates(&newer, "1.0.0").message(), "Update available 1.2.0");

        let same = serve("200 OK", r#"{"version": "1.0.0"}"#);
        assert_eq!(check_for_updates(&same, "1.0.0"), UpdateCheck::UpToDate { current: "1.0.0".into() });
        assert_eq!(check_for_updates(&same, "1.0.0").message(), "Inventia v1.0.0 is up to date");
        assert_eq!(check_for_updates(&same, "1.10.0"), UpdateCheck::UpToDate { current: "1.10.0".into() }, "an older release is no update");

        let bad = serve("200 OK", "<html>not json</html>");
        let r = check_for_updates(&bad, "1.0.0");
        assert!(matches!(r, UpdateCheck::Failed(_)), "{r:?}");
        assert!(r.message().starts_with("Could not check for updates (invalid manifest"), "{}", r.message());

        let no_version = serve("200 OK", r#"{"version": "latest"}"#);
        assert!(matches!(check_for_updates(&no_version, "1.0.0"), UpdateCheck::Failed(_)));

        // Nothing listening.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/version.json", l.local_addr().unwrap())
        };
        assert!(matches!(check_for_updates(&closed, "1.0.0"), UpdateCheck::Failed(_)));
    }

    /// The Settings button runs the check on a worker thread and shows its answer.
    #[test]
    fn settings_check_for_updates_shows_the_answer() {
        let mut l = LauncherState::load();
        l.settings_open = true;
        l.settings.update_manifest_url = serve("404 Not Found", "");
        let mut h = UiHarness::with_size(1600.0, 1400.0);
        let mut draw = |ctx: &egui::Context| {
            l.draw_settings_modal(ctx);
        };
        h.settle(&mut draw);
        h.click_exact_text("Check for Updates", &mut draw);
        let t0 = Instant::now();
        while !h.has_text("Could not check for updates (HTTP 404)") && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.frame(Vec::new(), &mut draw);
        }
        assert!(h.has_text("Could not check for updates (HTTP 404)"), "{:?}", h.texts_with_rects());
        assert!(!h.has_text("is up to date"));
    }

    fn launcher_with_gpus() -> LauncherState {
        let mut l = LauncherState::load();
        l.settings.gpu_adapter = None;
        l.settings_open = true;
        l.gpu = GpuStatus {
            active: "NVIDIA GeForce RTX 5080 Laptop GPU".into(),
            backend: "Vulkan".into(),
            available: vec!["Intel(R) Arc(TM) Graphics".into(), "NVIDIA GeForce RTX 5080 Laptop GPU".into()],
            started_with: None,
            note: None,
        };
        l
    }

    /// Settings lists each GPU by name, shows the one in use, and a different choice
    /// says a restart is required.
    #[test]
    fn settings_list_gpus_by_name_and_ask_for_a_restart_after_a_change() {
        let mut l = launcher_with_gpus();
        let mut h = UiHarness::with_size(1280.0, 1000.0);
        let mut draw = |ctx: &egui::Context| {
            l.draw_settings_modal(ctx);
        };
        h.settle(&mut draw);
        assert!(h.has_text("In use: NVIDIA GeForce RTX 5080 Laptop GPU (Vulkan)"));
        assert!(!h.has_text("restart required"), "nothing changed yet");
        h.click_text("Automatic (discrete GPU first)", &mut draw);
        assert!(h.has_text("Intel(R) Arc(TM) Graphics"), "the list names every GPU");
        h.click_exact_text("Intel(R) Arc(TM) Graphics", &mut draw);
        assert!(h.has_text("restart required"), "{:?}", h.texts_with_rects());
        drop(draw);
        assert_eq!(l.settings.gpu_adapter.as_deref(), Some("Intel(R) Arc(TM) Graphics"));
    }

    #[test]
    fn a_gpu_fallback_note_is_shown_in_settings() {
        let mut l = launcher_with_gpus();
        l.gpu.note = Some("GPU \"Old GPU\" was not found; using NVIDIA GeForce RTX 5080 Laptop GPU".into());
        let mut h = UiHarness::with_size(1280.0, 1000.0);
        h.settle(|ctx| {
            l.draw_settings_modal(ctx);
        });
        assert!(h.has_text("was not found"));
    }

    fn release(version: &str, url: Option<&str>) -> Result<ReleaseInfo, String> {
        Ok(ReleaseInfo { version: version.into(), download_url: url.map(str::to_string) })
    }

    /// The startup decision. No URL: nothing is fetched; offline / a bad answer: silent;
    /// a newer release: its version and download link.
    #[test]
    fn startup_update_notice_decides_silently_unless_newer() {
        let mut fetched = false;
        assert_eq!(startup_update_notice("  ", "1.0.0", |_| { fetched = true; release("9.0.0", None) }), None);
        assert!(!fetched, "an unset URL is never fetched");
        assert_eq!(startup_update_notice("http://x/version.json", "1.0.0", |_| Err("offline".into())), None);
        assert_eq!(startup_update_notice("http://x/version.json", "1.2.0", |_| release("1.2.0", None)), None);
        assert_eq!(startup_update_notice("http://x/version.json", "1.10.0", |_| release("1.9.0", None)), None);
        assert_eq!(startup_update_notice("http://x/version.json", "1.0.0", |_| release("latest", None)), None);
        let n = startup_update_notice("http://x/version.json", "1.0.0", |u| {
            assert_eq!(u, "http://x/version.json");
            release("v1.2.0", Some("https://example.invalid/Inventia-Setup-x64.exe"))
        })
        .expect("a newer release is announced");
        assert_eq!(n.latest, "1.2.0");
        assert_eq!(n.download_url, "https://example.invalid/Inventia-Setup-x64.exe");
        assert!(n.text().contains("1.2.0") && n.text().contains("1.0.0"), "{}", n.text());
        let n = startup_update_notice("http://x/version.json", "1.0.0", |_| release("1.2.0", None)).unwrap();
        assert_eq!(n.download_url, RELEASES_PAGE_URL, "no link in the manifest: the releases page");
    }

    /// The startup check runs on a worker thread, once, and reads the manifest's
    /// installer link; an unset URL starts nothing.
    #[test]
    fn startup_update_check_runs_off_the_ui_thread_and_reports_a_newer_release() {
        let mut l = LauncherState::load();
        l.settings.update_manifest_url = String::new();
        l.start_startup_update_check(env!("CARGO_PKG_VERSION"));
        assert!(l.startup_update_pending.is_none(), "unset URL: no check");

        l.settings.update_manifest_url =
            serve("200 OK", r#"{"version": "999.0.0", "installer_url": "https://example.invalid/setup.exe"}"#);
        l.start_startup_update_check("1.0.0");
        assert!(l.startup_update_pending.is_some());
        let t0 = Instant::now();
        let mut notice = None;
        while notice.is_none() && t0.elapsed() < std::time::Duration::from_secs(10) {
            notice = l.poll_startup_update();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let n = notice.expect("notice from the worker");
        assert_eq!((n.latest.as_str(), n.download_url.as_str()), ("999.0.0", "https://example.invalid/setup.exe"));
        assert!(l.startup_update_pending.is_none() && l.poll_startup_update().is_none(), "reported once");

        // Offline: nothing is reported.
        l.settings.update_manifest_url = {
            let c = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/version.json", c.local_addr().unwrap())
        };
        l.start_startup_update_check("1.0.0");
        let t0 = Instant::now();
        while l.startup_update_pending.is_some() && t0.elapsed() < std::time::Duration::from_secs(10) {
            assert!(l.poll_startup_update().is_none());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(l.startup_update_pending.is_none());
    }

    /// The notice is a toast with the version and a download link that stays until
    /// dismissed.
    #[test]
    fn startup_update_toast_shows_version_and_download_link() {
        let mut cloud = crate::collab::state::CloudState::new();
        let n = UpdateNotice { latest: "1.2.0".into(), current: "1.0.0".into(), download_url: "https://example.invalid/setup.exe".into() };
        cloud.toast_link(crate::collab::state::ToastKind::Info, n.text(), n.download_url.clone());
        let mut h = UiHarness::new();
        h.settle(|ctx| crate::collab::toasts::draw_toasts(ctx, &mut cloud));
        assert!(h.has_text("1.2.0") && h.has_text("Download"), "{:?}", h.texts_with_rects());
        assert_eq!(cloud.toasts[0].link.as_deref(), Some("https://example.invalid/setup.exe"));
    }
}
