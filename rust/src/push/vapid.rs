//! VAPID: the key pair a head signs with, and the JWT it puts on every push.
//!
//! Web push asks the sender to prove it is the same application the subscription was created
//! against. That proof is a short-lived ES256 JWT in `Authorization: vapid t=<jwt>, k=<pubkey>`.
//!
//! Two details in here are where real implementations go wrong, and both are load-bearing:
//!
//!   1. **`aud` is the endpoint's origin**, not the full endpoint URL. Sending the whole URL is
//!      accepted by nobody and produces a `401` that looks like a bad key.
//!   2. **The public key goes on the wire as the raw uncompressed point**, base64url, 65 bytes —
//!      not DER, not the base64 of a PEM.
//!
//! `exp` is 12 hours rather than the 24 the specification permits: the push services have been
//! tightening, and a JWT is minted per send anyway, so a long window buys nothing.

use p256::ecdsa::{signature::Signer, Signature, SigningKey};

/// How long a minted JWT is valid for. See the note above on why this is 12 and not 24.
pub const JWT_LIFETIME_S: u64 = 12 * 60 * 60;

/// A VAPID key pair, in the two encodings the protocol needs.
///
/// The private half is 32 raw bytes — the scalar — because that is what
/// `p256::SecretKey::from_slice` round-trips and what a backup file should contain. Storing DER
/// would invite a parser for a format that carries nothing extra here.
#[derive(Clone)]
pub struct KeyPair {
    private: [u8; 32],
    public_raw: Vec<u8>,
}

impl KeyPair {
    /// Generate a fresh pair. Called once, on first push use, never on a schedule.
    pub fn generate() -> Result<Self, String> {
        let mut scalar = [0u8; 32];
        getrandom::getrandom(&mut scalar).map_err(|e| e.to_string())?;
        // `from_slice` rejects zero and values at or above the curve order, which a raw random
        // 32 bytes genuinely can produce.
        let key = p256::SecretKey::from_slice(&scalar)
            .map_err(|_| "generated scalar was not a valid P-256 key".to_string())?;
        Self::from_secret(&key)
    }

    /// Load from a 32-byte scalar, e.g. from the key file beside the database.
    pub fn from_bytes(scalar: &[u8]) -> Result<Self, String> {
        if scalar.len() != 32 {
            return Err(format!("a VAPID private key is 32 bytes, got {}", scalar.len()));
        }
        let key = p256::SecretKey::from_slice(scalar)
            .map_err(|_| "not a valid P-256 scalar".to_string())?;
        Self::from_secret(&key)
    }

    fn from_secret(key: &p256::SecretKey) -> Result<Self, String> {
        use p256::elliptic_curve::sec1::ToEncodedPoint;
        let public = key.public_key().to_encoded_point(false);
        let mut private = [0u8; 32];
        private.copy_from_slice(&key.to_bytes());
        Ok(Self {
            private,
            public_raw: public.as_bytes().to_vec(),
        })
    }

    /// The 32-byte scalar, for writing to the key file.
    pub fn private_bytes(&self) -> &[u8; 32] {
        &self.private
    }

    /// The public key as base64url of the raw uncompressed point — what goes in `k=`.
    pub fn public_base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&self.public_raw)
    }

    /// Sign a VAPID JWT for one endpoint origin.
    ///
    /// `origin` must be scheme + host (+ port), with no path: `https://fcm.googleapis.com`.
    /// `subject` must be a `mailto:` or an `https:` URL identifying the operator; the push services
    /// require it and reject a bare address.
    pub fn jwt(&self, origin: &str, subject: &str, now_s: u64) -> Result<String, String> {
        let exp = now_s + JWT_LIFETIME_S;
        let header = json_b64(&format!(r#"{{"typ":"JWT","alg":"ES256"}}"#));
        // Field order is irrelevant to a verifier, but `aud` first reads the way the RFC states it.
        let claims = json_b64(&format!(
            r#"{{"aud":"{}","exp":{},"sub":"{}"}}"#,
            escape(origin),
            exp,
            escape(subject)
        ));
        let signing_input = format!("{header}.{claims}");

        let key = SigningKey::from_slice(&self.private).map_err(|e| e.to_string())?;
        let signature: Signature = key.sign(signing_input.as_bytes());
        // ES256 signatures on the wire are the fixed 64-byte r||s form, which is what `to_bytes`
        // returns — not the DER encoding that `to_der` produces.
        use base64::Engine;
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes());

        Ok(format!("{signing_input}.{sig}"))
    }
}

