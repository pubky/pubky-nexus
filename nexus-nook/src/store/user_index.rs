//! One user's saved index, loaded from their folder and held in memory, merged (pubky-app `savedIndex.ts`).
//!
//! A load reads `hot`, the packs its directory names, and every writer's delta. Every file is a set of valid runs, so
//! any subset of them merges into a truthful index: a missing file is skipped, a file that fails is left for the next
//! load, and a file that does not decode, belongs to another seed, holds other groups or contradicts what is already
//! merged is refused whole, as pubky-app refuses it.

use std::collections::BTreeMap;

use tracing::{debug, warn};

use super::files::IndexFiles;
use crate::index::layout::{folder_of, full_path, hot_path, pack_path, SOCIAL_GROUPS};
use crate::index::merge::{compact_runs, merge_runs};
use crate::index::{
    decode, Entry, HomeserverRow, IndexFile, IndexFileError, InvalidIndexInput, Part, Resolved, Run,
};

/// One author's paths in one group on one homeserver.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeKey {
    pub author: String,
    pub homeserver: String,
    pub group: String,
}

impl ScopeKey {
    pub fn of(run: &Run) -> Self {
        Self {
            author: run.author.clone(),
            homeserver: run.homeserver.clone(),
            group: run.group.clone(),
        }
    }
}

/// A user's index in memory: every scope's runs, compacted, and what the writers recorded of members and homeservers.
#[derive(Debug, Clone, PartialEq)]
pub struct UserIndex {
    pub seed: String,
    /// Each scope's runs, one per contiguous range of what was read.
    pub scopes: BTreeMap<ScopeKey, Vec<Run>>,
    /// Per user, the newest homeserver resolution a writer recorded (by when the PKARR packet was signed).
    pub resolved: BTreeMap<String, Resolved>,
    /// Per homeserver, the row with the highest mark. The reader checks marks before it trusts runs (N5b).
    pub homeservers: BTreeMap<String, HomeserverRow>,
}

/// What a load found, per file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// Files merged in.
    pub applied: Vec<String>,
    /// Files refused whole, with why.
    pub refused: Vec<(String, String)>,
    /// Files, or the listing of the deltas, the homeserver did not answer: the next load tries them again.
    pub pending: Vec<String>,
}

/// What reading one file gave.
enum Read {
    Missing,
    Refused(String),
    Failed,
    File(IndexFile),
}

impl UserIndex {
    /// The index of a user with no saved index yet.
    pub fn empty(seed: &str) -> Self {
        Self {
            seed: seed.to_owned(),
            scopes: BTreeMap::new(),
            resolved: BTreeMap::new(),
            homeservers: BTreeMap::new(),
        }
    }

    /// Loads `seed`'s saved index from their folder. Only a failure to reach any file at all is an error; a folder
    /// with no files loads as [`UserIndex::empty`].
    pub async fn load(files: &dyn IndexFiles, seed: &str) -> (Self, LoadReport) {
        let folder = full_path(&folder_of(&SOCIAL_GROUPS));
        let mut index = Self::empty(seed);
        let mut report = LoadReport::default();

        let hot = format!("{folder}{}", hot_path(""));
        let directory = match read(files, &hot, seed, |part| matches!(part, Part::Hot { .. })).await
        {
            Read::File(file) => {
                let directory = match &file.part {
                    Part::Hot { shards, packs, .. } => Some((*shards, packs.clone())),
                    _ => None,
                };
                index.apply(hot, file, &mut report);
                directory
            }
            other => {
                other.report(hot, &mut report);
                None
            }
        };

        if let Some((shards, packs)) = directory {
            for pack in packs {
                let path = format!("{folder}{}", pack_path("", shards, pack.bucket));
                let expected = |part: &Part| {
                    *part
                        == Part::Pack {
                            shards,
                            bucket: pack.bucket,
                        }
                };
                match read(files, &path, seed, expected).await {
                    Read::File(file) => index.apply(path, file, &mut report),
                    other => other.report(path, &mut report),
                }
            }
        }

        let deltas = format!("{folder}d/");
        match files.list(&deltas).await {
            Ok(paths) => {
                for path in paths {
                    let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                    let expected = |part: &Part| matches!(part, Part::Delta { .. });
                    match read(files, &path, seed, expected).await {
                        Read::File(file) if file.writer != name => report.refused.push((
                            path,
                            format!("a delta of writer {} under d/{name}", file.writer),
                        )),
                        Read::File(file) => index.apply(path, file, &mut report),
                        other => other.report(path, &mut report),
                    }
                }
            }
            Err(error) => {
                warn!(seed, %error, "Listing the deltas failed");
                report.pending.push(deltas);
            }
        }
        index.compact();
        debug!(seed, ?report, "Saved index loaded");
        (index, report)
    }

    /// Compacts each scope's runs, once every file is applied, to one run per contiguous range.
    fn compact(&mut self) {
        for runs in self.scopes.values_mut() {
            // Every scope's runs merged when their files were applied, so compacting them cannot fail.
            if let Ok(compacted) = compact_runs(runs) {
                *runs = compacted;
            }
        }
    }

