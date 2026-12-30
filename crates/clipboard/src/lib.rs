//! Text that is shared between the clipboards of two computers.

#[cfg(feature = "system")]
mod system;

use cleandesk_proto::CLIPBOARD_LIMIT;
#[cfg(feature = "system")]
pub use system::*;
use tracing::info;

/// Decides which text travels between the two clipboards, whatever kind of clipboard it is.
#[derive(Default)]
pub struct Filter {
    /// What last went in either direction, so that text does not travel back to where it came from.
    last: Option<String>,
}

impl Filter {
    /// What to send to the other computer after `text` was copied on this one.
    pub fn copied(&mut self, text: String) -> Option<String> {
        usable(text).filter(|text| self.last.as_ref() != Some(text)).inspect(|text| self.remember(text))
    }

    /// What to put on this computer's clipboard after `text` came from the other one.
    pub fn received(&mut self, text: String) -> Option<String> {
        usable(text).inspect(|text| self.remember(text))
    }

    /// Any text is new from now on.
    pub fn forget(&mut self) {
        self.last = None;
    }

    fn remember(&mut self, text: &str) {
        self.last = Some(text.to_owned());
    }
}

/// The text as it is shared, or `None` if it is empty or too long. Uses the same line endings everywhere.
/// Otherwise text would look new after a round trip.
pub fn usable(text: String) -> Option<String> {
    let text = if text.contains("\r\n") { text.replace("\r\n", "\n") } else { text };
    if text.len() > CLIPBOARD_LIMIT {
        info!("not sharing {} bytes of copied text, which is over the limit", text.len());
        return None;
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_does_not_travel_back() {
        let mut filter = Filter::default();
        assert_eq!(filter.received("a\r\nb".into()).as_deref(), Some("a\nb"));
        // Windows changes the line endings.
        assert_eq!(filter.copied("a\r\nb".into()), None);
        assert_eq!(filter.copied("c".into()).as_deref(), Some("c"));
        assert_eq!(filter.copied("c".into()), None);
        // Something else was there in between.
        assert_eq!(filter.copied("a\nb".into()).as_deref(), Some("a\nb"));
        filter.forget();
        assert_eq!(filter.copied("a\nb".into()).as_deref(), Some("a\nb"));
    }

    #[test]
    fn only_text_of_a_reasonable_size() {
        let mut filter = Filter::default();
        assert_eq!(filter.copied(String::new()), None);
        assert_eq!(filter.received(String::new()), None);
        let longest = "x".repeat(CLIPBOARD_LIMIT);
        assert_eq!(filter.received(format!("{longest}x")), None);
        assert_eq!(filter.copied(format!("{longest}x")), None);
        assert!(filter.copied(longest).is_some());
    }
}
