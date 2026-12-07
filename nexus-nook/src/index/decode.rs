//! Reading a file, which any program may have written: every field is checked as pubky-app's `decodeIndexFile` checks
//! it, and anything wrong refuses the whole file.

use std::collections::HashSet;
use std::io::Read;

use flate2::read::GzDecoder;
use serde_json::Value;

use super::{
    is_epoch, is_writer_id, validate_run, Cursor, Cut, Entry, EventType, Folded, HomeserverRow,
    IndexFile, IndexFileError, Mark, Member, Pack, Part, Resolved, Run, INDEX_FILE_VERSION,
};

/// The most JSON one file may expand to, so a small gzip cannot fill memory. The app keeps a whole folder within 200
/// MB, and pointers-only folders within 8 MB.
const MAX_JSON_BYTES: u64 = 256 * 1024 * 1024;
/// The most bytes the entries' full paths may add up to. Each run's prefix is copied into every entry's path, so
/// a small file with a long prefix could otherwise expand far past [`MAX_JSON_BYTES`].
const MAX_PATH_BYTES: usize = MAX_JSON_BYTES as usize;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const RECORD: f64 = 0.0;
const TOMBSTONE: f64 = 1.0;

type Result<T> = std::result::Result<T, IndexFileError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(IndexFileError::Malformed(message.into()))
}

/// Reads a saved index file: gzip of the UTF-8 JSON of one array. A record's data is dropped and its hash kept whole.
pub fn decode(bytes: &[u8]) -> Result<IndexFile> {
    let mut json = Vec::new();
    let read = GzDecoder::new(bytes)
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut json);
    if let Err(e) = read {
        return fail(format!("the index file is not gzipped: {e}"));
    }
    if json.len() as u64 > MAX_JSON_BYTES {
        return fail(format!(
            "the index file expands past {MAX_JSON_BYTES} bytes"
        ));
    }
    // A byte order mark is dropped, as the browser's TextDecoder does.
    let text = json.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&json);
    match serde_json::from_slice(text) {
        Ok(top) => parse(&top),
        Err(e) => fail(format!("the index file is not UTF-8 JSON: {e}")),
    }
}

fn array<'a>(value: &'a Value, what: &str) -> Result<&'a [Value]> {
    match value {
        Value::Array(items) => Ok(items),
        _ => fail(format!("{what} is not an array")),
    }
}

fn tuple<'a>(value: &'a Value, lengths: &[usize], what: &str) -> Result<&'a [Value]> {
    let items = array(value, what)?;
    if lengths.contains(&items.len()) {
        Ok(items)
    } else {
        fail(format!("{what} has {} fields", items.len()))
    }
}

fn string<'a>(value: &'a Value, what: &str) -> Result<&'a str> {
    match value {
        Value::String(text) => Ok(text),
        _ => fail(format!("{what} is not a string")),
    }
}

/// A JSON number equal to `wanted`, as JavaScript's `===` compares them (`1.0` is `1`).
fn is_number(value: &Value, wanted: f64) -> bool {
    value.as_f64() == Some(wanted)
}

/// A non-negative safe integer, as JavaScript reads one: `1.0`, `1e3` and `-0` count.
fn count(value: &Value, what: &str) -> Result<u64> {
    let Value::Number(number) = value else {
        return fail(format!("{what} is not a non-negative integer"));
    };
    let read = if let Some(n) = number.as_u64() {
        Some(n)
    } else if let Some(n) = number.as_i64() {
        (n == 0).then_some(0)
    } else {
        number
            .as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
            .filter(|f| *f <= MAX_SAFE_INTEGER as f64)
            .map(|f| f as u64)
    };
    match read {
        Some(n) if n <= MAX_SAFE_INTEGER => Ok(n),
        _ => fail(format!("{what} is not a non-negative integer")),
    }
}

fn cursor(value: &Value, what: &str) -> Result<Cursor> {
    match Cursor::parse(string(value, what)?) {
        Some(cursor) => Ok(cursor),
        None => fail(format!("{what} is not a cursor")),
    }
}

/// Shards are 0 or a power of two, checked with JavaScript's 32-bit `&` as pubky-app checks them.
fn is_shards(value: u64) -> bool {
    value == 0 || ((value as u32 as i32) & ((value - 1) as u32 as i32)) == 0
}

struct Keys<'a>(Vec<&'a str>);

impl Keys<'_> {
    fn get(&self, value: &Value, what: &str) -> Result<String> {
        let index = count(value, what)?;
        match self.0.get(index as usize) {
            Some(key) => Ok((*key).to_owned()),
            None => fail(format!("{what} is not a key index")),
        }
    }
}

