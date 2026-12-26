//! "AI chat": the panel at the right where the user connects a model and talks to it. The
//! conversation itself runs in `inventia_assistant::chat` on its own thread and connection;
//! this file draws it and answers for the user (what is on the screen, may this script run).
//! Desktop only: the tools talk to the node on this computer.

use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Instant;

use egui::{Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText};
use inventia_assistant::chat::{Chat, Decision, Event, Place, Question};
use inventia_assistant::keys;
use inventia_assistant::provider::{Connection, Kind, Model, Pace, find_local};
use inventia_assistant::sign_in::SignIn;
use inventia_protocol::cloud::OpenTarget;
use inventia_protocol::{ClientRequest, StudioTabKind};
use serde::{Deserialize, Serialize};

use crate::assistant_pictures::{self, Picture};
use crate::launcher::LauncherState;
use crate::rpc_client::RpcClientHandle;
use crate::selection::GeomOwner;
use crate::ui_state::ClientUiState;
use crate::widgets::ACCENT;

const PROBLEM: Color32 = Color32::from_rgb(232, 86, 76);
const CAUTION: Color32 = Color32::from_rgb(230, 160, 60);

const EXAMPLES: [&str; 3] = [
    "A 60 x 40 mm plate, 5 mm thick, with a 4 mm hole in each corner",
    "Round the edges I selected by 2 mm",
    "A gear with 24 teeth, 8 mm thick, for a 6 mm shaft",
];

/// The choice kept in the settings file. The key is not in it (see `inventia_assistant::keys`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedAssistant {
    pub kind: Kind,
    /// Address of a [`Kind::Custom`] server.
    #[serde(default)]
    pub address: String,
    pub model: Model,
    #[serde(default)]
    pub pace: Pace,
    /// The model may use the internet.
    #[serde(default)]
    pub web: bool,
}

enum Entry {
    You(String, Vec<egui::TextureHandle>),
    /// What the model thought, and for how many seconds (`None` = it still does).
    Thought { text: String, seconds: Option<u64> },
    Ai(String),
    Step { text: String, running: bool, problem: Option<String>, picture: Option<egui::TextureHandle> },
    Problem { text: String, again: bool },
    Note(String),
    /// Pages the answer refers to: title, address.
    Sources(Vec<(String, String)>),
}

/// Pictures one message can take.
const MAX_PICTURES: usize = 8;
const INPUT: &str = "ai_chat_text";

/// What the model is busy with while nothing new appears.
#[derive(Clone, Copy, PartialEq)]
enum Busy {
    Waiting,
    Thinking,
    Preparing,
}

struct Connected {
    conn: Connection,
    address: String,
    models: Vec<Model>,
    model: Model,
}

/// A connection attempt on a worker thread: the connection with its models, and a note when the
/// key could not be kept.
type Attempt = Receiver<Result<(Connection, Vec<Model>, Option<String>), String>>;
type LocalPrograms = Vec<(Kind, Result<Vec<Model>, String>)>;

pub struct AssistantState {
    pub open: bool,
    node_addr: String,
    link: Option<Connected>,
    /// The connect screen is shown although a model is connected.
    choosing: bool,
    attempt: Option<(Kind, String, Attempt)>,
    /// The stored choice was looked at once.
    restored: bool,
    error: Option<String>,
    /// Provider whose key field is open.
    key_for: Option<Kind>,
    key: String,
    address: String,
    sign_in: Option<SignIn>,
    looking: Option<Receiver<LocalPrograms>>,
    local: Option<LocalPrograms>,
    chat: Option<Chat>,
    /// Document the chat is about, and the tab it works in.
    doc: Option<String>,
    chat_tab: Option<u64>,
    entries: Vec<Entry>,
    input: String,
    running: bool,
    busy: Option<(Busy, Instant)>,
    pace: Pace,
    web: bool,
    /// Whether the running chat was started with the internet: it stays that way.
    chat_web: bool,
    sources: Vec<(String, String)>,
    /// Goes with the next message.
    pictures: Vec<(Vec<u8>, egui::TextureHandle)>,
    /// Being read on worker threads.
    reading: Vec<Receiver<Result<Option<Picture>, String>>>,
    picture_error: Option<String>,
    /// Script waiting for an answer: name, code, "do not ask again" ticked.
    review: Option<(String, String, bool)>,
    tokens: (u64, u64),
}

