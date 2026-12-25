#![forbid(unsafe_code)]
//! Finding, downloading and installing a newer release.
//!
//! The release manifest (`version.json`) is read when the app starts and every
//! [`CHECK_EVERY`]; nothing is downloaded or installed without a click. A download counts only
//! when it comes over HTTPS and has the SHA-256 published next to it (`<file>.sha256`).
//! The Windows installer then closes Inventia, replaces it and starts it again; an AppImage is
//! replaced in place. Any other copy (portable ZIP, tar.gz, own build) gets the download page.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Duration;

use egui::{Color32, RichText};
use web_time::Instant;

use crate::platform;
use crate::widgets::WindowPlacement as _;

/// The `version.json` of the latest GitHub release (`.github/workflows/release.yml` uploads it;
/// the release has to be published, not a draft). Any other HTTPS address with the same files
/// can be set in Settings.
pub const DEFAULT_MANIFEST_URL: &str = "https://github.com/petrustoica/inventia/releases/latest/download/version.json";
/// Where a release can be downloaded by hand.
pub const RELEASES_PAGE_URL: &str = "https://github.com/petrustoica/inventia/releases/latest";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
#[cfg(not(target_arch = "wasm32"))]
const MAX_DOWNLOAD: u64 = 2 << 30;

/// How this copy of Inventia can be replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// Installed on Windows: its installer replaces it.
    Installer,
    /// The AppImage file that runs.
    AppImage(PathBuf),
    /// By hand.
    Manual,
}

impl InstallKind {
    pub fn of_this_program() -> Self {
        if cfg!(target_os = "linux")
            && let Some(file) = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file())
        {
            return Self::AppImage(file);
        }
        let installed = cfg!(windows)
            && std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("Uninstall.exe").is_file())).unwrap_or(false);
        if installed { Self::Installer } else { Self::Manual }
    }
}

/// Release manifest (`version.json`, written by `deploy/build_installer.py`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub installer_url: String,
    pub linux_appimage_url: String,
}

impl Release {
    fn number(&self) -> &str {
        self.version.trim().trim_start_matches('v')
    }

    /// Whether it is newer than `current`; an error when that cannot be told.
    fn is_newer_than(&self, current: &str) -> Result<bool, String> {
        match (parse_version(&self.version), parse_version(current)) {
            (Some(latest), Some(installed)) => Ok(latest > installed),
            _ => Err(format!("invalid manifest: version {:?}", self.version)),
        }
    }

    /// The file that replaces a copy of this kind.
    fn file_for(&self, kind: &InstallKind) -> Option<&str> {
        let url = match kind {
            InstallKind::Installer => self.installer_url.trim(),
            InstallKind::AppImage(_) => self.linux_appimage_url.trim(),
            InstallKind::Manual => "",
        };
        (!url.is_empty()).then_some(url)
    }
}

/// `"1.2.3"`, `"v1.2.3"`, `"1.2.3-rc1"` -> `[1, 2, 3]` (pre-release / build suffixes are ignored).
fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

#[derive(Default)]
struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    stop: AtomicBool,
}

enum Stage {
    Idle,
    Checking(Receiver<Result<Release, String>>),
    UpToDate,
    /// The check or the download did not work.
    Failed(String),
    Available(Release),
    Downloading(Release, Arc<Progress>, Receiver<Result<PathBuf, String>>),
    Ready(Release, PathBuf),
    /// The installer was started, or the file replaced.
    Done(String),
}

pub struct Updater {
    current: String,
    kind: InstallKind,
    dir: Option<PathBuf>,
    stage: Stage,
    last_check: Option<Instant>,
    /// Nobody asked for this check: only a newer release is worth a word.
    quiet: bool,
    window: bool,
    /// Version the user does not want to hear about again until the next start.
    later: Option<String>,
}

impl Updater {
    pub fn new(current: &str, kind: InstallKind, dir: Option<PathBuf>) -> Self {
        Self { current: current.into(), kind, dir, stage: Stage::Idle, last_check: None, quiet: true, window: false, later: None }
    }

