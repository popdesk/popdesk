//! Tells from a window's title whether it's a bank, a wallet or a password manager.

/// Whole words that only show up where money or passwords are.
const WORDS: &[&str] = &[
    "banking",
    "netbank",
    "nordea",
    "bkash",
    "nagad",
    "paypal",
    "revolut",
    "coinbase",
    "binance",
    "kraken",
    "metamask",
    "1password",
    "bitwarden",
    "keepass",
    "keepassxc",
    "lastpass",
    "dashlane",
];
/// Endings, for names like "S-Pankki", "Swedbank" and "Commerzbank".
const ENDINGS: &[&str] = &[
    "bank", "banks", "banken", "bankin", "pankki", "banque", "banco",
];
/// Things called a bank that hold no money.
const HARMLESS: &[&str] = &[
    "power", "food", "blood", "piggy", "data", "memory", "image", "question", "west", "river",
    "seed",
];

pub fn is_private(title: &str) -> bool {
    let title = title.to_lowercase();
    let mut before = "";
    for word in title.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        let bank = ENDINGS.iter().any(|ending| word.ends_with(ending));
        if WORDS.contains(&word) || (bank && !HARMLESS.contains(&before)) {
            return true;
        }
        before = word;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_private_windows() {
        for title in [
            "Log in - Nordea Netbank - Google Chrome",
            "S-Pankki – Verkkopankki — Mozilla Firefox",
            "BRAC Bank PLC. | Internet Banking and 3 more pages - Microsoft Edge",
            "bKash",
            "Swedbank",
            "PayPal: Summary",
            "My vault | Bitwarden Password Manager",
        ] {
            assert!(is_private(title), "{title}");
        }
        for title in [
            "",
            "Anker power bank 20000 mAh - Amazon",
            "Food bank near me - Google Search",
            "popdesk",
            "report.docx - Word",
            "bankruptcy law - Wikipedia",
        ] {
            assert!(!is_private(title), "{title}");
        }
    }
}
