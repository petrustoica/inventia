//! Browser sign-in at OpenRouter (OAuth with PKCE): the user clicks "Allow" on its page and the
//! app gets a key, with nothing to copy. The page answers to a port that only this computer can
//! reach, open for one answer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::http::{self, HttpError, Request};
use crate::provider::explain;

/// How long the user may take in the browser (the code itself lives 10 minutes).
const PATIENCE: Duration = Duration::from_secs(600);

pub struct SignIn {
    /// Page to open in the browser.
    pub url: String,
    result: std::sync::mpsc::Receiver<Result<String, String>>,
    cancel: Arc<AtomicBool>,
}

impl SignIn {
    pub fn start() -> Result<Self, String> {
        Self::start_at("https://openrouter.ai")
    }

    /// `site`: OpenRouter, or a stand-in for tests.
    pub fn start_at(site: &str) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot wait for the browser: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let (verifier, state) = (secret()?, secret()?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = format!(
            "{site}/auth?callback_url=http%3A%2F%2Flocalhost%3A{port}%2Finventia&code_challenge={challenge}&code_challenge_method=S256&key_label=Inventia&state={state}"
        );
        let (tx, result) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (stop, site) = (cancel.clone(), site.to_string());
        std::thread::Builder::new()
            .name("ai-sign-in".into())
            .spawn(move || {
                let _ = tx.send(wait_for_code(&listener, &state, &stop).and_then(|code| exchange(&site, &code, &verifier)));
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { url, result, cancel })
    }

    /// The key or what went wrong; `None` while the user is still in the browser.
    pub fn poll(&self) -> Option<Result<String, String>> {
        match self.result.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("the sign-in ended".into())),
        }
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn secret() -> Result<String, String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

fn wait_for_code(listener: &TcpListener, state: &str, stop: &AtomicBool) -> Result<String, String> {
    let start = Instant::now();
    while start.elapsed() < PATIENCE {
        if stop.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(answer) = answer(stream, state) {
                    return answer;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err("nobody signed in".into())
}

/// Reads one browser request. `None` = not the sign-in's answer (a favicon, another program).
fn answer(mut stream: TcpStream, state: &str) -> Option<Result<String, String>> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    BufReader::new(Read::take(&stream, 8192)).read_line(&mut line).ok()?;
    let path = line.strip_prefix("GET ")?.split(' ').next()?.to_string();
    let query = path.strip_prefix("/inventia").map(|q| q.trim_start_matches('?').to_string());
    let get = |key: &str| query.as_deref()?.split('&').find_map(|p| p.strip_prefix(key)?.strip_prefix('=').map(str::to_string));
    let result = match (query.is_some(), get("code"), get("state")) {
        // The code only counts with the secret this sign-in sent along.
        (true, Some(code), Some(s)) if s == state => Some(Ok(code)),
        (true, None, _) => Some(Err("access was not allowed in the browser".to_string())),
        _ => None,
    };
    let (status, text) = match &result {
        Some(Ok(_)) => ("200 OK", "Connected. You can close this page and go back to Inventia."),
        Some(Err(_)) => ("200 OK", "Not connected. You can close this page and try again in Inventia."),
        None => ("404 Not Found", "Not found"),
    };
    let page = format!("<!doctype html><meta charset=utf-8><title>Inventia</title><p style=\"font:18px sans-serif;margin:3em\">{text}");
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
    result
}

fn exchange(site: &str, code: &str, verifier: &str) -> Result<String, String> {
    let req = Request {
        url: format!("{site}/api/v1/auth/keys"),
        headers: vec![],
        body: Some(json!({ "code": code, "code_verifier": verifier, "code_challenge_method": "S256" })),
    };
    let v = http::json(req, Duration::from_secs(30)).map_err(|e| match e {
        HttpError::Status { code: 403, .. } => "the sign-in expired; try again".to_string(),
        e => explain("OpenRouter", &e),
    })?;
    v["key"].as_str().filter(|k| !k.is_empty()).map(str::to_string).ok_or_else(|| "OpenRouter sent no key".to_string())
}
