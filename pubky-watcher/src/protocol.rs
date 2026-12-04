//! The Protocol checks: the rules of an Events feed (`/events/`) and an Event stream
//! (`/events-stream`), which the Consumers apply to a Homeserver's answer.
//!
//! Use them when you read a Homeserver yourself, in your own [`Run`](crate::run::Run). A
//! Consumer ([`Watcher`](crate::Watcher)) calls them for you. Each reports the
//! [`ProtocolViolation`] in the answer, and stops nothing: the caller decides what follows.
//!
//! - **An Events feed**, read through [`FeedReader`](crate::FeedReader): a `text/plain` body
//!   with one Event line per Event (`PUT <uri>` / `DEL <uri>`), closed by a
//!   `cursor: <value>` line. [`FeedBatch::split`] splits it into its Event lines and its
//!   Cursor; [`FeedBatch::check_limit`] and [`FeedBatch::closing_cursor`] are its Protocol
//!   checks.
//! - **An Event stream**, read through [`StreamReader`](crate::StreamReader):
//!   [`check_stream_limit`], [`check_stream_cursors`] and [`check_stream_user_pubkey`].

#![allow(
    clippy::result_large_err,
    reason = "`ProtocolViolation` is about 392 bytes, for the User pubkeys it carries, and its fields stay unboxed"
)]

use pubky::{EventCursor, PublicKey};

use crate::client::{format_error_body, MAX_ERROR_BODY};
use crate::{ProtocolViolation, StreamEvent};

/// Prefix of the line closing an Events feed's Batch with the Cursor to resume from.
/// [`FeedBatch::split`] reads it.
pub const CURSOR_PREFIX: &str = "cursor: ";

/// The Batch one read of an Events feed returns, split into its Event lines and the Cursor
/// closing it.
///
/// The Homeserver sends the cursor line last, but an untrusted one may not: the split finds
/// a cursor line wherever it is, and takes the last of several, where the Batch ends.
/// Built by [`FeedBatch::split`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FeedBatch<'a> {
    /// The Event lines, in the order the Homeserver sent them, for
    /// [`FromEventLine::from_event_line`](crate::run::FromEventLine::from_event_line).
    pub event_lines: Vec<&'a str>,
    /// Raw, still unparsed value of the Batch's cursor line, if it carried one.
    /// It is what follows [`CURSOR_PREFIX`].
    pub cursor: Option<&'a str>,
}

impl<'a> FeedBatch<'a> {
    /// Splits the lines of an Events feed's response.
    /// A line starting with [`CURSOR_PREFIX`] is a cursor line; any other is an Event line.
    pub fn split(lines: &'a [String]) -> Self {
        let mut event_lines = Vec::with_capacity(lines.len());
        let mut cursor = None;

        for line in lines {
            match line.strip_prefix(CURSOR_PREFIX) {
                Some(value) => cursor = Some(value),
                None => event_lines.push(line.as_str()),
            }
        }

        Self {
            event_lines,
            cursor,
        }
    }

    /// Whether the Batch carried anything other than its cursor line: whether
    /// [`Self::event_lines`] is non-empty.
    ///
    /// Deliberately counts *every* non-cursor line, including ones that later
    /// parse as skipped or unrecognized: those still legitimately advance the
    /// Cursor, so narrowing this to "lines that reached a Handler" would let a
    /// non-advancing Cursor through and re-open the replay loop.
    pub fn has_events(&self) -> bool {
        !self.event_lines.is_empty()
    }

    /// A Protocol check of an Events feed's Batch: the Batch, read with `limit`, holds no
    /// more than `limit` Event lines. Call it before any Event of the Batch is handled.
    ///
    /// Like [`Self::has_events`], it counts every Event line, one that parses as skipped or
    /// unrecognized included: a Homeserver sends one line per Event it was asked for.
    ///
    /// Its error is always [`ProtocolViolation::TooManyEvents`] with no User pubkey.
    pub fn check_limit(&self, limit: u16) -> Result<(), ProtocolViolation> {
        let got = self.event_lines.len();
        if got > usize::from(limit) {
            return Err(ProtocolViolation::TooManyEvents {
                user_pubkey: None,
                got,
                limit,
            });
        }
        Ok(())
    }

