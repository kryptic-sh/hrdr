//! ID token validation: RS256 against the published keys, then the claims.

use anyhow::{
    Result,
    anyhow,
    bail,
    ensure,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use graviola::signing::rsa::VerifyingKey;
use serde::Deserialize;
use serde_json::Value;

/// Clock difference allowed on `exp`.
const EXPIRY_LEEWAY_SECS: u64 = 60;
const ID_TOKEN_MAX_BYTES: usize = 16 * 1024;

/// A JSON Web Key Set.
#[derive(Deserialize)]
pub(super) struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// What a token must match.
pub(super) struct Expected<'a> {
    pub(super) issuer: &'a str,
    pub(super) client_id: &'a str,
    pub(super) nonce: &'a str,
    pub(super) now_secs: u64,
}

/// The claims of a validated token.
#[derive(Debug)]
pub(super) struct Identity {
    pub(super) sub: String,
    pub(super) email: Option<String>,
}

/// Fail, saying why, on a processor graviola would panic on.
pub(super) fn check_cpu() -> Result<()> {
    match hrdr_llm::unsupported_cpu() {
        Some(reason) => bail!("cannot sign in with ChatGPT: {reason}"),
        None => Ok(()),
    }
}

/// Check the signature, then issuer, audience, expiry, nonce and subject.
pub(super) fn validate(token: &str, jwks: &Jwks, expected: &Expected<'_>) -> Result<Identity> {
    check_cpu()?;
    ensure!(
        token.len() <= ID_TOKEN_MAX_BYTES,
        "the ID token is too large"
    );
    let (signed, signature) = token
        .rsplit_once('.')
        .ok_or_else(|| anyhow!("the ID token is not a signed JWT"))?;
    let (header, payload) = signed
        .split_once('.')
        .ok_or_else(|| anyhow!("the ID token is not a signed JWT"))?;

    let header = decode_json(header)?;
    // The one algorithm accepted; the token only gets to agree with it.
    ensure!(
        header["alg"] == "RS256",
        "the ID token is not signed with RS256"
    );
    ensure!(
        header.get("crit").is_none(),
        "the ID token needs an unknown extension"
    );
    let kid = header["kid"]
        .as_str()
        .ok_or_else(|| anyhow!("the ID token names no key"))?;
    let key = jwks
        .keys
        .iter()
        .find(|key| key.kid.as_deref() == Some(kid))
        .ok_or_else(|| anyhow!("the ID token's key is not published"))?;
    verifying_key(key)?
        .verify_pkcs1_sha256(&decode(signature)?, signed.as_bytes())
        .map_err(|_| anyhow!("the ID token's signature is wrong"))?;

    let claims = decode_json(payload)?;
    ensure!(
        claims["iss"] == expected.issuer,
        "the ID token is from another issuer"
    );
    let audience_matches = match &claims["aud"] {
        Value::String(aud) => aud == expected.client_id,
        Value::Array(all) => all.iter().any(|aud| aud == expected.client_id),
        _ => false,
    };
    ensure!(audience_matches, "the ID token is for another client");
    if let Some(party) = claims.get("azp") {
        ensure!(
            party == expected.client_id,
            "the ID token is for another party"
        );
    }
    let exp = claims["exp"]
        .as_f64()
        .ok_or_else(|| anyhow!("the ID token has no expiry"))?;
    ensure!(
        exp + EXPIRY_LEEWAY_SECS as f64 > expected.now_secs as f64,
        "the ID token has expired"
    );
    ensure!(
        claims["nonce"] == expected.nonce,
        "the ID token is from another sign-in attempt"
    );
    let Some(sub) = claims["sub"].as_str().filter(|sub| !sub.is_empty()) else {
        bail!("the ID token names no subject");
    };
    Ok(Identity {
        sub: sub.to_string(),
        email: claims["email"].as_str().map(str::to_string),
    })
}

fn decode(segment: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(segment)
        .map_err(|_| anyhow!("bad base64url in the ID token or its key"))
}

fn decode_json(segment: &str) -> Result<Value> {
    serde_json::from_slice(&decode(segment)?).map_err(|_| anyhow!("the ID token is not JSON"))
}

fn verifying_key(key: &Jwk) -> Result<VerifyingKey> {
    ensure!(
        key.kty == "RSA"
            && key.alg.as_deref().is_none_or(|alg| alg == "RS256")
            && key.usage.as_deref().is_none_or(|usage| usage == "sig"),
        "the ID token's key is not an RS256 signing key"
    );
    let (Some(n), Some(e)) = (&key.n, &key.e) else {
        bail!("the ID token's key is incomplete");
    };
    // PKCS#1 RSAPublicKey: SEQUENCE { INTEGER n, INTEGER e }.
    let mut body = der_integer(&decode(n)?);
    body.extend(der_integer(&decode(e)?));
    VerifyingKey::from_pkcs1_der(&der(0x30, &body))
        .map_err(|_| anyhow!("the ID token's key is not a usable RSA key"))
}

/// An unsigned big-endian number as a DER INTEGER.
fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let mut value = bytes[start..].to_vec();
    if value.first().is_none_or(|&b| b >= 0x80) {
        value.insert(0, 0);
    }
    der(0x02, &value)
}

/// One DER element.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(0);
        out.push(0x80 | (bytes.len() - start) as u8);
        out.extend_from_slice(&bytes[start..]);
    }
    out.extend_from_slice(content);
    out
}