impl AssistantState {
    pub fn new(node_addr: &str) -> Self {
        Self {
            open: false,
            node_addr: node_addr.to_string(),
            link: None,
            choosing: false,
            attempt: None,
            restored: false,
            error: None,
            key_for: None,
            key: String::new(),
            address: String::new(),
            sign_in: None,
            looking: None,
            local: None,
            chat: None,
            doc: None,
            chat_tab: None,
            entries: Vec::new(),
            input: String::new(),
            running: false,
            busy: None,
            pace: Pace::Normal,
            web: false,
            chat_web: false,
            sources: Vec::new(),
            pictures: Vec::new(),
            reading: Vec::new(),
            picture_error: None,
            review: None,
            tokens: (0, 0),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    fn new_chat(&mut self) {
        // Dropping it stops the running answer.
        self.chat = None;
        self.entries.clear();
        self.running = false;
        self.busy = None;
        self.sources.clear();
        self.review = None;
        self.tokens = (0, 0);
    }

    /// Tries `kind` with `key`, or with the stored key when none is given.
    fn connect(&mut self, kind: Kind, address: String, key: Option<String>) {
        self.error = None;
        let (tx, rx) = channel();
        let at = address.clone();
        let work = move || {
            let given = key.is_some();
            // The credential store may ask the user to unlock it: never on the interface's thread.
            let key = key.or_else(|| kind.needs_key().then(|| keys::load(kind)).flatten()).or_else(|| (kind == Kind::Custom).then(|| keys::load(kind)).flatten());
            let conn = if kind == Kind::Custom { Connection::at(kind, &at, key.clone()) } else { Connection::new(kind, key.clone()) };
            let result = conn.models().map(|models| {
                let note = key.filter(|_| given).and_then(|k| keys::store(kind, &k).err()).map(|e| format!("The key could not be saved on this computer ({e}); you will be asked again next time."));
                (conn, models, note)
            });
            let _ = tx.send(result);
        };
        match std::thread::Builder::new().name("ai-connect".into()).spawn(work) {
            Ok(_) => self.attempt = Some((kind, address, rx)),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn look_for_local(&mut self) {
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new().name("ai-local".into()).spawn(move || {
            let _ = tx.send(find_local());
        });
        self.looking = spawned.is_ok().then_some(rx);
    }

    /// Takes what the worker threads finished.
    fn poll(&mut self, ctx: &egui::Context, launcher: &mut LauncherState, rpc: &RpcClientHandle, active_tab: u64) {
        if !self.restored {
            self.restored = true;
            if let Some(s) = launcher.settings.assistant.clone() {
                self.address = s.address.clone();
                self.pace = s.pace;
                self.web = s.web;
                self.connect(s.kind, s.address, None);
            }
        }
        if let Some(r) = self.sign_in.as_ref().and_then(SignIn::poll) {
            self.sign_in = None;
            match r {
                Ok(key) => self.connect(Kind::OpenRouter, String::new(), Some(key)),
                Err(e) => self.error = Some(format!("Not signed in: {e}.")),
            }
        }
        if let Some((_, address, rx)) = &self.attempt {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(Ok((conn, models, note))) => {
                    let saved = launcher.settings.assistant.as_ref().filter(|s| s.kind == conn.kind).map(|s| s.model.id.clone());
                    let model = models.iter().find(|m| Some(&m.id) == saved.as_ref()).or(models.first()).cloned();
                    let address = address.clone();
                    self.attempt = None;
                    self.key.clear();
                    self.key_for = None;
                    self.choosing = false;
                    self.new_chat();
                    self.entries.extend(note.map(Entry::Note));
                    if let Some(model) = model {
                        self.link = Some(Connected { conn, address, models, model });
                        self.remember(launcher);
                    }
                }
                Ok(Err(e)) => {
                    self.error = Some(e);
                    self.attempt = None;
                }
                Err(TryRecvError::Disconnected) => self.attempt = None,
            }
        }
        if let Some(r) = self.looking.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.local = Some(r);
            self.looking = None;
        }
        self.reading.retain(|rx| {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return true,
                Ok(Ok(Some(p))) if self.pictures.len() < MAX_PICTURES => self.pictures.push((p.bytes, ctx.load_texture("ai_picture", p.thumb, egui::TextureOptions::LINEAR))),
                Ok(Ok(Some(_))) => self.picture_error = Some(format!("One message takes {MAX_PICTURES} pictures at most.")),
                Ok(Err(e)) => self.picture_error = Some(e),
                Ok(Ok(None)) | Err(TryRecvError::Disconnected) => {}
            }
            false
        });
        while let Some(e) = self.chat.as_ref().and_then(Chat::poll) {
            self.apply(ctx, e, rpc, active_tab);
        }
        if self.running || self.attempt.is_some() || self.sign_in.is_some() || self.looking.is_some() || !self.reading.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(99));
        }
    }

    fn sees(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.model.sees)
    }

    /// Reads a picture for the next message without holding up the window.
    fn add_picture(&mut self, read: impl FnOnce() -> Result<Option<Picture>, String> + Send + 'static) {
        self.picture_error = None;
        if !self.sees() {
            self.picture_error = Some("This model cannot see pictures. Choose another one above.".into());
            return;
        }
        let (tx, rx) = channel();
        if std::thread::Builder::new().name("ai-picture".into()).spawn(move || tx.send(read())).is_ok() {
            self.reading.push(rx);
        }
    }

    /// Ctrl+V: takes a picture from the clipboard while the user writes a message.
    pub fn paste_picture(&mut self, ctx: &egui::Context) {
        if self.open && self.sees() && ctx.memory(|m| m.has_focus(egui::Id::new(INPUT))) {
            self.add_picture(assistant_pictures::from_clipboard);
            ctx.request_repaint();
        }
    }

    fn remember(&self, launcher: &mut LauncherState) {
        launcher.settings.assistant =
            self.link.as_ref().map(|l| SavedAssistant { kind: l.conn.kind, address: l.address.clone(), model: l.model.clone(), pace: self.pace, web: self.web });
        launcher.save_config();
    }

    /// The model does something else now (`None` = something the user sees by itself).
    fn now(&mut self, busy: Option<Busy>) {
        if busy.is_some() && self.busy.map(|(b, _)| b) == busy {
            return;
        }
        if let (Some((Busy::Thinking, since)), Some(Entry::Thought { seconds, .. })) = (self.busy, self.entries.last_mut()) {
            seconds.get_or_insert(since.elapsed().as_secs());
        }
        self.busy = busy.map(|b| (b, Instant::now()));
    }

    fn apply(&mut self, ctx: &egui::Context, e: Event, rpc: &RpcClientHandle, active_tab: u64) {
        match &e {
            Event::Asked => self.now(Some(Busy::Waiting)),
            Event::Thought(_) => self.now(Some(Busy::Thinking)),
            Event::Preparing => self.now(Some(Busy::Preparing)),
            Event::Used(..) | Event::TabMade(_) | Event::Source { .. } => {}
            // Some send line breaks between their thoughts.
            Event::Text(t) if t.trim().is_empty() => {}
            _ => self.now(None),
        }
        // Below the whole answer, not between its lines.
        if matches!(e, Event::Step(_) | Event::Lookup(_) | Event::Done | Event::Stopped | Event::Failed { .. }) && !self.sources.is_empty() {
            self.entries.push(Entry::Sources(std::mem::take(&mut self.sources)));
        }
        match e {
            Event::Asked | Event::Preparing => {}
            Event::Thought(t) => match self.entries.last_mut() {
                Some(Entry::Thought { text, seconds: None }) => text.push_str(&t),
                _ if t.trim().is_empty() => {}
                _ => self.entries.push(Entry::Thought { text: t, seconds: None }),
            },
            Event::Text(t) => match self.entries.last_mut() {
                Some(Entry::Ai(all)) => all.push_str(&t),
                _ if t.trim().is_empty() => {}
                _ => self.entries.push(Entry::Ai(t)),
            },
            Event::Step(text) => self.entries.push(Entry::Step { text, running: true, problem: None, picture: None }),
            Event::Lookup(text) => self.entries.push(Entry::Step { text, running: false, problem: None, picture: None }),
            Event::Source { title, url } => {
                // The address comes from the internet: only ordinary pages are made clickable.
                let page = url.starts_with("https://") || url.starts_with("http://");
                if page && !self.sources.iter().any(|(_, u)| *u == url) {
                    self.sources.push((if title.trim().is_empty() { url.clone() } else { title }, url));
                }
            }
            Event::StepDone { problem: p, png } => {
                if let Some(Entry::Step { running, problem, picture, .. }) = self.entries.last_mut() {
                    *running = false;
                    *problem = p;
                    *picture = png.and_then(|b| image::load_from_memory(&b).ok()).map(|i| {
                        let i = i.to_rgba8();
                        let size = [i.width() as usize, i.height() as usize];
                        ctx.load_texture("ai_view", egui::ColorImage::from_rgba_unmultiplied(size, &i), egui::TextureOptions::LINEAR)
                    });
                }
            }
            Event::Review { name, code } => self.review = Some((name, code, false)),
            // Follow the assistant, unless the user went to look at another tab meanwhile.
            Event::TabMade(tab) => {
                if self.chat_tab == Some(active_tab) {
                    rpc.send(ClientRequest::SelectTab { tab_id: tab });
                }
                self.chat_tab = Some(tab);
            }
            Event::Waiting(text) => self.entries.push(Entry::Note(format!("{text} Trying again..."))),
            Event::Used(i, o) => self.tokens = (i, o),
            Event::Done => self.running = false,
            Event::Stopped => {
                self.running = false;
                self.review = None;
                self.entries.push(Entry::Note("Stopped".into()));
            }
            Event::Failed { message, again } => {
                self.running = false;
                self.entries.push(Entry::Problem { text: message, again });
            }
        }
    }

    fn send(&mut self, place: Place, screen: String) {
        let text = self.input.trim().to_string();
        let Some(link) = &self.link else { return };
        if text.is_empty() && self.pictures.is_empty() || self.running || !self.reading.is_empty() {
            return;
        }
        if self.chat.is_none() {
            match Chat::start(link.conn.clone(), link.model.clone(), self.web, &self.node_addr) {
                Ok(c) => {
                    self.chat = Some(c);
                    self.chat_web = self.web;
                }
                Err(e) => {
                    self.entries.push(Entry::Problem { text: e, again: false });
                    return;
                }
            }
        }
        if let Some(chat) = &self.chat {
            self.chat_tab = Some(place.tab_id);
            self.doc = Some(place.doc_id.clone());
            let (pictures, shown) = std::mem::take(&mut self.pictures).into_iter().unzip();
            chat.ask(Question { text: text.clone(), place, screen, pace: self.pace, pictures });
            self.entries.push(Entry::You(text, shown));
            self.picture_error = None;
            self.input.clear();
            self.running = true;
        }
    }
}

