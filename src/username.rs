//! Usernames: a way to be called without telling anyone your ID or your server.
//!
//! A username comes with a key, and only someone who has both can look it up.
//! Everything is scrambled before it leaves this PC, so the directory that lists
//! usernames can't read a key or tell which server a username belongs to.

use argon2::Argon2;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};

use crate::hex::{from_hex, to_hex};

/// No I, L, O or U, which look like other characters or make up words.
const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const KEY_LENGTH: usize = 8;
const NAME_LENGTH: std::ops::RangeInclusive<usize> = 3..=30;
const NONCE_LENGTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Username {
    pub name: String,
    key: String,
}

/// Where the owner of a username can be called.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Home {
    pub id: String,
    pub server: String,
}

/// What the directory gets to see of a username.
pub struct Scrambled {
    pub name: String,
    pub key: String,
    cipher: ChaCha20Poly1305,
}

impl Username {
    /// With a new random key. The key can't be chosen, because people pick bad ones.
    pub fn new(name: &str) -> Option<Self> {
        let name = clean_name(name)?;
        let mut bytes = [0; KEY_LENGTH];
        getrandom::fill(&mut bytes).expect("the system always provides random bytes");
        let key = bytes
            .iter()
            .map(|byte| char::from(ALPHABET[usize::from(byte % 32)]))
            .collect();
        Some(Self { name, key })
    }

    pub fn from_parts(name: &str, key: &str) -> Option<Self> {
        let key: String = key
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| match c.to_ascii_lowercase() {
                'o' => '0',
                'i' | 'l' => '1',
                c => c,
            })
            .collect();
        let valid = key.len() == KEY_LENGTH && key.bytes().all(|b| ALPHABET.contains(&b));
        Some(Self {
            name: clean_name(name).filter(|_| valid)?,
            key,
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Takes a moment on purpose: it makes guessing a key or a name slow.
    pub fn scramble(&self) -> Scrambled {
        let name = stretch::<32>(self.name.as_bytes(), b"popdesk username name v1");
        let salt = format!("popdesk username key v1 {}", self.name);
        let secrets = stretch::<64>(self.key.as_bytes(), salt.as_bytes());
        let (key, cipher) = secrets.split_at(32);
        Scrambled {
            name: to_hex(&name),
            key: to_hex(key),
            cipher: ChaCha20Poly1305::new(Key::from_slice(cipher)),
        }
    }
}

/// Such as "robin-k7f2-9xqd". Names can't contain a dash, so it can be read back.
impl std::fmt::Display for Username {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (first, second) = self.key.split_at(KEY_LENGTH / 2);
        write!(f, "{}-{first}-{second}", self.name)
    }
}

impl Scrambled {
    pub fn seal(&self, home: &Home) -> String {
        let mut nonce = [0; NONCE_LENGTH];
        getrandom::fill(&mut nonce).expect("the system always provides random bytes");
        let plain = serde_json::to_vec(home).expect("a home always encodes");
        let sealed = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), &*plain)
            .expect("a home is far below the size limit");
        to_hex(&nonce) + &to_hex(&sealed)
    }

    pub fn open(&self, data: &str) -> Option<Home> {
        let data = from_hex(data)?;
        let (nonce, sealed) = data.split_at_checked(NONCE_LENGTH)?;
        let plain = self.cipher.decrypt(Nonce::from_slice(nonce), sealed).ok()?;
        serde_json::from_slice(&plain).ok()
    }
}

/// Splits what someone typed into a name and, if there is one, a key.
pub fn split(text: &str) -> (&str, Option<&str>) {
    match text.trim().split_once('-') {
        Some((name, key)) => (name, Some(key)),
        None => (text.trim(), None),
    }
}

/// Lowercase letters, digits, dots and underscores, with at least one letter, so
/// nobody confuses a username with an ID.
pub fn clean_name(name: &str) -> Option<String> {
    let name = name.trim().to_ascii_lowercase();
    let valid = NAME_LENGTH.contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_')
        && name.bytes().any(|b| b.is_ascii_lowercase())
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..");
    valid.then_some(name)
}

fn stretch<const LENGTH: usize>(secret: &[u8], salt: &[u8]) -> [u8; LENGTH] {
    let mut output = [0; LENGTH];
    Argon2::default()
        .hash_password_into(secret, salt, &mut output)
        .expect("the lengths are always valid");
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_be_written_down_and_typed_back() {
        let username = Username::new(" Robin_1 ").unwrap();
        assert_eq!(username.name, "robin_1");
        let text = username.to_string();
        assert_eq!(text.len(), "robin_1-k7f2-9xqd".len());
        for typed in [text.clone(), text.to_uppercase(), text.replace("-", " - ")] {
            let (name, key) = split(&typed);
            let read = Username::from_parts(name, key.unwrap());
            assert_eq!(read.as_ref(), Some(&username), "{typed}");
        }
        assert_eq!(split("robin"), ("robin", None));
        assert_ne!(
            Username::new("robin_1"),
            Some(username),
            "a new key each time"
        );

        let lookalikes = Username::from_parts("robin", "OIL0-1234").unwrap();
        assert_eq!(lookalikes.key(), "01101234");
        for bad in ["", "k7f2", "k7f2-9xqd-1", "k7f2-9xqu", "k7f2-9xqé"] {
            assert_eq!(Username::from_parts("robin", bad), None, "{bad}");
        }
    }

    #[test]
    fn allows_only_sensible_names() {
        for good in ["abc", "a.b", "x_1", "2fast", &"a".repeat(30)] {
            assert_eq!(clean_name(good).as_deref(), Some(good));
        }
        for bad in [
            "",
            "ab",
            "123456789",
            ".abc",
            "abc.",
            "a..b",
            "a b",
            "a-b",
            "a@b",
            "é12",
            &"a".repeat(31),
        ] {
            assert_eq!(clean_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_right_key_opens_it() {
        let home = Home {
            id: "123456789".into(),
            server: "popdesk-signal.friend.workers.dev".into(),
        };
        let username = Username::from_parts("robin", "k7f29xqd").unwrap();
        let scrambled = username.scramble();
        let sealed = scrambled.seal(&home);
        assert!(sealed.len() <= 1024, "the server takes no more");
        assert_ne!(sealed, scrambled.seal(&home), "never looks the same twice");
        assert_eq!(username.scramble().open(&sealed), Some(home));

        let others = [("robin", "k7f29xqe"), ("robim", "k7f29xqd")];
        for (name, key) in others {
            let other = Username::from_parts(name, key).unwrap().scramble();
            assert_eq!(other.open(&sealed), None);
            assert_ne!(other.key, scrambled.key, "names don't share anything");
        }
        for broken in ["", "00", "zz", &sealed[..sealed.len() - 2]] {
            assert_eq!(scrambled.open(broken), None);
        }
    }
}
