//! Replacing configured credentials in text that may reach a frontend or the
//! model.

/// The shortest secret substituted in error text. Short values are likely
/// ordinary words or single characters and would shred unrelated messages.
pub const MIN_SECRET_LEN: usize = 4;

/// Replace every configured secret in `text` with `[redacted]`.
///
/// Secrets are matched longest first so a shorter key cannot leave part of a
/// longer one behind. Empty and very short values are ignored.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut ordered: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|secret| secret.len() >= MIN_SECRET_LEN)
        .collect();
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    ordered.dedup();
    let mut redacted = text.to_string();
    for secret in ordered {
        if redacted.contains(secret) {
            redacted = redacted.replace(secret, "[redacted]");
        }
    }
    redacted
}

/// Whether an env var name looks like one that holds a credential.
pub fn env_name_holds_credential(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "auth",
        "credential",
        "bearer",
        "api",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
}
