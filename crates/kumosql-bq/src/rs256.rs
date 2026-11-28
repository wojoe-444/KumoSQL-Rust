//! The built-in RS256 signer for service-account keys, in pure Rust.
//!
//! [`RsaJwtSigner`] signs a JWT with RSASSA-PKCS1-v1_5 over SHA-256 (JWS `RS256`, RFC 7518 §3.3), the
//! only algorithm Google's token endpoint accepts for a service-account assertion. It reads the PEM
//! private key a service-account JSON key file carries (PKCS#8, `-----BEGIN PRIVATE KEY-----`) and
//! also the older PKCS#1 form (`-----BEGIN RSA PRIVATE KEY-----`). Everything is the `rsa`, `pkcs8`
//! and `sha2` crates: no C compiler, OpenSSL or `ring` is needed on any target.
//!
//! The key is parsed for each signature and dropped right after; it is never logged, cached or
//! written anywhere, and no error message repeats any part of it. Signing uses RSA blinding with
//! the operating system's random generator, so the time a signature takes does not depend on the
//! key's private exponent.

use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{RandomizedSigner, SignatureEncoding};
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use sha2::Sha256;

use crate::auth::JwtSigner;

/// The smallest modulus accepted: Google issues 2048-bit service-account keys.
pub const MIN_KEY_BITS: usize = 2048;

/// RS256 signatures with the `rsa` crate (pure Rust). The default signer of
/// [`crate::Authenticator`]; stateless, so one value can be shared freely.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RsaJwtSigner;

impl RsaJwtSigner {
    pub fn new() -> Self {
        RsaJwtSigner
    }
}

impl JwtSigner for RsaJwtSigner {
    fn sign_rs256(&self, private_key: &str, message: &[u8]) -> Result<Vec<u8>, String> {
        let key = parse_private_key(private_key)?;
        let signing_key = SigningKey::<Sha256>::new(key);
        let signature = signing_key
            .try_sign_with_rng(&mut rand::rngs::OsRng, message)
            .map_err(|_| "the RSA signature could not be computed".to_string())?;
        Ok(signature.to_vec())
    }
}

/// The RSA private key in a PEM text: PKCS#8 (`BEGIN PRIVATE KEY`, what service-account JSON keys
/// hold) or PKCS#1 (`BEGIN RSA PRIVATE KEY`). Line endings may be `\n` or `\r\n`, and a key whose
/// newlines arrived as the two characters `\n` (an environment variable pasted from JSON) is read
/// too. Encrypted keys, public keys and keys under [`MIN_KEY_BITS`] are refused.
///
/// Error messages describe the problem only; they never contain any part of the key.
pub fn parse_private_key(pem: &str) -> Result<RsaPrivateKey, String> {
    let text = normalize_pem(pem);
    let key = if text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        return Err("the private key is encrypted; service-account keys are not".to_string());
    } else if text.contains("-----BEGIN PRIVATE KEY-----") {
        RsaPrivateKey::from_pkcs8_pem(&text)
            .map_err(|_| "the PKCS#8 private key is not a readable RSA key".to_string())?
    } else if text.contains("-----BEGIN RSA PRIVATE KEY-----") {
        RsaPrivateKey::from_pkcs1_pem(&text)
            .map_err(|_| "the PKCS#1 private key is not a readable RSA key".to_string())?
    } else if text.contains("PUBLIC KEY-----") {
        return Err("a public key cannot sign; the private key is needed".to_string());
    } else {
        return Err("the private key is not a PEM RSA private key".to_string());
    };
    let bits = key.size() * 8;
    if bits < MIN_KEY_BITS {
        return Err(format!(
            "the RSA key has {bits} bits; at least {MIN_KEY_BITS} are needed"
        ));
    }
    Ok(key)
}

