//! Encrypted delivery between the two disposable tenants. The driver-only
//! protocol and both peers' key material stay out of the shipped helper.

use std::error::Error;
use std::fs;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use rand::RngCore;
use sha2::Sha256;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};
use zeroize::Zeroizing;

type DriverResult<T> = Result<T, Box<dyn Error>>;

pub const DRIVER_KDF_DOMAIN: &str = "lunarwing.darkirc.stage-c.driver.v1";

pub fn installed_field(dir: &Path, contact: &str, field: &str) -> DriverResult<String> {
    let config = Zeroizing::new(fs::read_to_string(dir.join("darkirc_config.toml"))?);
    let document: toml::Table = toml::from_str(&config).map_err(|_| "invalid peer config")?;
    document
        .get("contact")
        .and_then(|contacts| contacts.get(contact))
        .and_then(|entry| entry.get(field))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "missing installed contact field".into())
}

fn decode_key(encoded: &str) -> DriverResult<[u8; 32]> {
    let decoded = Zeroizing::new(bs58::decode(encoded).into_vec()?);
    decoded
        .as_slice()
        .try_into()
        .map_err(|_| "key material is not 32 bytes".into())
}

fn dm_key(dir: &Path, contact: &str) -> DriverResult<Zeroizing<[u8; 32]>> {
    let own_private = Zeroizing::new(installed_field(dir, contact, "my_dm_chacha_secret")?);
    let peer_public = installed_field(dir, contact, "dm_chacha_public")?;
    let secret = StaticSecret::from(decode_key(&own_private)?);
    let peer = X25519PublicKey::from(decode_key(&peer_public)?);
    let shared = secret.diffie_hellman(&peer);
    let hkdf = Hkdf::<Sha256>::new(Some(DRIVER_KDF_DOMAIN.as_bytes()), shared.as_bytes());
    let mut key = Zeroizing::new([0_u8; 32]);
    hkdf.expand(b"dm-round-trip", &mut *key)
        .map_err(|_| "DM key expansion failed")?;
    Ok(key)
}

/// A decryption failure is an observation; setup errors are inconclusive.
pub fn deliver(
    from: (&Path, &str),
    to: (&Path, &str),
    plaintext: &[u8],
    corrupt: bool,
) -> DriverResult<Option<Vec<u8>>> {
    let sender = dm_key(from.0, from.1)?;
    let recipient = dm_key(to.0, to.1)?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.try_fill_bytes(&mut nonce)?;
    let nonce = Nonce::from_slice(&nonce);
    let mut ciphertext = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&*sender))
        .encrypt(nonce, plaintext)
        .map_err(|_| "DM sealing failed")?;
    if corrupt && let Some(byte) = ciphertext.first_mut() {
        *byte ^= 0xff;
    }
    Ok(Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&*recipient))
        .decrypt(nonce, ciphertext.as_slice())
        .ok())
}
