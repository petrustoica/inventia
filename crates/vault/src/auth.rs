//! Password hashing (argon2id, PHC strings) and session token helpers.
//!
//! * Passwords: argon2id with the crate's default (OWASP) parameters and a 16-byte random
//!   salt, stored as a PHC string (`$argon2id$v=19$m=...`). Verification reads the parameters
//!   from the stored string, so parameters can be raised later without a migration.
//! * Session tokens: 32 random bytes, hex encoded (64 chars). Only `blake3(token)` is stored.
use std::sync::OnceLock;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;

use crate::{VaultError, VaultResult};

/// The shared password rule lives in `inventia-protocol` (vault, hub and client use the same one).
pub use inventia_protocol::cloud::{MAX_PASSWORD_BYTES, MIN_PASSWORD_LEN};

fn argon() -> Argon2<'static> {
    #[cfg(test)]
    {
        // Cheap parameters keep the test-suite fast; production uses the defaults.
        let params = argon2::Params::new(256, 1, 1, None).unwrap_or_default();
        Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
    }
    #[cfg(not(test))]
    {
        Argon2::default()
    }
}

/// Fill `buf` from the OS CSPRNG.
pub fn random_bytes(buf: &mut [u8]) -> VaultResult<()> {
    getrandom::getrandom(buf).map_err(|e| VaultError::Invalid(format!("OS RNG unavailable: {e}")))
}

/// Hash a password into an argon2id PHC string.
pub fn hash_password(password: &str) -> VaultResult<String> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(VaultError::Invalid("password too long".into()));
    }
    let mut salt_bytes = [0u8; 16];
    random_bytes(&mut salt_bytes)?;
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| VaultError::Invalid(format!("salt encoding failed: {e}")))?;
    argon()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| VaultError::Invalid(format!("password hashing failed: {e}")))
}

/// Verify `password` against a stored PHC string. Malformed hashes never verify.
pub fn verify_password_hash(password: &str, phc: &str) -> bool {
    if password.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    match PasswordHash::new(phc) {
        Ok(parsed) => argon().verify_password(password.as_bytes(), &parsed).is_ok(),
        Err(_) => false,
    }
}

/// Spend the time of a real verification (used when the account does not exist, so response
/// timing does not reveal which emails are registered). Fails closed: if the dummy hash cannot
/// be made, the error is returned (the caller's request fails) instead of skipping the work.
pub fn dummy_verify(password: &str) -> VaultResult<()> {
    dummy_verify_with(password, || hash_password("inventia-dummy-password-for-timing"), verify_password_hash)
}

fn dummy_verify_with(
    password: &str,
    make_hash: impl FnOnce() -> VaultResult<String>,
    verify: impl FnOnce(&str, &str) -> bool,
) -> VaultResult<()> {
    static DUMMY: OnceLock<String> = OnceLock::new();
    // Only a successfully made hash is cached; an error is never turned into an empty hash.
    let phc = match DUMMY.get() {
        Some(p) => p.clone(),
        None => {
            let made = make_hash()?;
            DUMMY.get_or_init(|| made).clone()
        }
    };
    let _ = verify(password, &phc);
    Ok(())
}

/// New opaque bearer token (32 random bytes, hex).
pub fn new_token() -> VaultResult<String> {
    let mut b = [0u8; 32];
    random_bytes(&mut b)?;
    Ok(hex::encode(b))
}

/// What is stored for a token: blake3 hex of the token string.
pub fn token_hash(token: &str) -> String {
    crate::hash_bytes(token.as_bytes())
}

/// Canonical email form: trimmed + lowercase.
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// Validate a (normalized) email.
pub fn validate_email(email: &str) -> VaultResult<()> {
    let ok = email.len() <= 254
        && !email.chars().any(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty() && !domain.contains('@'));
    if ok { Ok(()) } else { Err(VaultError::Invalid(format!("invalid email address '{email}'"))) }
}

/// Validate a new password ([`inventia_protocol::cloud::password_problem`]).
pub fn validate_password(password: &str) -> VaultResult<()> {
    match inventia_protocol::cloud::password_problem(password) {
        Some(problem) => Err(VaultError::Invalid(problem)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password_hash("correct horse", &h));
        assert!(!verify_password_hash("wrong horse", &h));
        assert!(!verify_password_hash("x", "not a phc string"));
        dummy_verify("anything").unwrap();
    }

    #[test]
    fn dummy_verify_runs_the_verifier_and_fails_closed() {
        use std::cell::Cell;
        // Hash error: no verifier call is skipped silently; the error reaches the caller.
        let called = Cell::new(false);
        let r = dummy_verify_with(
            "pw",
            || Err(VaultError::Invalid("hash failed".into())),
            |_, _| {
                called.set(true);
                false
            },
        );
        assert!(r.is_err(), "a hash error must fail closed");
        assert!(!called.get());
        // Success: the verifier really runs against a real argon2id hash.
        let called = Cell::new(false);
        dummy_verify_with("pw", || hash_password("x"), |pw, phc| {
            assert_eq!(pw, "pw");
            assert!(phc.starts_with("$argon2id$"), "never an empty hash: {phc}");
            called.set(true);
            false
        })
        .unwrap();
        assert!(called.get(), "the verifier must run");
    }

    #[test]
    fn tokens_and_emails() {
        let t = new_token().unwrap();
        assert_eq!(t.len(), 64);
        assert_ne!(t, new_token().unwrap());
        assert_eq!(token_hash(&t).len(), 64);
        assert_eq!(normalize_email("  Bob@Example.COM "), "bob@example.com");
        assert!(validate_email("bob@example.com").is_ok());
        assert!(validate_email("bobexample.com").is_err());
        assert!(validate_email("@x").is_err());
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
    }
}
