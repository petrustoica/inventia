#![forbid(unsafe_code)]

//! Log files shared by every program: one file per program, renewed when it is full, with
//! times, crash reports, and a note when the last run did not end by itself.
//!
//! What a log may contain: what was asked for, how long it took, sizes, ids and errors. Never
//! passwords, keys, sign-in tokens or the contents of documents.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A full file is renamed to `<name>.1.log`, that one to `<name>.2.log`, ...
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const OLD_FILES: usize = 4;

/// Where programs of this user write their logs: `INVENTIA_LOG_DIR`, else `logs` in the app's
/// data folder (`%APPDATA%\inventia`, `~/.local/share/inventia`). `None`: `INVENTIA_LOG_DIR` is
/// `off`, or there is no home folder.
pub fn user_logs_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = var("INVENTIA_LOG_DIR") {
        return (d != Path::new("off")).then_some(d);
    }
    let base = if cfg!(windows) {
        var("APPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Application Support")
    } else {
        var("XDG_DATA_HOME").filter(|p| p.is_absolute()).or_else(|| var("HOME").map(|h| h.join(".local/share")))?
    };
    Some(base.join("inventia").join("logs"))
}

/// A log file that renames itself when full. Several processes may write to the same one.
pub struct RotatingFile {
    path: PathBuf,
    file: File,
    max_bytes: u64,
}

impl RotatingFile {
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d)?;
        }
        Ok(Self { path: path.to_path_buf(), file: Self::append(path)?, max_bytes })
    }

    fn append(path: &Path) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(path)
    }

    fn old(&self, n: usize) -> PathBuf {
        self.path.with_extension(format!("{n}.log"))
    }

    fn renew(&mut self) -> io::Result<()> {
        // Another process may have done it already: then `path` is a new, small file.
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            let _ = std::fs::remove_file(self.old(OLD_FILES));
            for n in (1..OLD_FILES).rev() {
                let _ = std::fs::rename(self.old(n), self.old(n + 1));
            }
            let _ = std::fs::rename(&self.path, self.old(1));
        }
        self.file = Self::append(&self.path)?;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.file.metadata().is_ok_and(|m| m.len() >= self.max_bytes) {
            self.renew()?;
        }
        self.file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct Tee {
    file: Option<RotatingFile>,
    echo: bool,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(f) = &mut self.file {
            // A full disk must not stop the program.
            let _ = f.write_all(buf);
        }
        if self.echo {
            let _ = io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Setup<'a> {
    /// `client`, `server`, ...: the file is `<name>.log`.
    pub name: &'a str,
    pub version: &'a str,
    /// Folder of the log files; `None` = no file.
    pub dir: Option<PathBuf>,
    /// This file instead of `<dir>/<name>.log`.
    pub file: Option<PathBuf>,
    /// As in `RUST_LOG` (`info`, `warn,inventia_server=debug`).
    pub filter: &'a str,
    /// Write to stderr as well.
    pub echo: bool,
}

/// Held while the program runs. Dropped at an orderly end; a run that ends without it (a crash,
/// a kill, a power cut) is reported by the next one.
pub struct Running {
    mark: Option<(PathBuf, File)>,
    pub log_file: Option<PathBuf>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((path, file)) = self.mark.take() {
            log::info!("Ended normally");
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Starts logging, crash reports included. Without a writable folder it goes on without a file.
pub fn start(s: Setup) -> Result<Running, String> {
    let path = s.file.clone().or_else(|| s.dir.as_ref().map(|d| d.join(format!("{}.log", s.name))));
    let mut problem = None;
    let file = path.as_ref().and_then(|p| match RotatingFile::open(p, MAX_FILE_BYTES) {
        Ok(f) => Some(f),
        Err(e) => {
            problem = Some(format!("Cannot write the log file {}: {e}", p.display()));
            None
        }
    });
    // A file somebody asked for by name must work.
    if let (Some(p), true) = (&problem, s.file.is_some()) {
        return Err(p.clone());
    }
    let log_file = file.is_some().then_some(path).flatten();
    let pid = std::process::id();
    let mut b = env_logger::Builder::new();
    // What the graphics libraries say at start-up on every computer is no news.
    for module in ["wgpu_core", "wgpu_hal", "naga"] {
        b.filter_module(module, log::LevelFilter::Error);
    }
    b.parse_filters(s.filter);
    b.format(move |out, r| {
        let at = out.timestamp_millis();
        writeln!(out, "{at} {:<5} [{pid}] {}: {}", r.level(), r.target(), r.args())
    });
    b.target(env_logger::Target::Pipe(Box::new(Tee { file, echo: s.echo || problem.is_some() })));
    b.try_init().map_err(|e| e.to_string())?;
    if let Some(p) = problem {
        log::warn!("{p}");
    }
    log::info!("{} {} started ({} {}, {} processors)", s.name, s.version, std::env::consts::OS, std::env::consts::ARCH, std::thread::available_parallelism().map_or(0, |n| n.get()));
    report_panics();
    let mark = log_file.as_ref().and_then(|p| p.parent()).and_then(|d| mark_running(d, s.name));
    Ok(Running { mark, log_file })
}

/// Every panic goes to the log with the place it happened and how it got there.
fn report_panics() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".into());
        let at = info.location().map_or_else(|| "unknown place".to_string(), |l| format!("{}:{}", l.file(), l.line()));
        log::error!("CRASH in thread \"{}\" at {at}: {what}\n{}", thread.name().unwrap_or("?"), std::backtrace::Backtrace::force_capture());
    }));
}

