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
    /// What `last` was before the text that was received last, unless something was copied since.
    before: Option<Option<String>>,
}

impl Filter {
    /// What to send to the other computer after `text` was copied on this one.
    pub fn copied(&mut self, text: String) -> Option<String> {
        let text = usable(text).filter(|text| self.last.as_ref() != Some(text))?;
        self.last = Some(text.clone());
        self.before = None;
        Some(text)
    }

    /// What to put on this computer's clipboard after `text` came from the other one.
    pub fn received(&mut self, text: String) -> Option<String> {
        let text = usable(text)?;
        self.before = Some(self.last.replace(text.clone()));
        Some(text)
    }

    /// To be called if the text from [`Self::received`] did not get to the clipboard. What was there before
    /// still is.
    pub fn not_set(&mut self) {
        if let Some(before) = self.before.take() {
            self.last = before;
        }
    }

    /// Any text is new from now on.
    pub fn forget(&mut self) {
        *self = Self::default();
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
    fn text_that_could_not_be_set() {
        let mut filter = Filter::default();
        filter.received("old".into());
        filter.received("new".into());
        filter.not_set();
        // Still there, so it is nothing new. The other one is, if somebody copies it here.
        assert_eq!(filter.copied("old".into()), None);
        assert_eq!(filter.copied("new".into()).as_deref(), Some("new"));
        // Too late to matter.
        filter.not_set();
        assert_eq!(filter.copied("new".into()), None);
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
