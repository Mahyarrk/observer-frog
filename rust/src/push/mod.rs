//! The cryptography web push needs, and nothing else.
//!
//! Three pieces, deliberately separated from the network layer so they can be proven against known
//! answers rather than against themselves:
//!
//!   1. `backend` — the primitives `ece` calls. The crate implements RFC 8291's protocol but supplies
//!      no cryptography: with `default-features = false` its `autoinit_crypto()` is an empty function
//!      and every `encrypt()` panics with "cryptographer not initialized". This module is that
//!      cryptographer, built from `p256`, `aes-gcm`, `hkdf` and `sha2` — no openssl, no ring.
//!   2. `payload` — RSA-less, plain `ece::encrypt` over a subscription's `p256dh` and `auth`.
//!   3. `vapid` — the ES256 JWT that authorises the push, and the key pair it is signed with.
//!
//! Nothing here does I/O, so all of it is testable on any machine.

pub mod backend;
pub mod keystore;
pub mod payload;
pub mod send;
pub mod vapid;

use std::sync::Once;

static INIT: Once = Once::new();

/// Register the pure-Rust cryptographer with `ece`.
///
/// Must run before the first `encrypt`. `ece` holds it in a `OnceCell` and panics if it is missing,
/// so this is called from every entry point that might push rather than from `main`: a test that
/// only calls `encrypt` should not have to know the process bootstrap exists.
pub fn init() {
    INIT.call_once(|| {
        // The result is ignored on purpose: `set_cryptographer` fails only if one is already set,
        // and a second call is exactly the case this guards.
        let _ = ece::crypto::set_boxed_cryptographer(Box::new(backend::P256Backend));
    });
}
