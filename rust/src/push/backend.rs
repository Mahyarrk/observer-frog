//! The pure-Rust `Cryptographer` that `ece` needs in order to function.
//!
//! `ece` is an RFC 8291 state machine with no primitives of its own. Every one of the nine methods
//! below is called by it: P-256 ECDH for the shared secret, HKDF-SHA256 for the key derivation, and
//! AES-128-GCM for the record. They come from `p256`, `hkdf`/`sha2` and `aes-gcm` — the same family
//! `rustls` already pulls in through `ring`, so this adds no C toolchain and no openssl.
//!
//! A note on why this exists at all: the alternative was `web-push`, which is async and pins
//! `hyper` 0.14. This program has no runtime, and adopting an executor for one feature is a cost
//! paid forever. The alternative to *this* file was hand-rolling RFC 8291, whose failure mode is
//! silent — the push service accepts a payload the phone cannot decrypt — so the protocol stays in
//! the crate and only the primitives are ours.

use ece::crypto::{Cryptographer, EcKeyComponents, LocalKeyPair, RemotePublicKey};
use ece::Error;
use p256::elliptic_curve::sec1::ToEncodedPoint;

pub struct P256Backend;

struct Local(p256::SecretKey);
struct Remote(p256::PublicKey);

impl LocalKeyPair for Local {
    fn pub_as_raw(&self) -> ece::Result<Vec<u8>> {
        Ok(self.0.public_key().to_encoded_point(false).as_bytes().to_vec())
    }

