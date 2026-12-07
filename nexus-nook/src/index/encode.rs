//! Writing a file in the positional layout pubky-app's `encodeIndexFile` writes, key table in the same order, so the
//! JSON is the same as the app's for the same model.

use std::collections::HashMap;
use std::io::Write;

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};

use super::run::common_prefix;
use super::{decode, short_hash, Entry, IndexFile, IndexFileError, Part, INDEX_FILE_VERSION};

const RECORD: u8 = 0;
const TOMBSTONE: u8 = 1;

/// The key table: every key once, numbered in the order the file first names it.
#[derive(Default)]
struct Keys {
    keys: Vec<String>,
    index: HashMap<String, usize>,
}

impl Keys {
    fn index(&mut self, key: &str) -> usize {
        if let Some(index) = self.index.get(key) {
            return *index;
        }
        self.keys.push(key.to_owned());
        self.index.insert(key.to_owned(), self.keys.len() - 1);
        self.keys.len() - 1
    }
}

/// A number as JavaScript's `JSON.stringify` writes it: an integral value without a fraction (`30`, not `30.0`).
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The file's JSON value, before compression. A record is written without data: its hash cut to 16 bytes.
pub fn to_json(file: &IndexFile) -> Value {
    let mut keys = Keys::default();
    let seed = keys.index(&file.seed);
    let members: Vec<Value> = file
        .members
        .iter()
        .map(|member| match &member.resolved {
            None => json!([keys.index(&member.user), member.hop]),
            Some(at) => {
                let user = keys.index(&member.user);
                json!([
                    user,
                    member.hop,
                    keys.index(&at.homeserver),
                    at.signed_at,
                    at.resolved_at
                ])
            }
        })
        .collect();
    let homeservers: Vec<Value> = file
        .homeservers
        .iter()
        .map(|row| {
            let homeserver = keys.index(&row.homeserver);
            match &row.mark {
                None => json!([homeserver, row.epoch]),
                Some(mark) => json!([
                    homeserver,
                    row.epoch,
                    mark.cursor.to_string(),
                    keys.index(&mark.author),
                    mark.event_type.as_str(),
                    mark.path,
                    mark.hash
                ]),
            }
        })
        .collect();
    let runs: Vec<Value> = file
        .runs
        .iter()
        .map(|run| {
            let paths: Vec<&str> = run.entries.iter().map(Entry::path).collect();
            let prefix = common_prefix(&paths);
            let entries: Vec<Value> = run
                .entries
                .iter()
                .map(|entry| {
                    let path = &entry.path()[prefix.len()..];
                    let cursor = entry.cursor().to_string();
                    match entry {
                        Entry::Tombstone { .. } => json!([path, cursor, TOMBSTONE]),
                        Entry::Record { hash: None, .. } => json!([path, cursor, RECORD]),
                        Entry::Record {
                            hash: Some(hash), ..
                        } => json!([path, cursor, RECORD, short_hash(hash)]),
                    }
                })
                .collect();
            let author = keys.index(&run.author);
            json!([
                author,
                keys.index(&run.homeserver),
                run.group,
                run.tail.to_string(),
                run.head.to_string(),
                prefix,
                entries
            ])
        })
        .collect();
    let extra = match &file.part {
        Part::Hot {
            shards,
            folded,
            packs,
            cut,
        } => json!([
            shards,
            folded
                .iter()
                .map(|f| json!([f.writer, f.gen]))
                .collect::<Vec<_>>(),
            packs
                .iter()
                .map(|p| json!([p.bucket, p.bytes, p.authors, p.written_at]))
                .collect::<Vec<_>>(),
            cut.iter()
                .map(|c| json!([keys.index(&c.homeserver), c.cursor.to_string()]))
                .collect::<Vec<_>>(),
        ]),
        Part::Pack { shards, bucket } => json!([shards, bucket]),
        Part::Delta { gen, base } => json!([gen, base]),
    };
    json!([
        INDEX_FILE_VERSION,
        file.part.kind(),
        file.writer,
        file.written_at,
        seed,
        file.hops,
        js_number(file.window_days),
        keys.keys,
        members,
        homeservers,
        runs,
        extra
    ])
}

/// The file's bytes: gzip of the UTF-8 JSON. Refused unless the bytes read back, so the Nook never writes a file
/// that it, or pubky-app, would refuse.
pub fn encode(file: &IndexFile) -> Result<Vec<u8>, IndexFileError> {
    let json = serde_json::to_vec(&to_json(file)).expect("a JSON value always serializes");
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&json)
        .and_then(|()| gzip.finish())
        .map_err(|e| IndexFileError::Malformed(format!("gzip failed: {e}")))
        .and_then(|bytes| decode(&bytes).map(|_| bytes))
}
