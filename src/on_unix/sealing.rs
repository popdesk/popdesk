//! Encrypts secrets with this computer's own number, so a copy of the settings
//! tells nothing on another one. The file itself is only for this user.

use anyhow::{Context as _, Result, ensure};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

const NONCE: usize = 12;

pub fn seal(secret: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).expect("the system always provides random bytes");
    let sealed = cipher()?
        .encrypt(Nonce::from_slice(&nonce), secret)
        .ok()
        .context("couldn't encrypt")?;
    Ok([&nonce[..], &sealed].concat())
}

pub fn unseal(sealed: &[u8]) -> Result<Vec<u8>> {
    ensure!(sealed.len() > NONCE, "too short");
    let (nonce, sealed) = sealed.split_at(NONCE);
    cipher()?
        .decrypt(Nonce::from_slice(nonce), sealed)
        .ok()
        .context("made on another computer")
}

fn cipher() -> Result<ChaCha20Poly1305> {
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(None, &computer()?)
        .expand(b"popdesk settings v1", &mut key)
        .expect("a valid length");
    Ok(ChaCha20Poly1305::new(Key::from_slice(&key)))
}

/// A number that every installation of the system has, and no other shares.
#[cfg(target_os = "linux")]
fn computer() -> Result<Vec<u8>> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|file| std::fs::read(file).ok())
        .filter(|id| id.len() >= 32)
        .context("this computer has no number")
}

#[cfg(target_os = "macos")]
fn computer() -> Result<Vec<u8>> {
    let mut id = [0; 16];
    let wait = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let result = unsafe { libc::gethostuuid(id.as_mut_ptr(), &raw const wait) };
    ensure!(result == 0, "this computer has no number");
    Ok(id.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_opens_what_it_sealed() {
        let sealed = seal(b"secret").unwrap();
        assert_ne!(sealed, seal(b"secret").unwrap(), "never the same twice");
        assert_eq!(unseal(&sealed).unwrap(), b"secret");
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(unseal(&changed).is_err());
        assert!(unseal(&sealed[..5]).is_err());
    }
}