/// The top bar's button.
pub fn draw_button(ui: &mut egui::Ui, state: &mut AssistantState) {
    let label = if state.running { "AI chat ●" } else { "AI chat" };
    if ui.selectable_label(state.open, RichText::new(label).strong().color(ACCENT)).on_hover_text("Describe what you want and let an AI build or change it").clicked() {
        state.open = !state.open;
    }
}

/// What the model should know about the screen, in one line.
fn screen(s: &ClientUiState) -> String {
    let snap = &s.snapshot;
    let mut out = String::new();
    if let Some(d) = &s.cloud.open_doc {
        out += &format!("document \"{}\", ", d.name);
    }
    if let Some(t) = snap.tabs.iter().find(|t| t.id == snap.active_tab_id) {
        let kind = match t.kind {
            StudioTabKind::PartStudio => "Part Studio",
            StudioTabKind::Assembly => "Assembly",
            StudioTabKind::Drawing => "Drawing, which your tools cannot change",
            StudioTabKind::Simulation => "Simulation, which your tools cannot change",
        };
        out += &format!("tab {} \"{}\" ({kind}), {} features, {} parts", t.id, t.name, snap.features.len(), snap.parts.len());
    }
    if let Some(e) = &snap.last_error {
        out += &format!(", error shown: {e}");
    }
    let mut picked = Vec::new();
    // Mesh of the picked thing's part, and "instance n, " in an assembly.
    let owner = |o: GeomOwner| match o {
        GeomOwner::Part(id) => snap.parts.iter().find(|p| p.part_id == id).map(|p| (p, String::new())),
        GeomOwner::Instance(i) => snap.part_catalog.iter().find(|c| c.instance_id == Some(i)).map(|c| (&c.part, format!("instance {i}, "))),
    };
    for f in &s.selected_faces {
        if let Some((p, at)) = owner(f.owner) {
            picked.push(format!("{at}face {}/{}", p.part_id, f.face_id));
        }
    }
    for e in &s.selected_edges {
        if let Some((p, at)) = owner(e.owner) {
            picked.extend(p.mesh.edges.iter().filter(|x| x.edge_id == e.edge_id).map(|x| format!("{at}edge {}/{}/{}", p.part_id, x.edge_id, x.local_edge_index)));
        }
    }
    if picked.is_empty() && let Some(p) = s.selected_part_id {
        picked.push(format!("part {p}"));
    }
    out += &if picked.is_empty() { "; nothing is selected".to_string() } else { format!("; selected by the person: {}", picked.join("; ")) };
    out
}

