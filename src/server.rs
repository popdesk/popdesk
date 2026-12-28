//! Which server a PC is on. Anyone can run one in their own Cloudflare account,
//! and PCs on different servers can still call each other: the caller visits the
//! server of the PC it calls. The servers don't need to know each other.

use std::path::{Path, PathBuf};

/// Used until someone picks another one. People only ever see its name.
const STANDARD: &str = "popdesk-signal.hamimifty.workers.dev";
const STANDARD_NAME: &str = "popdesk";
/// What a server is called in its owner's Cloudflare account, unless they change it.
const WORKER: &str = "popdesk-signal";
const CLOUDFLARE: &str = "workers.dev";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    host: String,
}

impl Server {
    pub fn standard() -> Self {
        Self {
            host: STANDARD.into(),
        }
    }

    /// Reads the name of a Cloudflare account, such as "friend", or a whole
    /// address, such as "https://popdesk.example.com".
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        let text = text.split_once("://").map_or(&*text, |(_, rest)| rest);
        let text = text.split('/').next()?;
        if text == STANDARD_NAME {
            return Some(Self::standard());
        }
        if text.contains(['.', ':']) {
            let (name, port) = text.split_once(':').map_or((text, None), |(name, port)| {
                (name, Some(port.parse::<u16>()))
            });
            let valid = name.len() <= 253
                && name.contains('.')
                && name.split('.').all(is_label)
                && port.is_none_or(|port| port.is_ok());
            valid.then(|| Self { host: text.into() })
        } else {
            is_label(text).then(|| Self {
                host: format!("{WORKER}.{text}.{CLOUDFLARE}"),
            })
        }
    }

    /// The shortest name that `parse` understands.
    pub fn name(&self) -> &str {
        if self.host == STANDARD {
            return STANDARD_NAME;
        }
        self.host
            .strip_prefix(WORKER)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(CLOUDFLARE))
            .and_then(|rest| rest.strip_suffix('.'))
            .filter(|name| is_label(name))
            .unwrap_or(&self.host)
    }

    pub fn url(&self, path: &str) -> String {
        // A server on this same PC is only for trying out changes to it.
        let is_here = self.host.starts_with("127.0.0.1:");
        let scheme = if is_here { "ws" } else { "wss" };
        format!("{scheme}://{}/{path}", self.host)
    }

    /// Every server gets its own ID and secret. With a shared secret, the owner of
    /// one server could pretend to be this PC on another.
    pub fn identity_folder(&self, settings: &Path) -> PathBuf {
        if *self == Self::standard() {
            settings.into()
        } else {
            settings
                .join("servers")
                .join(self.host.replace(':', "_port_"))
        }
    }

    /// The whole address, without any shortcut.
    pub fn address(&self) -> &str {
        &self.host
    }
}

/// One part of an internet address, between two dots.
fn is_label(text: &str) -> bool {
    (1..=63).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !text.starts_with('-')
        && !text.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_names_and_addresses() {
        for (text, name, url) in [
            (
                "friend",
                "friend",
                "wss://popdesk-signal.friend.workers.dev/ws",
            ),
            (
                " Friend-2 ",
                "friend-2",
                "wss://popdesk-signal.friend-2.workers.dev/ws",
            ),
            (
                "https://popdesk-signal.friend.workers.dev/",
                "friend",
                "wss://popdesk-signal.friend.workers.dev/ws",
            ),
            (
                "my-desk.friend.workers.dev",
                "my-desk.friend.workers.dev",
                "wss://my-desk.friend.workers.dev/ws",
            ),
            (
                "desk.example.com/ws?x=1",
                "desk.example.com",
                "wss://desk.example.com/ws",
            ),
            ("127.0.0.1:8787", "127.0.0.1:8787", "ws://127.0.0.1:8787/ws"),
        ] {
            let server = Server::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((server.name(), server.url("ws").as_str()), (name, url));
            assert_eq!(Server::parse(server.name()), Some(server.clone()));
        }
        for bad in [
            "", " ", "a b", "a@b", "-a", "a..b", ".", "a.b:port", "a:1", "..\\x.y", "é.com",
        ] {
            assert_eq!(Server::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn has_its_own_identity() {
        let folder = Path::new("settings");
        assert_eq!(Server::standard().identity_folder(folder), folder);
        assert_eq!(Server::standard().name(), "popdesk");
        assert_eq!(Server::parse(" Popdesk "), Some(Server::standard()));
        assert_eq!(Server::parse(STANDARD), Some(Server::standard()));
        let friend = Server::parse("friend").unwrap();
        assert_ne!(friend.identity_folder(folder), folder);
    }
}