fn normalize_pem(pem: &str) -> String {
    let text = pem.trim().replace("\r\n", "\n");
    let text = if !text.contains('\n') && text.contains("\\n") {
        text.replace("\\n", "\n")
    } else {
        text
    };
    format!("{}\n", text.trim())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::pkcs8::DecodePublicKey;
    use rsa::signature::Verifier;
    use rsa::RsaPublicKey;
    use serde_json::{json, Value};

    use super::*;
    use crate::auth::{Authenticator, CredentialSource, BIGQUERY_READONLY_SCOPE};
    use crate::env::MapEnv;
    use crate::transport::{HttpMethod, MockTransport};
    use crate::util::ManualClock;

    // A 2048-bit key generated for these tests only (`openssl genpkey -algorithm RSA`); it has never
    // signed anything but test vectors and grants access to nothing.
    const KEY_PKCS8: &str = include_str!("testdata/rs256_test_key.pem");
    const KEY_PKCS1: &str = include_str!("testdata/rs256_test_key_pkcs1.pem");
    const PUBLIC_KEY: &str = include_str!("testdata/rs256_test_pub.pem");

    /// `openssl dgst -sha256 -sign rs256_test_key.pem` over [`VECTOR_MESSAGE`], base64url: an
    /// independent implementation's RS256 signature. PKCS#1 v1.5 signatures are deterministic, so
    /// this signer must produce exactly these bytes.
    const VECTOR_MESSAGE: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJ0ZXN0In0";
    const VECTOR_SIGNATURE: &str = "FE0JMGd4hZt0FAxR-ZH7J2FfpPu6fY2pdaR9tDgXlodyHSfYfQirvZ8Dmvl1_FGgVf1VP2fNEK-fUJVZMVWlhEZQzj1-7vMuuzZOSno-rNHLEX415mTGxUzXORlHdZj7qA52htv4DalEZybBZS5k2YFFJjrOrw7p0ASyKKyYqrdupFu9zYpAexSyM76OBTQ3nHq_DT3fyejJukfVn2Ofn_Cgw5ApLCMwkmSINKyldb5bw1fg0lcbCuJpOA_vZtyUeuMkrIMXcaUhXDwzmdwQefpMpH4DgXSYKPIWCTveLN0aDgUFRRCiSb1SY8c4EE2P79WIoaescNP0BcVb2FZThA";

    fn public_key() -> RsaPublicKey {
        RsaPublicKey::from_public_key_pem(&PUBLIC_KEY.replace("\r\n", "\n")).unwrap()
    }

    fn verify(message: &[u8], signature: &[u8]) -> bool {
        let verifier = VerifyingKey::<Sha256>::new(public_key());
        let Ok(signature) = Signature::try_from(signature) else {
            return false;
        };
        verifier.verify(message, &signature).is_ok()
    }

    fn base64url_decode(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let (mut bits, mut count, mut out) = (0u32, 0u32, Vec::new());
        for byte in text.bytes() {
            bits = (bits << 6) | ALPHABET.iter().position(|&a| a == byte).unwrap() as u32;
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        out
    }

    #[test]
    fn pkcs8_and_pkcs1_pem_keys_parse_to_the_same_key() {
        let pkcs8 = parse_private_key(KEY_PKCS8).unwrap();
        let pkcs1 = parse_private_key(KEY_PKCS1).unwrap();
        assert_eq!(pkcs8, pkcs1);
        assert_eq!(pkcs8.size() * 8, 2048);
        assert_eq!(RsaPublicKey::from(&pkcs8), public_key());
        // CRLF line endings and JSON-escaped newlines are the same key
        assert_eq!(
            parse_private_key(&KEY_PKCS8.replace('\n', "\r\n")).unwrap(),
            pkcs8
        );
        assert_eq!(
            parse_private_key(&KEY_PKCS8.replace('\n', "\\n")).unwrap(),
            pkcs8
        );
    }

    #[test]
    fn unreadable_keys_are_refused_without_echoing_them() {
        let body: String = KEY_PKCS8
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        let second_line = KEY_PKCS8.lines().nth(2).unwrap();
        let truncated = KEY_PKCS8.replacen(&second_line[8..40], "", 1);
        assert_ne!(truncated, KEY_PKCS8);
        let cases = [
            ("k", "not a PEM"),
            ("-----BEGIN PRIVATE KEY-----\nk\n-----END PRIVATE KEY-----\n", "PKCS#8"),
            (truncated.as_str(), "PKCS#8"),
            (PUBLIC_KEY, "public key"),
            (
                "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
                "encrypted",
            ),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n",
                "PKCS#1",
            ),
        ];
        for (pem, expected) in cases {
            let message = parse_private_key(pem).unwrap_err();
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains(&body[..16]), "{message}");
            assert!(RsaJwtSigner.sign_rs256(pem, b"x").is_err());
        }
    }

    #[test]
    fn signatures_match_openssl_and_verify_with_the_public_key() {
        let signature = RsaJwtSigner
            .sign_rs256(KEY_PKCS8, VECTOR_MESSAGE.as_bytes())
            .unwrap();
        assert_eq!(signature.len(), 256);
        assert_eq!(signature, base64url_decode(VECTOR_SIGNATURE));
        assert!(verify(VECTOR_MESSAGE.as_bytes(), &signature));
        // the PKCS#1 form of the key signs identically
        assert_eq!(
            RsaJwtSigner
                .sign_rs256(KEY_PKCS1, VECTOR_MESSAGE.as_bytes())
                .unwrap(),
            signature
        );
        // a changed message or signature does not verify
        assert!(!verify(b"eyJhbGciOiJSUzI1NiJ9.e30", &signature));
        let mut flipped = signature.clone();
        flipped[17] ^= 0x01;
        assert!(!verify(VECTOR_MESSAGE.as_bytes(), &flipped));
    }

    fn service_account_key() -> Value {
        json!({
            "type": "service_account",
            "project_id": "signer-test",
            "private_key_id": "0123456789abcdef",
            "private_key": KEY_PKCS8,
            "client_email": "signer-test@signer-test.iam.gserviceaccount.com",
            "client_id": "1",
            "token_uri": "https://oauth2.googleapis.com/token",
        })
    }

    /// The assertion the mock token endpoint received: its claims, after its signature was
    /// checked against the public key.
    fn verified_claims(mock: &MockTransport) -> (Value, Value) {
        let request = &mock.requests()[0];
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, "https://oauth2.googleapis.com/token");
        assert_eq!(
            request.form_field("grant_type"),
            Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
        );
        let assertion = request.form_field("assertion").unwrap();
        let parts: Vec<&str> = assertion.split('.').collect();
        assert_eq!(parts.len(), 3, "{assertion}");
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert!(
            verify(signing_input.as_bytes(), &base64url_decode(parts[2])),
            "the assertion's RS256 signature must verify with the service account's public key"
        );
        let segment =
            |text: &str| -> Value { serde_json::from_slice(&base64url_decode(text)).unwrap() };
        (segment(parts[0]), segment(parts[1]))
    }

    #[test]
    fn a_service_account_key_gets_a_token_with_no_custom_signer() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "sa-token", "expires_in": 3600, "token_type": "Bearer"}),
        );
        let env = MapEnv::new()
            .with("CLOUDSDK_CONFIG", dir.path().to_string_lossy())
            .with(
                crate::auth::ENV_CREDENTIALS_JSON,
                service_account_key().to_string(),
            );
        let auth = Authenticator::new(mock.clone())
            .with_env(Arc::new(env))
            .without_gcloud()
            .with_clock(ManualClock::new(1_700_000_000.0).clock());
        let token = auth.resolve().unwrap();
        assert_eq!(token.token.expose(), "sa-token");
        assert_eq!(token.source, CredentialSource::CredentialsJson);
        let (header, claims) = verified_claims(&mock);
        assert_eq!(
            header,
            json!({"alg": "RS256", "typ": "JWT", "kid": "0123456789abcdef"})
        );
        assert_eq!(
            claims,
            json!({
                "iss": "signer-test@signer-test.iam.gserviceaccount.com",
                "scope": BIGQUERY_READONLY_SCOPE,
                "aud": "https://oauth2.googleapis.com/token",
                "iat": 1_700_000_000u64,
                "exp": 1_700_003_600u64,
            })
        );
        // the key went into the signature only: no request carries it
        let body: String = KEY_PKCS8
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        for request in mock.requests() {
            assert!(!format!("{request:?}").contains(&body[..24]));
        }
        assert!(!format!("{auth:?}").contains(&body[..24]));
    }

    #[test]
    fn google_application_credentials_file_with_a_service_account_key_works() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key.json");
        std::fs::write(&key_file, service_account_key().to_string()).unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "file-token", "expires_in": 3600}),
        );
        let env = MapEnv::new()
            .with("CLOUDSDK_CONFIG", dir.path().join("none").to_string_lossy())
            .with(
                crate::auth::ENV_CREDENTIALS_FILE,
                key_file.to_string_lossy(),
            );
        let auth = Authenticator::new(mock.clone())
            .with_env(Arc::new(env))
            .without_gcloud()
            .with_clock(ManualClock::new(1_800_000_000.0).clock());
        let token = auth.resolve().unwrap();
        assert_eq!(token.token.expose(), "file-token");
        assert_eq!(token.source, CredentialSource::CredentialsFile);
        let (_, claims) = verified_claims(&mock);
        assert_eq!(claims["iat"], json!(1_800_000_000u64));
        assert_eq!(claims["exp"], json!(1_800_003_600u64));
    }

    #[test]
    fn a_service_account_with_a_broken_key_fails_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut key = service_account_key();
        key["private_key"] =
            json!("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n");
        let mock = Arc::new(MockTransport::new());
        let env = MapEnv::new()
            .with("CLOUDSDK_CONFIG", dir.path().to_string_lossy())
            .with(crate::auth::ENV_CREDENTIALS_JSON, key.to_string());
        let auth = Authenticator::new(mock.clone())
            .with_env(Arc::new(env))
            .without_gcloud();
        let message = auth.resolve().unwrap_err().to_string();
        assert!(message.contains("could not sign"), "{message}");
        assert!(message.contains("PKCS#8"), "{message}");
        assert_eq!(mock.request_count(), 0);
    }
}
