//! What differs between a desktop computer and a browser tab: file dialogs, stored settings,
//! downloads and the clipboard. Everything else in this crate is the same on both.
//!
//! - Exports: [`save_dialog`] answers where the node should write. In a browser that is only a
//!   file name: the node sends the file back (`ServerResponse::FileExported`) and [`save_file`]
//!   downloads it.
//! - Files to read: [`request_picture`] opens a dialog, [`take_picture`] has the answer later (a
//!   browser cannot wait for a dialog).

/// Kind of file a save dialog asks for.
pub struct FileKind<'a> {
    pub title: &'a str,
    pub name: &'a str,
    pub extensions: &'a [&'a str],
}

/// True in a browser: the node is a server elsewhere, and there are no local files.
pub const IS_WEB: bool = cfg!(target_arch = "wasm32");

pub use imp::*;

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::cell::RefCell;

    use super::FileKind;

    thread_local! {
        static PICTURE: RefCell<Option<Result<Vec<u8>, String>>> = const { RefCell::new(None) };
    }

    pub fn save_dialog(kind: &FileKind, file_name: &str) -> Option<String> {
        rfd::FileDialog::new()
            .set_title(kind.title)
            .set_file_name(file_name)
            .add_filter(kind.name, kind.extensions)
            .save_file()
            .map(|p| p.to_string_lossy().into_owned())
    }

    /// STEP file to import, as a path the local node can read.
    pub fn open_step_dialog() -> Option<String> {
        rfd::FileDialog::new()
            .add_filter("STEP Model", &["step", "stp", "STEP", "STP"])
            .pick_file()
            .map(|p| p.to_string_lossy().into_owned())
    }

    pub fn request_picture() {
        if let Some(path) = rfd::FileDialog::new().add_filter("Picture", &["png", "jpg", "jpeg", "PNG", "JPG", "JPEG"]).pick_file() {
            let read = std::fs::read(&path).map_err(|e| format!("Cannot read the picture: {e}"));
            PICTURE.with(|p| *p.borrow_mut() = Some(read));
        }
    }

    /// Pictures for the AI chat.
    pub fn pick_pictures() -> Vec<std::path::PathBuf> {
        rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "PNG", "JPG", "JPEG", "WEBP"]).pick_files().unwrap_or_default()
    }

    pub fn take_picture() -> Option<Result<Vec<u8>, String>> {
        PICTURE.with(|p| p.borrow_mut().take())
    }

    /// A node on another computer sent an export: ask where to keep it. (A local node writes
    /// the file itself.)
    pub fn save_file(name: &str, bytes: &[u8]) -> Result<(), String> {
        let path = rfd::FileDialog::new().set_file_name(name).save_file().ok_or("not saved")?;
        std::fs::write(&path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub use inventia_log::Watch;

    /// Tells the log when the window does not answer.
    pub fn watch_interface() -> Watch {
        Watch::start("The window", std::time::Duration::from_secs(2))
    }

    pub fn logs_dir() -> Option<std::path::PathBuf> {
        inventia_log::user_logs_dir()
    }

    /// Shows the log files in the file manager.
    pub fn open_logs() -> Result<(), String> {
        let dir = logs_dir().ok_or("there is no folder for logs")?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let program = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        std::process::Command::new(program).arg(&dir).spawn().map(|_| ()).map_err(|e| format!("cannot open {}: {e}", dir.display()))
    }

    /// The end of every log, to paste into a problem report.
    pub fn diagnostics() -> String {
        let head = format!("Inventia {}, {} {}\n", inventia_protocol::APP_VERSION_LABEL, std::env::consts::OS, std::env::consts::ARCH);
        head + &logs_dir().map_or_else(String::new, |d| inventia_log::recent(&d, 40_000))
    }

    pub fn load_settings() -> Option<String> {
        // Tests neither depend on this computer's settings nor change them.
        if cfg!(test) {
            return None;
        }
        std::fs::read_to_string(crate::launcher::config_path()?).ok()
    }

    pub fn store_settings(json: &str) {
        if cfg!(test) {
            return;
        }
        let Some(path) = crate::launcher::config_path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, json);
    }

    /// Browser only (the desktop signs in to remote nodes per start).
    pub fn remembers_sign_in() -> bool {
        false
    }

    pub fn remember_sign_in(_on: bool) {}

    /// Keeps a copy of a custom script in the user's data folder.
    pub fn cache_script(account: &str, uuid: &str, script: &str) {
        let dir = crate::inspector_panels::get_inventia_data_dir().join("accounts").join(account).join("custom_scripts");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{uuid}.py")), script);
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use std::cell::RefCell;
    use std::rc::Rc;

    use wasm_bindgen::prelude::*;
    use web_sys::{ClipboardEvent, HtmlAnchorElement, HtmlInputElement};

    use super::FileKind;

    const SETTINGS_KEY: &str = "inventia.settings";

    thread_local! {
        static PICTURE: RefCell<Option<Result<Vec<u8>, String>>> = const { RefCell::new(None) };
        static CLIPBOARD: RefCell<Vec<egui::Event>> = const { RefCell::new(Vec::new()) };
        static WAKE: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    }

    fn document() -> Option<web_sys::Document> {
        web_sys::window()?.document()
    }

    fn wake() {
        if let Some(w) = WAKE.with(|w| w.borrow().clone()) {
            w();
        }
    }

    /// Browsers ask for a place themselves (or use the Downloads folder): only the name is sent.
    pub fn save_dialog(_kind: &FileKind, file_name: &str) -> Option<String> {
        let plain: String = file_name.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
        Some(plain)
    }

    /// STEP imports read a file path on the node's computer: not offered in a browser.
    pub fn open_step_dialog() -> Option<String> {
        None
    }

    pub fn request_picture() {
        let Some(input) = document().and_then(|d| d.create_element("input").ok()).and_then(|e| e.dyn_into::<HtmlInputElement>().ok()) else {
            return;
        };
        input.set_type("file");
        input.set_accept("image/png,image/jpeg");
        let chosen = input.clone();
        let onchange = Closure::once_into_js(move || {
            let Some(file) = chosen.files().and_then(|f| f.get(0)) else { return };
            wasm_bindgen_futures::spawn_local(async move {
                let read = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await;
                let read = read.map(|b| js_sys::Uint8Array::new(&b).to_vec()).map_err(|_| "Cannot read the picture".to_string());
                PICTURE.with(|p| *p.borrow_mut() = Some(read));
                wake();
            });
        });
        input.set_onchange(Some(onchange.unchecked_ref()));
        input.click();
    }

    pub fn take_picture() -> Option<Result<Vec<u8>, String>> {
        PICTURE.with(|p| p.borrow_mut().take())
    }

    /// Downloads `bytes` as `name`.
    pub fn save_file(name: &str, bytes: &[u8]) -> Result<(), String> {
        let fail = |_| format!("The browser could not save {name}");
        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
        let blob = web_sys::Blob::new_with_u8_array_sequence(&parts).map_err(fail)?;
        let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(fail)?;
        let link = document().and_then(|d| d.create_element("a").ok()).and_then(|e| e.dyn_into::<HtmlAnchorElement>().ok());
        let link = link.ok_or_else(|| fail(JsValue::NULL))?;
        link.set_href(&url);
        link.set_download(name);
        link.click();
        web_sys::Url::revoke_object_url(&url).map_err(fail)
    }

    fn storage() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok()?
    }

    /// A browser tells by itself when a page does not answer.
    #[derive(Clone)]
    pub struct Watch;

    impl Watch {
        pub fn busy(&self, _what: &'static str) {}
    }

    pub fn watch_interface() -> Watch {
        Watch
    }

    pub fn open_logs() -> Result<(), String> {
        Err("the log of a page is in the browser's developer tools".into())
    }

    pub fn diagnostics() -> String {
        String::new()
    }

    pub fn load_settings() -> Option<String> {
        storage()?.get_item(SETTINGS_KEY).ok()?
    }

    pub fn store_settings(json: &str) {
        if let Some(s) = storage() {
            let _ = s.set_item(SETTINGS_KEY, json);
        }
    }

    pub fn remembers_sign_in() -> bool {
        storage().is_some_and(|s| s.get_item(inventia_client_core::REMEMBER_KEY).ok().flatten().is_some())
    }

    pub fn remember_sign_in(on: bool) {
        if let Some(s) = storage() {
            let _ = if on { s.set_item(inventia_client_core::REMEMBER_KEY, "1") } else { s.remove_item(inventia_client_core::REMEMBER_KEY) };
        }
    }

    pub fn cache_script(_account: &str, _uuid: &str, _script: &str) {}

    /// Replaces the page's loading text (`#status` in `index.html`).
    pub fn show_page_message(text: &str) {
        if let Some(e) = document().and_then(|d| d.get_element_by_id("status")) {
            e.set_text_content(Some(text));
        }
    }

    /// The first picture is coming: take the loading text away.
    pub fn hide_page_message() {
        if let Some(e) = document().and_then(|d| d.get_element_by_id("status")) {
            e.remove();
        }
    }

    /// Keeps the browser from acting on input meant for the app (scrolling, its context menu,
    /// Ctrl+S, Backspace, Tab, ...), except its own keys: clipboard, reload, tabs, developer tools.
    pub fn keep_events(canvas: &web_sys::HtmlCanvasElement) {
        let on = |name: &str, f: Closure<dyn Fn(web_sys::Event)>| {
            let _ = canvas.add_event_listener_with_callback(name, f.as_ref().unchecked_ref());
            // Lives as long as the page.
            f.forget();
        };
        on("contextmenu", Closure::new(|e: web_sys::Event| e.prevent_default()));
        on("wheel", Closure::new(|e: web_sys::Event| e.prevent_default()));
        on("mousedown", Closure::new(|e: web_sys::Event| {
            // The middle button would start the browser's scrolling mode.
            if e.dyn_ref::<web_sys::MouseEvent>().is_some_and(|m| m.button() == 1) {
                e.prevent_default();
            }
        }));
        on("keydown", Closure::new(|e: web_sys::Event| {
            let Some(k) = e.dyn_ref::<web_sys::KeyboardEvent>() else { return };
            let key = k.key().to_ascii_lowercase();
            let browser_key = if k.ctrl_key() || k.meta_key() {
                matches!(key.as_str(), "c" | "v" | "x" | "r" | "t" | "w" | "n" | "l" | "tab" | "+" | "-" | "0" | "=") || (k.shift_key() && matches!(key.as_str(), "i" | "j"))
            } else {
                matches!(key.as_str(), "f5" | "f11" | "f12")
            };
            if !browser_key {
                e.prevent_default();
            }
        }));
    }

    /// Browser clipboard and page events. The page only lets a program read the clipboard while
    /// the user pastes, so paste / copy / cut arrive as events and egui gets them from here.
    pub fn listen(on_wake: Rc<dyn Fn()>) {
        WAKE.with(|w| *w.borrow_mut() = Some(on_wake));
        let Some(doc) = document() else { return };
        let on = |name: &str, make: fn(&ClipboardEvent) -> Option<egui::Event>| {
            let f = Closure::<dyn Fn(ClipboardEvent)>::new(move |e: ClipboardEvent| {
                if let Some(ev) = make(&e) {
                    CLIPBOARD.with(|c| c.borrow_mut().push(ev));
                    e.prevent_default();
                    wake();
                }
            });
            let _ = doc.add_event_listener_with_callback(name, f.as_ref().unchecked_ref());
            // Lives as long as the page.
            f.forget();
        };
        on("paste", |e| {
            let text = e.clipboard_data()?.get_data("text").ok()?.replace("\r\n", "\n");
            (!text.is_empty()).then_some(egui::Event::Paste(text))
        });
        on("copy", |_| Some(egui::Event::Copy));
        on("cut", |_| Some(egui::Event::Cut));
    }

    pub fn take_clipboard_events() -> Vec<egui::Event> {
        CLIPBOARD.with(|c| std::mem::take(&mut *c.borrow_mut()))
    }

    pub fn write_clipboard(text: &str) {
        if let Some(w) = web_sys::window() {
            // The answer (a promise) only says whether the browser allowed it.
            let _ = w.navigator().clipboard().write_text(text);
        }
    }
}
