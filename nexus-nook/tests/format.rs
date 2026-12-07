//! The saved index codec against pubky-app's own vectors: the example in `docs/saved-index-format.md`
//! (`fixtures/spec-example.json`, compact) and the cases of `indexFile.test.ts`.

use std::io::{Read, Write};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use nexus_nook::index::{
    decode, encode, to_json, Cursor, Entry, IndexFileError, Part, INDEX_FILE_VERSION,
};
use serde_json::{json, Value};

const SPEC_EXAMPLE: &str = include_str!("fixtures/spec-example.json");
const FULL: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";

/// pubky-app's reference vector of version 6 (`FIXED_JSON` in `indexFile.test.ts`).
const FIXED_JSON: &str = concat!(
    r#"[6,"hot","w1",1700000000000,0,2,30,["alice","hs1","bob"],[[0,0,1,1699999998000000,1699999999000],[2,1]],"#,
    r#"[[1,"r1700000000000.k3","9",2,"PUT","/pub/f/9","h9"]],"#,
    r#"[[0,1,"graph","0","4","/follows/",[["bob","2",0],["carol","4",1]]],"#,
    r#"[2,1,"activity","5","9","",[["/posts/1","9",0,"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",{"text":"hi"}]]]],"#,
    r#"[4,[["w2",3]],[[1,2048,2,1699999990000]],[[1,"5"]]]]"#
);

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

fn gzip_json(value: &Value) -> Vec<u8> {
    gzip(&serde_json::to_vec(value).unwrap())
}

fn gunzip(bytes: &[u8]) -> String {
    let mut out = String::new();
    GzDecoder::new(bytes).read_to_string(&mut out).unwrap();
    out
}

fn fixed() -> Value {
    serde_json::from_str(FIXED_JSON).unwrap()
}

#[test]
fn reads_the_spec_example_and_writes_it_back_byte_for_byte() {
    let json = SPEC_EXAMPLE.trim_end();
    let file = decode(&gzip(json.as_bytes())).unwrap();

    assert_eq!(file.seed, "alice");
    assert_eq!(file.writer, "w1a2b3c4d5");
    assert_eq!(
        file.part,
        Part::Hot {
            shards: 0,
            folded: vec![nexus_nook::index::Folded {
                writer: "w1a2b3c4d5".into(),
                gen: 3
            }],
            packs: vec![],
            cut: vec![],
        }
    );
    let members: Vec<(&str, u64)> = file
        .members
        .iter()
        .map(|m| (m.user.as_str(), m.hop))
        .collect();
    assert_eq!(members, [("alice", 0), ("bob", 1)]);
    assert_eq!(file.runs.iter().map(|r| r.entries.len()).sum::<usize>(), 5);
    assert_eq!(
        file.runs[2].entries[1],
        Entry::Tombstone {
            path: "/pub/social/v1/tags/0034A0Z3XKT00".into(),
            cursor: Cursor(1200)
        }
    );

    // The JSON written back is the example's, byte for byte. The gzip bytes around it depend on the compressor.
    let bytes = encode(&file).unwrap();
    assert_eq!(gunzip(&bytes), json);
    assert_eq!(serde_json::to_string(&to_json(&file)).unwrap(), json);
}

#[test]
fn reads_the_reference_vector_dropping_data_and_keeping_its_whole_hash() {
    let file = decode(&gzip(FIXED_JSON.as_bytes())).unwrap();

    assert_eq!(file.written_at, 1_700_000_000_000);
    assert_eq!(file.window_days, 30.0);
    let alice = file.members[0].resolved.as_ref().unwrap();
    assert_eq!(
        (alice.homeserver.as_str(), alice.signed_at),
        ("hs1", 1_699_999_998_000_000)
    );
    assert_eq!(file.members[1].resolved, None);
    let mark = file.homeservers[0].mark.as_ref().unwrap();
    assert_eq!(
        (mark.cursor, mark.author.as_str(), mark.hash.as_deref()),
        (Cursor(9), "bob", Some("h9"))
    );
    assert_eq!(
        file.runs[0].entries,
        [
            Entry::Record {
                path: "/follows/bob".into(),
                cursor: Cursor(2),
                hash: None
            },
            Entry::Tombstone {
                path: "/follows/carol".into(),
                cursor: Cursor(4)
            },
        ]
    );
    assert_eq!(
        file.runs[1].entries,
        [Entry::Record {
            path: "/posts/1".into(),
            cursor: Cursor(9),
            hash: Some(FULL.into())
        }]
    );
    let Part::Hot {
        shards,
        folded,
        packs,
        cut,
    } = &file.part
    else {
        panic!("not hot: {:?}", file.part)
    };
    assert_eq!(
        (*shards, folded[0].gen, packs[0].bytes, cut[0].cursor),
        (4, 3, 2048, Cursor(5))
    );

    // Written back as the app writes a file it read without a reviver: no data, the hash cut to 16 bytes.
    let expected = FIXED_JSON.replace(
        r#"["/posts/1","9",0,"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",{"text":"hi"}]"#,
        r#"["/posts/1","9",0,"AQIDBAUGBwgJCgsMDQ4PEA=="]"#,
    );
    assert_eq!(gunzip(&encode(&file).unwrap()), expected);
}

