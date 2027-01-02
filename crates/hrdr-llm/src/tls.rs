//! The TLS crypto provider (`rustls-graviola`) and the one builder every HTTP
//! client in hrdr starts from.
//!
//! reqwest is built without a crypto provider of its own, so a client built
//! before one is installed panics: start from [`client_builder`], never from
//! `reqwest::Client::new` or `reqwest::Client::builder`.

use std::sync::Once;

use rustls::NamedGroup;
use rustls::crypto::ActiveKeyExchange;
use rustls::crypto::CryptoProvider;
use rustls::crypto::SupportedKxGroup;

/// What graviola needs from the processor. It asserts them at the first
/// cryptographic operation, which would be a panic in the middle of a
/// handshake.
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
        let _ =
            crypto_provider(&missing_features(REQUIRED_CPU_FEATURES, cpu_has)).install_default();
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

/// The names in `required` that `has` does not report.
fn missing_features(required: &[&'static str], has: impl Fn(&str) -> bool) -> Vec<&'static str> {
    required
        .iter()
        .copied()
        .filter(|feature| !has(feature))
        .collect()
}

/// graviola's provider, or, when processor features are `missing`, one whose
/// handshakes fail before any of graviola's cryptography runs. Public for the
/// test that installs the refusing one in a process of its own.
#[doc(hidden)]
pub fn crypto_provider(missing: &[&str]) -> CryptoProvider {
    let mut provider = rustls_graviola::default_provider();
    if !missing.is_empty() {
        // Leaked once: the provider lives as long as the process.
        let refusal: &'static UnsupportedCpu = Box::leak(Box::new(UnsupportedCpu {
            message: format!(
                "hrdr's HTTPS needs processor features this machine lacks: {}",
                missing.join(", ")
            ),
        }));
        provider.kx_groups = vec![refusal];
    }
    provider
}

/// The only key exchange offered on an unsupported processor. rustls starts
/// it before it sends the first byte, so the handshake ends with its message.
#[derive(Debug)]
struct UnsupportedCpu {
    message: String,
}

impl SupportedKxGroup for UnsupportedCpu {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Err(rustls::Error::General(self.message.clone()))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

#[cfg(test)]
mod tests;