pub fn draw_panel(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle, launcher: &mut LauncherState) {
    let mut a = std::mem::replace(&mut ui_state.assistant, AssistantState::new(""));
    if a.open || a.running {
        a.poll(ctx, launcher, rpc, ui_state.snapshot.active_tab_id);
    }
    let doc = ui_state.cloud.open_doc.as_ref().map(|d| d.doc_id.clone());
    if a.doc.is_some() && a.doc != doc {
        // Another document: the old conversation is about things that are not here.
        a.new_chat();
        a.doc = None;
    }
    if a.open {
        egui::SidePanel::right("ai_chat").default_width(340.0).width_range(280.0..=700.0).resizable(true).show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("AI chat").strong().size(15.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        a.open = false;
                    }
                    if a.link.is_some() && !a.choosing && !a.entries.is_empty() && ui.button("New chat").on_hover_text("Start over; your model stays as it is").clicked() {
                        a.new_chat();
                    }
                });
            });
            ui.separator();
            if inventia_assistant::tools::check_loopback(&a.node_addr).is_err() {
                ui.label("The AI chat works with documents opened on this computer. This window is connected to a server elsewhere.");
            } else if a.link.is_none() || a.choosing {
                draw_connect(ui, &mut a, launcher);
            } else {
                draw_chat(ui, &mut a, ui_state, launcher);
            }
        });
    }
    ui_state.assistant = a;
}

fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).strong().color(Color32::WHITE)).fill(ACCENT)
}

fn draw_connect(ui: &mut egui::Ui, a: &mut AssistantState, launcher: &mut LauncherState) {
    if a.local.is_none() && a.looking.is_none() {
        a.look_for_local();
    }
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        if let Some(l) = &a.link {
            let name = l.conn.kind.label();
            let kind = l.conn.kind;
            let mut forget = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Connected to {name}."));
                if ui.button("Back to the chat").clicked() {
                    a.choosing = false;
                }
                forget = ui.button("Disconnect").on_hover_text("Forgets the key on this computer").clicked();
            });
            if forget {
                a.new_chat();
                a.link = None;
                a.choosing = false;
                a.remember(launcher);
                a.error = keys::forget(kind).err().map(|e| format!("The key could not be removed: {e}"));
            }
            ui.separator();
        }
        if let Some((kind, ..)) = &a.attempt {
            let kind = *kind;
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Connecting to {}...", kind.label()));
                if ui.button("Cancel").clicked() {
                    a.attempt = None;
                }
            });
            return;
        }
        if let Some(s) = &a.sign_in {
            let url = s.url.clone();
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Click \"Authorize\" in your browser.");
            });
            ui.horizontal(|ui| {
                if ui.button("Open the page again").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
                if ui.button("Cancel").clicked() {
                    a.sign_in = None;
                }
            });
            return;
        }
        ui.label(RichText::new("Who should answer?").strong());
        ui.label("You use your own account, and the service charges you for what you use. It receives what you write, and the names, sizes and pictures of the open document.");
        if let Some(e) = &a.error {
            ui.add_space(4.0);
            ui.colored_label(PROBLEM, e);
        }
        ui.add_space(8.0);
        if ui.add_sized([ui.available_width(), 30.0], primary("Sign in with OpenRouter")).clicked() {
            a.error = None;
            match SignIn::start() {
                Ok(s) => {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(&s.url));
                    a.sign_in = Some(s);
                }
                Err(e) => a.error = Some(e),
            }
        }
        ui.label("Easiest: one account for Claude, GPT, Gemini and more.");
        ui.add_space(8.0);
        ui.label("Or use your own key:");
        ui.horizontal(|ui| {
            for kind in [Kind::Claude, Kind::OpenAi, Kind::Gemini] {
                if ui.add(egui::Button::new(kind.label()).selected(a.key_for == Some(kind))).clicked() {
                    a.key_for = if a.key_for == Some(kind) { None } else { Some(kind) };
                    a.key.clear();
                    a.error = None;
                }
            }
        });
        if let Some(kind) = a.key_for.filter(|k| *k != Kind::Custom) {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("1.");
                    if ui.button(format!("Open the {} key page", kind.label())).clicked()
                        && let Some(page) = kind.key_page()
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(page));
                    }
                    ui.label("and make a key. This account is separate from a chat subscription.");
                });
                ui.label("2. Paste it here:");
                let field = ui.add(egui::TextEdit::singleline(&mut a.key).password(true).hint_text("Key").desired_width(f32::INFINITY));
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let ready = !a.key.trim().is_empty();
                if (ui.add_enabled(ready, egui::Button::new("Connect")).clicked() || entered) && ready {
                    let key = a.key.trim().to_string();
                    a.connect(kind, String::new(), Some(key));
                }
                ui.label("Kept in this computer's password store.");
            });
        }
        ui.add_space(10.0);
        ui.separator();
        ui.label(RichText::new("On this computer").strong());
        ui.label("Free and private. Needs a strong graphics card, and makes more mistakes.");
        let mut use_local = None;
        match &a.local {
            None => {
                ui.weak("Looking for Ollama and LM Studio...");
            }
            Some(found) => {
                for (kind, models) in found {
                    match models {
                        Ok(m) => {
                            let what = if m.len() == 1 { "1 model".to_string() } else { format!("{} models", m.len()) };
                            if ui.button(format!("Use {} ({what})", kind.label())).clicked() {
                                use_local = Some(*kind);
                            }
                        }
                        Err(e) => {
                            ui.colored_label(CAUTION, e);
                        }
                    }
                }
                if found.is_empty() {
                    ui.label("Neither Ollama nor LM Studio is running. Install one and get a model that can use tools, for example Qwen 3.");
                }
            }
        }
        if let Some(kind) = use_local {
            a.connect(kind, String::new(), None);
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(a.looking.is_none(), egui::Button::new("Look again")).clicked() {
                a.local = None;
            }
            if ui.selectable_label(a.key_for == Some(Kind::Custom), "Other server...").on_hover_text("llama.cpp, vLLM or any program with an OpenAI-style address").clicked() {
                a.key_for = if a.key_for == Some(Kind::Custom) { None } else { Some(Kind::Custom) };
                a.key.clear();
            }
        });
        if a.key_for == Some(Kind::Custom) {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label("Address:");
                ui.add(egui::TextEdit::singleline(&mut a.address).hint_text("http://127.0.0.1:8080/v1").desired_width(f32::INFINITY));
                ui.label("Key, if it needs one:");
                ui.add(egui::TextEdit::singleline(&mut a.key).password(true).desired_width(f32::INFINITY));
                if ui.add_enabled(!a.address.trim().is_empty(), egui::Button::new("Connect")).clicked() {
                    let (address, key) = (a.address.trim().to_string(), Some(a.key.trim().to_string()).filter(|k| !k.is_empty()));
                    a.connect(Kind::Custom, address, key);
                }
            });
        }
    });
}

