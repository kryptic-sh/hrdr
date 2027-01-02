//! The TLS crypto provider (`rustls-graviola`) and the one builder every HTTP
//! client in hrdr starts from.
//!
//! reqwest is built without a crypto provider of its own, so a client built
//! before one is installed panics: start from [`client_builder`], never from
//! `reqwest::Client::new` or `reqwest::Client::builder`.

use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::Once;

use rustls::NamedGroup;
use rustls::OtherError;
use rustls::crypto::ActiveKeyExchange;
use rustls::crypto::CryptoProvider;
use rustls::crypto::SupportedKxGroup;

use crate::client::ChatError;
use crate::client::ChatErrorKind;

/// What graviola needs from the processor. On `x86_64` it asserts `aes`,
/// `pclmulqdq`, `bmi1`, `adx`, `avx` and `avx2` at its first cryptographic
/// operation, which would be a panic in the middle of a handshake; `ssse3` and
/// `bmi2` it uses without asserting. On `aarch64` it asserts all four.
#[cfg(target_arch = "x86_64")]
const REQUIRED_CPU_FEATURES: &[&str] = &[
    "aes",
    "ssse3",
    "avx",
    "avx2",
    "adx",
    "bmi1",
    "bmi2",
    "pclmulqdq",
];
#[cfg(target_arch = "aarch64")]
const REQUIRED_CPU_FEATURES: &[&str] = &["neon", "aes", "sha2", "pmull"];

/// A `reqwest::ClientBuilder` with the TLS crypto provider installed.
///
/// On a processor graviola cannot run on, the client still builds and plain
/// `http` works; an `https` request fails with an error naming the missing
/// processor features.
pub fn client_builder() -> reqwest::ClientBuilder {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // An error means a provider is already installed, which serves as well.
        let _ = crypto_provider(
            &missing_features(REQUIRED_CPU_FEATURES, cpu_has),
            graviola::util::is_cpu_supported(),
        )
        .install_default();
    });
    reqwest::Client::builder()
}

#[cfg(target_arch = "x86_64")]
fn cpu_has(feature: &str) -> bool {
    use std::arch::is_x86_feature_detected as has;
    match feature {
        "aes" => has!("aes"),
        "ssse3" => has!("ssse3"),
        "avx" => has!("avx"),
        "avx2" => has!("avx2"),
        "adx" => has!("adx"),
        "bmi1" => has!("bmi1"),
        "bmi2" => has!("bmi2"),
        "pclmulqdq" => has!("pclmulqdq"),
        _ => false,
    }
}

#[cfg(target_arch = "aarch64")]
fn cpu_has(feature: &str) -> bool {
    use std::arch::is_aarch64_feature_detected as has;
    match feature {
        "neon" => has!("neon"),
        "aes" => has!("aes"),
        "sha2" => has!("sha2"),
        "pmull" => has!("pmull"),
        _ => false,
    }
}

/// Why graviola cannot run on this processor, or `None` when it can. Its own
/// entry points panic otherwise, so ask this before using it outside a TLS
/// handshake.
pub fn unsupported_cpu() -> Option<String> {
    refusal(
        &missing_features(REQUIRED_CPU_FEATURES, cpu_has),
        graviola::util::is_cpu_supported(),
    )
}

/// The names in `required` that `has` does not report.
fn missing_features(required: &[&'static str], has: impl Fn(&str) -> bool) -> Vec<&'static str> {
    required
        .iter()
        .copied()
        .filter(|feature| !has(feature))
        .collect()
}

/// graviola's provider, or, on a processor it cannot run on, one whose
/// handshakes fail before any of graviola's cryptography runs. That is when
/// processor features are `missing`, or when graviola itself says no, as a
/// later release with a new requirement would. Public for the test that
/// installs the refusing one in a process of its own.
#[doc(hidden)]
pub fn crypto_provider(missing: &[&str], graviola_supported: bool) -> CryptoProvider {
    let mut provider = rustls_graviola::default_provider();
    if let Some(message) = refusal(missing, graviola_supported) {
        // Leaked once: the provider lives as long as the process.
        let refusal: &'static UnsupportedCpu =
            Box::leak(Box::new(UnsupportedCpu(Refusal(message))));
        provider.kx_groups = vec![refusal];
    }
    provider
}

/// Why HTTPS cannot run on this processor, or `None` when it can.
fn refusal(missing: &[&str], graviola_supported: bool) -> Option<String> {
    if !missing.is_empty() {
        Some(format!(
            "hrdr's HTTPS needs processor features this machine lacks: {}",
            missing.join(", ")
        ))
    } else if !graviola_supported {
        Some(
            "hrdr's HTTPS cannot run on this processor: its TLS library, graviola, \
             reports it as unsupported"
                .to_string(),
        )
    } else {
        None
    }
}

/// The refusal, as rustls carries it inside a failed request, so that the send
/// site finds it by type.
#[derive(Debug)]
struct Refusal(String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Refusal {}

/// The error of a request that got no response. An unsupported processor's
/// refusal becomes a permanent [`ChatError`], as no retry can change it;
/// anything else keeps `context`, without the URL, which can hold a credential.
pub(crate) fn send_error(error: reqwest::Error, context: &'static str) -> anyhow::Error {
    match refusal_in(&error) {
        Some(refusal) => anyhow::Error::new(ChatError {
            status: None,
            retry_after: None,
            kind: ChatErrorKind::Other,
            message: refusal.to_string(),
        }),
        None => anyhow::Error::new(error.without_url()).context(context),
    }
}

/// The [`Refusal`] among the causes of `error`.
fn refusal_in<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Refusal> {
    let mut next = Some(error);
    while let Some(cause) = next {
        if let Some(rustls::Error::Other(other)) = cause.downcast_ref::<rustls::Error>()
            && let Some(refusal) = other.0.downcast_ref::<Refusal>()
        {
            return Some(refusal);
        }
        // An `io::Error`'s source is its payload's source, which skips the
        // payload itself.
        next = match cause
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
        {
            Some(payload) => Some(payload),
            None => cause.source(),
        };
    }
    None
}

/// The only key exchange offered on an unsupported processor. rustls starts
/// it before it sends the first byte, so the handshake ends with its message.
#[derive(Debug)]
struct UnsupportedCpu(Refusal);

impl SupportedKxGroup for UnsupportedCpu {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Err(rustls::Error::Other(OtherError(Arc::new(Refusal(
            self.0.0.clone(),
        )))))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

#[cfg(test)]
mod tests;
