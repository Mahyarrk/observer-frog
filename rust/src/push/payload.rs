//! Encrypting an alert for one subscription, per RFC 8291 (`aes128gcm`).
//!
//! This is a thin, honest wrapper: the protocol belongs to `ece`, the primitives to `backend`, and
//! this module only turns a browser's two base64url fields into the byte strings `ece` wants. The
//! reason it is a separate file is that the base64url decoding is where a real bug lives — a
//! subscription's `p256dh` and `auth` arrive from JavaScript as unpadded base64url, and decoding
//! them as standard base64 yields a plausible-looking key that fails only at the phone.

use ece::Error;

/// A browser `PushSubscription`, as the dashboard receives it.
#[derive(Debug, Clone)]
pub struct Subscription {
    /// The push service endpoint. A capability URL: whoever holds it can send to that device.
    pub endpoint: String,
    /// The device's public key, base64url, 65 bytes decoded.
    pub p256dh: String,
    /// The auth secret, base64url, 16 bytes decoded.
    pub auth: String,
}

impl Subscription {
    /// Decode the two keys, rejecting anything the wrong shape before it reaches the crypto.
    ///
    /// Both are unpadded base64url by specification. `padded` accepts the padded spelling too,
    /// because a hand-rolled client sometimes sends it and refusing that would be pedantry rather
    /// than safety.
    pub fn keys(&self) -> Result<(Vec<u8>, Vec<u8>), String> {
        let p256dh = decode(&self.p256dh).map_err(|e| format!("p256dh: {e}"))?;
        let auth = decode(&self.auth).map_err(|e| format!("auth: {e}"))?;

        if p256dh.len() != 65 || p256dh[0] != 0x04 {
            return Err(format!(
                "p256dh must be an uncompressed P-256 point (65 bytes, 0x04 first), got {} bytes",
                p256dh.len()
            ));
        }
        if auth.len() != 16 {
            return Err(format!("auth must be 16 bytes, got {}", auth.len()));
        }
        if !self.endpoint.starts_with("https://") {
            return Err("endpoint must be https".to_string());
        }
        Ok((p256dh, auth))
    }
}

fn decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("empty".to_string());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
        .map_err(|e| e.to_string())
}

/// Encrypt one payload for one subscription.
///
/// `plaintext` is the JSON body the service worker will read out of `event.data`. `ece` produces a
/// single record; a payload larger than one record needs the padded/multi-record path, which web
/// push does not use because push services cap payloads well below that.
pub fn encrypt(sub: &Subscription, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let (p256dh, auth) = sub.keys()?;
    crate::push::init();
    ece::encrypt(&p256dh, &auth, plaintext).map_err(|e| describe(&e))
}

fn describe(e: &Error) -> String {
    match e {
        Error::CryptoError => "crypto backend refused the request".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use p256::elliptic_curve::sec1::ToSec1Point;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// A subscription with a real keypair, so decryption can prove the payload.
    fn subscription() -> (Subscription, p256::SecretKey, [u8; 16]) {
        // `rand_core` 0.10 dropped `OsRng`, and p256 0.14 no longer takes an RNG. This program
        // already links `getrandom` for its own key material, so a test key comes from the same
        // place rather than pulling a `rand` dependency in for one line.
        let mut scalar = [0u8; 32];
        getrandom::getrandom(&mut scalar).expect("entropy");
        let secret = p256::SecretKey::from_slice(&scalar).expect("a valid scalar");
        let public = secret.public_key().to_uncompressed_point();
        let auth = [0x42u8; 16];
        (
            Subscription {
                endpoint: "https://push.example.test/abc".into(),
                p256dh: b64(public.as_slice()),
                auth: b64(&auth),
            },
            secret,
            auth,
        )
    }

    /// The test that matters, and the one a compile cannot replace: encrypt, then decrypt with the
    /// device's private key and read the plaintext back. If the backend were wrong-but-self-
    /// consistent this still passes only if it agrees with `ece`'s record format.
    #[test]
    fn a_payload_round_trips_through_ece() {
        let (sub, secret, auth) = subscription();
        let plaintext = br#"{"title":"nginx is down","body":"card 3 red"}"#;

        let ct = encrypt(&sub, plaintext).expect("encrypt");
        assert!(ct.len() > plaintext.len(), "the record must carry a header and a tag");

        let public = secret.public_key().to_uncompressed_point();
        let components = ece::crypto::EcKeyComponents::new(
            secret.to_bytes().to_vec(),
            public.as_slice().to_vec(),
        );
        let back = ece::decrypt(&components, &auth, &ct).expect("decrypt");
        assert_eq!(back, plaintext, "the device must read exactly what was sent");
    }

    #[test]
    fn keys_are_validated_before_the_crypto_is_reached() {
        let (mut sub, _, _) = subscription();
        sub.p256dh = b64(&[0x04]); // too short
        assert!(sub.keys().is_err());
        assert!(encrypt(&sub, b"x").is_err());

        let (mut sub, _, _) = subscription();
        sub.auth = b64(&[0u8; 8]); // wrong length
        assert!(sub.keys().unwrap_err().contains("16 bytes"));

        let (mut sub, _, _) = subscription();
        sub.endpoint = "http://push.example.test/abc".into();
        assert!(sub.keys().unwrap_err().contains("https"));

        let (mut sub, _, _) = subscription();
        sub.p256dh = String::new();
        assert!(sub.keys().is_err());
    }

    #[test]
    fn padded_base64_is_accepted() {
        let (mut sub, _, _) = subscription();
        sub.p256dh = base64::engine::general_purpose::URL_SAFE.encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&sub.p256dh)
                .unwrap(),
        );
        assert!(sub.keys().is_ok());
    }
}
