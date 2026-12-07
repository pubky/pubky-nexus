/// Whether `value` names a homeserver log as files carry it (pubky-app `epoch.ts`): `""` for a homeserver never read,
/// else `c<ms>.<id>` for a first read or `r<ms>.<id>` after a restore, `<ms>` 1 to 16 digits and `<id>` 1 to 16 of
/// `0-9 a-z`.
pub fn is_epoch(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(rest) = value.strip_prefix('c').or_else(|| value.strip_prefix('r')) else {
        return false;
    };
    let Some((ms, id)) = rest.split_once('.') else {
        return false;
    };
    (1..=16).contains(&ms.len())
        && ms.bytes().all(|b| b.is_ascii_digit())
        && (1..=16).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_an_epoch() {
        for good in [
            "",
            "c1764590000000.k3j9x2ab",
            "r1.b2",
            "c1234567890123456.0123456789abcdef",
        ] {
            assert!(is_epoch(good), "{good:?}");
        }
        for bad in [
            "r1.",
            "c.a1",
            "x1.a1",
            "c12345678901234567.a1",
            "c1.0123456789abcdefg",
            "c1.A1",
            "c1.a.1",
            "c1a1",
            "c١.a1",
        ] {
            assert!(!is_epoch(bad), "{bad:?}");
        }
    }
}
