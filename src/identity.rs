//! This PC's permanent ID, and the secret that proves it owns that ID.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

const FILE: &str = "identity.json";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Nine digits, shown to the user and typed on the other PC.
    pub id: String,
    /// Never shown. Without it, nobody else can go online with this ID.
    pub secret: String,
}

impl Identity {
    fn new() -> Self {
        let mut bytes = [0; 40];
        getrandom::fill(&mut bytes).expect("the system always provides random bytes");
        let (number, secret) = bytes.split_at(8);
        let number = u64::from_le_bytes(number.try_into().expect("split at 8"));
        Self {
            id: (100_000_000 + number % 900_000_000).to_string(),
            secret: secret.iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    pub fn load_or_create(folder: &Path) -> Result<Self> {
        let saved = std::fs::read(folder.join(FILE)).ok();
        match saved.and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok()) {
            Some(identity) if is_valid_id(&identity.id) => Ok(identity),
            _ => Self::replace(folder),
        }
    }

    /// Makes and saves a new identity, for when the ID turns out to be taken.
    pub fn replace(folder: &Path) -> Result<Self> {
        let identity = Self::new();
        std::fs::create_dir_all(folder).context("couldn't create the settings folder")?;
        std::fs::write(folder.join(FILE), serde_json::to_vec_pretty(&identity)?)
            .context("couldn't save this PC's ID")?;
        Ok(identity)
    }
}

pub fn is_valid_id(id: &str) -> bool {
    id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0')
}

/// "123456789" as "123 456 789".
pub fn spaced(id: &str) -> String {
    id.as_bytes()
        .chunks(3)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("popdesk-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn keeps_the_same_id_until_replaced() {
        let folder = folder("keep");
        let first = Identity::load_or_create(&folder).unwrap();
        assert!(is_valid_id(&first.id));
        assert_eq!(first.secret.len(), 64);
        assert!(Identity::load_or_create(&folder).unwrap() == first);
        let replaced = Identity::replace(&folder).unwrap();
        assert!(replaced != first);
        assert!(Identity::load_or_create(&folder).unwrap() == replaced);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn recovers_from_a_damaged_file() {
        let folder = folder("damaged");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(FILE), "{\"id\":\"12\"").unwrap();
        assert!(is_valid_id(&Identity::load_or_create(&folder).unwrap().id));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn checks_and_formats_ids() {
        assert!(is_valid_id("123456789"));
        for bad in ["", "12345678", "1234567890", "012345678", "12345678a"] {
            assert!(!is_valid_id(bad), "{bad}");
        }
        assert_eq!(spaced("123456789"), "123 456 789");
    }
}
