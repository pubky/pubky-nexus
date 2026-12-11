//! How a person's events become runs of the saved index format, as pubky-app's crawler folds them: per group, per
//! path the event with the highest cursor, a PUT as a record with its content hash and a DEL as a tombstone.

use std::collections::BTreeMap;

use base64::Engine;
use nexus_hs_reader::homeserver::HsStreamEvent;
use nexus_hs_reader::EventType;
use pubky_social_specs::{validate_timestamp_id_format, ParsedUri, Resource, Visibility};

use crate::index::layout::{post_leaf, PROFILE_LEAF};
use crate::index::{compare_paths, Cursor, Entry, Run};
use crate::store::{FOLLOWS_PREFIX, GRAPH_GROUP};

/// The social folder's group read whole, from the stream's start: a user's follows and profile.
pub const GRAPH_PATHS: [&str; 2] = [FOLLOWS_PREFIX, PROFILE_PATH];
/// The social folder's group read from the window on: posts and tags.
pub const ACTIVITY_PATHS: [&str; 2] = [POSTS_PREFIX, TAGS_PREFIX];
pub const ACTIVITY_GROUP: &str = "activity";
/// Every path the social folder indexes: what the reader asks homeservers for.
pub const SOCIAL_PATHS: [&str; 4] = [FOLLOWS_PREFIX, PROFILE_PATH, POSTS_PREFIX, TAGS_PREFIX];

pub const PROFILE_PATH: &str = "/pub/social/v1/profile.json";
pub const POSTS_PREFIX: &str = "/pub/social/v1/posts/";
const TAGS_PREFIX: &str = "/pub/social/v1/tags/";

/// The group a path belongs to, `None` for a path the social folder does not index.
pub fn group_of(path: &str) -> Option<&'static str> {
    if path.starts_with(FOLLOWS_PREFIX) || path == PROFILE_PATH {
        Some(GRAPH_GROUP)
    } else if path.starts_with(POSTS_PREFIX) || path.starts_with(TAGS_PREFIX) {
        Some(ACTIVITY_GROUP)
    } else {
        None
    }
}

/// The post id of a post version path, `/pub/social/v1/posts/{id}/{file}.json` with `id` a timestamp id, as pubky-app
/// tells the paths that render before they show.
pub fn post_id_of(path: &str) -> Option<&str> {
    let (id, file) = path.strip_prefix(POSTS_PREFIX)?.split_once('/')?;
    (!file.contains('/') && file.ends_with(".json") && validate_timestamp_id_format(id).is_ok())
        .then_some(id)
}

/// The folder of a post's versions, what its leaf reads: `/pub/social/v1/posts/{id}/` (pubky-app `postPath`).
pub fn post_folder(post_id: &str) -> String {
    format!("{POSTS_PREFIX}{post_id}/")
}

/// The post a `pubky://` URI names, `(author, post id)`, as pubky-app's `targetOf` takes it: a public post, not one of
/// its versions.
pub fn post_target(uri: &str) -> Option<(String, String)> {
    let parsed = ParsedUri::try_from(uri).ok()?;
    match (parsed.visibility, parsed.resource) {
        (
            Visibility::Public,
            Resource::Post {
                id, version: None, ..
            },
        ) => Some((parsed.user_id.to_string(), id)),
        _ => None,
    }
}

/// When a post was made (µs since the epoch), from its id.
pub fn post_micros(post_id: &str) -> Option<i64> {
    validate_timestamp_id_format(post_id).ok()
}

/// The leaves of an outsider's post and profile, read whole from `events` up to `head`, as pubky-app's `syncLeaf` keeps
/// them: a run of group `post:<id>` with the post's versions, and one of `profile` with their profile. A leaf with no
/// entry is left out: it moves a head and says nothing.
pub fn leaf_runs(
    author: &str,
    homeserver: &str,
    post_id: &str,
    head: u64,
    events: &[HsStreamEvent],
) -> Vec<Run> {
    let folder = post_folder(post_id);
    [
        run_where(
            author,
            homeserver,
            &post_leaf(post_id),
            0,
            head,
            events,
            |path| path.starts_with(&folder),
        ),
        run_where(author, homeserver, PROFILE_LEAF, 0, head, events, |path| {
            path == PROFILE_PATH
        }),
    ]
    .into_iter()
    .flatten()
    .filter(|run| !run.entries.is_empty())
    .collect()
}

/// Whether the path is a tag.
pub fn is_tag(path: &str) -> bool {
    path.starts_with(TAGS_PREFIX)
}

