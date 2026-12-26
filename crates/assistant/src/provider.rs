//! Who answers in the chat: the services and local programs a user can connect, and the models
//! each one offers.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{self, HttpError, Request};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    OpenRouter,
    Claude,
    OpenAi,
    Gemini,
    Ollama,
    LmStudio,
    /// Any other program with an OpenAI-style address (llama.cpp, vLLM, Unsloth, ...).
    Custom,
}

impl Kind {
    pub const ONLINE: [Kind; 4] = [Kind::OpenRouter, Kind::Claude, Kind::OpenAi, Kind::Gemini];
    pub const LOCAL: [Kind; 2] = [Kind::Ollama, Kind::LmStudio];

    pub fn id(self) -> &'static str {
        match self {
            Kind::OpenRouter => "openrouter",
            Kind::Claude => "claude",
            Kind::OpenAi => "openai",
            Kind::Gemini => "gemini",
            Kind::Ollama => "ollama",
            Kind::LmStudio => "lmstudio",
            Kind::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::OpenRouter => "OpenRouter",
            Kind::Claude => "Claude",
            Kind::OpenAi => "OpenAI",
            Kind::Gemini => "Gemini",
            Kind::Ollama => "Ollama",
            Kind::LmStudio => "LM Studio",
            Kind::Custom => "Other server",
        }
    }

    /// Page where a user makes a key.
    pub fn key_page(self) -> Option<&'static str> {
        match self {
            Kind::Claude => Some("https://platform.claude.com/settings/keys"),
            Kind::OpenAi => Some("https://platform.openai.com/api-keys"),
            Kind::Gemini => Some("https://aistudio.google.com/apikey"),
            Kind::OpenRouter => Some("https://openrouter.ai/settings/keys"),
            _ => None,
        }
    }

    pub fn needs_key(self) -> bool {
        self.key_page().is_some()
    }

    pub fn is_local(self) -> bool {
        matches!(self, Kind::Ollama | Kind::LmStudio | Kind::Custom)
    }

    fn base(self) -> &'static str {
        match self {
            Kind::OpenRouter => "https://openrouter.ai/api/v1",
            Kind::Claude => "https://api.anthropic.com/v1",
            Kind::OpenAi => "https://api.openai.com/v1",
            Kind::Gemini => "https://generativelanguage.googleapis.com/v1beta/openai",
            Kind::Ollama => "http://127.0.0.1:11434",
            Kind::LmStudio => "http://127.0.0.1:1234/v1",
            Kind::Custom => "",
        }
    }
}

/// One provider with its address and key.
#[derive(Clone)]
pub struct Connection {
    pub kind: Kind,
    base: String,
    key: Option<String>,
}

/// Never prints the key.
impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Connection({:?} at {})", self.kind, self.base)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// Can look at the pictures of `view`.
    pub sees: bool,
    /// Tokens it can remember, when known.
    pub context: Option<u64>,
    /// Longest answer it can give, when known.
    pub max_output: Option<u64>,
    /// Claude: thinks when asked with `thinking: adaptive`.
    #[serde(default)]
    pub adaptive_thinking: bool,
    /// How hard it can be told to think, in the provider's words; empty = it cannot be told.
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// How long the model may take. `Normal` leaves everything to the provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pace {
    Fast,
    #[default]
    Normal,
    Thorough,
}

impl Pace {
    pub fn label(self) -> &'static str {
        match self {
            Pace::Fast => "Fast",
            Pace::Normal => "Normal",
            Pace::Thorough => "Thorough",
        }
    }
}

impl Model {
    /// What to ask for at this pace; `None` = nothing, the provider decides.
    pub(crate) fn effort(&self, pace: Pace) -> Option<&str> {
        // Without any thinking models make many more mistakes: only when there is nothing between.
        let order: &[&str] = match pace {
            Pace::Fast => &["low", "minimal", "none"],
            Pace::Normal => &[],
            Pace::Thorough => &["xhigh", "max", "high"],
        };
        order.iter().find_map(|o| self.efforts.iter().find(|e| e == o)).map(String::as_str)
    }
}

impl Connection {
    pub fn new(kind: Kind, key: Option<String>) -> Self {
        Self::at(kind, kind.base(), key)
    }

