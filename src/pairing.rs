//! Turns the one-time code into an encrypted channel for connection details.
//!
//! The code itself is never sent. SPAKE2 gives both PCs the same key only if
//! they typed the same code, and an attacker (including the signalling server)
//! gets a single guess per attempt with nothing to try guesses against offline.
//! The WebRTC fingerprints travel inside this channel, so the media connection
//! can't be intercepted either.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

const CODE_DIGITS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Host,
}

/// The two PCs used different codes, or a message was changed on the way.
#[derive(Debug, PartialEq, Eq)]
pub struct WrongCode;

/// A fresh random code, such as "048213".
pub fn new_code() -> String {
    let range = 10u32.pow(CODE_DIGITS as u32);
    // Skip the uneven tail of the u32 range so every code is equally likely.
    let limit = u32::MAX - u32::MAX % range;
    loop {
        let mut bytes = [0; 4];
        getrandom::fill(&mut bytes).expect("the system always provides random bytes");
        let number = u32::from_le_bytes(bytes);
        if number < limit {
            return format!("{:0CODE_DIGITS$}", number % range);
        }
    }
}

/// Half of a key exchange, waiting for the other PC's message.
pub struct Handshake {
    role: Role,
    context: Vec<u8>,
    state: Spake2<Ed25519Group>,
}

impl Handshake {
    /// Returns the handshake and the message to send to the other PC.
    pub fn start(role: Role, code: &str, viewer_id: &str, host_id: &str) -> (Self, Vec<u8>) {
        let password = Password::new(code.as_bytes());
        let viewer = Identity::new(viewer_id.as_bytes());
        let host = Identity::new(host_id.as_bytes());
        let (state, message) = match role {
            Role::Viewer => Spake2::<Ed25519Group>::start_a(&password, &viewer, &host),
            Role::Host => Spake2::<Ed25519Group>::start_b(&password, &viewer, &host),
        };
        let context = format!("popdesk v1 {viewer_id} {host_id}").into_bytes();
        let handshake = Self {
            role,
            context,
            state,
        };
        (handshake, message)
    }

    /// Succeeds even with a wrong code. The first `open` is what proves the code.
    pub fn finish(self, their_message: &[u8]) -> Result<SecureChannel, WrongCode> {
        let shared = self.state.finish(their_message).map_err(|_| WrongCode)?;
        let hkdf = Hkdf::<Sha256>::new(Some(&self.context), &shared);
        let cipher = |label: &[u8]| {
            let mut key = Key::default();
            hkdf.expand(label, &mut key)
                .expect("32 bytes is a valid length");
            ChaCha20Poly1305::new(&key)
        };
        let (from_viewer, from_host) = (cipher(b"viewer to host"), cipher(b"host to viewer"));
        let (sending, receiving) = match self.role {
            Role::Viewer => (from_viewer, from_host),
            Role::Host => (from_host, from_viewer),
        };
        Ok(SecureChannel {
            sending,
            receiving,
            sent: 0,
            received: 0,
        })
    }
}

/// Encrypts messages in both directions. They must arrive in order.
pub struct SecureChannel {
    sending: ChaCha20Poly1305,
    receiving: ChaCha20Poly1305,
    sent: u64,
    received: u64,
}

impl SecureChannel {
    pub fn seal(&mut self, message: &[u8]) -> Vec<u8> {
        let sealed = self
            .sending
            .encrypt(&nonce(self.sent), message)
            .expect("setup messages are far below the size limit");
        self.sent += 1;
        sealed
    }

    pub fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>, WrongCode> {
        let message = self
            .receiving
            .decrypt(&nonce(self.received), sealed)
            .map_err(|_| WrongCode)?;
        self.received += 1;
        Ok(message)
    }
}

/// Never repeats: each direction has its own key and counts its messages.
fn nonce(count: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[4..].copy_from_slice(&count.to_be_bytes());
    nonce
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(viewer_code: &str, host_code: &str, host_seen_by_viewer: &str) -> [SecureChannel; 2] {
        let (viewer, to_host) =
            Handshake::start(Role::Viewer, viewer_code, "111111111", host_seen_by_viewer);
        let (host, to_viewer) = Handshake::start(Role::Host, host_code, "111111111", "222222222");
        [
            viewer.finish(&to_viewer).unwrap(),
            host.finish(&to_host).unwrap(),
        ]
    }

    #[test]
    fn same_code_opens_a_channel_both_ways() {
        let [mut viewer, mut host] = pair("123456", "123456", "222222222");
        for text in ["offer", "candidate"] {
            let sealed = viewer.seal(text.as_bytes());
            assert_eq!(host.open(&sealed).unwrap(), text.as_bytes());
        }
        let sealed = host.seal(b"answer");
        assert_eq!(viewer.open(&sealed).unwrap(), b"answer");
    }

    #[test]
    fn wrong_code_or_wrong_pc_is_refused() {
        let [mut viewer, mut host] = pair("123456", "123457", "222222222");
        assert_eq!(host.open(&viewer.seal(b"offer")), Err(WrongCode));
        let [mut viewer, mut host] = pair("123456", "123456", "333333333");
        assert_eq!(host.open(&viewer.seal(b"offer")), Err(WrongCode));
    }

    #[test]
    fn changed_replayed_or_reflected_messages_are_refused() {
        let [mut viewer, mut host] = pair("123456", "123456", "222222222");
        let sealed = viewer.seal(b"offer");
        let mut changed = sealed.clone();
        changed[0] ^= 1;
        assert_eq!(host.open(&changed), Err(WrongCode));
        assert_eq!(viewer.open(&sealed), Err(WrongCode), "reflected");
        assert!(host.open(&sealed).is_ok());
        assert_eq!(host.open(&sealed), Err(WrongCode), "replayed");
    }

    #[test]
    fn garbage_handshakes_are_refused() {
        for message in [&[][..], &[0; 5], &[0xFF; 33]] {
            let (host, _) = Handshake::start(Role::Host, "123456", "111111111", "222222222");
            assert!(host.finish(message).is_err());
        }
    }

    #[test]
    fn codes_are_six_digits_and_vary() {
        let codes: std::collections::HashSet<String> = (0..200).map(|_| new_code()).collect();
        assert!(
            codes
                .iter()
                .all(|c| c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()))
        );
        assert!(codes.len() > 190);
    }
}
