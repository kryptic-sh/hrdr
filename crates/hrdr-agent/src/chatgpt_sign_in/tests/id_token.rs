//! Each ID token rule, against tokens that break exactly it.

use super::super::id_token::{
    Expected,
    Jwks,
    validate,
};
use super::*;

const NOW: u64 = 1_000_000;

fn header() -> Value {
    json!({"alg": "RS256", "kid": PUBLISHED.kid})
}

fn claims() -> Value {
    json!({"iss": ISSUER, "aud": ISSUED, "sub": "s", "nonce": "n", "exp": NOW + 600})
}

fn jwks() -> Jwks {
    serde_json::from_value(json!({"keys": [PUBLISHED.jwk()]})).unwrap()
}

fn check(token: &str) -> Result<String, String> {
    let expected = Expected {
        issuer: ISSUER,
        client_id: ISSUED,
        nonce: "n",
        now_secs: NOW,
    };
    validate(token, &jwks(), &expected)
        .map(|identity| identity.sub)
        .map_err(|e| e.to_string())
}

fn with(claim: &str, value: Value) -> String {
    let mut claims = claims();
    claims[claim] = value;
    PUBLISHED.token(&header(), &claims)
}

#[track_caller]
fn refused(token: &str, why: &str) {
    let error = check(token).unwrap_err();
    assert!(error.contains(why), "{error}");
}

#[test]
fn a_good_token_gives_its_subject() {
    assert_eq!(check(&PUBLISHED.token(&header(), &claims())).unwrap(), "s");
    assert_eq!(check(&with("aud", json!(["x", ISSUED]))).unwrap(), "s");
    // Just expired is within the leeway.
    assert_eq!(check(&with("exp", json!(NOW - 30))).unwrap(), "s");
}

#[test]
fn a_wrong_claim_is_refused() {
    refused(&with("iss", json!("https://evil")), "another issuer");
    refused(&with("aud", json!("other")), "another client");
    refused(&with("aud", json!(["other"])), "another client");
    refused(&with("azp", json!("other")), "another party");
    refused(&with("exp", json!(NOW - 61)), "expired");
    refused(&with("exp", Value::Null), "no expiry");
    refused(&with("nonce", json!("m")), "another sign-in attempt");
    refused(&with("nonce", Value::Null), "another sign-in attempt");
    refused(&with("sub", json!("")), "no subject");
}

#[test]
fn only_rs256_under_a_published_key_is_accepted() {
    refused(&FORGER.token(&header(), &claims()), "signature is wrong");
    for alg in ["none", "HS256", "RS512"] {
        let mut header = header();
        header["alg"] = json!(alg);
        refused(
            &PUBLISHED.token(&header, &claims()),
            "not signed with RS256",
        );
    }
    let unsigned = format!("{}.{}.", encode(&json!({"alg": "none"})), encode(&claims()));
    refused(&unsigned, "not signed with RS256");
    let mut unknown = header();
    unknown["kid"] = json!("other");
    refused(&PUBLISHED.token(&unknown, &claims()), "not published");
    refused(
        &PUBLISHED.token(&json!({"alg": "RS256"}), &claims()),
        "names no key",
    );
}

#[test]
fn a_tampered_token_is_refused() {
    let token = PUBLISHED.token(&header(), &claims());
    let mut other = claims();
    other["sub"] = json!("attacker");
    let mut parts: Vec<&str> = token.split('.').collect();
    let payload = encode(&other);
    parts[1] = &payload;
    refused(&parts.join("."), "signature is wrong");
    refused("only.two", "not a signed JWT");
}

#[test]
fn a_key_of_the_wrong_kind_is_not_used() {
    for (field, value) in [("kty", "EC"), ("alg", "RS512"), ("use", "enc")] {
        let mut jwk = PUBLISHED.jwk();
        jwk[field] = json!(value);
        let jwks: Jwks = serde_json::from_value(json!({"keys": [jwk]})).unwrap();
        let expected = Expected {
            issuer: ISSUER,
            client_id: ISSUED,
            nonce: "n",
            now_secs: NOW,
        };
        let error = validate(&PUBLISHED.token(&header(), &claims()), &jwks, &expected)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("not an RS256 signing key"),
            "{field}: {error}"
        );
    }
}

#[test]
fn an_unknown_critical_extension_or_an_oversized_token_is_refused() {
    let mut header = header();
    header["crit"] = json!(["exp"]);
    refused(&PUBLISHED.token(&header, &claims()), "unknown extension");
    refused(&with("padding", json!("x".repeat(16 * 1024))), "too large");
}
