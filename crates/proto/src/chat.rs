use std::fmt;

use serde::{Deserialize, Serialize};

/// What someone has written in the chat of a session. It never has anything in it that could change how the rest of
/// the window looks, no matter where it comes from. `Debug` hides the text so it cannot end up in logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String")]
pub struct ChatText(String);

impl ChatText {
    /// Longest text, in characters. The rest is cut off.
    pub const LIMIT: usize = 2000;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Nothing is left of it, so there is nothing to show.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for ChatText {
    fn from(text: String) -> Self {
        let text = text.replace("\r\n", "\n");
        let kept = text.chars().filter_map(|c| match c {
            // The other ways to say that a line ends.
            '\r' | '\u{85}' | '\u{2028}' | '\u{2029}' => Some('\n'),
            '\t' => Some(' '),
            '\n' => Some(c),
            c if c.is_control() || is_invisible_command(c) => None,
            c => Some(c),
        });
        let text: String = kept.take(Self::LIMIT).collect();
        Self(text.trim_start_matches('\n').trim_end().to_owned())
    }
}

/// Characters that change the direction or the shape of others. Not those that languages and emoji need to join
/// letters, such as U+200D.
fn is_invisible_command(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

impl fmt::Debug for ChatText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChatText(..)")
    }
}

/// Why the person at the computer cannot see a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatProblem {
    /// The computer shows its login screen.
    NobodySignedIn,
    /// The window for it did not open.
    NoWindow,
    TooFast,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As it arrives from a peer that does not clean anything itself.
    fn received(text: &str) -> String {
        let bytes = postcard::to_stdvec(text).unwrap();
        postcard::from_bytes::<ChatText>(&bytes).unwrap().as_str().to_owned()
    }

    #[test]
    fn received_text_is_harmless_but_complete() {
        for (sent, shown) in [
            ("one\r\ntwo\rthree\u{2028}four", "one\ntwo\nthree\nfour"),
            ("safe \u{202e}exe.txt\u{2066}\u{200f}", "safe exe.txt"),
            ("\u{1b}[31mred\u{7}\0\u{9b}", "[31mred"),
            ("\n\n  indented\n\nend \n\n", "  indented\n\nend"),
            (" \t\n\u{200e}\u{feff}", ""),
        ] {
            assert_eq!(received(sent), shown);
        }
        for text in [
            "¿Qué? Grüße, żółć",
            "שלום עולם",
            "می\u{200c}خواهم",
            "क्\u{200d}ष",
            "日本語",
            "👩\u{200d}💻 ❤\u{fe0f}",
        ] {
            assert_eq!(received(text), text);
        }
        assert_eq!(received(&"ä".repeat(1_000_000)), "ä".repeat(ChatText::LIMIT));
        assert_eq!(format!("{:?}", ChatText::from("private".to_owned())), "ChatText(..)");
    }
}
