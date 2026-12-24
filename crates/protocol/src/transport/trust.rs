//! Client-side trust: webpki roots and trust-on-first-use certificate pins per `host:port`.

use std::collections::BTreeMap;
use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};

use super::identity::{fingerprint_of, provider};
use super::{NetStream, host_of, lock};

/// First words of every [`ConnectError::PinMismatch`] message (UIs match on it).
pub const PIN_MISMATCH_PREFIX: &str = "TLS CERTIFICATE MISMATCH";

/// Why a client connection failed.
#[derive(Debug)]
pub enum ConnectError {
    /// TCP connect / socket error.
    Io(io::Error),
    /// TLS setup or handshake failure (not a pin mismatch).
    Tls(String),
    /// The server presented a certificate other than the one pinned for this address.
    PinMismatch { address: String, pinned: String, presented: String, pin_file: Option<PathBuf> },
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Io(e) => write!(f, "{e}"),
            ConnectError::Tls(m) => write!(f, "{m}"),
            ConnectError::PinMismatch { address, pinned, presented, pin_file } => {
                write!(
                    f,
                    "{PIN_MISMATCH_PREFIX} for {address}: the server presented certificate SHA-256 {presented}, \
                     but {pinned} is pinned for this address. Connection refused (the server was replaced or \
                     someone is intercepting the connection)."
                )?;
                match pin_file {
                    Some(p) => write!(
                        f,
                        " If the certificate was changed on purpose, remove the \"{address}\" entry from {}.",
                        p.display()
                    ),
                    None => Ok(()),
                }
            }
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<io::Error> for ConnectError {
    fn from(e: io::Error) -> Self {
        ConnectError::Io(e)
    }
}

// ---------------------------------------------------------------------------------------------
// Pin store
// ---------------------------------------------------------------------------------------------

#[derive(Default, Serialize, Deserialize)]
struct PinFile {
    /// `host:port` (lowercase) -> SHA-256 of the pinned leaf certificate (lowercase hex).
    pins: BTreeMap<String, String>,
}

struct PinInner {
    path: Option<PathBuf>,
    pins: BTreeMap<String, String>,
}

/// Trust-on-first-use certificate pins, one per `host:port`, optionally persisted as JSON.
/// Clones share one store.
#[derive(Clone)]
pub struct PinStore {
    inner: Arc<Mutex<PinInner>>,
}

fn pin_key(address: &str) -> String {
    address.trim().to_ascii_lowercase()
}

impl PinStore {
    /// Store that lives only in memory (tests).
    pub fn memory() -> Self {
        Self { inner: Arc::new(Mutex::new(PinInner { path: None, pins: BTreeMap::new() })) }
    }

    /// Store persisted at `path` (created on the first pin). An unreadable or invalid file is
    /// an error: pins are never dropped silently.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let pins = match std::fs::read(&path) {
            Ok(bytes) => {
                let f: PinFile = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("invalid TLS pin file {}: {e}", path.display()))?;
                f.pins
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("cannot read TLS pin file {}: {e}", path.display())),
        };
        Ok(Self { inner: Arc::new(Mutex::new(PinInner { path: Some(path), pins })) })
    }

    pub fn path(&self) -> Option<PathBuf> {
        lock(&self.inner).path.clone()
    }

    /// Pinned fingerprint of `address`.
    pub fn get(&self, address: &str) -> Option<String> {
        lock(&self.inner).pins.get(&pin_key(address)).cloned()
    }

    /// Pin `fingerprint` for `address` (replaces an existing pin) and persist.
    pub fn set(&self, address: &str, fingerprint: &str) -> Result<(), String> {
        let mut g = lock(&self.inner);
        g.pins.insert(pin_key(address), fingerprint.to_ascii_lowercase());
        save(&g)
    }

    /// Forget the pin of `address`. Returns whether one existed.
    pub fn remove(&self, address: &str) -> Result<bool, String> {
        let mut g = lock(&self.inner);
        let had = g.pins.remove(&pin_key(address)).is_some();
        if had {
            save(&g)?;
        }
        Ok(had)
    }
}