    /// The provider at another address: a local program elsewhere, or a stand-in for tests.
    pub fn at(kind: Kind, base: &str, key: Option<String>) -> Self {
        let key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        Self { kind, base: base.trim().trim_end_matches('/').to_string(), key }
    }

    /// The paces that make a difference with this model.
    pub fn paces(&self, model: &Model) -> Vec<Pace> {
        let works = |p: Pace| match p {
            Pace::Normal => true,
            Pace::Fast => self.kind == Kind::OpenRouter || model.effort(p).is_some(),
            Pace::Thorough => model.effort(p).is_some(),
        };
        let list: Vec<Pace> = [Pace::Fast, Pace::Normal, Pace::Thorough].into_iter().filter(|p| works(*p)).collect();
        if list.len() > 1 { list } else { Vec::new() }
    }

    pub(crate) fn request(&self, path: &str, body: Option<Value>) -> Request {
        let mut headers = Vec::new();
        if let Some(key) = &self.key {
            match self.kind {
                Kind::Claude => headers.push(("x-api-key", key.clone())),
                _ => headers.push(("authorization", format!("Bearer {key}"))),
            }
        }
        if self.kind == Kind::Claude {
            headers.push(("anthropic-version", "2026-10-21".to_string()));
        }
        if self.kind == Kind::OpenRouter {
            headers.push(("x-title", "Inventia".to_string()));
        }
        Request { url: format!("{}{path}", self.base), headers, body }
    }

    fn get(&self, path: &str, body: Option<Value>, timeout: Duration) -> Result<Value, HttpError> {
        http::json(self.request(path, body), timeout)
    }

    /// Models that can use tools, best choice first. Also proves that the key works. Blocking.
    pub fn models(&self) -> Result<Vec<Model>, String> {
        let wait = if self.kind.is_local() { Duration::from_secs(5) } else { Duration::from_secs(30) };
        let explained = |e: HttpError| explain(self.kind.label(), &e);
        let mut models = match self.kind {
            Kind::Claude => self.get("/models?limit=1000", None, wait).map(|v| items(&v, "data").filter_map(claude_model).collect()),
            Kind::OpenAi => self.get("/models", None, wait).map(|v| openai_models(&v)),
            Kind::Gemini => self.get("/models", None, wait).map(|v| gemini_models(&v)),
            Kind::OpenRouter => {
                // The list is public: ask about the key itself first.
                self.get("/key", None, wait).map_err(explained)?;
                self.get("/models?supported_parameters=tools", None, wait).map(|v| items(&v, "data").filter_map(openrouter_model).collect())
            }
            Kind::Ollama => self.get("/api/tags", None, wait).map(|v| self.ollama_models(&v)),
            Kind::LmStudio | Kind::Custom => self.get("/models", None, wait).map(|v| {
                let detail = if self.kind == Kind::LmStudio { self.lm_studio_details() } else { Value::Null };
                items(&v, "data").filter_map(|m| compatible_model(m, &detail)).collect()
            }),
        }
        .map_err(explained)?;
        let rank = |m: &Model| self.kind.favourites().iter().position(|f| m.id.starts_with(f)).unwrap_or(usize::MAX);
        // Stable: within a rank the provider's own order (newest first) stays.
        models.sort_by_key(rank);
        if models.is_empty() {
            return Err(match self.kind {
                Kind::Ollama => "Ollama runs, but none of its models can use tools. Get one that can, for example \"qwen3\", in the Ollama app.".into(),
                Kind::LmStudio => "LM Studio runs, but no model is loaded. Download and load one in LM Studio first.".into(),
                k => format!("{} offers no model that can use tools.", k.label()),
            });
        }
        Ok(models)
    }

