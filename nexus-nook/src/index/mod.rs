//! The saved index format, version 6: the files pubky-app keeps in a user's `/priv/app.pubky/v1/index/` and the Nook
//! writes for them. `docs/saved-index-format.md` in pubky-app specifies it; its code is the reference, and this module
//! follows it check for check: `indexFile.ts` (the file, here [`decode`] and [`encode`]), `merge.ts` (how copies of an
//! entry combine, here [`merge`]) and `savedIndex.layout.ts` (the folder, here [`layout`]).
//!
//! The Nook never writes a record's data, only pointers: a record read with data keeps its whole hash and loses the
//! data, as pubky-app's reader without a reviver does.

mod cursor;
mod decode;
mod encode;
mod epoch;
mod error;
mod hash;
pub mod layout;
pub mod merge;
mod model;
mod run;

pub use cursor::Cursor;
pub use decode::decode;
pub use encode::{encode, to_json};
pub use epoch::is_epoch;
pub use error::{IndexFileError, InvalidIndexInput};
pub use hash::short_hash;
pub use model::{
    Cut, Entry, EventType, Folded, HomeserverRow, IndexFile, Mark, Member, Pack, Part, Resolved,
    Run,
};
pub use run::{compare_paths, validate_run};

/// The format version this module reads and writes. Any other is refused as unknown.
pub const INDEX_FILE_VERSION: u64 = 6;

/// Whether `id` may name a writer: 1 to 64 of `A-Z a-z 0-9 _ -`. A delta's writer is also its file name.
pub fn is_writer_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
