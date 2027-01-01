//! Names that are not valid Unicode, written inside of strings.
//!
//! Every part of a name that is not Unicode is written as a NUL and three hexadecimal digits: the byte on Unix,
//! and on Windows what follows the "d" of half a surrogate pair. No system allows a NUL in a name, so this cannot
//! be mistaken for a name that is valid. Those stay as they are. A program that knows nothing of this can still
//! put such a name into a path and send it back. 255 of them are still shorter than [`MAX_NAME`](crate::MAX_NAME).

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt::Write;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

const MARK: char = '\0';
const DIGITS: usize = 3;

/// A name or path as a string that [`parse`] turns back into exactly the same.
pub(crate) fn write(name: &OsStr) -> String {
    let mut text = String::new();
    let mark = |text: &mut String, code: u16| {
        let _ = write!(text, "{MARK}{code:03x}");
    };
    #[cfg(unix)]
    for chunk in name.as_bytes().utf8_chunks() {
        text.push_str(chunk.valid());
        chunk.invalid().iter().for_each(|byte| mark(&mut text, (*byte).into()));
    }
    #[cfg(windows)]
    for part in char::decode_utf16(name.encode_wide()) {
        match part {
            Ok(c) => text.push(c),
            Err(e) => mark(&mut text, e.unpaired_surrogate() & 0xfff),
        }
    }
    text
}

/// The path that [`write`] has written.
pub(crate) fn parse(text: &str) -> Result<PathBuf> {
    const INVALID: &str = "this is not a valid path";
    if !text.contains(MARK) {
        return Ok(text.into());
    }
    // Windows leaves out dots and spaces at the end of a name, and would open the one without them.
    if cfg!(windows) && text.split(['\\', '/']).any(|name| name.ends_with(['.', ' '])) {
        bail!("Windows cannot open a name with a dot or space at its end");
    }
    let mut parts = text.split(MARK);
    let mut path = OsString::from(parts.next().unwrap_or_default());
    for part in parts {
        let (code, rest) = part.split_at_checked(DIGITS).context(INVALID)?;
        let code = u16::from_str_radix(code, 16).context(INVALID)?;
        #[cfg(unix)]
        path.push(OsString::from_vec(vec![u8::try_from(code).context(INVALID)?]));
        #[cfg(windows)]
        path.push(OsString::from_wide(&[0xd000 | code]));
        path.push(rest);
    }
    // Anything that is written in another way could lead somewhere else than it seems to.
    if write(&path) != text {
        bail!(INVALID);
    }
    Ok(path.into())
}

/// The same name or path for people to read. Only for that, because different ones can look the same.
pub fn readable(text: &str) -> Cow<'_, str> {
    let mut parts = text.split(MARK);
    let first = parts.next().unwrap_or_default();
    if first.len() == text.len() {
        return Cow::Borrowed(text);
    }
    let rest = parts.map(|part| part.split_at_checked(DIGITS).map_or(part, |(_, rest)| rest));
    Cow::Owned(rest.fold(first.to_owned(), |text, part| text + "\u{fffd}" + part))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn raw(bytes: &[u8]) -> OsString {
        OsString::from_vec(bytes.to_vec())
    }

    #[test]
    fn valid_names_stay_as_they_are() {
        // Also those that look a little like the other ones.
        for name in
            ["", "photo (1).jpg", "/home/語/é", "C:\\x", "\u{fffd}", "%E9", "\\xe9", "\\0", "0e9", "😀"]
        {
            assert_eq!(write(OsStr::new(name)), name);
            assert_eq!(parse(name).unwrap(), PathBuf::from(name));
            assert!(matches!(readable(name), Cow::Borrowed(text) if text == name));
        }
    }

    #[cfg(unix)]
    #[test]
    fn bytes_that_are_not_unicode_come_back() {
        for (bytes, text) in [
            (&b"caf\xe9.txt"[..], "caf\x000e9.txt"),
            (b"\xff", "\x000ff"),
            // The beginning of a longer character, and one that is not allowed.
            (b"/a\xe2\x82/b", "/a\x000e2\x00082/b"),
            (b"\xed\xa0\x80", "\x000ed\x000a0\x00080"),
            (b"\xe90e9", "\x000e90e9"),
        ] {
            assert_eq!(write(&raw(bytes)), text);
            assert_eq!(parse(text).unwrap().as_os_str(), raw(bytes));
        }
        for byte in 0x80..=0xff {
            assert_eq!(parse(&write(&raw(&[b'a', byte]))).unwrap().as_os_str(), raw(&[b'a', byte]));
        }
    }

    #[cfg(windows)]
    #[test]
    fn halves_of_pairs_come_back() {
        for (wide, text) in [
            (&[0x61, 0xd800, 0x62][..], "a\x00800b"),
            (&[0xdfff], "\x00fff"),
            (&[0xdc00, 0xd83d], "\x00c00\x0083d"),
            (&[0xd83d, 0xd83d, 0xde00], "\x0083d😀"),
        ] {
            let name = OsString::from_wide(wide);
            assert_eq!(write(&name), text);
            assert_eq!(parse(text).unwrap().as_os_str(), name);
        }
        // Windows would open another one.
        for text in ["C:\\\x00800.", "C:\\\x00800 \\a", "C:\\\x00800\\a."] {
            assert!(parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn nothing_else_is_accepted() {
        // Not complete, not a number, or something that would not have been written like this.
        let mut texts =
            vec!["\0", "a\0", "\x000e", "\0xyz", "\0+e9", "\x000é", "a\0/etc", "\x0002f", "\x00061"];
        // A whole character, in parts.
        texts.push(if cfg!(windows) { "\x0083d\x00e00" } else { "\x000c3\x000a9" });
        // From the other system.
        texts.push(if cfg!(windows) { "\x000e9" } else { "\x00800" });
        for text in texts {
            assert!(parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn the_longest_names_are_not_too_long() {
        #[cfg(unix)]
        let name = raw(&[0xff; 255]);
        #[cfg(windows)]
        let name = OsString::from_wide(&[0xd800; 255]);
        assert!(write(&name).len() <= crate::MAX_NAME);
    }

    #[test]
    fn people_see_a_replacement() {
        assert_eq!(readable("caf\x000e9.txt"), "caf\u{fffd}.txt");
        assert_eq!(readable("\x00800\x00801"), "\u{fffd}\u{fffd}");
        // From an agent that does something else.
        assert_eq!(readable("a\0é"), "a\u{fffd}é");
    }
}
