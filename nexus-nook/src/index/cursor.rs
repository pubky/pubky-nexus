use std::fmt;

/// A homeserver's event sequence number: an unsigned 64-bit integer, increasing in commit order. Cursors of different
/// homeservers do not compare. Files carry it as a canonical decimal string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Cursor(pub u64);

impl Cursor {
    pub const ZERO: Cursor = Cursor(0);

    /// Parses the wire form: decimal digits, no sign, no leading zero, no spaces, fitting in 64 bits.
    pub fn parse(text: &str) -> Option<Cursor> {
        let digits = text.as_bytes();
        let canonical = !digits.is_empty()
            && digits.iter().all(u8::is_ascii_digit)
            && (digits.len() == 1 || digits[0] != b'0');
        if !canonical {
            return None;
        }
        text.parse().ok().map(Cursor)
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_canonical_form() {
        assert_eq!(Cursor::parse("0"), Some(Cursor(0)));
        assert_eq!(Cursor::parse("1300"), Some(Cursor(1300)));
        assert_eq!(
            Cursor::parse("18446744073709551615"),
            Some(Cursor(u64::MAX))
        );
        for bad in [
            "",
            "04",
            "00",
            "-1",
            "+1",
            " 1",
            "1 ",
            "1.0",
            "1e3",
            "18446744073709551616",
        ] {
            assert_eq!(Cursor::parse(bad), None, "{bad:?}");
        }
        assert_eq!(Cursor(u64::MAX).to_string(), "18446744073709551615");
    }
}
