//! Server certificates: configured PEM files (Let's Encrypt) or a persisted self-signed pair.

use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};

use super::NetStream;

/// Self-signed certificate file kept in a data directory.
pub const SELF_SIGNED_CERT_FILE: &str = "tls-cert.pem";
/// Private key of [`SELF_SIGNED_CERT_FILE`].
pub const SELF_SIGNED_KEY_FILE: &str = "tls-key.pem";

/// Configured certificate chain + private key (PEM), e.g. Let's Encrypt `fullchain.pem` and
/// `privkey.pem`. Both or neither; neither = self-signed certificate in the data directory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TlsFiles {
    pub cert_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
}

impl TlsFiles {
    pub fn is_configured(&self) -> bool {
        self.cert_file.is_some() || self.key_file.is_some()
    }

    /// Both paths or none.
    pub fn validate(&self) -> Result<(), String> {
        match (&self.cert_file, &self.key_file) {
            (Some(_), None) => Err("a TLS certificate file needs a key file too".into()),
            (None, Some(_)) => Err("a TLS key file needs a certificate file too".into()),
            _ => Ok(()),
        }
    }
}

/// SHA-256 of a DER certificate, lowercase hex (64 chars). The value TOFU pins store.
pub fn fingerprint_of(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// TLS server identity (rustls config + certificate fingerprint).
#[derive(Clone)]
pub struct TlsServer {
    config: Arc<rustls::ServerConfig>,
    fingerprint: String,
    source: String,
}

impl std::fmt::Debug for TlsServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsServer").field("fingerprint", &self.fingerprint).field("source", &self.source).finish()
    }
}

impl TlsServer {
    /// From a PEM certificate chain (leaf first) and a PEM private key (PKCS#8, PKCS#1 or SEC1).
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8], source: &str) -> Result<Self, String> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{source}: invalid certificate PEM: {e}"))?;
        if certs.is_empty() {
            return Err(format!("{source}: no certificate found"));
        }
        let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| format!("{source}: invalid private key PEM: {e}"))?;
        let fingerprint = fingerprint_of(&certs[0]);
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| format!("{source}: certificate and key do not form a usable pair: {e}"))?;
        // No session tickets: nothing is written after the handshake unless the peer asks.
        config.send_tls13_tickets = 0;
        Ok(Self { config: Arc::new(config), fingerprint, source: source.to_string() })
    }

    /// From PEM files (e.g. Let's Encrypt `fullchain.pem` + `privkey.pem`). Read once; restart
    /// the server after a renewal.
    pub fn from_files(cert: &Path, key: &Path) -> Result<Self, String> {
        let c = std::fs::read(cert).map_err(|e| format!("cannot read TLS certificate {}: {e}", cert.display()))?;
        let k = std::fs::read(key).map_err(|e| format!("cannot read TLS key {}: {e}", key.display()))?;
        Self::from_pem(&c, &k, &cert.display().to_string())
    }

    /// Self-signed certificate kept in `dir` ([`SELF_SIGNED_CERT_FILE`] /
    /// [`SELF_SIGNED_KEY_FILE`]): loaded when present, generated (for `names`) and written
    /// once otherwise, so the fingerprint clients pin stays the same across restarts.
    pub fn self_signed_in(dir: &Path, names: &[&str]) -> Result<Self, String> {
        let cert_path = dir.join(SELF_SIGNED_CERT_FILE);
        let key_path = dir.join(SELF_SIGNED_KEY_FILE);
        match (cert_path.is_file(), key_path.is_file()) {
            (true, true) => Self::from_files(&cert_path, &key_path),
            (false, false) => {
                let (cert_pem, key_pem) = generate_self_signed(names)?;
                std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                write_private(&key_path, key_pem.as_bytes())?;
                std::fs::write(&cert_path, cert_pem.as_bytes())
                    .map_err(|e| format!("cannot write {}: {e}", cert_path.display()))?;
                Self::from_pem(cert_pem.as_bytes(), key_pem.as_bytes(), &cert_path.display().to_string())
            }
            _ => Err(format!(
                "incomplete TLS identity in {}: {SELF_SIGNED_CERT_FILE} and {SELF_SIGNED_KEY_FILE} must both exist (delete the other to regenerate)",
                dir.display()
            )),
        }
    }

    /// Configured `files` when set, else the self-signed pair in `dir`.
    pub fn load(files: &TlsFiles, dir: &Path, names: &[&str]) -> Result<Self, String> {
        files.validate()?;
        match (&files.cert_file, &files.key_file) {
            (Some(c), Some(k)) => Self::from_files(c, k),
            _ => Self::self_signed_in(dir, names),
        }
    }

    /// SHA-256 of the leaf certificate (what clients pin).
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Where the certificate came from (file path), for logs.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Run the server side of a TLS handshake on `tcp` (bounded by `HANDSHAKE_TIMEOUT`).
    pub fn handshake(&self, mut tcp: TcpStream) -> io::Result<NetStream> {
        let conn = rustls::ServerConnection::new(Arc::clone(&self.config)).map_err(io::Error::other)?;
        let mut conn = rustls::Connection::Server(conn);
        super::handshake(&mut tcp, &mut conn)?;
        NetStream::tls(tcp, conn, None)
    }
}

/// New self-signed certificate for `names` (DNS names or IP literals) as `(cert_pem, key_pem)`.
pub fn generate_self_signed(names: &[&str]) -> Result<(String, String), String> {
    let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    let ck = rcgen::generate_simple_self_signed(names).map_err(|e| format!("cannot generate a TLS certificate: {e}"))?;
    Ok((ck.cert.pem(), ck.key_pair.serialize_pem()))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.write_all(bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}
