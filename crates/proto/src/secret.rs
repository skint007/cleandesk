use std::fmt;

use serde::{Deserialize, Serialize};

const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz023456789";
const CODE_CHARS: usize = 8;
const TOKEN_CHARS: usize = 32;

/// A random token. `Debug` hides the value so it cannot end up in logs.
#[derive(Clone, Serialize, Deserialize)]
pub struct Secret(String);

impl Secret {
    /// 160 random bits, in characters that are easy to read out and type.
    pub fn generate() -> Self {
        Self(random::<TOKEN_CHARS>())
    }

    /// 40 random bits, such as `7k3m-9p2x`. Only for something that works once, for a short time, and where
    /// guesses are limited.
    pub fn generate_code() -> Self {
        let code = random::<CODE_CHARS>();
        let (start, end) = code.split_at(CODE_CHARS / 2);
        Self(format!("{start}-{end}"))
    }

    /// The same code without what people may type differently.
    pub fn normalized(&self) -> Self {
        let typed = self.0.chars().filter(|c| *c != '-' && !c.is_whitespace());
        Self(typed.map(|c| c.to_ascii_lowercase()).collect())
    }

    /// Whether this is exactly what [`Self::generate_code`] makes, and nothing that a shell could take for more.
    pub fn is_plain_code(&self) -> bool {
        let plain = |part: &str| part.len() == CODE_CHARS / 2 && part.bytes().all(|b| ALPHABET.contains(&b));
        self.0.split_once('-').is_some_and(|(start, end)| plain(start) && plain(end))
    }

    /// `None` if it can be neither, for example because a character is missing.
    pub fn kind(&self) -> Option<Kind> {
        match self.normalized().0.chars().count() {
            CODE_CHARS => Some(Kind::Code),
            TOKEN_CHARS => Some(Kind::Token),
            _ => None,
        }
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// What someone has typed to get access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// From [`Secret::generate_code`].
    Code,
    /// From [`Secret::generate`].
    Token,
}

fn random<const CHARS: usize>() -> String {
    let mut bytes = [0u8; CHARS];
    getrandom::fill(&mut bytes).expect("the operating system has no random source");
    bytes.iter().map(|b| ALPHABET[usize::from(b % 32)] as char).collect()
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value.trim().to_owned())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Compares in time that depends only on the length.
impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.0.as_bytes(), other.0.as_bytes());
        a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
    }
}

impl Eq for Secret {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_does_not_leak() {
        let secret = Secret::generate();
        assert_eq!(secret.expose().len(), 32);
        assert!(!format!("{secret:?}").contains(secret.expose()));
    }

    #[test]
    fn codes_can_be_typed_differently() {
        let code = Secret::generate_code();
        assert_eq!(code.expose().len(), 9);
        let typed = Secret::from(format!(" {} ", code.expose().to_uppercase().replace('-', " ")));
        assert_eq!((code.kind(), typed.kind()), (Some(Kind::Code), Some(Kind::Code)));
        assert_eq!(Secret::generate().kind(), Some(Kind::Token));
        let mut short = code.expose().to_owned();
        short.pop();
        assert_eq!(Secret::from(short).kind(), None);
        assert_eq!(typed.normalized(), code.normalized());
    }

    #[test]
    fn a_code_has_nothing_else_in_it() {
        assert!(Secret::generate_code().is_plain_code());
        for other in ["", "7k3m9p2x", "7k3m-9p2", "7k3m-9p2x;", "$(a)-9p2x", "7k3m-`ab`", "7k3m-9p2x\nrm"] {
            assert!(!Secret(other.into()).is_plain_code(), "{other}");
        }
    }

    #[test]
    fn equality() {
        let a = Secret::from("abc\n".to_owned());
        assert_eq!(a, Secret::from("abc".to_owned()));
        assert_ne!(a, Secret::from("abd".to_owned()));
        assert_ne!(a, Secret::from("abcd".to_owned()));
    }
}
