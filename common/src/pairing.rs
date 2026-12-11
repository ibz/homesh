//! Pairing: how a new device gets the network key, and how the gateway backs
//! it up on the server. See DESIGN.md, "Pairing".
//!
//! The network key is sealed to the recipient's X25519 public key: a fresh
//! ephemeral key pair, X25519 with the recipient's key, SHA-256 of the shared
//! secret and both public keys as the AES-128-CCM key. Someone who only
//! listens can't read it; only the holder of the recipient's secret can.
//!
//! - New node: a fresh X25519 key pair per boot; its public key goes in JOIN.
//! - Gateway ↔ server (backup and restore): their Ed25519 keys, converted
//!   (`SigningKey::to_scalar_bytes`, `VerifyingKey::to_montgomery`).

use aes::Aes128;
use ccm::Ccm;
use ccm::aead::{AeadInOut, KeyInit};
use ccm::consts::{U8, U13};
use curve25519_dalek::montgomery::MontgomeryPoint;
use sha2::{Digest, Sha256};

/// The radio network key.
pub type NetKey = [u8; 16];
/// Ephemeral public key (32), encrypted key (16), tag (8).
pub const SEALED_LEN: usize = 56;
pub type Sealed = [u8; SEALED_LEN];

type Cipher = Ccm<Aes128, U8, U13>;

/// The X25519 public key for `secret` (any 32 random bytes).
pub fn public(secret: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

fn cipher(shared: &MontgomeryPoint, eph: &[u8; 32], to: &[u8; 32]) -> Option<Cipher> {
    // A low-order public key gives an all-zero secret: refuse it.
    if shared.to_bytes() == [0; 32] {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"homesh pairing v1");
    h.update(shared.to_bytes());
    h.update(eph);
    h.update(to);
    let d = h.finalize();
    let mut k = [0u8; 16];
    k.copy_from_slice(&d[..16]);
    Some(Cipher::new(&k.into()))
}

/// Seal `key` to the X25519 public key `to`. `eph_secret`: 32 fresh random
/// bytes, used once.
pub fn seal(eph_secret: &[u8; 32], to: &[u8; 32], key: &NetKey) -> Option<Sealed> {
    let eph = public(eph_secret);
    let shared = MontgomeryPoint(*to).mul_clamped(*eph_secret);
    let c = cipher(&shared, &eph, to)?;
    let mut ct = *key;
    // Nonce zero: every key is used once (fresh ephemeral key).
    let tag = c.encrypt_inout_detached(&[0u8; 13].into(), &[], (&mut ct[..]).into()).ok()?;
    let mut out = [0u8; SEALED_LEN];
    out[..32].copy_from_slice(&eph);
    out[32..48].copy_from_slice(&ct);
    out[48..].copy_from_slice(&tag);
    Some(out)
}

/// Open what [`seal`] made for the public key of `secret`.
pub fn open(secret: &[u8; 32], sealed: &Sealed) -> Option<NetKey> {
    let eph: [u8; 32] = sealed[..32].try_into().ok()?;
    let shared = MontgomeryPoint(eph).mul_clamped(*secret);
    let c = cipher(&shared, &eph, &public(secret))?;
    let mut key: NetKey = sealed[32..48].try_into().ok()?;
    let tag: [u8; 8] = sealed[48..].try_into().ok()?;
    c.decrypt_inout_detached(&[0u8; 13].into(), &[], (&mut key[..]).into(), &tag.into()).ok()?;
    Some(key)
}

/// Hex, for JSON and logs.
pub fn sealed_from_hex(s: &str) -> Option<Sealed> {
    let b = s.as_bytes();
    if b.len() != SEALED_LEN * 2 {
        return None;
    }
    let mut out = [0u8; SEALED_LEN];
    for (i, o) in out.iter_mut().enumerate() {
        let d = |c: u8| (c as char).to_digit(16);
        *o = (d(b[2 * i])? * 16 + d(b[2 * i + 1])?) as u8;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: NetKey = [0x42; 16];

    #[test]
    fn seal_open() {
        let node = [7u8; 32];
        let s = seal(&[9u8; 32], &public(&node), &KEY).unwrap();
        assert_eq!(open(&node, &s), Some(KEY));
        assert_eq!(open(&[8u8; 32], &s), None, "other recipient");
        let mut t = s;
        t[40] ^= 1;
        assert_eq!(open(&node, &t), None, "tampered");
        assert_eq!(seal(&[9u8; 32], &[0u8; 32], &KEY), None, "low-order key");
    }

    #[test]
    fn with_ed25519_keys() {
        use ed25519_dalek::SigningKey;
        let server = SigningKey::from_bytes(&[3u8; 32]);
        let to = server.verifying_key().to_montgomery().to_bytes();
        assert_eq!(to, public(&server.to_scalar_bytes()));
        let s = seal(&[5u8; 32], &to, &KEY).unwrap();
        assert_eq!(open(&server.to_scalar_bytes(), &s), Some(KEY));
    }

    #[test]
    fn hex() {
        let s = seal(&[9u8; 32], &public(&[7u8; 32]), &KEY).unwrap();
        let h: std::string::String = s.iter().map(|b| std::format!("{b:02x}")).collect();
        assert_eq!(sealed_from_hex(&h), Some(s));
        assert_eq!(sealed_from_hex("zz"), None);
    }
}
