//! `inventia-server` configuration: one TOML file configures both the
//! local-first **node** and the collaboration **hub**.
//!
//! Precedence (lowest to highest): built-in defaults < config file < environment < command line.
//!
//! File lookup: `--config <path>`, else `$INVENTIA_SERVER_CONFIG` (both must exist), else the
//! first existing of `./inventia-server.toml` and
//! `<platform config dir>/inventia/inventia-server.toml`. No file is
//! ever created automatically; `--print-default-config` prints a commented template.
//! An unreadable / invalid file is a hard error (never a silent fallback to defaults).
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use inventia_protocol::transport::TlsFiles;

use crate::ServerConfig;
use crate::hub::HubConfig;

pub const CONFIG_FILE_NAME: &str = "inventia-server.toml";
pub const ENV_CONFIG: &str = "INVENTIA_SERVER_CONFIG";

/// Commented default configuration (`--print-default-config`).
pub const DEFAULT_CONFIG_TOML: &str = r#"# inventia-server configuration (TOML).
# Precedence: defaults < this file < environment variables < command line.
# Lookup: --config <path> | $INVENTIA_SERVER_CONFIG | ./inventia-server.toml |
#         <user config dir>/inventia/inventia-server.toml

[server]
# "node": local-first engine + offline vault (what the desktop client talks to).
# "hub":  collaboration server (accounts, teams, sharing, sync). Same as --hub.
mode = "node"
# Display name of this node (shown to hubs) or hub (when [hub].hub_name is not set).
# name = "Inventia-CAD-Server"
# Free-text location shown in the client (node only).
# location = "LAN / Self-Hosted"

[network]
# Interface to listen on: "127.0.0.1" = this machine only, "0.0.0.0" = all interfaces.
# "ip:port" is accepted too. Default: 127.0.0.1 for a node (a node reachable from other
# machines needs [node] allow_remote), 0.0.0.0 for a hub.
# bind = "127.0.0.1"
# TCP port. Default: 7878 for a node, 7979 for a hub. 0 = pick a free port.
# port = 7878
# Maximum simultaneous client connections. Default: 32 for a node, 4096 for a hub.
# max_clients = 32

[storage]
# Data directory (node: node.sqlite3, hub: hub.sqlite3).
# Default node: <user data dir>/inventia/node ; default hub: ./inventia_hub
# data_dir = "./inventia_hub"
# Garbage-collect unreachable vault objects every N hours (0 or unset = never).
gc_interval_h = 24
# Periodic online SQLite backups (VACUUM INTO) of the node/hub database. Unset = disabled.
# backup_dir = "./backups"
# backup_interval_h = 24
# Number of backups to keep (oldest are deleted).
# backup_keep = 7

[hub]
# Anyone who can reach the hub may create an account (never an admin: create the first server
# admin on the hub machine with `inventia-server admin --data <dir> user create <email> --admin`).
# false = invite-only (same as --invite-only): only server admins create accounts.
registration_open = true
# Simultaneous connections from one IP address (loopback is not limited).
max_clients_per_ip = 64
# Lifetime of sign-in sessions in days.
session_ttl_days = 30
# Hub display name.
hub_name = "Inventia Hub"

[tls]
# Certificate chain + private key (PEM) served to non-loopback peers, e.g. Let's Encrypt
# files for a public hub. Both or neither. Unset = a self-signed certificate generated once in
# the data directory (tls-cert.pem / tls-key.pem); clients pin it on first use.
# Loopback connections stay plaintext; non-loopback plaintext is always refused.
# Files are read at start: restart after a certificate renewal.
# cert_file = "/etc/letsencrypt/live/hub.example.com/fullchain.pem"
# key_file = "/etc/letsencrypt/live/hub.example.com/privkey.pem"

[gateway]
# Web gateway (hub mode only): browser tabs connect over WebSocket (wss://host:7880/) and
# each tab runs as its own client of a per-account node on this server. Off by default.
# Uses the [tls] certificate (browsers need a trusted one, e.g. Let's Encrypt). Starting it
# disables Python custom features and STEP imports by file path in this process.
enabled = false
# bind = "0.0.0.0"
# port = 7880
# Browser origins (scheme://host[:port]) allowed to open the WebSocket. Empty = none.
# allowed_origins = ["https://cad.example.com"]
# Simultaneous WebSocket connections.
max_clients = 64

[node]
# Hubs this node connects to on start (added once; sign in from the client).
# default_remotes = [
#   { name = "Company hub", address = "hub.example.lan:7979" },
# ]
# Serve clients on other machines (same as --allow-remote; binds 0.0.0.0 unless [network] bind
# is set). They must use TLS and sign in with an account of remote_hub; they then work as that
# account, never as this node's user. Disables Python custom features and STEP imports by file
# path in this process.
allow_remote = false
# Hub whose accounts remote clients sign in with (required with allow_remote).
# remote_hub = "hub.example.lan:7979"

[logging]
# error | warn | info | debug | trace, or an env_logger filter such as "info,inventia_server=debug".
level = "info"
# Log file. Default: server.log / hub.log in the user's logs folder, or <data_dir>/logs when
# data_dir is set. Renewed at 10 MB, four old ones are kept.
# file = "./inventia-server.log"
"#;

pub const HELP: &str = "\
inventia-server - Inventia CAD node (local-first engine + vault) or collaboration hub

USAGE:
    inventia-server [OPTIONS] [BIND]
    inventia-server admin [--data <DIR>] [--config <PATH>] <COMMAND>   (see `admin help`)