fn parse(top: &Value) -> Result<IndexFile> {
    let fields = array(top, "the file")?;
    let version = match fields.first() {
        Some(Value::Number(version)) => version,
        _ => return fail("the file has no version"),
    };
    if version.as_f64() != Some(INDEX_FILE_VERSION as f64) {
        return Err(IndexFileError::UnknownVersion(version.to_string()));
    }
    let fields = tuple(top, &[12], "the file")?;

    let writer = string(&fields[2], "writer")?;
    if !is_writer_id(writer) {
        return fail("writer is not a writer id");
    }
    let mut keys = Vec::new();
    for (i, value) in array(&fields[7], "keys")?.iter().enumerate() {
        let key = string(value, &format!("key {i}"))?;
        if key.is_empty() {
            return fail(format!("key {i} is empty"));
        }
        keys.push(key);
    }
    if keys.iter().collect::<HashSet<_>>().len() != keys.len() {
        return fail("keys repeat");
    }
    let keys = Keys(keys);
    let window_days = match fields[6].as_f64() {
        Some(days) if days.is_finite() && days >= 0.0 => days,
        _ => return fail("windowDays is not a non-negative number"),
    };

    Ok(IndexFile {
        members: members(&fields[8], &keys)?,
        homeservers: homeservers(&fields[9], &keys)?,
        runs: runs(&fields[10], &keys)?,
        part: part(&fields[1], &fields[11], &keys)?,
        writer: writer.to_owned(),
        written_at: count(&fields[3], "writtenAt")?,
        seed: keys.get(&fields[4], "seed")?,
        hops: count(&fields[5], "hops")?,
        window_days,
    })
}

fn members(value: &Value, keys: &Keys) -> Result<Vec<Member>> {
    let mut users = HashSet::new();
    let mut members = Vec::new();
    for (i, value) in array(value, "members")?.iter().enumerate() {
        let member = tuple(value, &[2, 5], &format!("member {i}"))?;
        let user = keys.get(&member[0], &format!("member {i} user"))?;
        if !users.insert(user.clone()) {
            return fail(format!("member {user} repeats"));
        }
        let hop = count(&member[1], &format!("member {i} hop"))?;
        let resolved = if member.len() == 2 {
            None
        } else {
            Some(Resolved {
                homeserver: keys.get(&member[2], &format!("member {i} homeserver"))?,
                signed_at: count(&member[3], &format!("member {i} signedAt"))?,
                resolved_at: count(&member[4], &format!("member {i} resolvedAt"))?,
            })
        };
        members.push(Member {
            user,
            hop,
            resolved,
        });
    }
    Ok(members)
}

fn homeservers(value: &Value, keys: &Keys) -> Result<Vec<HomeserverRow>> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (i, value) in array(value, "homeservers")?.iter().enumerate() {
        let what = format!("homeserver {i}");
        let row = tuple(value, &[2, 7], &what)?;
        let homeserver = keys.get(&row[0], &format!("{what} key"))?;
        if !seen.insert(homeserver.clone()) {
            return fail(format!("homeserver {homeserver} repeats"));
        }
        let epoch = string(&row[1], &format!("{what} epoch"))?;
        if !is_epoch(epoch) {
            return fail(format!("{what} epoch is not one"));
        }
        let mark = if row.len() == 2 {
            None
        } else {
            let cursor = cursor(&row[2], &format!("{what} cursor"))?;
            let author = keys.get(&row[3], &format!("{what} author"))?;
            let event_type = match row[4].as_str() {
                Some("PUT") => EventType::Put,
                Some("DEL") => EventType::Del,
                _ => return fail(format!("{what} event type is not one")),
            };
            let path = string(&row[5], &format!("{what} event path"))?.to_owned();
            let hash = match &row[6] {
                Value::Null => None,
                hash => Some(string(hash, &format!("{what} event hash"))?.to_owned()),
            };
            Some(Mark {
                cursor,
                author,
                event_type,
                path,
                hash,
            })
        };
        rows.push(HomeserverRow {
            homeserver,
            epoch: epoch.to_owned(),
            mark,
        });
    }
    Ok(rows)
}

fn runs(value: &Value, keys: &Keys) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    let mut path_bytes = 0;
    for (i, value) in array(value, "runs")?.iter().enumerate() {
        let what = format!("run {i}");
        let fields = tuple(value, &[7], &what)?;
        let author = keys.get(&fields[0], &format!("{what} author"))?;
        let group = string(&fields[2], &format!("{what} group"))?;
        if group.is_empty() {
            return fail(format!("{what} group is empty"));
        }
        let prefix = string(&fields[5], &format!("{what} prefix"))?;
        let mut entries = Vec::new();
        for (j, item) in array(&fields[6], &format!("{what} entries"))?
            .iter()
            .enumerate()
        {
            entries.push(entry(
                item,
                prefix,
                &mut path_bytes,
                &format!("{what} entry {j}"),
            )?);
        }
        let run = Run {
            author,
            homeserver: keys.get(&fields[1], &format!("{what} homeserver"))?,
            group: group.to_owned(),
            tail: cursor(&fields[3], &format!("{what} tail"))?,
            head: cursor(&fields[4], &format!("{what} head"))?,
            entries,
        };
        let violations = validate_run(&run);
        if !violations.is_empty() {
            return fail(format!("{what} is invalid: {}", violations.join("; ")));
        }
        runs.push(run);
    }
    Ok(runs)
}

