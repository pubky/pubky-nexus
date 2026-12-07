/// Why a saved index file was refused. A file is taken whole or not at all.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IndexFileError {
    /// A file of another format version: never read, written over or deleted, since another build may use it.
    #[error("index file version {0} is not supported")]
    UnknownVersion(String),
    /// Not gzipped UTF-8 JSON, or a field breaks the format's rules.
    #[error("malformed index file: {0}")]
    Malformed(String),
}

/// Runs that cannot be combined: of different scopes, invalid, or disagreeing about one event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid index input: {0}")]
pub struct InvalidIndexInput(pub String);
