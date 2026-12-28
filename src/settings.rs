//! What this PC remembers between two starts, apart from its identity.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::password::Password;
use crate::server::Server;
use crate::username::Username;

const FILE: &str = "settings.json";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Nothing for the standard server.
    server: Option<String>,
    /// Some servers only let in PCs that know their key.
    pub server_key: Option<String>,
    pub username: Option<Username>,
    /// Whoever knows it gets in without asking.
    pub password: Option<Password>,
    /// The keys of usernames that were reached before, so nobody types them twice.
    pub contacts: BTreeMap<String, String>,
    /// PCs that were let in before, as "ID@server".
    pub known: BTreeSet<String>,
    /// PCs that can't ask any more, as "ID@server".
    pub blocked: BTreeSet<String>,
}

impl Settings {
    /// Starts fresh if there are none, or if they can't be read.
    pub fn load(folder: &Path) -> Self {
        std::fs::read(folder.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, folder: &Path) -> Result<()> {
        let text = serde_json::to_vec_pretty(self)?;
        std::fs::create_dir_all(folder).context("couldn't create the settings folder")?;
        // Written next to it first, so a crash can't leave half a file.
        let new = folder.join("settings.new.json");
        std::fs::write(&new, text)
            .and_then(|()| std::fs::rename(&new, folder.join(FILE)))
            .context("couldn't save the settings")
    }

    pub fn server(&self) -> Server {
        self.server
            .as_deref()
            .and_then(Server::parse)
            .unwrap_or_else(Server::standard)
    }

    pub fn set_server(&mut self, server: &Server) {
        self.server = (*server != Server::standard()).then(|| server.address().to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_remembered() {
        let folder =
            std::env::temp_dir().join(format!("popdesk-test-{}-settings", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(Settings::load(&folder), Settings::default());
        assert_eq!(Settings::default().server(), Server::standard());

        let friend = Server::parse("friend").unwrap();
        let mut settings = Settings {
            username: Username::new("robin"),
            contacts: [("friend".into(), "k7f29xqd".into())].into(),
            blocked: ["123456789@friend".into()].into(),
            ..Settings::default()
        };
        settings.set_server(&friend);
        settings.save(&folder).unwrap();
        assert_eq!(Settings::load(&folder), settings);
        assert_eq!(Settings::load(&folder).server(), friend);

        settings.set_server(&Server::standard());
        assert_eq!(
            settings.server, None,
            "follows the standard if it ever moves"
        );
        std::fs::write(folder.join(FILE), r#"{"server":"friend"}"#).unwrap();
        assert_eq!(
            Settings::load(&folder).server(),
            friend,
            "others are optional"
        );
        std::fs::write(folder.join(FILE), r#"{"server":"#).unwrap();
        assert_eq!(Settings::load(&folder), Settings::default());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