#[test]
fn refuses_truncated_and_non_gzip_bytes() {
    let bytes = gzip(FIXED_JSON.as_bytes());
    let malformed = |bytes: &[u8]| matches!(decode(bytes), Err(IndexFileError::Malformed(_)));

    assert!(malformed(&bytes[..bytes.len() / 2]));
    assert!(malformed(FIXED_JSON.as_bytes()));
    assert!(malformed(&gzip_json(&json!("not an index"))));
    assert!(malformed(&gzip(b"[6, \"hot\"")));
    assert!(malformed(&gzip(b"\xff\xfe")));
    assert!(malformed(&gzip_json(&json!([]))));
    assert!(malformed(&gzip_json(&json!(["6"]))));
}

/// Each change to the reference vector breaks one rule, and the whole file is refused.
#[test]
fn refuses_a_file_that_breaks_any_rule() {
    type Change = fn(&mut Value);
    let cases: &[(&str, Change)] = &[
        ("a writtenAt that is no number", |v| {
            v[3] = json!("1700000000000")
        }),
        ("a negative writtenAt", |v| v[3] = json!(-1)),
        ("a fractional writtenAt", |v| v[3] = json!(1.5)),
        ("a writtenAt above 2^53 - 1", |v| {
            v[3] = json!(9_007_199_254_740_992u64)
        }),
        ("a seed outside the key table", |v| v[4] = json!(3)),
        ("a repeated key", |v| v[7][2] = json!("alice")),
        ("an empty key", |v| v[7][2] = json!("")),
        ("a key that is no string", |v| v[7][2] = json!(2)),
        ("a writer that is no writer id", |v| v[2] = json!("w/1")),
        ("a negative windowDays", |v| v[6] = json!(-1)),
        ("a windowDays that is no number", |v| v[6] = json!("30")),
        ("a member twice", |v| v[8][1] = json!([0, 1])),
        ("a member of three fields", |v| v[8][1] = json!([2, 1, 1])),
        ("a member resolved to no homeserver", |v| {
            v[8][0][2] = Value::Null
        }),
        ("a member resolution with no packet time", |v| {
            v[8][0].as_array_mut().unwrap().remove(3);
        }),
        ("a homeserver twice", |v| {
            let row = v[9][0].clone();
            v[9].as_array_mut().unwrap().push(row);
        }),
        ("a high water author outside the key table", |v| {
            v[9][0][3] = json!(-1)
        }),
        ("an epoch that is no string", |v| v[9][0][1] = json!(2)),
        ("a mark event of no kind", |v| v[9][0][4] = json!("GET")),
        ("a mark event without its path", |v| {
            v[9][0].as_array_mut().unwrap().pop();
        }),
        ("a mark hash that is no string", |v| v[9][0][6] = json!(9)),
        ("an epoch that is no name", |v| v[9][0][1] = json!("r1.")),
        ("a cursor with a leading zero", |v| {
            v[10][0][4] = json!("04")
        }),
        ("a cursor above 64 bits", |v| {
            v[10][0][4] = json!("18446744073709551616")
        }),
        ("a cursor that is a number", |v| v[10][0][4] = json!(4)),
        ("a run whose tail is not below its head", |v| {
            v[10][0][3] = json!("4")
        }),
        ("an empty group", |v| v[10][0][2] = json!("")),
        ("an entry outside its run", |v| {
            v[10][0][6] = json!([["bob", "5", 0]])
        }),
        ("entries out of path order", |v| {
            v[10][0][6] = json!([["carol", "4", 1], ["bob", "2", 0]])
        }),
        ("a path twice", |v| {
            v[10][0][6] = json!([["bob", "2", 0], ["bob", "3", 0]])
        }),
        ("an entry of no kind", |v| {
            v[10][0][6] = json!([["bob", "2", 2]])
        }),
        ("a tombstone with a hash", |v| {
            v[10][0][6] = json!([["bob", "2", 1, "h"]])
        }),
        ("a missing field", |v| {
            v.as_array_mut().unwrap().pop();
        }),
        ("a hash that is no string", |v| v[10][1][6][0][3] = json!(7)),
        ("a record of four fields with a null hash", |v| {
            v[10][0][6] = json!([["bob", "2", 0, null]])
        }),
        ("a record of six fields", |v| {
            v[10][0][6] = json!([["bob", "2", 0, null, {}, 1]])
        }),
        ("an unknown kind", |v| v[1] = json!("cold")),
        ("shards that are no power of two", |v| v[11][0] = json!(3)),
        ("a pack bucket outside the shards", |v| {
            v[11][2][0][0] = json!(4)
        }),
        ("a pack bucket twice", |v| {
            let row = v[11][2][0].clone();
            v[11][2].as_array_mut().unwrap().push(row);
        }),
        ("a folded writer twice", |v| {
            v[11][1].as_array_mut().unwrap().push(json!(["w2", 1]))
        }),
        ("a cut twice", |v| {
            v[11][3].as_array_mut().unwrap().push(json!([1, "6"]))
        }),
        ("a pack of no shards", |v| {
            v[1] = json!("pack");
            v[11] = json!([0, 0]);
        }),
        ("a pack bucket outside its shards", |v| {
            v[1] = json!("pack");
            v[11] = json!([4, 4]);
        }),
        ("a delta of no generation", |v| {
            v[1] = json!("delta");
            v[11] = json!(["1", 0]);
        }),
        ("a hot extra of three fields", |v| {
            v[11].as_array_mut().unwrap().pop();
        }),
    ];
    for (name, change) in cases {
        let mut value = fixed();
        change(&mut value);
        let result = decode(&gzip_json(&value));
        assert!(
            matches!(result, Err(IndexFileError::Malformed(_))),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn reads_numbers_as_javascript_does() {
    // 1.0, 1e3 and -0 are integers to JSON.parse.
    let mut value = fixed();
    value[3] = json!(1.7e12);
    value[5] = json!(2.0);
    let text = serde_json::to_string(&value)
        .unwrap()
        .replacen(",30,", ",-0,", 1);
    let file = decode(&gzip(text.as_bytes())).unwrap();
    assert_eq!(
        (file.written_at, file.hops, file.window_days),
        (1_700_000_000_000, 2, 0.0)
    );

    // windowDays may be fractional, and is written back as JavaScript writes it.
    let mut value = fixed();
    value[6] = json!(12.5);
    let file = decode(&gzip_json(&value)).unwrap();
    assert_eq!(file.window_days, 12.5);
    assert!(gunzip(&encode(&file).unwrap()).starts_with(r#"[6,"hot","w1",1700000000000,0,2,12.5,"#));
}

#[test]
fn refuses_an_unknown_version_with_its_own_error() {
    let mut value = fixed();
    value[0] = json!(5);
    assert_eq!(
        decode(&gzip_json(&value)),
        Err(IndexFileError::UnknownVersion("5".into()))
    );
    for version in [json!([7]), json!([3])] {
        assert!(matches!(
            decode(&gzip_json(&version)),
            Err(IndexFileError::UnknownVersion(_))
        ));
    }
    let mut value = fixed();
    value[0] = json!(6.0);
    assert!(decode(&gzip_json(&value)).is_ok());
    assert_eq!(INDEX_FILE_VERSION, 6);
}

#[test]
fn refuses_to_write_a_file_it_could_not_read() {
    let mut file = decode(&gzip(FIXED_JSON.as_bytes())).unwrap();
    file.members.push(file.members[0].clone());
    assert!(matches!(encode(&file), Err(IndexFileError::Malformed(_))));

    let mut file = decode(&gzip(FIXED_JSON.as_bytes())).unwrap();
    file.window_days = f64::NAN;
    assert!(encode(&file).is_err());
}

/// A run's prefix is copied into every entry's path: a small file whose full paths add up past the limit is refused
/// before they are built.
#[test]
fn refuses_a_file_whose_full_paths_add_up_past_the_limit() {
    let prefix = "p".repeat(1 << 20);
    let entries: Vec<Value> = (1..=300)
        .map(|i| json!([format!("{i:04}"), i.to_string(), 0]))
        .collect();
    let mut value = fixed();
    value[10][0] = json!([0, 1, "graph", "0", "1000", prefix, entries]);
    let bytes = gzip_json(&value);
    assert!(bytes.len() < 1 << 20, "{} bytes", bytes.len());

    let result = decode(&bytes);
    assert!(
        matches!(&result, Err(IndexFileError::Malformed(m)) if m.contains("paths add up")),
        "{result:?}"
    );

    // The same run with fewer entries stays under the limit and reads.
    value[10][0][6] = json!(entries[..10]);
    assert!(decode(&gzip_json(&value)).is_ok());
}
