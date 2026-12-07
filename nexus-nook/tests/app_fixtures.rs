//! The Nook's codec against files pubky-app wrote (`fixtures/app-v6/`, made by `crosscheck.test.ts` there), and random
//! files the other way: written here, read back here, and with `--ignored` saved for pubky-app to read.

use std::io::Read;
use std::path::Path;

use flate2::read::GzDecoder;
use nexus_nook::index::{
    compare_paths, decode, encode, short_hash, Cursor, Cut, Entry, EventType, Folded,
    HomeserverRow, IndexFile, Mark, Member, Pack, Part, Resolved, Run,
};

fn gunzip(bytes: &[u8]) -> String {
    let mut out = String::new();
    GzDecoder::new(bytes).read_to_string(&mut out).unwrap();
    out
}

/// Every file pubky-app wrote (data, full hashes, all three kinds) reads here, and is written back with the JSON the
/// app itself writes back after reading it without a reviver.
#[test]
fn reads_files_pubky_app_wrote_and_writes_them_back_as_it_does() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app-v6");
    let mut cases = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "gz") {
            continue;
        }
        let file = decode(&std::fs::read(&path).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let expected = std::fs::read_to_string(path.with_extension("json")).unwrap();
        assert_eq!(
            gunzip(&encode(&file).unwrap()),
            expected,
            "{}",
            path.display()
        );
        cases += 1;
    }
    assert!(cases >= 20, "only {cases} fixtures in {}", dir.display());
}

/// A small deterministic generator, so a failing seed can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self) -> bool {
        self.below(2) == 0
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const FULL: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
/// Names that sort differently by bytes and by UTF-16 code units, and share a high surrogate.
const NAMES: &[&str] = &["a", "b", "zz", "é", "～", "😀", "😁", "𝄞", "tag x", "Ω/1"];
const USERS: &[&str] = &[
    "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo",
    "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy",
    "o4dksfbqk85ogzdb5osziw6befigbuxmuxkuxq8434q89uj56uyy",
];

fn random_run(rng: &mut Rng, author: &str, group: &str) -> Run {
    let tail = rng.below(1000);
    let head = tail + 1 + rng.below(1000);
    let mut paths: Vec<String> = (0..rng.below(8))
        .map(|_| {
            format!(
                "/pub/pubky.app/{}/{}",
                rng.pick(&["posts", "tags"]),
                rng.pick(NAMES)
            )
        })
        .collect();
    paths.sort_by(|a, b| compare_paths(a, b));
    paths.dedup();
    let entries = paths
        .into_iter()
        .map(|path| {
            let cursor = Cursor(tail + 1 + rng.below(head - tail));
            match rng.below(3) {
                0 => Entry::Tombstone { path, cursor },
                1 => Entry::Record {
                    path,
                    cursor,
                    hash: None,
                },
                _ => Entry::Record {
                    path,
                    cursor,
                    hash: Some(short_hash(FULL)),
                },
            }
        })
        .collect();
    Run {
        author: author.into(),
        homeserver: USERS[0].into(),
        group: group.into(),
        tail: Cursor(tail),
        head: Cursor(head),
        entries,
    }
}

fn random_file(seed: u64) -> IndexFile {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let part = match rng.below(3) {
        0 => Part::Delta {
            gen: 1 + rng.below(99),
            base: rng.below(9),
        },
        1 => Part::Pack {
            shards: 8,
            bucket: rng.below(8),
        },
        _ => Part::Hot {
            shards: 4,
            folded: vec![Folded {
                writer: format!("nook-{}", rng.below(9)),
                gen: rng.below(99),
            }],
            packs: vec![Pack {
                bucket: rng.below(4),
                bytes: rng.below(9999),
                authors: 3,
                written_at: rng.below(1 << 40),
            }],
            cut: vec![Cut {
                homeserver: USERS[0].into(),
                cursor: Cursor(rng.below(99)),
            }],
        },
    };
    let members = USERS
        .iter()
        .enumerate()
        .map(|(hop, user)| Member {
            user: (*user).into(),
            hop: hop as u64,
            resolved: rng.chance().then(|| Resolved {
                homeserver: USERS[0].into(),
                signed_at: rng.below(1 << 52),
                resolved_at: rng.below(1 << 40),
            }),
        })
        .collect();
    let mark = Mark {
        cursor: Cursor(rng.below(5000)),
        author: USERS[2].into(),
        event_type: if rng.chance() {
            EventType::Put
        } else {
            EventType::Del
        },
        path: "/pub/pubky.app/posts/0034A0Z3XKS1G".into(),
        hash: rng.chance().then(|| FULL.to_owned()),
    };
    let runs = USERS
        .iter()
        .flat_map(|user| {
            [
                random_run(&mut rng, user, "graph"),
                random_run(&mut rng, user, "activity"),
            ]
        })
        .collect();
    IndexFile {
        part,
        writer: format!("nook-{seed}"),
        written_at: rng.below(1 << 41),
        seed: USERS[0].into(),
        hops: 2,
        window_days: rng.below(61) as f64 / 2.0,
        members,
        homeservers: vec![HomeserverRow {
            homeserver: USERS[0].into(),
            epoch: if rng.chance() {
                String::new()
            } else {
                format!("c{}.nook{seed}", rng.below(1 << 41))
            },
            mark: Some(mark),
        }],
        runs,
    }
}

#[test]
fn reads_back_every_file_it_writes() {
    for seed in 1..=200 {
        let file = random_file(seed);
        assert_eq!(
            decode(&encode(&file).unwrap()).unwrap(),
            file,
            "seed {seed}"
        );
    }
}

/// Writes random files for pubky-app's `crosscheck.test.ts` to read: `NOOK_RUST_FILES_OUT=<dir>`.
#[test]
#[ignore = "writes files for pubky-app's cross-check"]
fn writes_files_for_pubky_app() {
    let dir = std::env::var("NOOK_RUST_FILES_OUT").expect("NOOK_RUST_FILES_OUT names a directory");
    std::fs::create_dir_all(&dir).unwrap();
    for seed in 1..=50 {
        let path = Path::new(&dir).join(format!("nook-{seed:02}.gz"));
        std::fs::write(path, encode(&random_file(seed)).unwrap()).unwrap();
    }
}
