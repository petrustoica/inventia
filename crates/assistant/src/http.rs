//! HTTPS to a model provider. A request runs on its own thread, so "Stop" never waits for the
//! network: the caller leaves and the thread ends with the connection.

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Longest accepted line of a streamed answer, and longest plain answer.
const MAX_BYTES: u64 = 64 << 20;

#[derive(Debug)]
pub enum HttpError {
    Stopped,
    /// No answer: offline, wrong address, nothing listening, or silence for too long.
    Unreachable(String),
    Status { code: u16, body: String },
}

pub struct Request {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    /// `None` = GET.
    pub body: Option<Value>,
}

/// Keys only travel encrypted, or to a program on this computer.
pub fn check_url(url: &str) -> Result<(), String> {
    let host = |rest: &str| {
        let h = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let h = h.rsplit('@').next().unwrap_or_default().to_string();
        match h.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default().to_string(),
            None => h.split(':').next().unwrap_or_default().to_string(),
        }
    };
    if let Some(rest) = url.strip_prefix("https://") {
        return if host(rest).is_empty() { Err("the address has no host".into()) } else { Ok(()) };
    }
    let Some(rest) = url.strip_prefix("http://") else { return Err("the address must start with https:// or http://".into()) };
    let h = host(rest);
    let private = h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        std::net::IpAddr::V6(v) => v.is_loopback(),
    });
    if private { Ok(()) } else { Err("http:// only works for this computer or your local network; use https://".into()) }
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirect could carry the key to another server.
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(15)))
            .build(),
    )
}

fn open(req: Request) -> Result<ureq::Body, HttpError> {
    check_url(&req.url).map_err(HttpError::Unreachable)?;
    let sent = match &req.body {
        Some(body) => {
            let mut b = agent().post(&req.url).header("content-type", "application/json");
            for (k, v) in &req.headers {
                b = b.header(*k, v);
            }
            b.send(body.to_string().as_bytes())
        }
        None => {
            let mut b = agent().get(&req.url);
            for (k, v) in &req.headers {
                b = b.header(*k, v);
            }
            b.call()
        }
    };
    let resp = sent.map_err(|e| HttpError::Unreachable(e.to_string()))?;
    let code = resp.status().as_u16();
    let body = resp.into_body();
    if (200..300).contains(&code) {
        return Ok(body);
    }
    let mut text = String::new();
    let _ = body.into_reader().take(64 << 10).read_to_string(&mut text);
    Err(HttpError::Status { code, body: text })
}

/// One plain JSON answer. Blocking, for worker threads.
pub fn json(req: Request, timeout: Duration) -> Result<Value, HttpError> {
    let stop = AtomicBool::new(false);
    let rx = spawn(move |tx| {
        let r = open(req).and_then(|b| {
            let mut text = String::new();
            b.into_reader().take(MAX_BYTES).read_to_string(&mut text).map_err(|e| HttpError::Unreachable(e.to_string()))?;
            serde_json::from_str::<Value>(&text).map_err(|_| HttpError::Unreachable("the answer is not JSON".into()))
        });
        let _ = tx.send(r);
    });
    receive(&rx, &stop, timeout)?.unwrap_or_else(|| Err(HttpError::Unreachable("no answer".into())))
}

/// Streams the answer's lines to `line` until it ends, `line` says so (`false`), or `stop` is set.
/// `silence` = longest wait for the next line.
pub fn lines(req: Request, stop: &AtomicBool, silence: Duration, mut line: impl FnMut(&str) -> bool) -> Result<(), HttpError> {
    let rx = spawn(move |tx| {
        let mut reader = match open(req) {
            Ok(b) => BufReader::new(b.into_reader()),
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        loop {
            let mut buf = Vec::new();
            match Read::take(&mut reader, MAX_BYTES).read_until(b'\n', &mut buf) {
                Ok(0) => return,
                Ok(_) => {
                    if tx.send(Ok(String::from_utf8_lossy(&buf).trim_end().to_string())).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(HttpError::Unreachable(e.to_string())));
                    return;
                }
            }
        }
    });
    while let Some(l) = receive(&rx, stop, silence)? {
        if !line(&l?) {
            return Ok(());
        }
    }
    Ok(())
}

fn spawn<T: Send + 'static>(work: impl FnOnce(std::sync::mpsc::Sender<T>) + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    // A failed spawn drops `tx`: the receiver sees the end.
    let _ = std::thread::Builder::new().name("ai-http".into()).spawn(move || work(tx));
    rx
}

/// The next message; `None` = the sender is done.
fn receive<T>(rx: &Receiver<T>, stop: &AtomicBool, patience: Duration) -> Result<Option<T>, HttpError> {
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(HttpError::Stopped);
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(v) => return Ok(Some(v)),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) if start.elapsed() > patience => return Err(HttpError::Unreachable("it stopped answering".into())),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::check_url;

    #[test]
    fn keys_never_travel_unencrypted_over_the_internet() {
        for ok in ["https://api.example.com/v1", "http://127.0.0.1:11434", "http://localhost:1234/v1", "http://192.168.1.20:8080", "http://[::1]:80/"] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in ["http://api.example.com", "http://localhost.example.com", "http://127.0.0.1@example.com/", "ftp://x", "https://", "example.com"] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