    /// Asks `url` for the newest release, off the UI thread. `quiet` = not asked for by the user.
    pub fn check(&mut self, url: &str, quiet: bool) {
        let url = url.trim().to_string();
        if url.is_empty() || platform::IS_WEB || matches!(self.stage, Stage::Checking(_) | Stage::Downloading(..) | Stage::Ready(..) | Stage::Done(_)) {
            return;
        }
        self.last_check = Some(Instant::now());
        self.quiet = quiet;
        let (tx, rx) = channel();
        let started = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            let _ = tx.send(fetch_release(&url));
        });
        self.stage = match started {
            Ok(_) => Stage::Checking(rx),
            Err(e) => Stage::Failed(e.to_string()),
        };
    }

    /// Checks again when the last check is long ago, and takes in what the worker found. Call
    /// every frame; true = something to draw.
    pub fn poll(&mut self, url: &str) -> bool {
        if self.last_check.is_none_or(|t| t.elapsed() > CHECK_EVERY) {
            // Also when nothing can be asked: once per period is enough.
            self.last_check = Some(Instant::now());
            self.check(url, true);
        }
        let gone = || "it stopped unexpectedly".to_string();
        let next = match &self.stage {
            Stage::Checking(rx) => match rx.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Stage::Failed(gone()),
                Ok(Err(e)) => Stage::Failed(e),
                Ok(Ok(release)) => match release.is_newer_than(&self.current) {
                    Err(e) => Stage::Failed(e),
                    Ok(false) => Stage::UpToDate,
                    Ok(true) => {
                        log::info!("Inventia {} is available", release.number());
                        self.window |= !self.quiet || self.later.as_deref() != Some(release.number());
                        Stage::Available(release)
                    }
                },
            },
            Stage::Downloading(release, _, rx) => match rx.try_recv() {
                // The bar moves.
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Stage::Failed(gone()),
                Ok(Err(e)) => Stage::Failed(e),
                Ok(Ok(file)) => Stage::Ready(release.clone(), file),
            },
            _ => return false,
        };
        if let Stage::Failed(e) = &next {
            log::info!("Update: {e}");
        }
        self.stage = next;
        true
    }

    fn download(&mut self) {
        let Stage::Available(release) = &self.stage else { return };
        let (Some(url), Some(dir)) = (release.file_for(&self.kind).map(str::to_string), self.dir.clone()) else { return };
        let (release, progress, (tx, rx)) = (release.clone(), Arc::<Progress>::default(), channel());
        let p = Arc::clone(&progress);
        let started = std::thread::Builder::new().name("update-download".into()).spawn(move || {
            let _ = tx.send(download(&url, &dir, &p));
        });
        self.stage = match started {
            Ok(_) => Stage::Downloading(release, progress, rx),
            Err(e) => Stage::Failed(e.to_string()),
        };
    }

    fn install(&mut self) {
        let Stage::Ready(release, file) = &self.stage else { return };
        let result = match &self.kind {
            InstallKind::Installer => std::process::Command::new(file)
                .args(["/S", "/RESTART"])
                .spawn()
                .map(|_| "Installing: Inventia closes now and starts again by itself.".to_string())
                .map_err(|e| e.to_string()),
            InstallKind::AppImage(old) => {
                replace_file(old, file).map(|()| format!("Inventia {} is in place: close Inventia and start it again.", release.number()))
            }
            InstallKind::Manual => return,
        };
        self.stage = match result {
            Ok(message) => {
                log::info!("Update: {message}");
                Stage::Done(message)
            }
            Err(e) => Stage::Failed(format!("the update could not be installed: {e}")),
        };
    }

    /// One line for Settings; none before the first answer.
    fn message(&self) -> Option<(String, Color32)> {
        let blue = Color32::from_rgb(100, 180, 255);
        Some(match &self.stage {
            Stage::Idle => return None,
            Stage::Checking(_) => ("Checking for updates...".into(), Color32::GRAY),
            Stage::UpToDate => (format!("Inventia {} is up to date", self.current), Color32::from_rgb(140, 220, 160)),
            Stage::Failed(_) if self.quiet => return None,
            Stage::Failed(e) => (format!("The update did not work ({e})"), Color32::from_rgb(255, 180, 80)),
            Stage::Available(r) => (format!("Inventia {} is available", r.number()), blue),
            Stage::Downloading(r, ..) => (format!("Downloading Inventia {}...", r.number()), blue),
            Stage::Ready(r, _) => (format!("Inventia {} is ready to install", r.number()), blue),
            Stage::Done(m) => (m.clone(), blue),
        })
    }

    /// The part of Settings about updates.
    pub fn draw_settings(&mut self, ui: &mut egui::Ui, url: &str) {
        ui.horizontal(|ui| {
            let busy = matches!(self.stage, Stage::Checking(_) | Stage::Downloading(..) | Stage::Done(_));
            if ui.add_enabled(!busy, egui::Button::new("Check for Updates")).clicked() {
                if matches!(self.stage, Stage::Ready(..)) {
                    self.window = true;
                } else {
                    self.check(url, false);
                }
            }
            if let Some((text, color)) = self.message() {
                ui.label(RichText::new(text).color(color));
            }
            if matches!(self.stage, Stage::Available(_) | Stage::Downloading(..) | Stage::Ready(..)) && ui.button("Show").clicked() {
                self.window = true;
            }
        });
        if matches!(self.stage, Stage::Checking(_)) {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }

    /// The window about a newer release.
    pub fn draw_window(&mut self, ctx: &egui::Context) {
        if !self.window {
            return;
        }
        let (mut open, mut download, mut install, mut stop, mut later) = (true, false, false, false, false);
        egui::Window::new("Update").open(&mut open).collapsible(false).resizable(true).min_size(crate::widgets::DIALOG_MIN_SIZE).show_dialog(ctx, |ui| {
            match &self.stage {
                Stage::Available(r) => {
                    ui.label(RichText::new(format!("Inventia {} is available (you have {}).", r.number(), self.current)).strong());
                    if !r.notes.trim().is_empty() {
                        egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| ui.label(r.notes.trim()));
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if r.file_for(&self.kind).is_some() {
                            download = ui.button("Download").on_hover_text("You are asked again before it is installed").clicked();
                        } else {
                            ui.hyperlink_to("Open the download page", RELEASES_PAGE_URL);
                        }
                        later = ui.button("Later").clicked();
                    });
                }
                Stage::Downloading(r, p, _) => {
                    let (done, total) = (p.done.load(Ordering::Relaxed) as f32, p.total.load(Ordering::Relaxed) as f32);
                    ui.label(format!("Downloading Inventia {}. You can go on working.", r.number()));
                    ui.add(egui::ProgressBar::new(if total > 0.0 { done / total } else { 0.0 }).text(format!("{:.0} of {:.0} MB", done / 1e6, total / 1e6)));
                    stop = ui.button("Cancel").clicked();
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
                Stage::Ready(r, _) => {
                    ui.label(RichText::new(format!("Inventia {} is ready.", r.number())).strong());
                    let closes = matches!(self.kind, InstallKind::Installer);
                    ui.label(if closes {
                        "Installing closes Inventia, AI agents connected to it and a server hosted on this computer, then starts Inventia again. Finish an open sketch or dialog first; everything else is saved."
                    } else {
                        "It replaces the file you started. Close Inventia and start it again afterwards."
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        install = ui.button(if closes { "Close and install" } else { "Install" }).clicked();
                        later = ui.button("Later").clicked();
                    });
                }
                _ => {
                    if let Some((text, color)) = self.message() {
                        ui.label(RichText::new(text).color(color));
                    }
                }
            }
        });
        if stop && let Stage::Downloading(r, p, _) = &self.stage {
            p.stop.store(true, Ordering::Relaxed);
            self.stage = Stage::Available(r.clone());
        }
        if later && let Stage::Available(r) | Stage::Ready(r, _) = &self.stage {
            self.later = Some(r.number().to_string());
        }
        if download {
            self.quiet = false;
            self.download();
        }
        if install {
            self.install();
        }
        self.window = open && !later;
    }
}

