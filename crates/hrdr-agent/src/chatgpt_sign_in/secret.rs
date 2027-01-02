//! A string that must not reach a log.

use std::fmt;

use serde::{
    Deserialize,
    Serialize,
};

/// A token, code, verifier or URL carrying one. `Debug` shows nothing of it and
/// there is no `Display`: [`Secret::expose`] is the only way to the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// The value, for the one place it is sent or stored.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(redacted)")
    }
}
