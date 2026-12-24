//! API keys in the system's credential store (Windows Credential Manager, macOS Keychain,
//! Secret Service on Linux). They are never written to a settings file, a log or a document.

use crate::provider::Kind;

const SERVICE: &str = "Inventia AI";

fn entry(kind: Kind) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, kind.id()).map_err(|e| e.to_string())
}

/// The stored key; `None` when there is none or the store cannot be opened.
pub fn load(kind: Kind) -> Option<String> {
    entry(kind).ok()?.get_password().ok().filter(|k| !k.is_empty())
}

pub fn store(kind: Kind, key: &str) -> Result<(), String> {
    entry(kind)?.set_password(key).map_err(|e| e.to_string())
}

pub fn forget(kind: Kind) -> Result<(), String> {
    match entry(kind)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses this computer's real credential store, under a provider that never has a key.
    #[test]
    #[ignore = "needs an unlocked credential store"]
    fn a_key_is_kept_and_forgotten() {
        let kind = Kind::LmStudio;
        store(kind, "not-a-real-key").unwrap();
        assert_eq!(load(kind).as_deref(), Some("not-a-real-key"));
        forget(kind).unwrap();
        assert_eq!(load(kind), None);
        forget(kind).unwrap();
    }
}