    /// A Protocol check of an Events feed's Batch: the Cursor that closes this Batch, read
    /// after `requested`, the Cursor the Batch was read from. Call it before any Event of the
    /// Batch is handled, and store the Cursor it returns once they are.
    ///
    /// The Batch's cursor line must be a number. With Events, it must advance past `requested`;
    /// without Events, it must be `requested` itself. A Batch with no Events and no cursor
    /// line, which is what an idle Homeserver sends, closes with `requested`.
    ///
    /// Its error is always one of [`ProtocolViolation::MissingCursor`],
    /// [`ProtocolViolation::MalformedCursor`], [`ProtocolViolation::CursorNotAdvanced`] (with
    /// no User pubkey) and [`ProtocolViolation::CursorMovedWithoutEvents`].
    pub fn closing_cursor(&self, requested: EventCursor) -> Result<EventCursor, ProtocolViolation> {
        let got = self
            .cursor
            .map(|raw| {
                raw.parse::<EventCursor>()
                    .map_err(|_| ProtocolViolation::MalformedCursor {
                        raw: format_error_body(raw.as_bytes(), MAX_ERROR_BODY),
                    })
            })
            .transpose()?;

        match (self.has_events(), got) {
            (false, None) => Ok(requested),
            (true, None) => Err(ProtocolViolation::MissingCursor),
            (true, Some(got)) if got <= requested => Err(ProtocolViolation::CursorNotAdvanced {
                user_pubkey: None,
                previous: requested,
                got,
            }),
            (false, Some(got)) if got != requested => {
                Err(ProtocolViolation::CursorMovedWithoutEvents { requested, got })
            }
            (_, Some(got)) => Ok(got),
        }
    }
}

/// A Protocol check of an Event stream's Batch: every Event's Cursor advances past the one
/// before it, starting from `requested`, the Cursor the Batch of `user_pubkey`'s Event stream
/// was read from. A Cursor that does not advance would let a Homeserver send the user's
/// Events again or out of order.
///
/// It reads the Cursors only, not whose Events they are: that is
/// [`check_stream_user_pubkey`]. A Batch with no Events passes.
///
/// Its error is always [`ProtocolViolation::CursorNotAdvanced`] naming `user_pubkey`, for the
/// first Event whose Cursor does not advance.
pub fn check_stream_cursors(
    user_pubkey: &PublicKey,
    requested: EventCursor,
    events: &[StreamEvent],
) -> Result<(), ProtocolViolation> {
    // The Cursor the next Event must advance past: `requested`, then each Event's in turn.
    let mut previous = requested;
    for event in events {
        if event.cursor <= previous {
            return Err(ProtocolViolation::CursorNotAdvanced {
                user_pubkey: Some(user_pubkey.clone()),
                previous,
                got: event.cursor,
            });
        }
        previous = event.cursor;
    }
    Ok(())
}

/// A Protocol check of one Stream event: `event` belongs to `user_pubkey`, the User pubkey
/// whose Event stream it was read from. Otherwise a Homeserver read for `user_pubkey` would
/// hand over Events of another User pubkey.
///
/// It checks one Event, so that a Run can call it before it hands each Event to the Handler,
/// and choose what becomes of the Events before an Event of another User pubkey.
///
/// Its error is always [`ProtocolViolation::UnexpectedUserPubkey`].
pub fn check_stream_user_pubkey(
    user_pubkey: &PublicKey,
    event: &StreamEvent,
) -> Result<(), ProtocolViolation> {
    if event.user_pubkey() != user_pubkey {
        return Err(ProtocolViolation::UnexpectedUserPubkey {
            user_pubkey: user_pubkey.clone(),
            got: event.user_pubkey().clone(),
        });
    }
    Ok(())
}