/// `[path, cursor, 1]` a tombstone; `[path, cursor, 0]`, `[path, cursor, 0, hash]` or `[path, cursor, 0, hash | null,
/// data]` a record, whose data is dropped.
/// `path_bytes` counts the full paths so far, refused past [`MAX_PATH_BYTES`] before the path is built.
fn entry(value: &Value, prefix: &str, path_bytes: &mut usize, at: &str) -> Result<Entry> {
    let fields = tuple(value, &[3, 4, 5], at)?;
    let suffix = string(&fields[0], &format!("{at} path"))?;
    *path_bytes += prefix.len() + suffix.len();
    if *path_bytes > MAX_PATH_BYTES {
        return fail(format!(
            "the entries' paths add up to more than {MAX_PATH_BYTES} bytes"
        ));
    }
    let path = format!("{prefix}{suffix}");
    let cursor = cursor(&fields[1], &format!("{at} cursor"))?;
    if is_number(&fields[2], TOMBSTONE) && fields.len() == 3 {
        return Ok(Entry::Tombstone { path, cursor });
    }
    if !is_number(&fields[2], RECORD) {
        return fail(format!("{at} has no valid kind"));
    }
    let hash = match fields.get(3) {
        None => None,
        Some(Value::Null) if fields.len() == 5 => None,
        Some(hash) => Some(string(hash, &format!("{at} hash"))?.to_owned()),
    };
    Ok(Entry::Record { path, cursor, hash })
}

fn part(kind: &Value, extra: &Value, keys: &Keys) -> Result<Part> {
    match string(kind, "kind")? {
        "pack" => {
            let fields = tuple(extra, &[2], "pack extra")?;
            let shards = count(&fields[0], "shards")?;
            let bucket = count(&fields[1], "bucket")?;
            if shards == 0 || !is_shards(shards) || bucket >= shards {
                return fail("pack bucket is not one of its shards");
            }
            Ok(Part::Pack { shards, bucket })
        }
        "delta" => {
            let fields = tuple(extra, &[2], "delta extra")?;
            Ok(Part::Delta {
                gen: count(&fields[0], "gen")?,
                base: count(&fields[1], "base")?,
            })
        }
        "hot" => hot(extra, keys),
        other => fail(format!("kind {other} is not one of hot, pack, delta")),
    }
}

fn hot(extra: &Value, keys: &Keys) -> Result<Part> {
    let fields = tuple(extra, &[4], "hot extra")?;
    let shards = count(&fields[0], "shards")?;
    if !is_shards(shards) {
        return fail("shards is not 0 or a power of two");
    }

    let mut writers = HashSet::new();
    let mut folded = Vec::new();
    for (i, value) in array(&fields[1], "folded")?.iter().enumerate() {
        let row = tuple(value, &[2], &format!("folded {i}"))?;
        let writer = string(&row[0], &format!("folded {i} writer"))?;
        if !is_writer_id(writer) || !writers.insert(writer) {
            return fail(format!("folded {i} writer is not a new writer id"));
        }
        folded.push(Folded {
            writer: writer.to_owned(),
            gen: count(&row[1], &format!("folded {i} gen"))?,
        });
    }

    let mut buckets = HashSet::new();
    let mut packs = Vec::new();
    for (i, value) in array(&fields[2], "packs")?.iter().enumerate() {
        let row = tuple(value, &[4], &format!("pack {i}"))?;
        let bucket = count(&row[0], &format!("pack {i} bucket"))?;
        if bucket >= shards || !buckets.insert(bucket) {
            return fail(format!("pack {i} bucket is not a new one of the shards"));
        }
        packs.push(Pack {
            bucket,
            bytes: count(&row[1], &format!("pack {i} bytes"))?,
            authors: count(&row[2], &format!("pack {i} authors"))?,
            written_at: count(&row[3], &format!("pack {i} writtenAt"))?,
        });
    }

    let mut cut_at = HashSet::new();
    let mut cut = Vec::new();
    for (i, value) in array(&fields[3], "cut")?.iter().enumerate() {
        let row = tuple(value, &[2], &format!("cut {i}"))?;
        let homeserver = keys.get(&row[0], &format!("cut {i} homeserver"))?;
        if !cut_at.insert(homeserver.clone()) {
            return fail(format!("cut of {homeserver} repeats"));
        }
        cut.push(Cut {
            homeserver,
            cursor: cursor(&row[1], &format!("cut {i} cursor"))?,
        });
    }

    Ok(Part::Hot {
        shards,
        folded,
        packs,
        cut,
    })
}