fn draw_chat(ui: &mut egui::Ui, a: &mut AssistantState, ui_state: &ClientUiState, launcher: &mut LauncherState) {
    draw_model_row(ui, a, launcher);
    ui.add_space(6.0);
    let place = ui_state.cloud.open_doc.as_ref().map(|d| Place {
        doc_id: d.doc_id.clone(),
        target: ui_state.cloud.open_target.clone().unwrap_or_else(|| OpenTarget::Branch(d.default_branch.clone())),
        tab_id: ui_state.snapshot.active_tab_id,
        read_only: ui_state.is_read_only(),
    });
    egui::TopBottomPanel::bottom("ai_chat_input").show_separator_line(false).show_inside(ui, |ui| {
        ui.add_space(4.0);
        if let Some(d) = a.review.as_mut().and_then(|(name, code, always)| draw_review(ui, name, code, always)) {
            if let Some(c) = &a.chat {
                c.decide(d);
            }
            a.review = None;
        }
        if let Some(sketching) = ui_state.active_sketch.as_ref().map(|_| "Finish your sketch first: the AI only sees finished ones.") {
            ui.colored_label(CAUTION, sketching);
        }
        if a.link.is_some() {
            for f in ui.ctx().input(|i| i.raw.dropped_files.clone()).into_iter().filter_map(|f| f.path) {
                a.add_picture(move || assistant_pictures::from_file(&f).map(Some));
            }
        }
        if let Some(e) = &a.picture_error {
            ui.colored_label(PROBLEM, e);
        }
        if !a.pictures.is_empty() || !a.reading.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let mut gone = None;
                for (i, (_, t)) in a.pictures.iter().enumerate() {
                    let b = egui::ImageButton::new((t.id(), t.size_vec2() * (56.0 / t.size_vec2().max_elem())));
                    if ui.add(b).on_hover_text("Click to take it out").clicked() {
                        gone = Some(i);
                    }
                }
                if !a.reading.is_empty() {
                    ui.spinner();
                }
                if let Some(i) = gone {
                    drop(a.pictures.remove(i));
                }
            });
        }
        let id = egui::Id::new(INPUT);
        crate::widgets::focus_when_opened(ui.ctx(), id);
        let field = egui::TextEdit::multiline(&mut a.input)
            .id(id)
            .hint_text("What should I build or change?")
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .return_key(Some(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)));
        let field = ui.add(field);
        let mut send = field.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
        ui.horizontal(|ui| {
            if a.running {
                if ui.button("Stop").clicked() && let Some(c) = &a.chat {
                    c.stop();
                }
                ui.spinner();
                if let Some((busy, since)) = a.busy {
                    let what = match busy {
                        Busy::Waiting => "Waiting for an answer",
                        Busy::Thinking => "Thinking",
                        Busy::Preparing => "Writing the next step",
                    };
                    ui.label(format!("{what}... {}", duration(since.elapsed().as_secs())));
                }
            } else {
                send |= ui.add_enabled(place.is_some() && a.reading.is_empty() && (!a.input.trim().is_empty() || !a.pictures.is_empty()), primary("Send")).on_hover_text("Enter sends, Shift+Enter starts a new line").clicked();
            }
            let add = ui.add_enabled(a.sees(), egui::Button::new("Add picture...")).on_hover_text("Or paste one (Ctrl+V), or drop its file on the window").on_disabled_hover_text("This model cannot see pictures");
            if add.clicked() {
                for f in crate::platform::pick_pictures() {
                    a.add_picture(move || assistant_pictures::from_file(&f).map(Some));
                }
            }
            let (sent, got) = a.tokens;
            if sent + got > 0 {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.weak(format!("{} tokens", thousands(sent + got))).on_hover_text(format!("{} sent, {} received in this chat. Services charge by tokens.", thousands(sent), thousands(got)));
                });
            }
        });
        if send && let Some(place) = place {
            a.send(place, screen(ui_state));
        }
        ui.add_space(4.0);
    });
    let mut example = None;
    let mut again = false;
    egui::CentralPanel::default().frame(egui::Frame::NONE).show_inside(ui, |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            if a.entries.is_empty() {
                ui.label("Describe a part, or select something and say what to change. For example:");
                for e in EXAMPLES {
                    if ui.add(egui::Button::new(e).wrap()).clicked() {
                        example = Some(e);
                    }
                }
                ui.add_space(4.0);
                ui.label("Undo (Ctrl+Z) takes its steps back one by one.");
            }
            let last = a.entries.len().saturating_sub(1);
            for (i, e) in a.entries.iter().enumerate() {
                ui.push_id(i, |ui| again |= draw_entry(ui, e, i == last && !a.running));
            }
        });
    });
    if let Some(e) = example {
        a.input = e.to_string();
        ui.ctx().memory_mut(|m| m.request_focus(egui::Id::new(INPUT)));
    }
    if again && let Some(c) = &a.chat {
        a.entries.pop();
        // A half answer is written again.
        while matches!(a.entries.last(), Some(Entry::Ai(_) | Entry::Thought { .. } | Entry::Sources(_))) {
            a.entries.pop();
        }
        c.go_on(a.pace);
        a.running = true;
    }
}