/// Leaves a locked file while this process lives. A mark nobody holds is of a run that did not
/// end by itself.
fn mark_running(dir: &Path, name: &str) -> Option<(PathBuf, File)> {
    let prefix = format!("{name}-");
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        let file_name = e.file_name();
        let Some(pid) = file_name.to_str().and_then(|n| n.strip_prefix(&prefix)).and_then(|n| n.strip_suffix(".running")) else { continue };
        let Ok(f) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
        if f.try_lock().is_ok() {
            drop(f);
            log::warn!("The last run (process {pid}) did not end by itself: it crashed, was stopped, or the computer went off. Its last lines are above.");
            let _ = std::fs::remove_file(&path);
        }
    }
    let path = dir.join(format!("{prefix}{}.running", std::process::id()));
    let file = OpenOptions::new().create(true).truncate(true).write(true).open(&path).ok()?;
    file.try_lock().ok()?;
    Some((path, file))
}

/// The end of the newest logs in `dir`, for a problem report.
pub fn recent(dir: &Path, bytes_each: u64) -> String {
    let mut out = String::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    // `client.log`, not `client.1.log`.
    files.retain(|p| p.extension().is_some_and(|e| e == "log") && p.file_stem().is_some_and(|s| !s.to_string_lossy().contains('.')));
    files.sort();
    for p in files {
        let mut text = Vec::new();
        let read = File::open(&p).and_then(|mut f| {
            let len = f.metadata()?.len();
            f.seek(SeekFrom::Start(len.saturating_sub(bytes_each)))?;
            f.take(bytes_each).read_to_end(&mut text)
        });
        if read.is_ok() {
            let _ = writeln!(out, "=== {} ===\n{}", p.file_name().unwrap_or_default().to_string_lossy(), String::from_utf8_lossy(&text));
        }
    }
    out
}

/// Something that takes long tells the log while it lasts, not only afterwards: `watch` starts a
/// thread that looks at `busy` and reports when one thing holds the caller for `limit`.
#[derive(Clone, Default)]
pub struct Watch(Arc<Mutex<Option<(std::time::Instant, &'static str, bool)>>>);

impl Watch {
    pub fn start(who: &'static str, limit: std::time::Duration) -> Self {
        let w = Self::default();
        let seen = Arc::downgrade(&w.0);
        let _ = std::thread::Builder::new().name("watch".into()).spawn(move || {
            while let Some(busy) = seen.upgrade() {
                if let Some((since, what, told)) = busy.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
                    && since.elapsed() >= limit
                    && !*told
                {
                    *told = true;
                    log::warn!("{who} has not answered for {:.1} s, busy with: {what}", since.elapsed().as_secs_f64());
                }
                drop(busy);
                std::thread::sleep(limit / 4);
            }
        });
        w
    }

    /// `what` begins, until the answer is dropped.
    pub fn busy(&self, what: &'static str) -> Busy<'_> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((std::time::Instant::now(), what, false));
        Busy(self)
    }
}

pub struct Busy<'a>(&'a Watch);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let was = self.0.0.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some((since, what, true)) = was {
            log::warn!("It answers again; {what} took {:.1} s", since.elapsed().as_secs_f64());
        }
    }
}
