// SPDX-License-Identifier: GPL-2.0-or-later
// JWT signing for script plugins (the Rhai function jwt_sign): ES256 with an ECDSA P-256 key, EdDSA with an Ed25519
// key. The algorithm follows from the key, as APIs such as Coinbase's expect.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value};

enum Key {
    Es256(p256::ecdsa::SigningKey),
    EdDsa(ed25519_dalek::SigningKey),
}

/// Accepts what secret stores tend to hold: a PEM (SEC1 or PKCS#8, with real or literal "\n" line breaks) for P-256
/// or Ed25519, or the base64 of an Ed25519 seed (32 bytes) or of seed plus public key (64 bytes, the way Coinbase
/// hands it out), with stray quotes or whitespace around it.
fn parse_key(secret: &str) -> Option<Key> {
    let s = secret.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'').replace("\\n", "\n");
    if s.contains("-----BEGIN") {
        use p256::pkcs8::DecodePrivateKey;
        if let Ok(k) = p256::SecretKey::from_sec1_pem(&s) {
            return Some(Key::Es256(k.into()));
        }
        if let Ok(k) = p256::ecdsa::SigningKey::from_pkcs8_pem(&s) {
            return Some(Key::Es256(k));
        }
        return ed25519_dalek::SigningKey::from_pkcs8_pem(&s).ok().map(Key::EdDsa);
    }
    let raw = STANDARD.decode(s.replace('-', "+").replace('_', "/")).ok()?; // the URL-safe alphabet too
    match raw.len() {
        32 | 64 => Some(Key::EdDsa(ed25519_dalek::SigningKey::from_bytes(raw[..32].try_into().ok()?))),
        _ => None,
    }
}

/// header.claims.signature, with "alg" set in the header from the key.
pub fn sign(mut header: Map<String, Value>, claims: &Value, secret: &str) -> Result<String, String> {
    let key = parse_key(secret).ok_or(
        "not a usable key: expected an ECDSA P-256 private key (PEM) or an Ed25519 key (PEM, or the base64 of its 32 or 64 bytes)",
    )?;
    header.insert("alg".into(), (if matches!(key, Key::Es256(_)) { "ES256" } else { "EdDSA" }).into());
    let part = |v: &Value| serde_json::to_vec(v).map(|b| URL_SAFE_NO_PAD.encode(b)).map_err(|e| e.to_string());
    let msg = format!("{}.{}", part(&Value::Object(header))?, part(claims)?);
    let sig = match key {
        Key::Es256(k) => {
            use p256::ecdsa::signature::Signer;
            let s: p256::ecdsa::Signature = k.sign(msg.as_bytes()); // r and s as two 32-byte numbers, not DER
            s.to_bytes().to_vec()
        }
        Key::EdDsa(k) => {
            use ed25519_dalek::Signer;
            k.sign(msg.as_bytes()).to_bytes().to_vec()
        }
    };
    Ok(format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// n random bytes as hex, for nonces.
pub fn random_hex(n: usize) -> Result<String, String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Signs a Coinbase-shaped JWT and checks the header, claims and signature with the public key.
    fn check(secret: &str, alg: &str, verify: impl Fn(&[u8], &[u8]) -> bool) {
        let claims = json!({ "sub": "organizations/o/apiKeys/k", "iss": "cdp", "uri": "GET api.coinbase.com/api/v3/brokerage/portfolios" });
        let header = json!({ "kid": "organizations/o/apiKeys/k", "typ": "JWT" }).as_object().unwrap().clone();
        let jwt = sign(header, &claims, secret).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        let h: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let c: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!((h["alg"].as_str(), h["kid"].as_str()), (Some(alg), Some("organizations/o/apiKeys/k")));
        assert_eq!(c, claims);
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64); // both algorithms give 64 raw bytes
        let msg = format!("{}.{}", parts[0], parts[1]);
        assert!(verify(msg.as_bytes(), &sig));
        assert!(!verify(b"something else", &sig));
    }

    #[test]
    fn ed25519_keys() {
        let k = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let mut both = k.to_bytes().to_vec();
        both.extend_from_slice(k.verifying_key().as_bytes());
        let verify = |m: &[u8], s: &[u8]| {
            use ed25519_dalek::Verifier;
            k.verifying_key().verify(m, &ed25519_dalek::Signature::from_slice(s).unwrap()).is_ok()
        };
        check(&STANDARD.encode(&both), "EdDSA", verify); // as the Coinbase UI hands it out
        check(&format!("  \"{}\"\n", STANDARD.encode(&both)), "EdDSA", verify); // quotes and a newline from an env file
        check(&STANDARD.encode(&both[..32]), "EdDSA", verify); // the bare seed
        check(&base64::engine::general_purpose::URL_SAFE.encode(&both), "EdDSA", verify); // URL-safe alphabet
    }

    #[test]
    fn p256_keys() {
        use p256::pkcs8::{EncodePrivateKey, LineEnding};
        let secret = p256::SecretKey::from_slice(&[1; 32]).unwrap();
        let k = p256::ecdsa::SigningKey::from(secret.clone());
        let verify = |m: &[u8], s: &[u8]| {
            use p256::ecdsa::signature::Verifier;
            k.verifying_key().verify(m, &p256::ecdsa::Signature::from_slice(s).unwrap()).is_ok()
        };
        let pkcs8 = secret.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        let sec1 = secret.to_sec1_pem(LineEnding::LF).unwrap().to_string();
        check(&pkcs8, "ES256", verify);
        check(&sec1, "ES256", verify);
        check(&pkcs8.replace('\n', "\\n"), "ES256", verify); // literal \n, as CI settings store it
    }

    #[test]
    fn refused_keys() {
        for bad in ["", "not a key at all", "-----BEGIN EC PRIVATE KEY-----\nAAAA\n-----END EC PRIVATE KEY-----\n"] {
            assert!(parse_key(bad).is_none(), "{bad}");
        }
        assert!(parse_key(&STANDARD.encode([9u8; 48])).is_none()); // neither 32 nor 64 bytes
    }
}
