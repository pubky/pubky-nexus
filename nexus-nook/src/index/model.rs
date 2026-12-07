use super::Cursor;

/// One saved index file, with every key resolved from the file's key table (pubky-app `IndexFileModel`).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexFile {
    pub part: Part,
    /// Who wrote it last; a delta's writer also names it.
    pub writer: String,
    /// When it was written, ms since the epoch.
    pub written_at: u64,
    /// The user whose folder it is, at hop 0.
    pub seed: String,
    /// How many hops from the seed the writer read.
    pub hops: u64,
    /// How far back the writer read windowed groups, in days.
    pub window_days: f64,
    pub members: Vec<Member>,
    pub homeservers: Vec<HomeserverRow>,
    pub runs: Vec<Run>,
}

/// Which part of the saved index a file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Hot {
        /// Packs the authors are spread over, 0 while `hot` holds the whole index.
        shards: u64,
        /// Per writer, the newest delta generation folded into `hot` and the packs.
        folded: Vec<Folded>,
        /// The pack directory.
        packs: Vec<Pack>,
        /// Per homeserver, the cursor above which `hot` keeps activity.
        cut: Vec<Cut>,
    },
    Pack {
        shards: u64,
        bucket: u64,
    },
    Delta {
        gen: u64,
        base: u64,
    },
}

impl Part {
    /// The kind as files name it.
    pub fn kind(&self) -> &'static str {
        match self {
            Part::Hot { .. } => "hot",
            Part::Pack { .. } => "pack",
            Part::Delta { .. } => "delta",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folded {
    pub writer: String,
    pub gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pack {
    pub bucket: u64,
    pub bytes: u64,
    pub authors: u64,
    pub written_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    pub homeserver: String,
    pub cursor: Cursor,
}

/// A member of the seed's circle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub user: String,
    pub hop: u64,
    /// The homeserver the user resolved to, once resolved.
    pub resolved: Option<Resolved>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub homeserver: String,
    /// When the user's PKARR packet naming that homeserver was signed (ms).
    pub signed_at: u64,
    /// When the writer looked it up (ms).
    pub resolved_at: u64,
}

/// A homeserver the runs were read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeserverRow {
    pub homeserver: String,
    /// The log the runs were read from (see [`super::is_epoch`]).
    pub epoch: String,
    /// The highest event the writer read there, checked against the homeserver before trusting the runs.
    pub mark: Option<Mark>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub cursor: Cursor,
    pub author: String,
    pub event_type: EventType,
    pub path: String,
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Put,
    Del,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::Put => "PUT",
            EventType::Del => "DEL",
        }
    }
}

/// What the writer knows of one author's paths in one group on one homeserver, for the events in `(tail, head]`:
/// `tail < head`, one entry per path, each cursor in the range, sorted by path in UTF-16 code-unit order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub author: String,
    pub homeserver: String,
    pub group: String,
    pub tail: Cursor,
    pub head: Cursor,
    pub entries: Vec<Entry>,
}

impl Run {
    /// Whether `other` is about the same author, homeserver and group.
    pub fn same_scope(&self, other: &Run) -> bool {
        self.author == other.author
            && self.homeserver == other.homeserver
            && self.group == other.group
    }
}

/// One statement about one path at one cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// The path was written at `cursor`. `hash` is the content hash, cut to 16 bytes when written without data.
    Record {
        path: String,
        cursor: Cursor,
        hash: Option<String>,
    },
    /// The path was deleted at `cursor`.
    Tombstone { path: String, cursor: Cursor },
}

impl Entry {
    pub fn path(&self) -> &str {
        match self {
            Entry::Record { path, .. } | Entry::Tombstone { path, .. } => path,
        }
    }

    pub fn cursor(&self) -> Cursor {
        match self {
            Entry::Record { cursor, .. } | Entry::Tombstone { cursor, .. } => *cursor,
        }
    }

    pub fn is_record(&self) -> bool {
        matches!(self, Entry::Record { .. })
    }
}
