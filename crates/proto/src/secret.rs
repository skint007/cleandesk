use std::fmt;

use serde::{Deserialize, Serialize};

/// A random token. `Debug` hides the value so it cannot end up in logs.
#[derive(Clone, Serialize, Deserialize)]
pub struct Secret(String);

impl Secret {
    /// 160 random bits, in characters that are easy to read out and type.
    pub fn generate() -> Self {
        const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz023456789";
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the operating system has no random source");
        Self(bytes.iter().map(|b| ALPHABET[usize::from(b % 32)] as char).collect())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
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
    fn equality() {
        let a = Secret::from("abc\n".to_owned());
        assert_eq!(a, Secret::from("abc".to_owned()));
        assert_ne!(a, Secret::from("abd".to_owned()));
        assert_ne!(a, Secret::from("abcd".to_owned()));
    }
}