fn draw_model_row(ui: &mut egui::Ui, a: &mut AssistantState, launcher: &mut LauncherState) {
    let Some(link) = &mut a.link else { return };
    let mut chosen = None;
    let mut change = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            change = ui.button("Change...").on_hover_text("Use another service, or disconnect").clicked();
            egui::ComboBox::from_id_salt("ai_model").width(ui.available_width() - 8.0).truncate().selected_text(format!("{}: {}", link.conn.kind.label(), link.model.name)).show_ui(ui, |ui| {
                for m in &link.models {
                    if ui.selectable_label(m.id == link.model.id, &m.name).on_hover_text("Another model starts a new chat").clicked() && m.id != link.model.id {
                        chosen = Some(m.clone());
                    }
                }
            });
        });
    });
    let paces = link.conn.paces(&link.model);
    let mut pace = a.pace;
    if !paces.is_empty() {
        ui.horizontal(|ui| {
            ui.label("Speed:");
            for p in paces {
                let what = match (p, link.conn.kind) {
                    (Pace::Fast, Kind::OpenRouter) => "Thinks less and uses the fastest computers OpenRouter has, which can cost more. Makes more mistakes on difficult parts.",
                    (Pace::Fast, _) => "Thinks less. Makes more mistakes on difficult parts.",
                    (Pace::Normal, _) => "The model's own setting",
                    (Pace::Thorough, _) => "Thinks as long as it can: slower, and uses more tokens",
                };
                ui.selectable_value(&mut pace, p, p.label()).on_hover_text(format!("{what}. Counts from your next message.").replace("..", "."));
            }
        });
    }
    let mut web = a.web;
    if link.conn.kind.has_web() {
        ui.checkbox(&mut web, "Internet").on_hover_text("Lets the model search the internet and read pages and PDF files, such as datasheets. The service charges a little for each search. Pages are written by strangers: read a script before you run it.");
        if a.chat.is_some() && a.chat_web != web {
            ui.weak(if web { "On from the next chat: click \"New chat\"." } else { "Off from the next chat: click \"New chat\"." });
        }
    }
    if !link.model.sees {
        ui.weak("This model cannot see pictures, so it checks its work by sizes only.");
    }
    if let Some(m) = chosen {
        link.model = m;
        a.new_chat();
        a.remember(launcher);
    }
    if pace != a.pace || web != a.web {
        a.pace = pace;
        a.web = web;
        a.remember(launcher);
    }
    if change {
        a.choosing = true;
        a.error = None;
        a.local = None;
    }
}

/// `true` = "Try again" was clicked.
fn draw_entry(ui: &mut egui::Ui, e: &Entry, last: bool) -> bool {
    let mut again = false;
    match e {
        Entry::You(t, pictures) => {
            ui.add_space(6.0);
            egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(6.0).inner_margin(8.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if !t.is_empty() {
                    ui.label(t);
                }
                if !pictures.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for p in pictures {
                            ui.image((p.id(), p.size_vec2()));
                        }
                    });
                }
            });
            ui.add_space(4.0);
        }
        Entry::Ai(t) => rich(ui, t),
        // Its last lines while it thinks; all of it afterwards, for who wants to read it.
        Entry::Thought { text, seconds: None } => {
            let from = text.char_indices().rev().nth(400).map_or(0, |(i, _)| i);
            let tail = printable(&text[from..]);
            ui.add(egui::Label::new(RichText::new(if from > 0 { format!("...{tail}") } else { tail }).weak().italics()).wrap());
        }
        Entry::Thought { text, seconds: Some(s) } => {
            egui::CollapsingHeader::new(RichText::new(format!("Thought for {}", duration(*s))).weak()).id_salt("thought").show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(260.0).auto_shrink([false, true]).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(printable(text)).weak()).wrap());
                });
            });
        }
        Entry::Step { text, running, problem, picture } => {
            ui.horizontal_top(|ui| {
                if *running {
                    ui.add(egui::Spinner::new().size(12.0));
                } else {
                    ui.colored_label(if problem.is_some() { CAUTION } else { Color32::from_rgb(46, 204, 113) }, "●");
                }
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(text).wrap());
                    if let Some(p) = problem {
                        let short: String = p.chars().take(160).collect();
                        let short = if short.len() < p.len() { format!("{short}...") } else { short };
                        ui.add(egui::Label::new(RichText::new(short).color(CAUTION)).wrap()).on_hover_text(p);
                    }
                });
            });
            if let Some(p) = picture {
                let size = p.size_vec2();
                let w = ui.available_width().min(260.0);
                ui.image((p.id(), size * (w / size.x)));
            }
        }
        Entry::Problem { text, again: may } => {
            ui.colored_label(PROBLEM, text);
            again = *may && last && ui.button("Try again").clicked();
        }
        Entry::Note(t) => {
            ui.weak(t);
        }
        Entry::Sources(list) => {
            ui.weak("Sources:");
            for (title, url) in list {
                let short: String = printable(title).chars().take(70).collect();
                ui.hyperlink_to(short, url).on_hover_text(url);
            }
        }
    }
    again
}

/// The card that asks before new Python code runs. It stays above the text field, so the
/// buttons are always in view.
fn draw_review(ui: &mut egui::Ui, name: &str, code: &str, always: &mut bool) -> Option<Decision> {
    let mut out = None;
    egui::Frame::group(ui.style()).stroke(egui::Stroke::new(1.0_f32, CAUTION)).show(ui, |ui| {
        ui.label(RichText::new(format!("Run this Python script? \"{name}\"")).strong());
        ui.label("It makes the shape, but a script can also read and change your files. It should only import inventia_py and math.");
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        // Whole lines, and never so high that the buttons leave the window.
        let rows = (ui.ctx().screen_rect().height() * 0.4 / row).floor().clamp(6.0, 22.0);
        egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            let style = egui::style::ScrollStyle::solid();
            let bar = style.bar_width + style.bar_inner_margin + style.bar_outer_margin;
            ui.spacing_mut().scroll = style;
            egui::ScrollArea::both().id_salt("ai_script").max_height(rows * row + bar).auto_shrink([false, true]).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(code.trim_end()).monospace()).extend());
            });
        });
        ui.label(format!("{} lines", code.trim_end().lines().count()));
        ui.checkbox(always, "Do not ask again in this chat");
        ui.horizontal(|ui| {
            if ui.add(primary("Run")).clicked() {
                out = Some(if *always { Decision::RunAll } else { Decision::Run });
            }
            if ui.button("Do not run").clicked() {
                out = Some(Decision::Refuse);
            }
        });
    });
    ui.add_space(4.0);
    out
}