/// Whether the path is a post version: what pubky-app fetches before showing it, and counts against a window's cap.
pub fn is_post_version(path: &str) -> bool {
    post_id_of(path).is_some()
}

/// When a write at `path` claims it happened (µs since the epoch), as pubky-app dates the homeserver's log: the edit id
/// of a post version `/pub/social/v1/posts/{id}/{editId}.json`, an edit of an old post being written now. `None` for
/// any other path.
pub fn dated_micros(path: &str) -> Option<i64> {
    post_id_of(path)?;
    let file = &path[path.rfind('/')? + 1..];
    validate_timestamp_id_format(file.strip_suffix(".json")?).ok()
}

/// The entry an event leaves for its path: a record with the content hash as the stream gives it (base64 of the
/// BLAKE3 digest), or a tombstone.
pub fn entry_of(event: &HsStreamEvent) -> Entry {
    let path = event.path().to_owned();
    let cursor = Cursor(event.cursor);
    match event.event_type {
        EventType::Put => Entry::Record {
            path,
            cursor,
            hash: event
                .content_hash()
                .map(|hash| base64::engine::general_purpose::STANDARD.encode(hash)),
        },
        EventType::Del => Entry::Tombstone { path, cursor },
    }
}

/// The run of `group` that `events`, every event of `author` on `homeserver` in `(tail, head]` under the group's
/// paths, fold to. `None` when the range is empty.
pub fn run_of<'a>(
    author: &str,
    homeserver: &str,
    group: &str,
    tail: u64,
    head: u64,
    events: impl IntoIterator<Item = &'a HsStreamEvent>,
) -> Option<Run> {
    run_where(author, homeserver, group, tail, head, events, |path| {
        group_of(path) == Some(group)
    })
}

