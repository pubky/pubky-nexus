use std::cmp::Ordering;

use super::Run;

/// Path order: UTF-16 code units, as JavaScript compares strings. It differs from byte order for characters above
/// U+FFFF, which sort before U+E000 to U+FFFF.
pub fn compare_paths(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Every broken rule of `run`, empty when it is valid (pubky-app `validateRun`).
pub fn validate_run(run: &Run) -> Vec<String> {
    let mut violations = Vec::new();
    if run.tail >= run.head {
        violations.push(format!("tail {} is not below head {}", run.tail, run.head));
    }
    for (i, entry) in run.entries.iter().enumerate() {
        let cursor = entry.cursor();
        if cursor <= run.tail || cursor > run.head {
            violations.push(format!(
                "entry {} at {cursor} is outside ({}, {}]",
                entry.path(),
                run.tail,
                run.head
            ));
        }
        if i == 0 {
            continue;
        }
        match compare_paths(run.entries[i - 1].path(), entry.path()) {
            Ordering::Equal => {
                violations.push(format!("path {} has more than one entry", entry.path()))
            }
            Ordering::Greater => {
                violations.push(format!("entry {} is out of path order", entry.path()))
            }
            Ordering::Less => {}
        }
    }
    violations
}

/// The longest common prefix of the paths, `""` for fewer than two. Cut at a character, never inside one, so no
/// entry path starts with half of a UTF-16 surrogate pair.
pub(super) fn common_prefix<'a>(paths: &[&'a str]) -> &'a str {
    let [first, rest @ ..] = paths else {
        return "";
    };
    if rest.is_empty() {
        return "";
    }
    let mut prefix = *first;
    for path in rest {
        let end = prefix
            .char_indices()
            .zip(path.chars())
            .find(|((_, a), b)| a != b)
            .map_or_else(|| prefix.len().min(path.len()), |((i, _), _)| i);
        prefix = &prefix[..end];
    }
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_paths_as_javascript_does() {
        // U+1F600 is a surrogate pair starting 0xD83D, below U+FF5E.
        assert_eq!(compare_paths("/😀", "/～"), Ordering::Less);
        assert_eq!("/😀".cmp("/～"), Ordering::Greater);
        assert_eq!(compare_paths("/a", "/b"), Ordering::Less);
        assert_eq!(compare_paths("/a", "/a"), Ordering::Equal);
    }

    #[test]
    fn finds_the_common_prefix_at_a_character() {
        assert_eq!(common_prefix(&["/pub/a/x", "/pub/a/y", "/pub/b"]), "/pub/");
        assert_eq!(common_prefix(&["/pub/a"]), "");
        assert_eq!(common_prefix(&[]), "");
        assert_eq!(common_prefix(&["/pub/a", "/pub/a/b"]), "/pub/a");
        // Both start with the surrogate 0xD83D; the prefix stops before the character.
        assert_eq!(common_prefix(&["/x😀", "/x😁"]), "/x");
    }
}