    fn raw_components(&self) -> ece::Result<EcKeyComponents> {
        Ok(EcKeyComponents::new(self.0.to_bytes().to_vec(), self.pub_as_raw()?))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl RemotePublicKey for Remote {
    fn as_raw(&self) -> ece::Result<Vec<u8>> {
        Ok(self.0.to_encoded_point(false).as_bytes().to_vec())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Cryptographer for P256Backend {
    fn generate_ephemeral_keypair(&self) -> ece::Result<Box<dyn LocalKeyPair>> {
        let mut bytes = [0u8; 32];
        self.random_bytes(&mut bytes)?;
        // `from_slice` rejects zero and out-of-range scalars, which is the validation a raw random
        // 32 bytes genuinely needs.
        let key = p256::SecretKey::from_slice(&bytes).map_err(|_| Error::CryptoError)?;
        Ok(Box::new(Local(key)))
    }

    fn import_key_pair(&self, components: &EcKeyComponents) -> ece::Result<Box<dyn LocalKeyPair>> {
        let key = p256::SecretKey::from_slice(components.private_key())
            .map_err(|_| Error::CryptoError)?;
        Ok(Box::new(Local(key)))
    }

    fn import_public_key(&self, raw: &[u8]) -> ece::Result<Box<dyn RemotePublicKey>> {
        let key = p256::PublicKey::from_sec1_bytes(raw).map_err(|_| Error::CryptoError)?;
        Ok(Box::new(Remote(key)))
    }

    fn compute_ecdh_secret(
        &self,
        remote: &dyn RemotePublicKey,
        local: &dyn LocalKeyPair,
    ) -> ece::Result<Vec<u8>> {
        let local = local.as_any().downcast_ref::<Local>().ok_or(Error::CryptoError)?;
        let remote = remote.as_any().downcast_ref::<Remote>().ok_or(Error::CryptoError)?;
        let shared = p256::ecdh::diffie_hellman(local.0.to_nonzero_scalar(), remote.0.as_affine());
        Ok(shared.raw_secret_bytes().to_vec())
    }

    fn hkdf_sha256(&self, salt: &[u8], secret: &[u8], info: &[u8], len: usize) -> ece::Result<Vec<u8>> {
        let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), secret);
        let mut out = vec![0u8; len];
        hk.expand(info, &mut out).map_err(|_| Error::CryptoError)?;
        Ok(out)
    }

    fn aes_gcm_128_encrypt(&self, key: &[u8], iv: &[u8], data: &[u8]) -> ece::Result<Vec<u8>> {
        use aes_gcm::{AeadInPlace, KeyInit};
        let cipher = aes_gcm::Aes128Gcm::new_from_slice(key).map_err(|_| Error::CryptoError)?;
        let mut buf = data.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(iv.into(), b"", &mut buf)
            .map_err(|_| Error::CryptoError)?;
        buf.extend_from_slice(&tag);
        Ok(buf)
    }

    fn aes_gcm_128_decrypt(&self, key: &[u8], iv: &[u8], ct: &[u8]) -> ece::Result<Vec<u8>> {
        use aes_gcm::{AeadInPlace, KeyInit};
        let cipher = aes_gcm::Aes128Gcm::new_from_slice(key).map_err(|_| Error::CryptoError)?;
        if ct.len() < 16 {
            return Err(Error::DecryptTruncated);
        }
        let (body, tag) = ct.split_at(ct.len() - 16);
        let mut buf = body.to_vec();
        cipher
            .decrypt_in_place_detached(iv.into(), b"", &mut buf, tag.into())
            .map_err(|_| Error::CryptoError)?;
        Ok(buf)
    }

    fn random_bytes(&self, dest: &mut [u8]) -> ece::Result<()> {
        getrandom::getrandom(dest).map_err(|_| Error::CryptoError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ece::crypto::Cryptographer;

    /// The backend's own contract, checked without `ece` in the way: each primitive must behave.
    #[test]
    fn primitives_round_trip() {
        let be = P256Backend;
        let mut iv = [0u8; 12];
        be.random_bytes(&mut iv).unwrap();
        let key = [7u8; 16];

        let ct = be.aes_gcm_128_encrypt(&key, &iv, b"observer-frog").unwrap();
        assert_ne!(&ct[..15], b"observer-frog", "the ciphertext must not be the plaintext");
        let pt = be.aes_gcm_128_decrypt(&key, &iv, &ct).unwrap();
        assert_eq!(pt, b"observer-frog");

        // A tampered tag must fail rather than return garbage.
        let mut bad = ct.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        assert!(be.aes_gcm_128_decrypt(&key, &iv, &bad).is_err(), "a broken tag must be refused");

        let out = be.hkdf_sha256(b"salt", b"secret", b"info", 32).unwrap();
        assert_eq!(out.len(), 32);
        assert_ne!(out, be.hkdf_sha256(b"salt", b"secret", b"other", 32).unwrap());
    }

    /// Two key pairs must agree on a shared secret, and the public key must survive a round trip
    /// through the binary encoding a browser sends.
    #[test]
    fn ecdh_agrees_and_public_keys_survive_encoding() {
        let be = P256Backend;
        let a = be.generate_ephemeral_keypair().unwrap();
        let b = be.generate_ephemeral_keypair().unwrap();

        let a_pub = be.import_public_key(&a.pub_as_raw().unwrap()).unwrap();
        let b_pub = be.import_public_key(&b.pub_as_raw().unwrap()).unwrap();

        let ab = be.compute_ecdh_secret(&*b_pub, &*a).unwrap();
        let ba = be.compute_ecdh_secret(&*a_pub, &*b).unwrap();
        assert_eq!(ab, ba, "ECDH must be symmetric");
        assert_eq!(ab.len(), 32);

        // An uncompressed P-256 point is 65 bytes starting 0x04, which is what a subscription's
        // `p256dh` decodes to.
        let raw = a.pub_as_raw().unwrap();
        assert_eq!(raw.len(), 65);
        assert_eq!(raw[0], 0x04);
    }

    #[test]
    fn a_malformed_public_key_is_refused_not_panicked() {
        let be = P256Backend;
        assert!(be.import_public_key(&[0x04]).is_err());
        assert!(be.import_public_key(&[]).is_err());
        assert!(be.import_public_key(&[0x05; 65]).is_err(), "0x05 is not a valid SEC1 prefix");
    }
}