    fn ollama_models(&self, tags: &Value) -> Vec<Model> {
        items(tags, "models")
            .filter_map(|m| {
                let id = m["name"].as_str()?.to_string();
                let show = self.get("/api/show", Some(json!({ "model": id })), Duration::from_secs(5)).ok()?;
                let can = |c: &str| show["capabilities"].as_array().is_some_and(|a| a.iter().any(|x| x == c));
                let context = show["model_info"].as_object().and_then(|o| o.iter().find(|(k, _)| k.ends_with(".context_length")).and_then(|(_, v)| v.as_u64()));
                let efforts = match can("thinking") {
                    // The only family that takes levels, and that always thinks.
                    true if id.starts_with("gpt-oss") => words(&["low", "high"]),
                    true => words(&["none"]),
                    false => Vec::new(),
                };
                can("tools").then(|| Model { name: id.clone(), id, sees: can("vision"), context, max_output: None, adaptive_thinking: false, efforts })
            })
            .collect()
    }

    /// LM Studio's own list, which knows what a model can do (`Null` when there is none).
    fn lm_studio_details(&self) -> Value {
        let own = Self { base: self.base.trim_end_matches("/v1").to_string(), ..self.clone() };
        own.get("/api/v0/models", None, Duration::from_secs(5)).unwrap_or(Value::Null)
    }
}

impl Kind {
    /// Offers web search and reading pages, which it carries out itself.
    pub fn has_web(self) -> bool {
        matches!(self, Kind::OpenRouter | Kind::Claude | Kind::OpenAi)
    }

    /// Models to offer first (the start of their ids).
    fn favourites(self) -> &'static [&'static str] {
        match self {
            Kind::Claude => &["claude-opus-5-6", "claude-opus-5", "claude-sonnet-5"],
            Kind::OpenAi => &["gpt-6.3-astra", "gpt-6.2", "gpt-6.1", "gpt-6"],
            Kind::Gemini => &["gemini-helium", "gemini-4", "gemini-3"],
            Kind::OpenRouter => &["anthropic/claude-opus-5", "anthropic/claude-sonnet-5", "openai/gpt-6", "google/gemini"],
            _ => &[],
        }
    }
}

fn items<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> + use<'a> {
    v[key].as_array().into_iter().flatten()
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn claude_model(m: &Value) -> Option<Model> {
    let id = m["id"].as_str()?.to_string();
    Some(Model {
        name: m["display_name"].as_str().unwrap_or(&id).to_string(),
        sees: m.pointer("/capabilities/image_input/supported").and_then(Value::as_bool).unwrap_or(true),
        context: m["max_input_tokens"].as_u64(),
        max_output: m["max_tokens"].as_u64(),
        adaptive_thinking: m.pointer("/capabilities/thinking/types/adaptive/supported").and_then(Value::as_bool).unwrap_or(false),
        efforts: ["low", "medium", "high", "xhigh", "max"].iter().filter(|e| m.pointer(&format!("/capabilities/effort/{e}/supported")) == Some(&Value::Bool(true))).map(|e| e.to_string()).collect(),
        id,
    })
}

fn openai_models(v: &Value) -> Vec<Model> {
    // The list mixes in models for sound, pictures and search; it does not say which is which.
    const OTHER: [&str; 12] = ["audio", "realtime", "image", "transcribe", "tts", "search", "instruct", "embedding", "moderation", "live", "gpt-3.5", "gpt-4-"];
    let mut list: Vec<&Value> = items(v, "data").filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with("gpt-") && !OTHER.iter().any(|o| id.contains(o)))).collect();
    list.sort_by_key(|m| std::cmp::Reverse(m["created"].as_i64().unwrap_or(0)));
    // Not in the list either: from GPT-5 on they think, except the chat ones; "pro" has one level.
    let thinks = |id: &str| id[4..].chars().next().is_some_and(|c| ('5'..='9').contains(&c)) && !id.contains("chat") && !id.contains("pro");
    let model = |id: &str| Model { efforts: if thinks(id) { words(&["low", "medium", "high"]) } else { Vec::new() }, ..plain_model(id) };
    list.iter().filter_map(|m| m["id"].as_str()).map(model).collect()
}

fn gemini_models(v: &Value) -> Vec<Model> {
    const OTHER: [&str; 8] = ["embedding", "image", "tts", "audio", "live", "omni", "robotics", "computer-use"];
    let ids = items(v, "data").filter_map(|m| m["id"].as_str()).map(|id| id.trim_start_matches("models/"));
    let mut list: Vec<Model> = ids.filter(|id| id.starts_with("gemini-") && !OTHER.iter().any(|o| id.contains(o))).map(gemini_model).collect();
    list.reverse();
    list
}