fn json_b64(json: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes())
}

/// Minimal JSON string escaping for the two values that go into the claims.
///
/// Not a general escaper: `origin` and `subject` are a URL and a mailto, and the whole point of
/// validating them is that they cannot contain anything exotic. This exists so a stray backslash
/// cannot produce malformed JSON, not to support arbitrary text.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The origin of a push endpoint: `https://host[:port]`, no path.
///
/// This is the single most common cause of a `401` from a push service, so it is a function rather
/// than an inline `split('/').take(3).join("/")` repeated at each call site.
pub fn origin_of(endpoint: &str) -> Option<String> {
    let rest = endpoint.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("https://{authority}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use p256::ecdsa::{signature::Verifier, VerifyingKey};

    #[test]
    fn origin_drops_the_path_and_keeps_the_port() {
        assert_eq!(
            origin_of("https://fcm.googleapis.com/wp/abc123").as_deref(),
            Some("https://fcm.googleapis.com")
        );
        assert_eq!(
            origin_of("https://updates.push.services.mozilla.com:8443/wpush/v2/x").as_deref(),
            Some("https://updates.push.services.mozilla.com:8443")
        );
        assert_eq!(origin_of("http://insecure.example/x"), None);
        assert_eq!(origin_of("https://"), None);
    }

    /// A minted JWT must verify with the public key, and its claims must say what was asked.
    #[test]
    fn a_jwt_verifies_and_carries_the_right_claims() {
        let kp = KeyPair::generate().unwrap();
        let jwt = kp.jwt("https://fcm.googleapis.com", "mailto:op@example.test", 1_700_000_000).unwrap();

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWT is three dot-separated parts");

        let header: serde_json::Value =
            serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "JWT");

        let claims: serde_json::Value =
            serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], "mailto:op@example.test");
        assert_eq!(claims["exp"], 1_700_000_000u64 + JWT_LIFETIME_S);

        // Verify against the public key, using the same encoding a push service would.
        let raw = kp.public_base64();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw).unwrap();
        let vk = VerifyingKey::from_sec1_bytes(&bytes).unwrap();
        let sig_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .expect("the signature must verify");
    }

    #[test]
    fn the_public_key_is_a_raw_p256_point() {
        let kp = KeyPair::generate().unwrap();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(kp.public_base64())
            .unwrap();
        assert_eq!(bytes.len(), 65, "uncompressed point, not DER");
        assert_eq!(bytes[0], 0x04);
    }

    #[test]
    fn a_key_survives_its_byte_round_trip() {
        // This is what a backup file does, so it must be exact: a restored key that differs by one
        // byte invalidates every existing subscription.
        let kp = KeyPair::generate().unwrap();
        let restored = KeyPair::from_bytes(kp.private_bytes()).unwrap();
        assert_eq!(kp.public_base64(), restored.public_base64());
        assert_eq!(
            kp.jwt("https://a.test", "mailto:x@y.test", 1).unwrap().len(),
            restored.jwt("https://a.test", "mailto:x@y.test", 1).unwrap().len()
        );
    }

    #[test]
    fn a_wrong_length_key_is_refused() {
        assert!(KeyPair::from_bytes(&[0u8; 31]).is_err());
        assert!(KeyPair::from_bytes(&[0u8; 33]).is_err());
        assert!(KeyPair::from_bytes(&[0u8; 32]).is_err(), "an all-zero scalar is not a key");
    }

    #[test]
    fn exp_moves_with_the_clock() {
        let kp = KeyPair::generate().unwrap();
        let a = kp.jwt("https://a.test", "mailto:x@y.test", 100).unwrap();
        let b = kp.jwt("https://a.test", "mailto:x@y.test", 200).unwrap();
        // Different claims and a fresh ephemeral signature nonce, so the tokens must differ.
        assert_ne!(a, b);
    }
}