/// A Protocol check of an Event stream's Batch: `events`, read from `user_pubkey`'s Event
/// stream with `limit`, holds no more than `limit` Events.
///
/// It is kept apart from [`check_stream_cursors`] and [`check_stream_user_pubkey`], so that a
/// Run can take it or leave it.
///
/// Its error is always [`ProtocolViolation::TooManyEvents`] naming `user_pubkey`.
pub fn check_stream_limit(
    user_pubkey: &PublicKey,
    limit: u16,
    events: &[StreamEvent],
) -> Result<(), ProtocolViolation> {
    if events.len() > usize::from(limit) {
        return Err(ProtocolViolation::TooManyEvents {
            user_pubkey: Some(user_pubkey.clone()),
            got: events.len(),
            limit,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pubky::EventCursor;

    use super::{check_stream_cursors, check_stream_limit, check_stream_user_pubkey, FeedBatch};
    use crate::client::MAX_ERROR_BODY;
    use crate::fixtures::{event, key, not_advanced};
    use crate::ProtocolViolation;

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|l| l.to_string()).collect()
    }

    // --- FeedBatch::split ---

    /// The usual shape: Event lines followed by the Cursor that closes the Batch.
    #[test]
    fn splits_events_from_the_trailing_cursor() {
        let lines = lines(&["PUT pubky://a/pub/x", "DEL pubky://b/pub/y", "cursor: 42"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(
            batch.event_lines,
            vec!["PUT pubky://a/pub/x", "DEL pubky://b/pub/y"]
        );
        assert_eq!(batch.cursor, Some("42"));
        assert!(batch.has_events());
    }

    /// An idle Homeserver: a Cursor and nothing else, which must not read as "had events".
    #[test]
    fn cursor_only_batch_has_no_events() {
        let lines = lines(&["cursor: 42"]);
        let batch = FeedBatch::split(&lines);

        assert!(batch.event_lines.is_empty());
        assert_eq!(batch.cursor, Some("42"));
        assert!(!batch.has_events());
    }

    /// The Cursor is found wherever it sits, not only in last position.
    #[test]
    fn cursor_is_found_out_of_position() {
        let lines = lines(&["cursor: 42", "PUT pubky://a/pub/x"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(batch.event_lines, vec!["PUT pubky://a/pub/x"]);
        assert_eq!(batch.cursor, Some("42"));
    }

    /// Several cursor lines: the last one wins, being where the Batch ends.
    #[test]
    fn last_cursor_line_wins() {
        let lines = lines(&["cursor: 41", "PUT pubky://a/pub/x", "cursor: 42"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(batch.event_lines, vec!["PUT pubky://a/pub/x"]);
        assert_eq!(batch.cursor, Some("42"));
    }

    /// A Batch with no cursor line at all, which the caller rejects as stalled
    /// when it carries Event lines: there is nothing to move the Checkpoint with.
    #[test]
    fn batch_without_cursor_line() {
        let lines = lines(&["PUT pubky://a/pub/x"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(batch.event_lines, vec!["PUT pubky://a/pub/x"]);
        assert_eq!(batch.cursor, None);
        assert!(batch.has_events());
    }

    /// Lines that will later parse as skipped or unrecognized still count as
    /// events: they legitimately advance the Cursor, so a Batch made only of
    /// them must not be treated as an idle Homeserver's.
    #[test]
    fn unrecognized_lines_count_as_events() {
        let lines = lines(&["garbage", "cursor: 42"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(batch.event_lines, vec!["garbage"]);
        assert!(batch.has_events());
    }

    // --- FeedBatch::check_limit ---

    /// A Batch may hold as many Event lines as were asked for, and one more is too many.
    /// The cursor line is no Event line.
    #[test]
    fn a_feed_batch_of_one_event_line_past_the_limit_is_too_many() {
        let lines = lines(&["PUT pubky://a/pub/x", "garbage", "cursor: 12"]);
        let batch = FeedBatch::split(&lines);

        assert_eq!(batch.check_limit(2), Ok(()));
        assert_eq!(
            batch.check_limit(1),
            Err(ProtocolViolation::TooManyEvents {
                user_pubkey: None,
                got: 2,
                limit: 1,
            })
        );
    }

    // --- FeedBatch::closing_cursor ---

    /// The Protocol check of the Homeserver's answer `raw`, read after `requested`.
    fn closing_cursor(raw: &[&str], requested: u64) -> Result<EventCursor, ProtocolViolation> {
        let lines = lines(raw);
        FeedBatch::split(&lines).closing_cursor(EventCursor::new(requested))
    }

    /// A Batch of Events closes with the Cursor its cursor line carries.
    #[test]
    fn a_batch_of_events_closes_with_its_cursor() {
        assert_eq!(
            closing_cursor(
                &["PUT pubky://a/pub/x", "DEL pubky://a/pub/y", "cursor: 12"],
                10
            ),
            Ok(EventCursor::new(12))
        );
    }

    /// An idle Homeserver may repeat the Cursor it was read from, with no Events.
    #[test]
    fn an_idle_batch_repeating_the_cursor_closes_with_it() {
        assert_eq!(
            closing_cursor(&["cursor: 10"], 10),
            Ok(EventCursor::new(10))
        );
    }

    /// An idle Homeserver may send nothing at all: the Batch closes with the Cursor it was
    /// read from.
    #[test]
    fn an_empty_answer_closes_with_the_requested_cursor() {
        assert_eq!(closing_cursor(&[], 10), Ok(EventCursor::new(10)));
    }

    /// Events without a cursor line would have the next Read ask for the same Batch again.
    #[test]
    fn events_without_a_cursor_line_are_a_missing_cursor() {
        assert_eq!(
            closing_cursor(&["PUT pubky://a/pub/x"], 10),
            Err(ProtocolViolation::MissingCursor)
        );
    }

    /// A Cursor that is no number is reported with the text the Homeserver sent. A space
    /// before or after the digits, and digits that are not ASCII, make it no number.
    #[test]
    fn a_cursor_that_is_no_number_is_malformed() {
        for (raw, sent) in [
            (vec!["PUT pubky://a/pub/x", "cursor: nope"], "nope"),
            (vec!["PUT pubky://a/pub/x", "cursor: -1"], "-1"),
            (vec!["cursor: 18446744073709551616"], "18446744073709551616"),
            (vec!["cursor: "], ""),
            (vec!["PUT pubky://a/pub/x", "cursor:  12"], " 12"),
            (vec!["PUT pubky://a/pub/x", "cursor: 12 "], "12 "),
            (vec!["PUT pubky://a/pub/x", "cursor: ١٢"], "١٢"),
        ] {
            assert_eq!(
                closing_cursor(&raw, 10),
                Err(ProtocolViolation::MalformedCursor { raw: sent.into() }),
                "{raw:?}"
            );
        }
    }

    /// A cursor line is parsed by the SDK's `EventCursor`, which takes a leading `+`: the
    /// Batch closes with Cursor 12. A change of that parser fails here.
    #[test]
    fn a_cursor_with_a_leading_plus_sign_is_a_number() {
        assert_eq!(
            closing_cursor(&["PUT pubky://a/pub/x", "cursor: +12"], 10),
            Ok(EventCursor::new(12))
        );
    }

    /// A cursor line far past 4 KiB is kept cut to its first 4 KiB, so that the violation
    /// does not carry megabytes of the Homeserver's text into a log line.
    #[test]
    fn a_malformed_cursor_is_cut_to_the_cap() {
        let sent = "9".repeat(MAX_ERROR_BODY * 256);
        let line = format!("cursor: {sent}");

        let Err(ProtocolViolation::MalformedCursor { raw }) =
            closing_cursor(&["PUT pubky://a/pub/x", &line], 10)
        else {
            panic!("a cursor of {} digits is no u64", sent.len());
        };
        assert_eq!(raw, format!("{}… (truncated)", &sent[..MAX_ERROR_BODY]));
    }

    /// Events whose Cursor does not advance would have the next Read ask for them again.
    #[test]
    fn events_whose_cursor_does_not_advance_past_the_requested_one_are_reported() {
        assert_eq!(
            closing_cursor(&["PUT pubky://a/pub/x", "cursor: 10"], 10),
            Err(not_advanced(None, 10, 10))
        );
        assert_eq!(
            closing_cursor(&["PUT pubky://a/pub/x", "cursor: 3"], 10),
            Err(not_advanced(None, 10, 3))
        );
    }

    /// A Batch with no Events that moves the Cursor, forward or back, would skip whatever lies
    /// between, or read it again.
    #[test]
    fn a_batch_without_events_that_moves_the_cursor_is_reported() {
        for got in [11, 9] {
            assert_eq!(
                closing_cursor(&[&format!("cursor: {got}")], 10),
                Err(ProtocolViolation::CursorMovedWithoutEvents {
                    requested: EventCursor::new(10),
                    got: EventCursor::new(got),
                }),
                "{got}"
            );
        }
    }

    // --- check_stream_cursors ---

    /// Cursors that advance from the requested one pass, and so does a Batch with none.
    #[test]
    fn cursors_that_advance_pass() {
        let alice = key();
        let events = [event(&alice, 11), event(&alice, 12), event(&alice, 20)];

        assert_eq!(
            check_stream_cursors(&alice, EventCursor::new(10), &events),
            Ok(())
        );
        assert_eq!(
            check_stream_cursors(&alice, EventCursor::new(10), &[]),
            Ok(())
        );
    }

    /// The first Event must advance past the Cursor the Batch was read from: one that does
    /// not would be read again.
    #[test]
    fn a_first_cursor_that_does_not_advance_past_the_requested_one_is_reported() {
        let alice = key();
        for got in [10, 3] {
            assert_eq!(
                check_stream_cursors(&alice, EventCursor::new(10), &[event(&alice, got)]),
                Err(not_advanced(Some(&alice), 10, got)),
                "{got}"
            );
        }
    }

    /// Each later Event must advance past the previous one's Cursor: a repeated or reordered
    /// Event is reported against the Cursor before it.
    #[test]
    fn a_cursor_that_does_not_advance_past_the_previous_events_is_reported() {
        let alice = key();
        for got in [12, 11] {
            let events = [event(&alice, 11), event(&alice, 12), event(&alice, got)];
            assert_eq!(
                check_stream_cursors(&alice, EventCursor::new(10), &events),
                Err(not_advanced(Some(&alice), 12, got)),
                "{got}"
            );
        }
    }

    /// The check reads Cursors only: the User pubkey it reports is the one given, whoever's
    /// the Event is.
    #[test]
    fn the_violation_names_the_user_pubkey_given() {
        let (alice, mallory) = (key(), key());
        assert_eq!(
            check_stream_cursors(&alice, EventCursor::new(10), &[event(&mallory, 9)]),
            Err(not_advanced(Some(&alice), 10, 9))
        );
    }

    // --- check_stream_user_pubkey ---

    /// An Event of the User pubkey whose Event stream it is passes.
    #[test]
    fn an_event_of_the_streams_own_user_pubkey_passes() {
        let alice = key();
        assert_eq!(check_stream_user_pubkey(&alice, &event(&alice, 11)), Ok(()));
    }

    /// An Event of another User pubkey in `user_pubkey`'s Event stream is reported.
    #[test]
    fn an_event_of_another_user_pubkey_is_unexpected() {
        let (alice, mallory) = (key(), key());
        assert_eq!(
            check_stream_user_pubkey(&alice, &event(&mallory, 11)),
            Err(ProtocolViolation::UnexpectedUserPubkey {
                user_pubkey: alice.clone(),
                got: mallory.clone(),
            })
        );
    }

    // --- check_stream_limit ---

    /// A Batch of exactly `limit` Events passes, and so does one with none.
    #[test]
    fn a_batch_of_at_most_the_limit_passes() {
        let alice = key();
        let events = [event(&alice, 11), event(&alice, 12)];

        assert_eq!(check_stream_limit(&alice, 2, &events), Ok(()));
        assert_eq!(check_stream_limit(&alice, 2, &[]), Ok(()));
    }

    /// One Event past the limit is more than was asked for.
    #[test]
    fn a_batch_of_one_event_past_the_limit_is_too_many() {
        let alice = key();
        let events = [event(&alice, 11), event(&alice, 12), event(&alice, 13)];

        assert_eq!(
            check_stream_limit(&alice, 2, &events),
            Err(ProtocolViolation::TooManyEvents {
                user_pubkey: Some(alice.clone()),
                got: 3,
                limit: 2,
            })
        );
    }
}
