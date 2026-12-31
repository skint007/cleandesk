use std::io::Read;
use std::ops::RangeInclusive;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::write_private;

/// The outline around the screen that someone else is viewing. Chosen in the viewer on that computer, and read by the
/// agent there. It has a file of its own, so that the agent does not have to open the one with the access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Outline {
    /// Red, green and blue.
    pub color: [u8; 3],
    /// In pixels of a screen that is not scaled.
    pub thickness: u32,
}

impl Default for Outline {
    fn default() -> Self {
        Self { color: [255, 0, 0], thickness: 4 }
    }
}

impl Outline {
    /// Next to the viewer's settings.
    pub const FILE: &str = "outline.json";
    /// Thin enough not to hide much, and never too thin to be noticed.
    pub const THICKNESS: RangeInclusive<u32> = 2..=20;
    /// In bytes. Far more than it needs.
    const LIMIT: u64 = 4096;

    /// `None` if nothing usable is there. The agent has more rights than whoever wrote the file, so it can contain
    /// anything.
    pub fn load(path: &Path) -> Option<Self> {
        let mut json = Vec::new();
        std::fs::File::open(path).ok()?.take(Self::LIMIT + 1).read_to_end(&mut json).ok()?;
        if json.len() as u64 > Self::LIMIT {
            return None;
        }
        let outline: Self = serde_json::from_slice(&json).ok()?;
        let thickness = outline.thickness.clamp(*Self::THICKNESS.start(), *Self::THICKNESS.end());
        Some(Self { thickness, ..outline })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: &str) -> Option<Outline> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(Outline::FILE);
        std::fs::write(&path, json).unwrap();
        Outline::load(&path)
    }

    #[test]
    fn survives_saving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(Outline::FILE);
        assert_eq!(Outline::load(&path), None);
        let outline = Outline { color: [1, 2, 3], thickness: 7 };
        outline.save(&path).unwrap();
        assert_eq!(Outline::load(&path), Some(outline));
    }

    #[test]
    fn keeps_to_the_limits() {
        let thickness = |json| load(json).map(|outline| outline.thickness);
        assert_eq!(thickness(r#"{"thickness": 0}"#), Some(2));
        assert_eq!(thickness(r#"{"thickness": 4000000000}"#), Some(20));
        assert_eq!(load("{}"), Some(Outline::default()));
    }

    #[test]
    fn anything_else_does_not_count() {
        for json in [
            "",
            "null",
            r#"{"color": [256, 0, 0]}"#,
            r#"{"color": [1, 2]}"#,
            r#"{"color": "red"}"#,
            r#"{"thickness": -1}"#,
            r#"{"thickness": 1e99}"#,
        ] {
            assert_eq!(load(json), None, "{json}");
        }
        let large = format!("{}{{}}", " ".repeat(5000));
        assert_eq!(load(&large), None);
    }
}
