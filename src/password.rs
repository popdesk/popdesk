//! A permanent password, for reaching your own PC when nobody sits at it.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use argon2::Argon2;
use serde::{Deserialize, Serialize};

use crate::hex::{from_hex, to_hex};
use crate::sealing;

pub const MIN_LENGTH: usize = 10;
pub const MAX_LENGTH: usize = 64;
/// Wrong ones in a row before waiting starts.
const FREE_TRIES: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_secs(3600);

/// The two can't be mixed up: a code has six digits, and a password is longer.
pub fn is_code(text: &str) -> bool {
    text.len() == 6 && text.bytes().all(|b| b.is_ascii_digit())
}

/// Says what's wrong with a password, if anything.
pub fn problem(password: &str) -> Option<&'static str> {
    let mut different: Vec<char> = password.chars().collect();
    different.sort_unstable();
    different.dedup();
    if password.len() < MIN_LENGTH {
        Some("The password needs at least 10 characters.")
    } else if password.len() > MAX_LENGTH {
        Some("The password can have at most 64 characters.")
    } else if different.len() < 5 || password.bytes().all(|b| b.is_ascii_digit()) {
        Some("That password is too easy to guess. Mix letters and digits.")
    } else {
        None
    }
}

/// What this PC keeps of its password: enough to check it, but not the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Password {
    /// The ID it belongs to. With another ID it has to be set again.
    id: String,
    stretched: Stored,
}

impl Password {
    pub fn new(password: &str, id: &str) -> Result<Self> {
        Ok(Self {
            id: id.to_owned(),
            stretched: Stored::new(&stretch(password, id))?,
        })
    }

    pub fn is_for(&self, id: &str) -> bool {
        self.id == id
    }

    /// The same as `stretch` gives for the right password.
    pub fn stretched(&self, id: &str) -> Option<String> {
        self.stretched.read().filter(|_| self.is_for(id))
    }
}

/// What the two PCs compare instead of the password. It's slow to work out, and
/// different for every PC, so a list of common passwords can't be prepared.
pub fn stretch(password: &str, host_id: &str) -> String {
    let mut output = [0; 32];
    let salt = format!("popdesk password v1 {host_id}");
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt.as_bytes(), &mut output)
        .expect("the lengths are always valid");
    to_hex(&output)
}

/// Encrypted, so it can only be read on this PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct Stored(String);

impl Stored {
    fn new(secret: &str) -> Result<Self> {
        let sealed = sealing::seal(secret.as_bytes()).context("couldn't save the password")?;
        Ok(Self(to_hex(&sealed)))
    }

    fn read(&self) -> Option<String> {
        let plain = sealing::unseal(&from_hex(&self.0)?).ok()?;
        String::from_utf8(plain).ok()
    }
}

/// Slows down guessing. Every wrong password doubles the wait.
#[derive(Default)]
pub struct Tries {
    wrong: u32,
    wait_until: Option<Instant>,
}

impl Tries {
    pub fn may_try(&self, now: Instant) -> bool {
        self.wait_until.is_none_or(|until| until <= now)
    }

    /// Returns true if nobody may try for a while now.
    pub fn wrong(&mut self, now: Instant) -> bool {
        self.wrong += 1;
        let Some(doublings) = self.wrong.checked_sub(FREE_TRIES) else {
            return false;
        };
        let wait = FIRST_WAIT * 2u32.pow(doublings.min(6));
        self.wait_until = Some(now + wait.min(LONGEST_WAIT));
        true
    }

    pub fn right(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_weak_passwords() {
        for good in ["correct-horse", "xK4!pq92Lm", &"abcde".repeat(12)] {
            assert_eq!(problem(good), None, "{good}");
            assert!(!is_code(good));
        }
        for bad in [
            "",
            "short",
            "123456",
            "1234567890123",
            "aaaaaaaaaaaa",
            &"abcde".repeat(13),
        ] {
            assert!(problem(bad).is_some(), "{bad}");
        }
        assert!(is_code("012345"));
        assert!(!is_code("01234") && !is_code("0123456") && !is_code("01234a"));
    }

    #[test]
    fn is_unreadable_on_disk() {
        let (id, stretched) = ("123456789", stretch("correct-horse", "123456789"));
        let password = Password::new("correct-horse", id).unwrap();
        let text = serde_json::to_string(&password).unwrap();
        for secret in ["correct-horse", &stretched, &to_hex(stretched.as_bytes())] {
            assert!(!text.contains(secret));
        }
        let read: Password = serde_json::from_str(&text).unwrap();
        assert_eq!(read.stretched(id), Some(stretched));
        assert_eq!(read.stretched("987654321"), None, "belongs to another ID");
        assert_eq!(Stored("00ff".into()).read(), None);
    }

    #[test]
    fn differs_for_every_pc() {
        let one = stretch("correct-horse", "123456789");
        assert_eq!(one, stretch("correct-horse", "123456789"));
        assert_ne!(one, stretch("correct-horse", "123456788"));
        assert_ne!(one, stretch("correct-hors3", "123456789"));
    }

    #[test]
    fn guessing_gets_slower_and_slower() {
        let mut now = Instant::now();
        let mut tries = Tries::default();
        let start = now;
        for _ in 0..FREE_TRIES - 1 {
            assert!(!tries.wrong(now));
        }
        assert!(tries.may_try(now));
        for _ in 0..20 {
            assert!(tries.wrong(now));
            assert!(!tries.may_try(now + Duration::from_secs(59)));
            while !tries.may_try(now) {
                now += Duration::from_secs(1);
            }
        }
        assert!(now - start > Duration::from_secs(14 * 3600));
        tries.right();
        assert!(tries.may_try(now) && !tries.wrong(now));
    }
}
