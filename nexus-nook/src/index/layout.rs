//! Where the files live (pubky-app `savedIndex.layout.ts`):
//!
//! ```text
//! /priv/app.pubky/v1/index/6/g<tag>/
//!   hot             shared by every writer
//!   p/<S>/<b>       shared: pack b of S
//!   d/<writer>      one per writer, written only by it
//! ```
//!
//! Paths here are inside the index folder, as the sealing key derivation names them (`6/gbb13a/hot`); [`full_path`]
//! puts the folder in front.

use sha2::{Digest, Sha256};

/// The folder every saved index lives in, in the user's storage.
pub const INDEX_ROOT: &str = "/priv/app.pubky/v1/index/";
/// The format version's folder. A folder of another version is never read, written or deleted.
pub const VERSION_DIR: &str = "6/";
/// The groups pubky-app's social domain reads, whose folder is `6/gbb13a/`.
pub const SOCIAL_GROUPS: [&str; 2] = ["graph", "activity"];
/// pubky-app's leaf scope of a user's profile alone (`profileLeaf`).
pub const PROFILE_LEAF: &str = "profile";

/// pubky-app's leaf scope of one post, every version of it (`postLeaf`).
pub fn post_leaf(post_id: &str) -> String {
    format!("post:{post_id}")
}

/// Whether `group` is one of pubky-app's leaf scopes: a profile, a post (`post:<id>`) or a file (`file:<id>`) read whole,
/// of someone who need not be in the circle. They are kept beside the circle's scopes, in the same files.
pub fn is_leaf_group(group: &str) -> bool {
    group == PROFILE_LEAF
        || group
            .strip_prefix("post:")
            .or_else(|| group.strip_prefix("file:"))
            .is_some_and(|id| !id.is_empty())
}

/// Whether a file of the social folder may hold a run of `group`: its own groups, and leaves.
pub fn is_saved_group(group: &str) -> bool {
    SOCIAL_GROUPS.contains(&group) || is_leaf_group(group)
}

/// The folder of a domain's groups: `6/g` and the first five hex digits of the SHA-256 of the group ids, sorted (as
/// JavaScript sorts strings) and joined with `,`.
pub fn folder_of(groups: &[&str]) -> String {
    let mut sorted = groups.to_vec();
    sorted.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let digest = Sha256::digest(sorted.join(",").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{VERSION_DIR}g{}/", &hex[..5])
}

pub fn hot_path(folder: &str) -> String {
    format!("{folder}hot")
}

pub fn delta_path(folder: &str, writer: &str) -> String {
    format!("{folder}d/{writer}")
}

pub fn pack_path(folder: &str, shards: u64, bucket: u64) -> String {
    format!("{folder}p/{shards}/{bucket}")
}

/// A path inside the index folder as a path in the user's storage.
pub fn full_path(path: &str) -> String {
    format!("{INDEX_ROOT}{path}")
}

/// FNV-1a 32 of the UTF-8 bytes.
pub fn fnv1a32(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5, |hash: u32, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// The pack of `author` among `shards`, `None` for 0 shards. `shards` is a power of two, so doubling splits bucket
/// `b` into `b` and `b + shards`.
pub fn bucket_of(author: &str, shards: u64) -> Option<u64> {
    u64::from(fnv1a32(author)).checked_rem(shards)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_social_folder_as_the_spec_does() {
        let folder = folder_of(&SOCIAL_GROUPS);
        assert_eq!(folder, "6/gbb13a/");
        assert_eq!(folder_of(&["activity", "graph"]), folder);
        assert_eq!(hot_path(&folder), "6/gbb13a/hot");
        assert_eq!(delta_path(&folder, "nook-1"), "6/gbb13a/d/nook-1");
        assert_eq!(pack_path(&folder, 4, 3), "6/gbb13a/p/4/3");
        assert_eq!(
            full_path(&hot_path(&folder)),
            "/priv/app.pubky/v1/index/6/gbb13a/hot"
        );
    }

    #[test]
    fn hashes_keys_into_buckets() {
        // FNV-1a 32 reference values.
        assert_eq!(fnv1a32(""), 0x811c_9dc5);
        assert_eq!(fnv1a32("a"), 0xe40c_292c);
        assert_eq!(fnv1a32("foobar"), 0xbf9c_f968);
        assert_eq!(bucket_of("a", 0), None);
        let key = "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo";
        let at_4 = bucket_of(key, 4).unwrap();
        let at_8 = bucket_of(key, 8).unwrap();
        assert!(at_8 == at_4 || at_8 == at_4 + 4);
    }
}
