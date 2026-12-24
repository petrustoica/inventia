//! Small node utilities: time formatting, data directories, a tiny LRU.
#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::path::PathBuf;

/// This machine's address on its default route (what other computers on the LAN usually reach),
/// found without sending anything (a UDP `connect` only picks the route). `None` offline.
pub fn primary_lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// UTC calendar fields for a UNIX time in milliseconds: (year, month, day, hour, minute, second).
pub fn utc_fields(ms: i64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = ms.div_euclid(1000);
    let sec = secs.rem_euclid(60);
    let min = (secs / 60).rem_euclid(60);
    let hour = (secs / 3600).rem_euclid(24);
    let days = secs.div_euclid(86400);
    // Julian day -> Gregorian (Fliegel & Van Flandern).
    let l = days + 68569 + 2440588;
    let n = 4 * l / 146097;
    let l = l - (146097 * n + 3) / 4;
    let i = 4000 * (l + 1) / 1461001;
    let l = l - 1461 * i / 4 + 31;
    let j = 80 * l / 2447;
    let day = l - 2447 * j / 80;
    let l = j / 11;
    let month = j + 2 - 12 * l;
    let year = 100 * (n - 49) + i + l;
    (year, month, day, hour, min, sec)
}

/// `YYYY-MM-DD hh:mm:ss` (UTC).
pub fn format_timestamp_ms(ms: i64) -> String {
    let (y, mo, d, h, mi, s) = utc_fields(ms);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

/// `yyyymmdd-hhmm` (UTC) for generated branch names.
pub fn compact_timestamp_ms(ms: i64) -> String {
    let (y, mo, d, h, mi, _) = utc_fields(ms);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}")
}

pub fn now_ms() -> i64 {
    inventia_vault::now_ms()
}

/// Per-user application data dir for the node vault:
/// Windows `%APPDATA%/inventia/node`, macOS `~/Library/Application Support/inventia/node`,
/// Linux `$XDG_DATA_HOME/inventia/node` or `~/.local/share/inventia/node`.
pub fn default_node_data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library").join("Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("inventia").join("node")
}

/// Minimal LRU map (capacity in entries).
pub struct Lru<K, V> {
    cap: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), map: HashMap::new(), order: VecDeque::new() }
    }

    pub fn get(&mut self, k: &K) -> Option<V> {
        let v = self.map.get(k).cloned()?;
        if let Some(pos) = self.order.iter().position(|x| x == k) {
            self.order.remove(pos);
        }
        self.order.push_back(k.clone());
        Some(v)
    }

    pub fn put(&mut self, k: K, v: V) {
        if self.map.insert(k.clone(), v).is_some()
            && let Some(pos) = self.order.iter().position(|x| x == &k) {
                self.order.remove(pos);
            }
        self.order.push_back(k);
        while self.map.len() > self.cap {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting() {
        // 2026-11-13 10:20:30 UTC
        let ms = 1_794_565_230_000;
        assert_eq!(format_timestamp_ms(ms), "2026-11-13 10:20:30");
        assert_eq!(compact_timestamp_ms(ms), "20261113-1020");
    }

    #[test]
    fn lru_evicts_oldest() {
        let mut l = Lru::new(2);
        l.put(1, "a");
        l.put(2, "b");
        assert_eq!(l.get(&1), Some("a"));
        l.put(3, "c");
        assert_eq!(l.get(&2), None);
        assert_eq!(l.get(&1), Some("a"));
        assert_eq!(l.len(), 2);
    }
}