fn save(inner: &PinInner) -> Result<(), String> {
    let Some(path) = &inner.path else { return Ok(()) };
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let body = serde_json::to_vec_pretty(&PinFile { pins: inner.pins.clone() }).map_err(|e| e.to_string())?;
    let tmp = tmp_path(path);
    std::fs::write(&tmp, body).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

// ---------------------------------------------------------------------------------------------
// Client config
// ---------------------------------------------------------------------------------------------

/// How a client decides to trust a server certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustMode {
    /// Trust on first use, then require the same certificate (client -> node, self-signed).
    Pinned,
    /// Accept a certificate that verifies against the webpki roots for the host name (Let's
    /// Encrypt hubs); anything else is pinned on first use like [`TrustMode::Pinned`].
    WebPkiOrPinned,
}

/// Client TLS settings: trust mode + pin store. Cheap to clone.
#[derive(Clone)]
pub struct ClientTls {
    mode: TrustMode,
    pins: PinStore,
    provider: Arc<CryptoProvider>,
    webpki: Option<Arc<WebPkiServerVerifier>>,
}

#[derive(Default)]
struct Outcome {
    presented: Option<String>,
    new_pin: Option<String>,
    mismatch: Option<String>,
}

impl ClientTls {
    pub fn new(mode: TrustMode, pins: PinStore) -> Self {
        let provider = provider();
        let webpki = match mode {
            TrustMode::Pinned => None,
            TrustMode::WebPkiOrPinned => {
                let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider)).build().ok()
            }
        };
        Self { mode, pins, provider, webpki }
    }

    /// Trust on first use only (client -> node).
    pub fn pinned(pins: PinStore) -> Self {
        Self::new(TrustMode::Pinned, pins)
    }

    /// webpki roots, else trust on first use (node -> hub).
    pub fn webpki_or_pinned(pins: PinStore) -> Self {
        Self::new(TrustMode::WebPkiOrPinned, pins)
    }

    pub fn mode(&self) -> TrustMode {
        self.mode
    }

    pub fn pins(&self) -> &PinStore {
        &self.pins
    }

    /// Client side of a TLS handshake with `address` (`host:port`, the pin key and the
    /// SNI / verification name) on an already connected `tcp`. A first-use pin is stored only
    /// after the handshake succeeded.
    pub fn handshake(&self, mut tcp: TcpStream, address: &str) -> Result<NetStream, ConnectError> {
        let outcome = Arc::new(Mutex::new(Outcome::default()));
        let verifier = Arc::new(Verifier {
            key: pin_key(address),
            mode: self.mode,
            pins: self.pins.clone(),
            provider: Arc::clone(&self.provider),
            webpki: self.webpki.clone(),
            outcome: Arc::clone(&outcome),
        });
        let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| ConnectError::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        let host = host_of(address).to_string();
        let name = ServerName::try_from(host.clone())
            .map_err(|e| ConnectError::Tls(format!("invalid TLS server name \"{host}\": {e}")))?;
        let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| ConnectError::Tls(e.to_string()))?;
        let mut conn = rustls::Connection::Client(conn);
        let result = super::handshake(&mut tcp, &mut conn);
        let o = std::mem::take(&mut *lock(&outcome));
        match result {
            Ok(()) => {
                if let Some(fp) = &o.new_pin {
                    self.pins.set(address, fp).map_err(ConnectError::Tls)?;
                }
                Ok(NetStream::tls(tcp, conn, o.presented)?)
            }
            Err(e) => match (o.mismatch, o.presented) {
                (Some(pinned), Some(presented)) => Err(ConnectError::PinMismatch {
                    address: pin_key(address),
                    pinned,
                    presented,
                    pin_file: self.pins.path(),
                }),
                _ => Err(ConnectError::Tls(format!("TLS handshake with {address} failed: {e}"))),
            },
        }
    }
}

struct Verifier {
    key: String,
    mode: TrustMode,
    pins: PinStore,
    provider: Arc<CryptoProvider>,
    webpki: Option<Arc<WebPkiServerVerifier>>,
    outcome: Arc<Mutex<Outcome>>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier").field("key", &self.key).field("mode", &self.mode).finish()
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint_of(end_entity);
        let mut o = lock(&self.outcome);
        o.presented = Some(fp.clone());
        if self.mode == TrustMode::WebPkiOrPinned
            && let Some(v) = &self.webpki
            && v.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now).is_ok()
        {
            return Ok(ServerCertVerified::assertion());
        }
        match self.pins.get(&self.key) {
            Some(pinned) if pinned == fp => Ok(ServerCertVerified::assertion()),
            Some(pinned) => {
                o.mismatch = Some(pinned);
                Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
            }
            None => {
                o.new_pin = Some(fp);
                Ok(ServerCertVerified::assertion())
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}