OPTIONS:
    --config <PATH>          Configuration file (TOML). Must exist.
    --exit-when-unused       Node: exit a few seconds after the last client disconnects, unless
                             it hosts a hub (the desktop app starts its node this way).
    -V, --version            Print the version and exit.
    --print-default-config   Print a commented default configuration to stdout and exit.
    --hub                    Run as a collaboration hub ([server] mode = \"hub\").
    --node                   Run as a node ([server] mode = \"node\", default).
    --mode <node|hub>        Same as --node / --hub.
    --bind <IP[:PORT]>       Listen address ([network] bind / port).
    --port <PORT>            Listen port ([network] port).
    --data <DIR>             Data directory ([storage] data_dir).
    --name <NAME>            Node / hub display name.
    --invite-only            Hub: disable self-registration ([hub] registration_open = false).
    --open-registration      Hub: allow self-registration.
    --max-clients <N>        Maximum simultaneous connections ([network] max_clients).
    --allow-remote           Node: serve clients on other machines ([node] allow_remote; binds
                             0.0.0.0 unless --bind is given). They use TLS and sign in with an
                             account of --remote-hub. Without it a node only binds loopback.
    --remote-hub <HOST:PORT> Node: hub whose accounts remote clients sign in with.
    --tls-cert <PATH>        TLS certificate chain, PEM ([tls] cert_file; needs --tls-key).
    --tls-key <PATH>         TLS private key, PEM ([tls] key_file).
    --gateway                Hub: also run the web gateway ([gateway] enabled = true).
    --gateway-port <PORT>    Web gateway port ([gateway] port, default 7880).
    --gateway-origin <URL>   Allowed browser origin, repeatable ([gateway] allowed_origins).
    --log-level <FILTER>     error|warn|info|debug|trace or an env_logger filter.
    --log-file <PATH>        This log file instead of the usual one.
    -h, --help               Show this help.

ENVIRONMENT (overrides the file, overridden by flags):
    INVENTIA_SERVER_CONFIG   Configuration file path.
    INVENTIA_MODE            node | hub
    INVENTIA_BIND            IP or IP:PORT
    INVENTIA_PORT            Port
    INVENTIA_DATA_DIR        Data directory
    INVENTIA_NAME            Display name
    INVENTIA_MAX_CLIENTS     Connection limit ([network] max_clients)
    INVENTIA_ALLOW_REMOTE    true | false: serve clients on other machines (node)
    INVENTIA_REMOTE_HUB      Hub of remote clients' accounts (node)
    INVENTIA_TLS_CERT        TLS certificate chain (PEM)
    INVENTIA_TLS_KEY         TLS private key (PEM)
    INVENTIA_GATEWAY         true | false: run the web gateway (hub mode)
    INVENTIA_GATEWAY_PORT    Web gateway port
    INVENTIA_GATEWAY_ORIGINS Allowed browser origins, comma-separated
    INVENTIA_LOG_LEVEL       Log filter (RUST_LOG is used when neither this nor the file sets one)
    INVENTIA_LOG_FILE        Log file

CONFIG FILE LOOKUP (first match):
    --config, $INVENTIA_SERVER_CONFIG, ./inventia-server.toml, <user config dir>/inventia/inventia-server.toml
    No file is created automatically. An invalid file aborts start-up with exit code 2.

EXAMPLES:
    inventia-server --print-default-config > inventia-server.toml
    inventia-server --config inventia-server.toml
    inventia-server --hub --bind 0.0.0.0:7979 --data ./inventia_hub
    inventia-server --allow-remote --remote-hub hub.example.lan:7979
    inventia-server admin --data ./inventia_hub user create admin@example.com --admin
    inventia-server admin --data ./inventia_hub shell
    inventia-server --hub --gateway --gateway-origin https://cad.example.com
";

// ---------------------------------------------------------------------------------------------
// File format
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Node,
    Hub,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "node" => Ok(Mode::Node),
            "hub" => Ok(Mode::Hub),
            other => Err(format!("invalid mode \"{other}\" (expected \"node\" or \"hub\")")),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerSection {
    pub mode: Option<Mode>,
    pub name: Option<String>,
    pub location: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NetworkSection {
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub max_clients: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageSection {
    pub data_dir: Option<String>,
    pub gc_interval_h: Option<f64>,
    pub backup_dir: Option<String>,
    pub backup_interval_h: Option<f64>,
    pub backup_keep: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HubSection {
    pub registration_open: Option<bool>,
    pub session_ttl_days: Option<u32>,
    pub hub_name: Option<String>,
    pub max_clients_per_ip: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteEntry {
    #[serde(default)]
    pub name: String,
    pub address: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NodeSection {
    pub default_remotes: Vec<RemoteEntry>,
    pub allow_remote: Option<bool>,
    pub remote_hub: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GatewaySection {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub allowed_origins: Option<Vec<String>>,
    pub max_clients: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LoggingSection {
    pub level: Option<String>,
    pub file: Option<String>,
}

/// Parsed configuration file (all values optional; unknown keys are rejected).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FileConfig {
    pub server: ServerSection,
    pub network: NetworkSection,
    pub storage: StorageSection,
    pub hub: HubSection,
    pub node: NodeSection,
    pub logging: LoggingSection,
    pub tls: TlsSection,
    pub gateway: GatewaySection,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TlsSection {
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
}

impl FileConfig {
    pub fn parse_toml(text: &str) -> Result<Self, String> {
        let c: FileConfig = toml::from_str(text).map_err(|e| e.to_string())?;
        c.validate()?;
        Ok(c)
    }

    /// Read and parse a TOML file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read config file {}: {e}", path.display()))?;
        Self::parse_toml(&text).map_err(|e| format!("invalid config file {}: {e}", path.display()))
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(b) = &self.network.bind {
            parse_bind(b).map_err(|e| format!("[network] bind: {e}"))?;
        }
        if self.network.max_clients == Some(0) {
            return Err("[network] max_clients must be at least 1".into());
        }
        for (key, v) in [("gc_interval_h", self.storage.gc_interval_h), ("backup_interval_h", self.storage.backup_interval_h)] {
            if let Some(v) = v
                && (!v.is_finite() || v < 0.0)
            {
                return Err(format!("[storage] {key} must be a non-negative number of hours"));
            }
        }
        if self.storage.backup_interval_h.is_some_and(|h| h > 0.0) && self.storage.backup_dir.is_none() {
            return Err("[storage] backup_interval_h needs backup_dir".into());
        }
        if self.storage.backup_keep == Some(0) {
            return Err("[storage] backup_keep must be at least 1".into());
        }
        if self.hub.max_clients_per_ip == Some(0) {
            return Err("[hub] max_clients_per_ip must be at least 1".into());
        }
        if self.hub.session_ttl_days == Some(0) {
            return Err("[hub] session_ttl_days must be at least 1".into());
        }
        for r in &self.node.default_remotes {
            if r.address.trim().is_empty() {
                return Err("[node] default_remotes: address is empty".into());
            }
        }
        if self.node.remote_hub.as_deref().is_some_and(|h| h.trim().is_empty()) {
            return Err("[node] remote_hub is empty".into());
        }
        if let Some(l) = &self.logging.level {
            validate_log_filter(l).map_err(|e| format!("[logging] level: {e}"))?;
        }
        if self.tls.cert_file.is_some() != self.tls.key_file.is_some() {
            return Err("[tls] cert_file and key_file must be set together".into());
        }
        if let Some(b) = &self.gateway.bind {
            match parse_bind(b) {
                Ok((_, None)) => {}
                Ok((_, Some(_))) => return Err("[gateway] bind: set the port with [gateway] port".into()),
                Err(e) => return Err(format!("[gateway] bind: {e}")),
            }
        }
        if self.gateway.max_clients == Some(0) {
            return Err("[gateway] max_clients must be at least 1".into());
        }
        for o in self.gateway.allowed_origins.iter().flatten() {
            validate_origin(o).map_err(|e| format!("[gateway] allowed_origins: {e}"))?;
        }
        Ok(())
    }
}

/// `"ip"`, `"ip:port"`, `"[v6]:port"` or `"v6"` -> (host, port).
pub fn parse_bind(s: &str) -> Result<(String, Option<u16>), String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty address".into());
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| format!("invalid address \"{s}\""))?;
        return match tail {
            "" => Ok((host.to_string(), None)),
            t => {
                let p = t.strip_prefix(':').ok_or_else(|| format!("invalid address \"{s}\""))?;
                Ok((host.to_string(), Some(parse_port(p)?)))
            }
        };
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Ok((host.to_string(), Some(parse_port(port)?))),
        _ => Ok((s.to_string(), None)), // plain host or bare IPv6
    }
}

fn parse_port(p: &str) -> Result<u16, String> {
    p.trim().parse::<u16>().map_err(|_| format!("invalid port \"{p}\""))
}

/// A browser origin: `http://` or `https://` + host (+ `:port`), no path, query or spaces.
pub fn validate_origin(origin: &str) -> Result<(), String> {
    let o = origin.trim().trim_end_matches('/');
    let rest = o
        .strip_prefix("https://")
        .or_else(|| o.strip_prefix("http://"))
        .ok_or_else(|| format!("origin \"{origin}\" must start with http:// or https://"))?;
    if rest.is_empty() || rest.contains(['/', '?', '#', ' ', '@']) {
        return Err(format!("origin \"{origin}\" must be scheme://host[:port] (no path)"));
    }
    Ok(())
}

fn validate_log_filter(level: &str) -> Result<(), String> {
    let l = level.trim();
    if l.is_empty() {
        return Err("empty log level".into());
    }
    // Simple levels must be valid; complex env_logger filters are accepted as written.
    if !l.contains(['=', ',', '/']) && l.parse::<log::LevelFilter>().is_err() {
        return Err(format!("invalid log level \"{l}\" (error|warn|info|debug|trace|off)"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Resolved settings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct BackupSettings {
    pub dir: PathBuf,
    pub interval: Duration,
    pub keep: usize,
}

/// Web gateway settings (`[gateway]`); see `crate::gateway`.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewaySettings {
    /// Off by default; only valid in hub mode.
    pub enabled: bool,
    pub bind_addr: String,
    pub port: u16,
    pub allowed_origins: Vec<String>,
    pub max_clients: usize,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: "0.0.0.0".into(),
            port: inventia_protocol::gateway::DEFAULT_GATEWAY_PORT,
            allowed_origins: Vec::new(),
            max_clients: 64,
        }
    }
}

/// Effective settings after defaults, file, environment and command line.
#[derive(Clone, Debug)]
pub struct Settings {
    pub mode: Mode,
    pub node: ServerConfig,
    pub hub: HubConfig,
    pub default_remotes: Vec<RemoteEntry>,
    pub gc_interval: Option<Duration>,
    pub backup: Option<BackupSettings>,
    /// `None` = `RUST_LOG`, else "info".
    pub log_level: Option<String>,
    pub log_file: Option<PathBuf>,
    /// The configuration file that was loaded, if any.
    pub config_file: Option<PathBuf>,
    /// TLS certificate / key for node and hub (unset = self-signed in the data directory).
    pub tls: TlsFiles,
    pub gateway: GatewaySettings,
}

/// Values from the environment or the command line (all optional).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overrides {
    pub mode: Option<Mode>,
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub data_dir: Option<String>,
    pub name: Option<String>,
    pub registration_open: Option<bool>,
    pub max_clients: Option<usize>,
    pub allow_remote: Option<bool>,
    pub remote_hub: Option<String>,
    pub log_level: Option<String>,
    pub log_file: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub gateway: Option<bool>,
    pub gateway_port: Option<u16>,
    /// Replaces the configured origins (flags: every `--gateway-origin`).
    pub gateway_origins: Option<Vec<String>>,
}

fn hours(h: f64) -> Option<Duration> {
    (h > 0.0).then(|| Duration::from_secs_f64(h * 3600.0))
}

impl Settings {
    pub fn defaults() -> Self {
        Self {
            mode: Mode::Node,
            node: ServerConfig::default(),
            hub: HubConfig::default(),
            default_remotes: Vec::new(),
            gc_interval: hours(24.0),
            backup: None,
            log_level: None,
            log_file: None,
            config_file: None,
            tls: TlsFiles::default(),
            gateway: GatewaySettings::default(),
        }
    }

    fn set_bind(&mut self, bind: &str) -> Result<(), String> {
        let (host, port) = parse_bind(bind)?;
        self.node.bind_addr = host.clone();
        self.hub.bind_addr = host;
        if let Some(p) = port {
            self.set_port(p);
        }
        Ok(())
    }

    fn set_port(&mut self, p: u16) {
        self.node.port = p;
        self.hub.port = p;
    }

    fn set_data_dir(&mut self, d: &str) {
        self.node.data_dir = Some(d.to_string());
        self.hub.data_dir = d.to_string();
    }

    /// Layer a configuration file over the current values.
    pub fn apply_file(&mut self, f: &FileConfig) {
        if let Some(m) = f.server.mode {
            self.mode = m;
        }
        if let Some(n) = &f.server.name {
            self.node.node_name = n.clone();
            if f.hub.hub_name.is_none() {
                self.hub.hub_name = n.clone();
            }
        }
        if let Some(l) = &f.server.location {
            self.node.location = l.clone();
        }
        if let Some(b) = &f.network.bind {
            // Validated by `FileConfig::validate`.
            let _ = self.set_bind(b);
        }
        if let Some(p) = f.network.port {
            self.set_port(p);
        }
        if let Some(m) = f.network.max_clients {
            self.node.max_clients = m;
            self.hub.max_clients = m;
        }
        if let Some(m) = f.hub.max_clients_per_ip {
            self.hub.max_clients_per_ip = m;
        }
        if let Some(d) = &f.storage.data_dir {
            self.set_data_dir(d);
        }
        if let Some(h) = f.storage.gc_interval_h {
            self.gc_interval = hours(h);
        }
        if let Some(dir) = &f.storage.backup_dir {
            let interval = hours(f.storage.backup_interval_h.unwrap_or(24.0));
            self.backup = interval.map(|interval| BackupSettings {
                dir: PathBuf::from(dir),
                interval,
                keep: f.storage.backup_keep.unwrap_or(7),
            });
        }
        if let Some(r) = f.hub.registration_open {
            self.hub.registration_open = r;
        }
        if let Some(t) = f.hub.session_ttl_days {
            self.hub.session_ttl_days = t;
        }
        if let Some(n) = &f.hub.hub_name {
            self.hub.hub_name = n.clone();
        }
        if !f.node.default_remotes.is_empty() {
            self.default_remotes = f.node.default_remotes.clone();
        }
        if let Some(a) = f.node.allow_remote {
            self.node.allow_remote = a;
        }
        if let Some(h) = &f.node.remote_hub {
            self.node.remote_hub = Some(h.trim().to_string());
        }
        if let Some(l) = &f.logging.level {
            self.log_level = Some(l.clone());
        }
        if let Some(p) = &f.logging.file {
            self.log_file = Some(PathBuf::from(p));
        }
        if let Some(c) = &f.tls.cert_file {
            self.tls.cert_file = Some(PathBuf::from(c));
        }
        if let Some(k) = &f.tls.key_file {
            self.tls.key_file = Some(PathBuf::from(k));
        }
        let g = &f.gateway;
        if let Some(e) = g.enabled {
            self.gateway.enabled = e;
        }
        if let Some(b) = &g.bind {
            self.gateway.bind_addr = b.trim().to_string();
        }
        if let Some(p) = g.port {
            self.gateway.port = p;
        }
        if let Some(o) = &g.allowed_origins {
            self.gateway.allowed_origins = o.clone();
        }
        if let Some(m) = g.max_clients {
            self.gateway.max_clients = m;
        }
    }

    /// Layer environment / command-line values over the current values.
    pub fn apply_overrides(&mut self, o: &Overrides) -> Result<(), String> {
        if let Some(m) = o.mode {
            self.mode = m;
        }
        if let Some(b) = &o.bind {
            self.set_bind(b)?;
        }
        if let Some(p) = o.port {
            self.set_port(p);
        }
        if let Some(d) = &o.data_dir {
            self.set_data_dir(d);
        }
        if let Some(n) = &o.name {
            self.node.node_name = n.clone();
            self.hub.hub_name = n.clone();
        }
        if let Some(r) = o.registration_open {
            self.hub.registration_open = r;
        }
        if let Some(m) = o.max_clients {
            if m == 0 {
                return Err("max clients must be at least 1".into());
            }
            self.node.max_clients = m;
            self.hub.max_clients = m;
        }
        if let Some(a) = o.allow_remote {
            self.node.allow_remote = a;
        }
        if let Some(h) = &o.remote_hub {
            if h.trim().is_empty() {
                return Err("the remote hub address is empty".into());
            }
            self.node.remote_hub = Some(h.trim().to_string());
        }
        if let Some(l) = &o.log_level {
            validate_log_filter(l)?;
            self.log_level = Some(l.clone());
        }
        if let Some(f) = &o.log_file {
            self.log_file = Some(PathBuf::from(f));
        }
        if let Some(c) = &o.tls_cert {
            self.tls.cert_file = Some(PathBuf::from(c));
        }
        if let Some(k) = &o.tls_key {
            self.tls.key_file = Some(PathBuf::from(k));
        }
        if let Some(e) = o.gateway {
            self.gateway.enabled = e;
        }
        if let Some(p) = o.gateway_port {
            self.gateway.port = p;
        }
        if let Some(origins) = &o.gateway_origins {
            for origin in origins {
                validate_origin(origin)?;
            }
            self.gateway.allowed_origins = origins.clone();
        }
        Ok(())
    }

    /// Hubs default to `DEFAULT_HUB_PORT` unless a port was configured explicitly.
    fn finish(mut self, port_set: bool) -> Self {
        if !port_set {
            self.node.port = ServerConfig::default().port;
            self.hub.port = HubConfig::default().port;
        }
        self.node.tls = self.tls.clone();
        self
    }

    /// SQLite database the maintenance tasks (GC, backups) operate on.
    pub fn database_path(&self) -> PathBuf {
        match self.mode {
            Mode::Node => self.node.resolved_data_dir().join("node.sqlite3"),
            Mode::Hub => PathBuf::from(&self.hub.data_dir).join("hub.sqlite3"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Command line / environment
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cli {
    pub config: Option<PathBuf>,
    pub print_default_config: bool,
    pub help: bool,
    pub version: bool,
    /// Node: exit once no client uses it (`NodeHandle::wait_until_unused`).
    pub exit_when_unused: bool,
    pub overrides: Overrides,
}

pub fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut value = |name: &str| -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("{name} needs a value"))
        };
        let o = &mut cli.overrides;
        match a {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "--print-default-config" => cli.print_default_config = true,
            "--config" => cli.config = Some(PathBuf::from(value(a)?)),
            "--hub" => o.mode = Some(Mode::Hub),
            "--node" => o.mode = Some(Mode::Node),
            "--mode" => o.mode = Some(value(a)?.parse()?),
            "--bind" => o.bind = Some(value(a)?),
            "--port" => o.port = Some(parse_port(&value(a)?)?),
            "--data" | "--data-dir" => o.data_dir = Some(value(a)?),
            "--name" => o.name = Some(value(a)?),
            "--invite-only" => o.registration_open = Some(false),
            "--open-registration" => o.registration_open = Some(true),
            "--max-clients" => {
                let v = value(a)?;
                o.max_clients = Some(v.parse().map_err(|_| format!("invalid --max-clients \"{v}\""))?);
            }
            "--exit-when-unused" => cli.exit_when_unused = true,
            "--allow-remote" => o.allow_remote = Some(true),
            "--remote-hub" => o.remote_hub = Some(value(a)?),
            "--log-level" => o.log_level = Some(value(a)?),
            "--log-file" => o.log_file = Some(value(a)?),
            "--tls-cert" => o.tls_cert = Some(value(a)?),
            "--tls-key" => o.tls_key = Some(value(a)?),
            "--gateway" => o.gateway = Some(true),
            "--gateway-port" => o.gateway_port = Some(parse_port(&value(a)?)?),
            "--gateway-origin" => {
                let v = value(a)?;
                o.gateway_origins.get_or_insert_with(Vec::new).push(v);
            }
            other => return Err(format!("unknown option \"{other}\"")),
        }
        i += 1;
    }
    Ok(cli)
}

/// `inventia-server admin ...`: splits the words after `admin` into the server options
/// that locate the hub data folder (`--data` / `--data-dir`, `--config`; anywhere on the line)
/// and the admin command. Returns `(server args, admin args)`; the server args always include
/// `--hub`, so `resolve` yields the hub data directory.
pub fn split_admin_args(args: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let mut server = vec!["--hub".to_string()];
    let mut admin = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "--data" | "--data-dir" | "--config") {
            let v = args.get(i + 1).ok_or_else(|| format!("{a} needs a value"))?;
            server.push(a.to_string());
            server.push(v.clone());
            i += 2;
        } else {
            admin.push(args[i].clone());
            i += 1;
        }
    }
    Ok((server, admin))
}

/// Environment overrides (`get` = `std::env::var(..).ok()`; injectable for tests).
pub fn env_overrides(get: &dyn Fn(&str) -> Option<String>) -> Result<Overrides, String> {
    let v = |k: &str| get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let mut o = Overrides::default();
    if let Some(m) = v("INVENTIA_MODE") {
        o.mode = Some(m.parse().map_err(|e| format!("INVENTIA_MODE: {e}"))?);
    }
    o.bind = v("INVENTIA_BIND");
    if let Some(p) = v("INVENTIA_PORT") {
        o.port = Some(parse_port(&p).map_err(|e| format!("INVENTIA_PORT: {e}"))?);
    }
    o.data_dir = v("INVENTIA_DATA_DIR");
    o.name = v("INVENTIA_NAME");
    if let Some(m) = v("INVENTIA_MAX_CLIENTS") {
        o.max_clients = Some(m.parse().map_err(|_| format!("INVENTIA_MAX_CLIENTS: invalid number \"{m}\""))?);
    }
    if let Some(a) = v("INVENTIA_ALLOW_REMOTE") {
        o.allow_remote = Some(parse_bool(&a).map_err(|e| format!("INVENTIA_ALLOW_REMOTE: {e}"))?);
    }
    o.remote_hub = v("INVENTIA_REMOTE_HUB");
    o.log_level = v("INVENTIA_LOG_LEVEL");
    o.log_file = v("INVENTIA_LOG_FILE");
    o.tls_cert = v("INVENTIA_TLS_CERT");
    o.tls_key = v("INVENTIA_TLS_KEY");
    if let Some(g) = v("INVENTIA_GATEWAY") {
        o.gateway = Some(parse_bool(&g).map_err(|e| format!("INVENTIA_GATEWAY: {e}"))?);
    }
    if let Some(p) = v("INVENTIA_GATEWAY_PORT") {
        o.gateway_port = Some(parse_port(&p).map_err(|e| format!("INVENTIA_GATEWAY_PORT: {e}"))?);
    }
    if let Some(list) = v("INVENTIA_GATEWAY_ORIGINS") {
        o.gateway_origins = Some(list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
    }
    Ok(o)
}

fn parse_bool(v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("expected true or false, got \"{other}\"")),
    }
}

/// User configuration directory (`%APPDATA%`, `~/Library/Application Support`,
/// `$XDG_CONFIG_HOME` or `~/.config`).
pub fn platform_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library").join("Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }
}

