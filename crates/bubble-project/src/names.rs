//! When two file names are the same. "é" can be written as one character or as "e" and an
//! accent: on a Mac disk both open the same file, on Windows they are two files. Names
//! typed there mostly have the first, those a Mac disk or an archive gives often the second.

use unicode_normalization::UnicodeNormalization;

/// One spelling for all the names that could be the same file on any disk: whatever the
/// accents, capitals ("ß" is "SS") and joined letters. Two names it makes the same may
/// still be two files: only for when that does no harm.
pub fn loosely(name: &str) -> String {
    name.nfd()
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .nfd()
        .collect()
}

/// One spelling for a name that reads the same: accents and capitals.
pub(crate) fn as_read(name: &str) -> String {
    name.to_lowercase().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names a Mac disk takes for one, and "ab" and "ac".
    const PAIRS: [(&str, &str); 9] = [
        ("Caf\u{e9}", "Cafe\u{301}"),
        ("\u{c9}t\u{e9}", "e\u{301}te\u{301}"),
        ("Stra\u{df}e", "STRASSE"),
        ("\u{1e9e}", "\u{df}"),
        ("\u{3c2}", "\u{3a3}"),
        ("\u{212b}", "\u{e5}"),
        ("\u{fb01}n", "fin"),
        ("\u{1e9b}\u{323}", "\u{1e69}"),
        ("\u{17f}", "S"),
    ];

    #[test]
    fn names_that_are_one_file_have_one_spelling() {
        for (a, b) in PAIRS {
            assert_eq!(loosely(a), loosely(b), "{a:?} {b:?}");
        }
        assert_ne!(loosely("Cafe"), loosely("Caf\u{e9}"));
    }

    /// The disk itself agrees.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_disk_opens_one_file_by_either_name() {
        let dir = tempfile::tempdir().unwrap();
        for (a, b) in PAIRS {
            let a = dir.path().join(a);
            std::fs::write(&a, b"x").unwrap();
            assert!(dir.path().join(b).is_file(), "{b:?}");
            std::fs::remove_file(a).unwrap();
        }
    }
}