/// The fonts have no emoji.
fn printable(text: &str) -> String {
    text.trim().chars().filter(|c| (*c as u32) < 0x1_F000 && !matches!(*c as u32, 0xFE00..=0xFE0F | 0x200D)).collect()
}

fn duration(seconds: u64) -> String {
    if seconds < 60 { format!("{seconds} s") } else { format!("{} min {} s", seconds / 60, seconds % 60) }
}

/// The little Markdown that models use: bold, headings, lists, code.
fn rich(ui: &mut egui::Ui, text: &str) {
    for line in printable(text).lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            continue;
        }
        let heading = trimmed.starts_with('#');
        let body = if heading { trimmed.trim_start_matches('#').trim_start() } else { trimmed };
        let (bullet, body) = match body.strip_prefix("- ").or(body.strip_prefix("* ")) {
            Some(b) => (true, b),
            None => (false, body),
        };
        if body.is_empty() {
            ui.add_space(4.0);
            continue;
        }
        let mut job = egui::text::LayoutJob::default();
        if bullet {
            RichText::new("  • ").append_to(&mut job, ui.style(), egui::FontSelection::Default, Align::Center);
        }
        for (i, piece) in body.split("**").enumerate() {
            for (k, part) in piece.split('`').enumerate() {
                let mut t = RichText::new(part);
                if heading || i % 2 == 1 {
                    t = t.strong();
                }
                if k % 2 == 1 {
                    t = t.code();
                }
                t.append_to(&mut job, ui.style(), egui::FontSelection::Default, Align::Center);
            }
        }
        ui.add(egui::Label::new(job).wrap());
    }
}