/// Config file to load: explicit (`--config`, then the env var) must exist; otherwise the first
/// existing default location, or `None`.
pub fn locate_config(explicit: Option<&Path>, env_path: Option<String>, cwd: &Path, user_dir: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let explicit = explicit.map(Path::to_path_buf).or_else(|| env_path.filter(|s| !s.trim().is_empty()).map(PathBuf::from));
    if let Some(p) = explicit {
        return if p.is_file() { Ok(Some(p)) } else { Err(format!("config file {} not found", p.display())) };
    }
    let mut candidates = vec![cwd.join(CONFIG_FILE_NAME)];
    if let Some(d) = user_dir {
        candidates.push(d.join("inventia").join(CONFIG_FILE_NAME));
    }
    Ok(candidates.into_iter().find(|p| p.is_file()))
}

/// Full resolution: defaults < file < environment < command line.
pub fn resolve(cli: &Cli, get_env: &dyn Fn(&str) -> Option<String>, cwd: &Path, user_dir: Option<PathBuf>) -> Result<Settings, String> {
    let path = locate_config(cli.config.as_deref(), get_env(ENV_CONFIG), cwd, user_dir)?;
    let file = match &path {
        Some(p) => Some(FileConfig::load(p)?),
        None => None,
    };
    let env = env_overrides(get_env)?;
    let mut s = Settings::defaults();
    let mut port_set = false;
    let mut bind_set = false;
    if let Some(f) = &file {
        s.apply_file(f);
        port_set |= f.network.port.is_some()
            || f.network.bind.as_deref().is_some_and(|b| matches!(parse_bind(b), Ok((_, Some(_)))));
        bind_set |= f.network.bind.is_some();
    }
    for o in [&env, &cli.overrides] {
        s.apply_overrides(o)?;
        port_set |= o.port.is_some() || o.bind.as_deref().is_some_and(|b| matches!(parse_bind(b), Ok((_, Some(_)))));
        bind_set |= o.bind.is_some();
    }
    if s.log_level.is_none() {
        s.log_level = get_env("RUST_LOG").filter(|l| !l.trim().is_empty());
    }
    s.tls.validate()?;
    if s.gateway.enabled && s.mode != Mode::Hub {
        return Err("the web gateway runs next to a hub: use --hub --gateway ([server] mode = \"hub\")".into());
    }
    match s.mode {
        // A node serves other machines only with --allow-remote (+ a hub for
        // their sign-in); --allow-remote alone listens on every interface.
        Mode::Node => {
            if s.node.allow_remote && !bind_set {
                s.node.bind_addr = "0.0.0.0".into();
            }
            if let Some(e) = crate::node::exposure_error(&s.node) {
                return Err(e);
            }
        }
        Mode::Hub => {
            if s.node.allow_remote {
                return Err("--allow-remote is a node option (a hub always serves the network)".into());
            }
        }
    }
    let mut s = s.finish(port_set);
    s.config_file = path;
    Ok(s)
}