/// [`run_of`] over the paths `keeps` takes.
fn run_where<'a>(
    author: &str,
    homeserver: &str,
    group: &str,
    tail: u64,
    head: u64,
    events: impl IntoIterator<Item = &'a HsStreamEvent>,
    keeps: impl Fn(&str) -> bool,
) -> Option<Run> {
    if tail >= head {
        return None;
    }
    let mut last: BTreeMap<&str, &HsStreamEvent> = BTreeMap::new();
    for event in events {
        if event.cursor <= tail || event.cursor > head || !keeps(event.path()) {
            continue;
        }
        let path = event.path();
        if last
            .get(path)
            .is_none_or(|known| event.cursor > known.cursor)
        {
            last.insert(path, event);
        }
    }
    let mut entries: Vec<Entry> = last.into_values().map(entry_of).collect();
    entries.sort_by(|a, b| compare_paths(a.path(), b.path()));
    Some(Run {
        author: author.to_owned(),
        homeserver: homeserver.to_owned(),
        group: group.to_owned(),
        tail: Cursor(tail),
        head: Cursor(head),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::validate_run;
    use pubky::{Keypair, PubkyResource};

    fn event(owner: &Keypair, put: bool, path: &str, cursor: u64) -> HsStreamEvent {
        let resource = PubkyResource::new(owner.public_key(), path).unwrap();
        let event_type = if put { EventType::Put } else { EventType::Del };
        let event = HsStreamEvent::new(event_type, &resource, cursor);
        if put {
            event.with_content_hash([cursor as u8; 32])
        } else {
            event
        }
    }

    #[test]
    fn a_post_target_is_a_public_post_not_a_version() {
        let alice = Keypair::random().public_key().z32();
        let id = "0034A0Z3XKS1G";
        assert_eq!(
            post_target(&pubky_social_specs::post_uri_builder(
                alice.clone(),
                id.into()
            )),
            Some((alice.clone(), id.to_owned()))
        );
        for uri in [
            format!("pubky://{alice}/pub/social/v1/posts/{id}/0034A0Z3XKT00.json"),
            format!("pubky://{alice}/pub/social/v1/tags/{id}"),
            format!("pubky://{alice}/pub/social/v1/posts/notanid"),
            format!("https://{alice}/pub/social/v1/posts/{id}"),
            format!("pubky://notakey/pub/social/v1/posts/{id}"),
        ] {
            assert_eq!(post_target(&uri), None, "{uri}");
        }
    }

    #[test]
    fn a_leaf_holds_the_posts_versions_and_the_profile_alone() {
        let owner = Keypair::random();
        let id = "0034A0Z3XKS1G";
        let other = "0034A0Z3XKT00";
        let events = [
            event(&owner, true, PROFILE_PATH, 2),
            event(
                &owner,
                true,
                &format!("/pub/social/v1/posts/{id}/{id}.json"),
                3,
            ),
            event(
                &owner,
                true,
                &format!("/pub/social/v1/posts/{other}/{other}.json"),
                4,
            ),
            event(
                &owner,
                true,
                &format!("/pub/social/v1/posts/{id}/{other}.json"),
                5,
            ),
        ];
        let runs = leaf_runs("o", "h", id, 6, &events);
        assert_eq!(runs.len(), 2);
        for run in &runs {
            assert!(validate_run(run).is_empty());
            assert_eq!((run.tail, run.head), (Cursor(0), Cursor(6)));
        }
        assert_eq!(runs[0].group, format!("post:{id}"));
        let paths: Vec<&str> = runs[0].entries.iter().map(Entry::path).collect();
        assert_eq!(
            paths,
            [
                format!("/pub/social/v1/posts/{id}/{id}.json"),
                format!("/pub/social/v1/posts/{id}/{other}.json"),
            ]
        );
        assert_eq!(runs[1].group, "profile");
        assert_eq!(runs[1].entries.len(), 1);

        // Without a profile, the post's leaf alone; without the post, nothing.
        assert_eq!(leaf_runs("o", "h", id, 6, &events[1..]).len(), 1);
        assert!(leaf_runs("o", "h", "0034A0Z3XKV00", 6, &events[2..3]).is_empty());
    }

    #[test]
    fn sorts_paths_into_the_two_groups() {
        assert_eq!(group_of("/pub/social/v1/follows/abc.json"), Some("graph"));
        assert_eq!(group_of("/pub/social/v1/profile.json"), Some("graph"));
        assert_eq!(
            group_of("/pub/social/v1/posts/0034A/0034A.json"),
            Some("activity")
        );
        assert_eq!(group_of("/pub/social/v1/tags/XYZ.json"), Some("activity"));
        assert_eq!(group_of("/pub/social/v1/bookmarks/x.json"), None);
        assert_eq!(group_of("/pub/other/posts/x.json"), None);
    }

    #[test]
    fn dates_a_post_version_by_its_edit_id_only() {
        // 0034NFGJ5MTX0 and 0034NFGJ5MTX2 are canonical timestamp ids.
        let edit = validate_timestamp_id_format("0034NFGJ5MTX2").unwrap();
        let path = |file: &str| format!("/pub/social/v1/posts/0034NFGJ5MTX0/{file}");
        assert_eq!(dated_micros(&path("0034NFGJ5MTX2.json")), Some(edit));
        assert!(is_post_version(&path("0034NFGJ5MTX2.json")));
        // A slug or another name keeps it a version, undated, as pubky-app reads it.
        assert_eq!(dated_micros(&path("0034NFGJ5MTX2-a-slug.json")), None);
        assert!(is_post_version(&path("not-an-id.json")));
        assert_eq!(
            dated_micros("/pub/social/v1/posts/0034NFGJ5MTX0.json"),
            None
        );
        assert!(!is_post_version(
            "/pub/social/v1/posts/not-an-id/0034NFGJ5MTX2.json"
        ));
        assert_eq!(dated_micros("/pub/social/v1/tags/XYZ.json"), None);
    }

    #[test]
    fn folds_each_path_to_its_last_event_inside_the_range() {
        let alice = Keypair::random();
        let follow = "/pub/social/v1/follows/b.json";
        let profile = "/pub/social/v1/profile.json";
        let events = [
            event(&alice, true, follow, 3),
            event(&alice, true, profile, 4),
            event(
                &alice,
                true,
                "/pub/social/v1/posts/0034NFGJ5MTX0/0034NFGJ5MTX0.json",
                5,
            ),
            event(&alice, false, follow, 6),
            event(&alice, true, profile, 9),
        ];
        let run = run_of("alice", "hs", "graph", 3, 8, &events).unwrap();
        assert!(validate_run(&run).is_empty(), "{run:?}");
        assert_eq!(
            run.entries,
            [
                Entry::Tombstone {
                    path: follow.into(),
                    cursor: Cursor(6)
                },
                Entry::Record {
                    path: profile.into(),
                    cursor: Cursor(4),
                    hash: Some(base64::engine::general_purpose::STANDARD.encode([4u8; 32])),
                },
            ]
        );
        assert_eq!(run_of("alice", "hs", "graph", 8, 8, &events), None);
    }
}