fn thousands(n: u64) -> String {
    if n < 1000 { n.to_string() } else { format!("{:.0}k", n as f64 / 1000.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;

    struct Bench {
        ui: ClientUiState,
        launcher: LauncherState,
        rpc: RpcClientHandle,
        h: UiHarness,
    }

    impl Bench {
        /// The open panel, without the stored choice, keys or programs of this computer.
        fn new() -> Self {
            let mut ui = ClientUiState::new("127.0.0.1:9099");
            ui.assistant.open = true;
            ui.assistant.restored = true;
            ui.assistant.local = Some(Vec::new());
            let mut launcher = LauncherState::load();
            launcher.in_launcher = false;
            launcher.settings.assistant = None;
            Self { ui, launcher, rpc: RpcClientHandle::detached_for_test(), h: UiHarness::new() }
        }

        fn connected() -> Self {
            let mut b = Self::new();
            let model = Model { id: "m".into(), name: "Clever 1".into(), sees: true, context: None, max_output: None, adaptive_thinking: false, efforts: vec!["low".into(), "high".into()] };
            b.ui.assistant.link = Some(Connected { conn: Connection::new(Kind::Claude, Some("secret".into())), address: String::new(), models: vec![model.clone()], model });
            b
        }

        fn apply(&mut self, e: Event) {
            let ctx = self.h.ctx().clone();
            self.ui.assistant.apply(&ctx, e, &self.rpc, 1);
        }

        fn draw(&mut self) {
            let Self { ui, launcher, rpc, h } = self;
            h.settle(|ctx| draw_panel(ctx, ui, rpc, launcher));
        }

        fn click(&mut self, text: &str) {
            let Self { ui, launcher, rpc, h } = self;
            h.click_exact_text(text, |ctx| draw_panel(ctx, ui, rpc, launcher));
        }
    }

    #[test]
    fn connecting_offers_every_way_and_hides_the_key() {
        let mut b = Bench::new();
        b.draw();
        for t in ["Sign in with OpenRouter", "Claude", "OpenAI", "Gemini", "Other server..."] {
            assert!(b.h.find_exact(t).is_some(), "{t}");
        }
        assert!(b.h.has_text("Neither Ollama nor LM Studio is running"));
        b.click("Gemini");
        assert!(b.h.find_exact("Open the Gemini key page").is_some());
        b.ui.assistant.key = "my-secret-key".into();
        b.draw();
        assert!(!b.h.has_text("my-secret-key"));
        // A click on another service does not carry the key along.
        b.click("Claude");
        assert!(b.ui.assistant.key.is_empty());
    }

    #[test]
    fn the_steps_and_problems_of_an_answer_are_shown() {
        let mut b = Bench::connected();
        b.draw();
        assert!(b.h.has_text("Clever 1") && b.h.has_text("Describe a part"));
        b.click(EXAMPLES[0]);
        assert_eq!(b.ui.assistant.input, EXAMPLES[0]);
        b.ui.assistant.running = true;
        b.apply(Event::Text("I will draw **the plate**".into()));
        b.apply(Event::Text(" first.".into()));
        b.apply(Event::Step("Sketch \"Plate\"".into()));
        b.apply(Event::StepDone { problem: None, png: None });
        b.apply(Event::Used(12_300, 200));
        b.draw();
        assert!(b.h.has_text("I will draw the plate first.") && b.h.has_text("Sketch \"Plate\"") && b.h.has_text("12k tokens"));
        assert!(b.h.find_exact("Stop").is_some() && b.h.find_exact("Send").is_none());
        b.apply(Event::Failed { message: "Claude has a problem right now.".into(), again: true });
        b.draw();
        assert!(b.h.has_text("Claude has a problem right now.") && b.h.find_exact("Try again").is_some());
        assert!(!b.ui.assistant.running);
    }

    #[test]
    fn thoughts_are_shown_live_and_folded_away_afterwards() {
        let mut b = Bench::connected();
        b.ui.assistant.running = true;
        b.apply(Event::Asked);
        b.draw();
        assert!(b.h.has_text("Waiting for an answer... 0 s"));
        b.apply(Event::Thought("The plate needs".into()));
        b.apply(Event::Text("\n".into()));
        b.apply(Event::Thought(" four holes".into()));
        b.draw();
        assert!(b.h.has_text("Thinking... 0 s") && b.h.has_text("The plate needs four holes"));
        b.apply(Event::Preparing);
        b.draw();
        assert!(b.h.has_text("Writing the next step... 0 s") && b.h.has_text("Thought for 0 s") && !b.h.has_text("four holes"));
        b.apply(Event::Step("Sketch".into()));
        b.draw();
        assert!(!b.h.has_text("Writing the next step"), "the step has its own sign");
        // A provider that hides the words still shows that the model thinks.
        b.apply(Event::Asked);
        b.apply(Event::Thought(String::new()));
        b.draw();
        assert!(b.h.has_text("Thinking... 0 s"));
        b.apply(Event::Done);
        b.draw();
        assert!(!b.h.has_text("Thinking"));
        assert_eq!(b.ui.assistant.entries.len(), 2);
        assert_eq!((duration(59), duration(125)), ("59 s".into(), "2 min 5 s".into()));
    }

    #[test]
    fn pictures_go_with_the_next_message() {
        let mut b = Bench::connected();
        let picture = || Picture { bytes: vec![1], thumb: egui::ColorImage::new([96, 64], Color32::RED) };
        let settle = |b: &mut Bench| {
            for _ in 0..200 {
                b.draw();
                if b.ui.assistant.reading.is_empty() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("still reading");
        };
        for _ in 0..=MAX_PICTURES {
            b.ui.assistant.add_picture(move || Ok(Some(picture())));
        }
        settle(&mut b);
        assert_eq!(b.ui.assistant.pictures.len(), MAX_PICTURES);
        assert!(b.h.has_text("8 pictures at most"));
        b.ui.assistant.add_picture(|| Err("\"a.step\" is not a picture".into()));
        settle(&mut b);
        assert!(b.h.has_text("is not a picture"));
        // A model that cannot see gets none.
        b.ui.assistant.pictures.clear();
        b.ui.assistant.link.as_mut().unwrap().model.sees = false;
        b.ui.assistant.add_picture(move || Ok(Some(picture())));
        settle(&mut b);
        assert!(b.ui.assistant.pictures.is_empty() && b.h.has_text("cannot see pictures. Choose another"));
    }

    #[test]
    fn the_internet_is_off_until_ticked_and_its_sources_are_listed() {
        let mut b = Bench::connected();
        b.draw();
        assert!(!b.ui.assistant.web);
        b.click("Internet");
        assert!(b.ui.assistant.web && b.launcher.settings.assistant.as_ref().unwrap().web);
        b.ui.assistant.running = true;
        b.apply(Event::Lookup("Searching the internet: 608 bearing".into()));
        b.apply(Event::Text("It is 22 mm".into()));
        for url in ["https://example.com/608.pdf", "https://example.com/608.pdf", "file:///C:/secret"] {
            b.apply(Event::Source { title: "608 datasheet".into(), url: url.into() });
        }
        b.apply(Event::Text(" wide.".into()));
        b.apply(Event::Done);
        b.draw();
        assert!(b.h.has_text("608 bearing") && b.h.has_text("It is 22 mm wide.") && b.h.find_exact("608 datasheet").is_some());
        assert!(matches!(b.ui.assistant.entries.last(), Some(Entry::Sources(l)) if l.len() == 1));
        // Local programs have no search of their own.
        b.ui.assistant.link.as_mut().unwrap().conn = Connection::new(Kind::Ollama, None);
        b.draw();
        assert!(b.h.find_exact("Internet").is_none());
    }

    #[test]
    fn the_speed_is_offered_where_it_works_and_remembered() {
        let mut b = Bench::connected();
        b.draw();
        b.click("Fast");
        assert_eq!(b.ui.assistant.pace, Pace::Fast);
        assert_eq!(b.launcher.settings.assistant.as_ref().unwrap().pace, Pace::Fast);
        b.ui.assistant.link.as_mut().unwrap().model.efforts.clear();
        b.draw();
        assert!(b.h.find_exact("Fast").is_none() && b.h.find_exact("Thorough").is_none());
    }

    #[test]
    fn a_script_is_shown_with_its_code_before_it_runs() {
        let mut b = Bench::connected();
        b.ui.assistant.running = true;
        b.apply(Event::Review { name: "Gear".into(), code: "import inventia_py as cad\ncad.extrude(tooth, 8)".into() });
        b.draw();
        assert!(b.h.has_text("Run this Python script? \"Gear\"") && b.h.has_text("cad.extrude(tooth, 8)"));
        assert!(b.ui.assistant.review.is_some());
        b.click("Do not run");
        assert!(b.ui.assistant.review.is_none(), "answered");
        b.apply(Event::Review { name: "Long".into(), code: "x = 1\n".repeat(300) });
        b.draw();
        b.draw();
        assert!(b.h.has_text("300 lines"));
        // However long the script is, the answer stays within reach.
        let bottom = |t: &str| b.h.find_exact(t).unwrap_or_else(|| panic!("{t} is not shown")).bottom();
        assert!(bottom("Run") < bottom("Stop") && bottom("Do not run") < bottom("Stop") && bottom("Stop") < 800.0);
    }

    #[test]
    fn a_new_tab_of_the_assistant_opens_only_while_the_user_watches() {
        let mut b = Bench::connected();
        b.ui.assistant.chat_tab = Some(1);
        b.apply(Event::TabMade(7));
        assert!(b.rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::SelectTab { tab_id: 7 })));
        // The user is in tab 1 now, the assistant in tab 7.
        b.apply(Event::TabMade(8));
        assert!(b.rpc.take_queued().0.is_empty());
    }

    #[test]
    fn the_model_is_told_what_is_selected() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        assert!(screen(&ui).contains("nothing is selected"));
        ui.snapshot.parts.push(crate::measure::tests::plate_part());
        ui.selected_faces.push(crate::selection::FaceKey::part(1, 7));
        ui.selected_edges.push(crate::selection::EdgeKey::part(1, 3));
        assert!(screen(&ui).ends_with("selected by the person: face 1/7; edge 1/3/0"), "{}", screen(&ui));
    }
}
