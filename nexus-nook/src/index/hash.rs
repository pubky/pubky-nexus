use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;

/// Standard base64 that, like the browser's `atob`, ignores bits past the last byte.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// A content hash cut to its first 16 bytes and re-encoded (24 characters), as a record without data keeps it. Any
/// value that is not the base64 of 32 bytes stays as it is (pubky-app `hash.ts`).
pub fn short_hash(hash: &str) -> String {
    let full = hash.len() == 44
        && hash.ends_with('=')
        && hash[..43]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    if !full {
        return hash.to_owned();
    }
    match BASE64.decode(hash) {
        Ok(bytes) if bytes.len() == 32 => BASE64.encode(&bytes[..16]),
        _ => hash.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_a_full_hash_to_16_bytes() {
        assert_eq!(
            short_hash("AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA="),
            "AQIDBAUGBwgJCgsMDQ4PEA=="
        );
        // Bits past the last byte are ignored, as `atob` does.
        assert_eq!(
            short_hash("AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyB="),
            "AQIDBAUGBwgJCgsMDQ4PEA=="
        );
        for kept in ["AQIDBAUGBwgJCgsMDQ4PEA==", "h9", "", "not base64 at all!"] {
            assert_eq!(short_hash(kept), kept);
        }
    }
}