/// Start-up summary printed to stdout: the mode, then one line per listener
/// (`(role, address)`, e.g. `("hub", 0.0.0.0:7979)`) saying who can reach it. `lan_ip` = this
/// machine's LAN address (`util::primary_lan_ip`), shown for listeners on every interface.
pub fn startup_lines(mode: Mode, listeners: &[(&str, std::net::SocketAddr)], lan_ip: Option<std::net::IpAddr>) -> Vec<String> {
    let mode = match mode {
        Mode::Node => "node mode (local engine + vault for the desktop client)",
        Mode::Hub => "hub mode (collaboration server)",
    };
    let mut lines = vec![format!("inventia-server: {mode}")];
    for (role, addr) in listeners {
        let reach = if addr.ip().is_loopback() {
            "this computer only".to_string()
        } else if addr.ip().is_unspecified() {
            match lan_ip {
                Some(ip) => format!("all interfaces; other computers use {}", std::net::SocketAddr::new(ip, addr.port())),
                None => "all interfaces".to_string(),
            }
        } else {
            "this address only".to_string()
        };
        lines.push(format!("  {role:<8} listening on {addr} ({reach})"));
    }
    lines
}

/// Starts the log (`inventia_log`): the configured file, else `server.log` / `hub.log` in the
/// user's logs folder, or in `<data folder>/logs` when a data folder was chosen; and stderr. The
/// answer is kept until the program ends.
pub fn init_logging(settings: &Settings) -> Result<inventia_log::Running, String> {
    let chosen = match settings.mode {
        Mode::Node => settings.node.data_dir.clone(),
        Mode::Hub => Some(settings.hub.data_dir.clone()),
    };
    let user = inventia_log::user_logs_dir();
    inventia_log::start(inventia_log::Setup {
        name: if settings.mode == Mode::Hub { "hub" } else { "server" },
        version: inventia_protocol::APP_VERSION_LABEL,
        // `INVENTIA_LOG_DIR` decides for every program.
        dir: match chosen {
            Some(d) if std::env::var_os("INVENTIA_LOG_DIR").is_none() => Some(PathBuf::from(d).join("logs")),
            _ => user,
        },
        file: settings.log_file.clone(),
        filter: settings.log_level.as_deref().unwrap_or("info"),
        echo: true,
    })
}