/// Puts `new` where `old` is (another file system is possible), executable.
fn replace_file(old: &Path, new: &Path) -> Result<(), String> {
    let beside = old.with_extension("new");
    std::fs::copy(new, &beside).map_err(|e| format!("{}: {e}", beside.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&beside, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&beside, old).map_err(|e| format!("{}: {e}", old.display()))?;
    let _ = std::fs::remove_file(new);
    Ok(())
}

/// Only HTTPS, except from this computer.
#[cfg(not(target_arch = "wasm32"))]
fn agent(url: &str, whole: Duration) -> Result<ureq::Agent, String> {
    let host = url.strip_prefix("http://").and_then(|r| r.split(['/', ':']).next());
    let here = matches!(host, Some("127.0.0.1" | "localhost"));
    if !url.starts_with("https://") && !here {
        return Err("updates are only taken from https:// addresses".into());
    }
    let config = ureq::Agent::config_builder()
        .https_only(!here)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(whole))
        .http_status_as_error(false)
        .build();
    Ok(ureq::Agent::new_with_config(config))
}

#[cfg(not(target_arch = "wasm32"))]
fn get(url: &str, whole: Duration) -> Result<ureq::http::Response<ureq::Body>, String> {
    let resp = agent(url, whole)?.get(url).call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) { Ok(resp) } else { Err(format!("HTTP {status}")) }
}