fn gemini_model(id: &str) -> Model {
    let thinks = !["gemini-1", "gemini-2.0"].iter().any(|o| id.starts_with(o));
    Model { efforts: if thinks { words(&["low", "high"]) } else { Vec::new() }, ..plain_model(id) }
}

fn plain_model(id: &str) -> Model {
    Model { id: id.to_string(), name: id.to_string(), sees: true, context: None, max_output: None, adaptive_thinking: false, efforts: Vec::new() }
}

fn openrouter_model(m: &Value) -> Option<Model> {
    let has = |v: &Value, x: &str| v.as_array().is_some_and(|a| a.iter().any(|s| s == x));
    let id = m["id"].as_str()?.to_string();
    has(&m["supported_parameters"], "tools").then(|| Model {
        name: m["name"].as_str().unwrap_or(&id).to_string(),
        sees: m.pointer("/architecture/input_modalities").is_some_and(|v| has(v, "image")),
        context: m["context_length"].as_u64(),
        max_output: None,
        adaptive_thinking: false,
        efforts: match m.pointer("/reasoning/supported_efforts") {
            Some(Value::Array(l)) => l.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            // `null` = every level is accepted; missing = it cannot be chosen.
            Some(Value::Null) => words(&["low", "medium", "high"]),
            _ => Vec::new(),
        },
        id,
    })
}

fn compatible_model(m: &Value, details: &Value) -> Option<Model> {
    let id = m["id"].as_str()?;
    let d = items(details, "data").find(|d| d["id"] == id);
    let kind = d.and_then(|d| d["type"].as_str()).unwrap_or_default();
    if kind == "embeddings" || id.contains("embed") {
        return None;
    }
    let context = d.and_then(|d| d["loaded_context_length"].as_u64().or(d["max_context_length"].as_u64()));
    Some(Model { sees: kind == "vlm", context, ..plain_model(id) })
}

/// What went wrong, in words a user can act on.
pub(crate) fn explain(who: &str, e: &HttpError) -> String {
    let (code, body) = match e {
        HttpError::Stopped => return "Stopped".into(),
        HttpError::Unreachable(why) => return format!("{who} cannot be reached: {why}"),
        HttpError::Status { code, body } => (*code, body),
    };
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    // Gemini wraps its error in a list.
    let v = if v.is_array() { v[0].clone() } else { v };
    let said = v.pointer("/error/message").or(v.get("error")).or(v.get("message")).and_then(Value::as_str).unwrap_or(body);
    let said: String = said.trim().chars().take(300).collect();
    let low = said.to_lowercase();
    let what = if low.contains("credit balance") || low.contains("insufficient_quota") || low.contains("exceeded your current quota") || code == 402 {
        format!("Your {who} account has no credit left. Add some on its website.")
    } else if low.contains("api key not valid") || matches!(code, 401 | 403) {
        format!("{who} did not accept the key.")
    } else if low.contains("prompt is too long") || low.contains("context length") || low.contains("context window") || code == 413 {
        "This chat has become too long for the model. Start a new chat; your model stays as it is.".to_string()
    } else {
        match code {
            404 => format!("{who} does not have this model."),
            429 => format!("{who} is receiving too many requests from you. Wait a moment and try again."),
            500.. => format!("{who} has a problem right now. Try again in a moment."),
            _ => format!("{who} refused the request."),
        }
    };
    if said.is_empty() { what } else { format!("{what} ({said})") }
}

/// Local programs that answer right now, with their models. Blocking, a few seconds at most.
pub fn find_local() -> Vec<(Kind, Result<Vec<Model>, String>)> {
    Kind::LOCAL
        .into_iter()
        .filter(|k| {
            let addr = if *k == Kind::Ollama { ([127, 0, 0, 1], 11434) } else { ([127, 0, 0, 1], 1234) };
            std::net::TcpStream::connect_timeout(&addr.into(), Duration::from_millis(300)).is_ok()
        })
        .map(|k| (k, Connection::new(k, None).models()))
        .collect()
}