// ---------------------------------------------------------------------------------------------
// Maintenance: vault GC and SQLite backups
// ---------------------------------------------------------------------------------------------

/// Online backup of an SQLite database with `VACUUM INTO` (consistent snapshot, WAL included)
/// into `dir/<stem>-<unix_ms>.sqlite3`; keeps the newest `keep` backups. Returns the new file.
pub fn backup_sqlite(db: &Path, dir: &Path, keep: usize) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create backup dir {}: {e}", dir.display()))?;
    let stem = db.file_stem().and_then(|s| s.to_str()).unwrap_or("db").to_string();
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let target = dir.join(format!("{stem}-{ms:015}.sqlite3"));
    let conn = rusqlite::Connection::open(db).map_err(|e| format!("cannot open {}: {e}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(30)).map_err(|e| e.to_string())?;
    conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])
        .map_err(|e| format!("backup of {} failed: {e}", db.display()))?;
    drop(conn);
    let prefix = format!("{stem}-");
    let mut existing: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".sqlite3"))
        })
        .collect();
    existing.sort();
    let excess = existing.len().saturating_sub(keep.max(1));
    for old in existing.into_iter().take(excess) {
        if let Err(e) = std::fs::remove_file(&old) {
            log::warn!("Cannot delete old backup {}: {e}", old.display());
        }
    }
    Ok(target)
}

