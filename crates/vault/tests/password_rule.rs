//! The vault applies the one shared password rule (`inventia_protocol::cloud::MIN_PASSWORD_LEN`).

use inventia_protocol::cloud::MIN_PASSWORD_LEN;
use inventia_vault::Vault;

#[test]
fn seven_characters_are_refused_and_eight_accepted() {
    assert_eq!(MIN_PASSWORD_LEN, 8);
    assert_eq!(inventia_vault::auth::MIN_PASSWORD_LEN, MIN_PASSWORD_LEN, "the vault re-exports the shared rule");
    let v = Vault::open_in_memory().unwrap();
    let err = v.create_user("seven@example.com", "Seven", "1234567").unwrap_err().to_string();
    assert!(err.contains("at least 8 characters"), "{err}");
    let err = inventia_vault::auth::validate_password("1234567").unwrap_err().to_string();
    assert!(err.contains("at least 8 characters"), "{err}");
    // Characters, not bytes: 8 multi-byte characters pass.
    assert!(inventia_vault::auth::validate_password("ääääääää").is_ok());
    v.create_user("eight@example.com", "Eight", "12345678").expect("8 characters are accepted");
}