    /// Adds a file's runs to the index, or refuses the whole file if any scope's runs would contradict any run
    /// applied before it. Runs stay as the files had them until [`UserIndex::compact`].
    fn apply(&mut self, path: String, file: IndexFile, report: &mut LoadReport) {
        let mut incoming: BTreeMap<ScopeKey, Vec<Run>> = BTreeMap::new();
        for run in file.runs {
            incoming.entry(ScopeKey::of(&run)).or_default().push(run);
        }
        let mut merged = Vec::with_capacity(incoming.len());
        for (key, runs) in incoming {
            let mut all = self.scopes.get(&key).cloned().unwrap_or_default();
            all.extend(runs);
            // Checked against every run applied so far, not their compaction: compacting keeps only each path's
            // winner, and a later file could then contradict an event a newer entry superseded.
            match merge_runs(&all) {
                Ok(_) => merged.push((key, all)),
                Err(error) => {
                    report.refused.push((path, error.to_string()));
                    return;
                }
            }
        }
        self.scopes.extend(merged);
        for member in file.members {
            if let Some(resolved) = member.resolved {
                let newer = self
                    .resolved
                    .get(&member.user)
                    .is_none_or(|known| resolved.signed_at > known.signed_at);
                if newer {
                    self.resolved.insert(member.user, resolved);
                }
            }
        }
        for row in file.homeservers {
            let cursor = |row: &HomeserverRow| row.mark.as_ref().map(|mark| mark.cursor);
            let higher = self
                .homeservers
                .get(&row.homeserver)
                .is_none_or(|known| cursor(&row) > cursor(known));
            if higher {
                self.homeservers.insert(row.homeserver.clone(), row);
            }
        }
        report.applied.push(path);
    }

    /// Adds runs read since the load, each scope compacted again. Refuses all of them, leaving the index as it was, if
    /// any would contradict what the index holds.
    pub fn add_runs(&mut self, runs: &[Run]) -> Result<(), InvalidIndexInput> {
        let mut incoming: BTreeMap<ScopeKey, Vec<Run>> = BTreeMap::new();
        for run in runs {
            incoming
                .entry(ScopeKey::of(run))
                .or_default()
                .push(run.clone());
        }
        let mut compacted = Vec::with_capacity(incoming.len());
        for (key, runs) in incoming {
            let mut all = self.scopes.get(&key).cloned().unwrap_or_default();
            all.extend(runs);
            compacted.push((key, compact_runs(&all)?));
        }
        self.scopes.extend(compacted);
        Ok(())
    }

    /// Every scope of `author`, on any homeserver and in any group, with its runs.
    pub fn runs_of<'a>(
        &'a self,
        author: &str,
    ) -> impl Iterator<Item = (&'a ScopeKey, &'a Vec<Run>)> {
        let first = ScopeKey {
            author: author.to_owned(),
            homeserver: String::new(),
            group: String::new(),
        };
        self.scopes
            .range(first.clone()..)
            .take_while(move |(key, _)| key.author == first.author)
    }

    /// Forgets everything read on `homeserver`, as after its mark was refuted: its runs and its row.
    pub fn drop_homeserver(&mut self, homeserver: &str) {
        self.scopes.retain(|key, _| key.homeserver != homeserver);
        self.homeservers.remove(homeserver);
    }

    /// The records served for a scope: the winners inside the top contiguous range of what was read.
    pub fn live(&self, key: &ScopeKey) -> Vec<Entry> {
        self.scopes
            .get(key)
            .and_then(|runs| merge_runs(runs).ok())
            .map(|merged| merged.live)
            .unwrap_or_default()
    }

    /// Every scope of `author` in `group`, on any homeserver.
    ///
    /// Scopes sort by author first, so one author's scopes sit together: a range from the smallest key of `author`
    /// finds them without scanning the others.
    pub fn scopes_of(&self, author: &str, group: &str) -> impl Iterator<Item = &ScopeKey> {
        let first = ScopeKey {
            author: author.to_owned(),
            homeserver: String::new(),
            group: String::new(),
        };
        let group = group.to_owned();
        self.scopes
            .range(first.clone()..)
            .map(|(key, _)| key)
            .take_while(move |key| key.author == first.author)
            .filter(move |key| key.group == group)
    }
}

impl Read {
    fn report(self, path: String, report: &mut LoadReport) {
        match self {
            Read::Missing => {}
            Read::Refused(why) => report.refused.push((path, why)),
            Read::Failed => report.pending.push(path),
            Read::File(_) => unreachable!("a file read is applied, not reported"),
        }
    }
}

/// Reads and checks one file as pubky-app's `readFile` does: it must decode, be of `seed`, be the part its path names,
/// and hold only groups of the social folder (a run of another group was read over other paths).
async fn read(
    files: &dyn IndexFiles,
    path: &str,
    seed: &str,
    expected: impl Fn(&Part) -> bool,
) -> Read {
    let bytes = match files.read(path).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Read::Missing,
        Err(error) => {
            warn!(path, %error, "Reading an index file failed");
            return Read::Failed;
        }
    };
    let file = match decode(&bytes) {
        Ok(file) => file,
        Err(IndexFileError::UnknownVersion(version)) => {
            return Read::Refused(format!("unknown version {version}"))
        }
        Err(IndexFileError::Malformed(why)) => return Read::Refused(why),
    };
    if file.seed != seed {
        return Read::Refused(format!("the index of {}", file.seed));
    }
    if !expected(&file.part) {
        return Read::Refused(format!(
            "a {} file where another part was expected",
            file.part.kind()
        ));
    }
    if let Some(run) = file
        .runs
        .iter()
        .find(|run| !SOCIAL_GROUPS.contains(&run.group.as_str()))
    {
        return Read::Refused(format!("a run of group {}", run.group));
    }
    Read::File(file)
}