/// Background thread running vault GC and backups at the configured intervals (no-op when
/// both are disabled). GC uses a second vault connection; it only removes objects that are
/// unreachable AND older than the vault's grace period, so it is safe next to the server.
pub fn spawn_maintenance(db: PathBuf, gc_interval: Option<Duration>, backup: Option<BackupSettings>) -> Option<std::thread::JoinHandle<()>> {
    if gc_interval.is_none() && backup.is_none() {
        return None;
    }
    std::thread::Builder::new()
        .name("maintenance".into())
        .spawn(move || {
            let start = Instant::now();
            let mut next_gc = gc_interval.map(|d| start + d);
            let mut next_backup = backup.as_ref().map(|b| start + b.interval);
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let now = Instant::now();
                if let (Some(t), Some(d)) = (next_gc, gc_interval)
                    && now >= t
                {
                    next_gc = Some(now + d);
                    match inventia_vault::Vault::open(&db).and_then(|v| v.gc()) {
                        Ok(n) => log::info!("Vault GC removed {n} unreachable objects from {}", db.display()),
                        Err(e) => log::warn!("Vault GC of {} failed: {e}", db.display()),
                    }
                }
                if let (Some(t), Some(b)) = (next_backup, &backup)
                    && now >= t
                {
                    next_backup = Some(now + b.interval);
                    match backup_sqlite(&db, &b.dir, b.keep) {
                        Ok(p) => log::info!("Backup written to {}", p.display()),
                        Err(e) => log::warn!("{e}"),
                    }
                }
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "inv_cfg_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn default_template_parses_and_matches_defaults() {
        let f = FileConfig::parse_toml(DEFAULT_CONFIG_TOML).unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        let s = s.finish(false);
        let d = Settings::defaults();
        assert_eq!(s.mode, Mode::Node);
        assert_eq!(s.node.port, 7878);
        assert_eq!(s.hub.port, inventia_protocol::cloud::DEFAULT_HUB_PORT);
        assert_eq!(s.node.bind_addr, d.node.bind_addr);
        assert_eq!(s.node.max_clients, d.node.max_clients);
        assert_eq!(s.hub.registration_open, d.hub.registration_open);
        assert_eq!(s.hub.session_ttl_days, d.hub.session_ttl_days);
        assert_eq!(s.hub.hub_name, d.hub.hub_name);
        assert_eq!(s.gc_interval, d.gc_interval);
        assert!(s.backup.is_none());
        assert_eq!(s.log_level.as_deref(), Some("info"));
    }

    #[test]
    fn full_file_is_applied() {
        let f = FileConfig::parse_toml(
            r#"
            [server]
            mode = "hub"
            name = "Acme"
            [network]
            bind = "127.0.0.1:9000"
            max_clients = 5
            [storage]
            data_dir = "/srv/inv"
            gc_interval_h = 0
            backup_dir = "/srv/bak"
            backup_interval_h = 6
            backup_keep = 3
            [hub]
            registration_open = false
            session_ttl_days = 7
            [node]
            default_remotes = [{ name = "Hub", address = "hub.lan:7979" }]
            [logging]
            level = "debug"
            file = "/var/log/inv.log"
            "#,
        )
        .unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        assert_eq!(s.mode, Mode::Hub);
        assert_eq!((s.hub.bind_addr.as_str(), s.hub.port), ("127.0.0.1", 9000));
        assert_eq!(s.hub.hub_name, "Acme");
        assert_eq!(s.node.node_name, "Acme");
        assert_eq!(s.node.max_clients, 5);
        assert_eq!(s.hub.data_dir, "/srv/inv");
        assert_eq!(s.node.data_dir.as_deref(), Some("/srv/inv"));
        assert!(s.gc_interval.is_none());
        assert_eq!(s.backup, Some(BackupSettings { dir: "/srv/bak".into(), interval: Duration::from_secs(6 * 3600), keep: 3 }));
        assert!(!s.hub.registration_open);
        assert_eq!(s.hub.session_ttl_days, 7);
        assert_eq!(s.default_remotes, vec![RemoteEntry { name: "Hub".into(), address: "hub.lan:7979".into() }]);
        assert_eq!(s.log_file, Some(PathBuf::from("/var/log/inv.log")));
    }

    /// `[network] max_clients` (file, env, flag) is the hub's connection cap too, and
    /// `[hub] max_clients_per_ip` its per-address cap; without them the hub keeps its defaults.
    #[test]
    fn hub_connection_limits_come_from_the_configuration() {
        let d = Settings::defaults();
        assert_eq!((d.hub.max_clients, d.hub.max_clients_per_ip), (crate::hub::DEFAULT_MAX_CLIENTS, crate::hub::DEFAULT_MAX_CLIENTS_PER_IP));
        let f = FileConfig::parse_toml("[network]\nmax_clients = 50\n[hub]\nmax_clients_per_ip = 3\n").unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        assert_eq!((s.hub.max_clients, s.hub.max_clients_per_ip), (50, 3));
        let dir = tmp("hublimits");
        let cli = parse_args(&args(&["--hub", "--max-clients", "7"])).unwrap();
        let s = resolve(&cli, &env_of(&[("INVENTIA_MAX_CLIENTS", "9")]), &dir, None).unwrap();
        assert_eq!(s.hub.max_clients, 7);
        let s = resolve(&parse_args(&args(&["--hub"])).unwrap(), &env_of(&[("INVENTIA_MAX_CLIENTS", "9")]), &dir, None).unwrap();
        assert_eq!(s.hub.max_clients, 9);
        assert!(FileConfig::parse_toml("[hub]\nmax_clients_per_ip = 0").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `admin` takes the data folder / config options anywhere and always resolves in
    /// hub mode; `--create-admin` is gone (folded into `admin user create --admin`).
    #[test]
    fn admin_args_locate_the_hub_data_folder() {
        let (server, admin) =
            split_admin_args(&args(&["user", "create", "--data", "/srv/hub", "root@example.com", "--admin"])).unwrap();
        assert_eq!(admin, args(&["user", "create", "root@example.com", "--admin"]));
        let dir = std::env::temp_dir().join(format!("inv_cfg_admin_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = resolve(&parse_args(&server).unwrap(), &env_of(&[]), &dir, None).unwrap();
        assert_eq!((s.mode, s.hub.data_dir.as_str()), (Mode::Hub, "/srv/hub"));
        let (server, _) = split_admin_args(&args(&["shell"])).unwrap();
        let s = resolve(&parse_args(&server).unwrap(), &env_of(&[("INVENTIA_DATA_DIR", "/env/hub")]), &dir, None).unwrap();
        assert_eq!(s.hub.data_dir, "/env/hub");
        assert!(split_admin_args(&args(&["user", "list", "--data"])).is_err(), "needs a value");
        assert!(parse_args(&args(&["--hub", "--create-admin", "root@example.com"])).is_err(), "folded into admin");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_files_are_errors() {
        for bad in [
            "[server]\nmode = \"proxy\"",
            "[network]\nport = 70000",
            "[network]\nbind = \"1.2.3.4:x\"",
            "[netwrk]\nport = 1",
            "[network]\nprot = 1",
            "[network]\nmax_clients = 0",
            "[storage]\nbackup_interval_h = 2",
            "[storage]\ngc_interval_h = -1",
            "[logging]\nlevel = \"loud\"",
            "[node]\ndefault_remotes = [{ name = \"x\", address = \"\" }]",
            "not toml at all = = =",
        ] {
            assert!(FileConfig::parse_toml(bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn precedence_cli_over_env_over_file() {
        let dir = tmp("prec");
        let file = dir.join("custom.toml");
        std::fs::write(&file, "[network]\nbind = \"10.0.0.1\"\nport = 1000\nmax_clients = 2\n[server]\nname = \"file\"\n[node]\nallow_remote = true\nremote_hub = \"hub.lan:7979\"\n").unwrap();
        let env = env_of(&[("INVENTIA_PORT", "2000"), ("INVENTIA_NAME", "env"), (ENV_CONFIG, file.to_str().unwrap())]);
        let cli = parse_args(&args(&["--port", "3000"])).unwrap();
        let s = resolve(&cli, &env, &dir, None).unwrap();
        assert_eq!(s.config_file.as_deref(), Some(file.as_path()));
        assert_eq!(s.node.bind_addr, "10.0.0.1"); // file
        assert_eq!(s.node.max_clients, 2); // file
        assert_eq!(s.node.node_name, "env"); // env over file
        assert_eq!(s.node.port, 3000); // cli over env over file

        // --config beats the env var.
        let other = dir.join("other.toml");
        std::fs::write(&other, "[network]\nmax_clients = 9\n").unwrap();
        let cli = parse_args(&args(&["--config", other.to_str().unwrap()])).unwrap();
        let s = resolve(&cli, &env, &dir, None).unwrap();
        assert_eq!(s.node.max_clients, 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A node binds loopback unless remote clients are allowed, which needs a
    /// hub for their sign-in; `--allow-remote` alone binds every interface.
    #[test]
    fn node_binds_loopback_unless_remote_clients_are_allowed() {
        let dir = tmp("remote");
        let resolve_args = |a: &[&str]| resolve(&parse_args(&args(a)).unwrap(), &env_of(&[]), &dir, None);
        let s = resolve_args(&[]).unwrap();
        assert_eq!((s.node.bind_addr.as_str(), s.node.allow_remote), ("127.0.0.1", false));
        assert_eq!(resolve_args(&["--hub"]).unwrap().hub.bind_addr, "0.0.0.0", "a hub serves the network");
        let e = resolve_args(&["--bind", "0.0.0.0"]).unwrap_err();
        assert!(e.contains("--allow-remote"), "{e}");
        let e = resolve_args(&["--allow-remote"]).unwrap_err();
        assert!(e.contains("--remote-hub"), "{e}");
        let s = resolve_args(&["--allow-remote", "--remote-hub", "hub.lan:7979"]).unwrap();
        assert_eq!((s.node.bind_addr.as_str(), s.node.allow_remote, s.node.remote_hub.as_deref()), ("0.0.0.0", true, Some("hub.lan:7979")));
        let s = resolve_args(&["--allow-remote", "--remote-hub", "hub.lan:7979", "--bind", "192.168.1.2"]).unwrap();
        assert_eq!(s.node.bind_addr, "192.168.1.2");
        assert!(resolve_args(&["--hub", "--allow-remote", "--remote-hub", "h:1"]).is_err());
        let env = env_of(&[("INVENTIA_ALLOW_REMOTE", "true"), ("INVENTIA_REMOTE_HUB", "hub.lan:7979")]);
        assert!(resolve(&Cli::default(), &env, &dir, None).unwrap().node.allow_remote);
        assert!(env_overrides(&env_of(&[("INVENTIA_ALLOW_REMOTE", "maybe")])).is_err());
        let f = FileConfig::parse_toml("[node]\nallow_remote = true\nremote_hub = \"hub.lan:7979\"\n").unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        assert!(s.node.allow_remote);
        assert!(FileConfig::parse_toml("[node]\nremote_hub = \" \"").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The start-up summary names the mode and every listener with who can reach it.
    #[test]
    fn startup_lines_name_the_mode_and_every_listener() {
        let lan: std::net::IpAddr = "192.168.1.5".parse().unwrap();
        let node = startup_lines(Mode::Node, &[("node", "127.0.0.1:7878".parse().unwrap())], Some(lan));
        assert!(node[0].contains("node mode"), "{node:?}");
        assert_eq!(node[1], "  node     listening on 127.0.0.1:7878 (this computer only)");
        let hub = startup_lines(
            Mode::Hub,
            &[("hub", "0.0.0.0:7979".parse().unwrap()), ("gateway", "0.0.0.0:7880".parse().unwrap())],
            Some(lan),
        );
        assert!(hub[0].contains("hub mode"), "{hub:?}");
        assert_eq!(hub[1], "  hub      listening on 0.0.0.0:7979 (all interfaces; other computers use 192.168.1.5:7979)");
        assert_eq!(hub[2], "  gateway  listening on 0.0.0.0:7880 (all interfaces; other computers use 192.168.1.5:7880)");
        let offline = startup_lines(Mode::Hub, &[("hub", "0.0.0.0:7979".parse().unwrap())], None);
        assert!(offline[1].ends_with("(all interfaces)"), "{offline:?}");
    }

    #[test]
    fn hub_mode_defaults_to_hub_port_and_flags_work() {
        let dir = tmp("hubport");
        let cli = parse_args(&args(&["--hub", "--invite-only", "--data", "x", "--name", "H"])).unwrap();
        let s = resolve(&cli, &env_of(&[]), &dir, None).unwrap();
        assert_eq!(s.mode, Mode::Hub);
        assert_eq!(s.hub.port, inventia_protocol::cloud::DEFAULT_HUB_PORT);
        assert!(!s.hub.registration_open);
        assert_eq!((s.hub.data_dir.as_str(), s.hub.hub_name.as_str()), ("x", "H"));
        let cli = parse_args(&args(&["--hub", "--bind", "0.0.0.0:7000"])).unwrap();
        assert_eq!(resolve(&cli, &env_of(&[]), &dir, None).unwrap().hub.port, 7000);
        assert!(parse_args(&args(&["127.0.0.1:5555"])).is_err(), "no positional bind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lookup_order_and_errors() {
        let dir = tmp("lookup");
        let user = dir.join("user");
        std::fs::create_dir_all(user.join("inventia")).unwrap();
        // Nothing anywhere: defaults, and nothing is created.
        assert_eq!(locate_config(None, None, &dir, Some(user.clone())).unwrap(), None);
        assert!(!dir.join(CONFIG_FILE_NAME).exists());
        std::fs::write(user.join("inventia").join(CONFIG_FILE_NAME), "").unwrap();
        assert_eq!(locate_config(None, None, &dir, Some(user.clone())).unwrap(), Some(user.join("inventia").join(CONFIG_FILE_NAME)));
        std::fs::write(dir.join(CONFIG_FILE_NAME), "").unwrap();
        assert_eq!(locate_config(None, None, &dir, Some(user.clone())).unwrap(), Some(dir.join(CONFIG_FILE_NAME)));
        // Explicit paths must exist.
        assert!(locate_config(Some(&dir.join("missing.toml")), None, &dir, None).is_err());
        assert!(locate_config(None, Some(dir.join("missing.toml").to_string_lossy().into_owned()), &dir, None).is_err());
        // Invalid file -> error from resolve (no silent fallback).
        std::fs::write(dir.join(CONFIG_FILE_NAME), "[server]\nmode = 5\n").unwrap();
        assert!(resolve(&Cli::default(), &env_of(&[]), &dir, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_and_env_errors() {
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--port"])).is_err());
        assert!(parse_args(&args(&["--port", "abc"])).is_err());
        assert!(parse_args(&args(&["--mode", "x"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().help);
        assert!(parse_args(&args(&["--version"])).unwrap().version);
        assert!(parse_args(&args(&["--print-default-config"])).unwrap().print_default_config);
        assert!(env_overrides(&env_of(&[("INVENTIA_PORT", "no")])).is_err());
        assert!(env_overrides(&env_of(&[("INVENTIA_MODE", "x")])).is_err());
        let dir = tmp("cli_err");
        let cli = parse_args(&args(&["--log-level", "shouting"])).unwrap();
        assert!(resolve(&cli, &env_of(&[]), &dir, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_parsing() {
        assert_eq!(parse_bind("1.2.3.4").unwrap(), ("1.2.3.4".into(), None));
        assert_eq!(parse_bind("1.2.3.4:80").unwrap(), ("1.2.3.4".into(), Some(80)));
        assert_eq!(parse_bind("[::1]:80").unwrap(), ("::1".into(), Some(80)));
        assert_eq!(parse_bind("::").unwrap(), ("::".into(), None));
        assert!(parse_bind("1.2.3.4:").is_err());
    }

    #[test]
    fn sqlite_backup_and_rotation() {
        let dir = tmp("backup");
        let db = dir.join("node.sqlite3");
        {
            let v = inventia_vault::Vault::open(&db).unwrap();
            v.kv_set("probe", Some("42")).unwrap();
        }
        let bak = dir.join("bak");
        let mut made = Vec::new();
        for _ in 0..3 {
            made.push(backup_sqlite(&db, &bak, 2).unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        let left: Vec<_> = std::fs::read_dir(&bak).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(left.len(), 2);
        assert!(!made[0].exists() && made[2].exists());
        let restored = inventia_vault::Vault::open(&made[2]).unwrap();
        assert_eq!(restored.kv_get("probe").unwrap().as_deref(), Some("42"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_gateway_is_off_by_default_and_runs_only_next_to_a_hub() {
        let dir = tmp("gateway");
        let d = Settings::defaults();
        assert!(!d.gateway.enabled);
        assert_eq!(d.gateway.port, inventia_protocol::gateway::DEFAULT_GATEWAY_PORT);
        assert!(d.gateway.allowed_origins.is_empty());
        let f = FileConfig::parse_toml(DEFAULT_CONFIG_TOML).unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        assert_eq!(s.gateway, d.gateway, "the template keeps the gateway off");

        let node_mode = parse_args(&args(&["--gateway"])).unwrap();
        assert!(resolve(&node_mode, &env_of(&[]), &dir, None).unwrap_err().contains("--hub --gateway"));

        let cli = parse_args(&args(&[
            "--hub", "--gateway", "--gateway-port", "9443", "--gateway-origin", "https://cad.example.com",
            "--gateway-origin", "http://localhost:8080",
        ]))
        .unwrap();
        let s = resolve(&cli, &env_of(&[]), &dir, None).unwrap();
        assert!(s.gateway.enabled);
        assert_eq!(s.gateway.port, 9443);
        assert_eq!(s.gateway.allowed_origins, vec!["https://cad.example.com".to_string(), "http://localhost:8080".to_string()]);

        let env = env_of(&[("INVENTIA_MODE", "hub"), ("INVENTIA_GATEWAY", "true"), ("INVENTIA_GATEWAY_ORIGINS", "https://a.example, https://b.example")]);
        let s = resolve(&Cli::default(), &env, &dir, None).unwrap();
        assert!(s.gateway.enabled);
        assert_eq!(s.gateway.allowed_origins.len(), 2);

        let cli = parse_args(&args(&["--hub", "--gateway", "--gateway-origin", "https://cad.example.com/app"])).unwrap();
        assert!(resolve(&cli, &env_of(&[]), &dir, None).is_err(), "an origin has no path");
        for bad in [
            "[gateway]
max_clients = 0",
            "[gateway]
allowed_origins = [\"cad.example.com\"]",
            "[gateway]
bind = \"0.0.0.0:7880\"",
            "[gateway]
enable = true",
        ] {
            assert!(FileConfig::parse_toml(bad).is_err(), "should reject: {bad}");
        }
        let f = FileConfig::parse_toml("[gateway]
enabled = true
port = 0
allowed_origins = [\"https://x.example\"]
max_clients = 3").unwrap();
        let mut s = Settings::defaults();
        s.apply_file(&f);
        assert!(s.gateway.enabled);
        assert_eq!((s.gateway.port, s.gateway.max_clients), (0, 3));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