/// A browser always loads the version its server has.
#[cfg(target_arch = "wasm32")]
fn fetch_release(_url: &str) -> Result<Release, String> {
    Err("the web app updates with its server".into())
}

#[cfg(target_arch = "wasm32")]
fn download(_url: &str, _dir: &Path, _progress: &Progress) -> Result<PathBuf, String> {
    Err("the web app updates with its server".into())
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_release(url: &str) -> Result<Release, String> {
    let body = get(url, Duration::from_secs(15))?.body_mut().with_config().limit(64 * 1024).read_to_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| format!("invalid manifest: {e}"))
}

/// Downloads `url` into `dir` and compares it with the SHA-256 in `<url>.sha256`.
#[cfg(not(target_arch = "wasm32"))]
fn download(url: &str, dir: &Path, progress: &Progress) -> Result<PathBuf, String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    let name = url.rsplit('/').next().unwrap_or_default();
    let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) && !name.starts_with('.');
    if !plain || !(name.ends_with(".exe") || name.ends_with(".AppImage")) {
        return Err(format!("{name:?} is not an installer"));
    }
    let sums = get(&format!("{url}.sha256"), Duration::from_secs(15))
        .and_then(|mut r| r.body_mut().with_config().limit(4096).read_to_string().map_err(|e| e.to_string()))
        .map_err(|e| format!("no checksum for {name}: {e}"))?;
    let expected = sums.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("the checksum of {name} cannot be read"));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (part, file) = (dir.join(format!("{name}.part")), dir.join(name));
    let mut resp = get(url, Duration::from_secs(3600))?;
    progress.total.store(resp.body().content_length().unwrap_or(0), Ordering::Relaxed);
    let mut from = resp.body_mut().with_config().limit(MAX_DOWNLOAD).reader();
    let mut to = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let (mut hash, mut buf) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        if progress.stop.load(Ordering::Relaxed) {
            drop(to);
            let _ = std::fs::remove_file(&part);
            return Err("cancelled".into());
        }
        let n = from.read(&mut buf).map_err(|e| format!("the download broke off: {e}"))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        to.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", part.display()))?;
        progress.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    to.sync_all().map_err(|e| e.to_string())?;
    drop(to);
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != expected {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{name} is damaged or not the published file; it was deleted"));
    }
    std::fs::rename(&part, &file).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;
    use std::collections::HashMap;
    use std::io::{Read, Write};

    /// A local HTTP server with these files; everything else is 404.
    fn serve(files: impl Fn(&str) -> HashMap<String, Vec<u8>>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let files = files(&base);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let (mut buf, mut req) = ([0u8; 4096], Vec::new());
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let path = String::from_utf8_lossy(&req).split_whitespace().nth(1).unwrap_or_default().to_string();
                let (status, body) = files.get(&path).map_or(("404 Not Found", &b""[..]), |b| ("200 OK", &b[..]));
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("{base}/version.json")
    }

    fn manifest(body: &str) -> String {
        let body = body.as_bytes().to_vec();
        serve(move |_| HashMap::from([("/version.json".to_string(), body.clone())]))
    }

    fn wait(u: &mut Updater, url: &str, over: impl Fn(&Stage) -> bool) {
        let t0 = Instant::now();
        while !over(&u.stage) {
            assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", u.message());
            u.poll(url);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn after_check(url: &str, current: &str, quiet: bool) -> Updater {
        let mut u = Updater::new(current, InstallKind::Manual, None);
        u.check(url, quiet);
        wait(&mut u, url, |s| !matches!(s, Stage::Checking(_)));
        u
    }

    #[test]
    fn a_check_says_what_the_address_really_answers() {
        let says = |url: &str, current: &str| after_check(url, current, false).message().unwrap().0;
        let gone = format!("{}x", manifest("{}"));
        assert_eq!(says(&gone, "1.0.0"), "The update did not work (HTTP 404)");
        let newer = manifest(r#"{"version": "v1.2.0"}"#);
        assert_eq!(says(&newer, "1.0.0"), "Inventia 1.2.0 is available");
        assert_eq!(says(&newer, "1.2.0"), "Inventia 1.2.0 is up to date");
        assert_eq!(says(&newer, "1.10.0"), "Inventia 1.10.0 is up to date", "an older release is no update");
        assert!(says(&manifest("<html>"), "1.0.0").contains("invalid manifest"));
        assert!(says(&manifest(r#"{"version": "latest"}"#), "1.0.0").contains("invalid manifest"));
        assert!(says("http://example.invalid/version.json", "1.0.0").contains("https://"), "never in the clear");
    }

    /// The check nobody asked for opens the window for a newer release and is silent otherwise.
    #[test]
    fn only_a_newer_release_is_worth_a_word() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/version.json", l.local_addr().unwrap())
        };
        let u = after_check(&closed, "1.0.0", true);
        assert!(!u.window && u.message().is_none(), "offline");
        assert!(!after_check(&manifest(r#"{"version": "1.0.0"}"#), "1.0.0", true).window);
        let url = manifest(r#"{"version": "1.2.0", "notes": "Faster."}"#);
        let mut u = after_check(&url, "1.0.0", true);
        let mut h = UiHarness::new();
        h.settle(|ctx| u.draw_window(ctx));
        assert!(h.has_text("Inventia 1.2.0 is available (you have 1.0.0).") && h.has_text("Faster.") && h.has_text("Open the download page"));
        h.click_exact_text("Later", |ctx| u.draw_window(ctx));
        assert!(!u.window);
        u.check(&url, true);
        wait(&mut u, &url, |s| matches!(s, Stage::Available(_)));
        assert!(!u.window, "not again for the same version");
        let mut none = Updater::new("1.0.0", InstallKind::Manual, None);
        none.poll("  ");
        assert!(matches!(none.stage, Stage::Idle), "no address: nothing is asked");
    }

    /// Download, checksum, replacing the file; a file that is not the published one is deleted.
    #[test]
    fn a_download_is_installed_only_with_the_published_checksum() {
        use sha2::{Digest, Sha256};
        let dir = std::env::temp_dir().join(format!("inventia_update_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for genuine in [true, false] {
            let program = vec![7u8; 300_000];
            let sum: String = Sha256::digest(if genuine { &program[..] } else { b"other" }).iter().map(|b| format!("{b:02x}")).collect();
            let url = serve(|base| {
                HashMap::from([
                    ("/version.json".into(), format!(r#"{{"version": "2.0.0", "linux_appimage_url": "{base}/New.AppImage"}}"#).into_bytes()),
                    ("/New.AppImage".into(), program.clone()),
                    ("/New.AppImage.sha256".into(), format!("{sum}  New.AppImage\n").into_bytes()),
                ])
            });
            let mine = dir.join("Inventia.AppImage");
            std::fs::write(&mine, b"old").unwrap();
            let mut u = Updater::new("1.0.0", InstallKind::AppImage(mine.clone()), Some(dir.join("updates")));
            u.check(&url, true);
            wait(&mut u, &url, |s| matches!(s, Stage::Available(_)));
            let mut h = UiHarness::new();
            h.settle(|ctx| u.draw_window(ctx));
            h.click_exact_text("Download", |ctx| u.draw_window(ctx));
            wait(&mut u, &url, |s| matches!(s, Stage::Ready(..) | Stage::Failed(_)));
            assert_eq!(std::fs::read(&mine).unwrap(), b"old", "nothing is installed without asking");
            h.settle(|ctx| u.draw_window(ctx));
            if genuine {
                h.click_exact_text("Install", |ctx| u.draw_window(ctx));
                assert_eq!(std::fs::read(&mine).unwrap(), program);
            } else {
                assert!(u.message().unwrap().0.contains("not the published file"), "{:?}", u.message());
                assert_eq!(std::fs::read_dir(dir.join("updates")).unwrap().count(), 0);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
