use nexus_common::db::{fetch_row_from_graph, queries, GraphResult};

/// A user's homeserver mapping, classified relative to a processor's HS: the
/// `HOSTED_BY` edge, or the homeserver the user publishes while they have no edge.
///
/// The `stale` flag is only carried where it is meaningful: a stale mapping means
/// the user's published HS has diverged from the stored one (see
/// [`set_user_homeserver_stale`](nexus_common::db::queries::put::set_user_homeserver_stale)).
#[derive(Clone, Debug, PartialEq)]
pub enum HsMapping {
    /// The user has no `HOSTED_BY` edge and the lookup found no published homeserver.
    /// On pubky 0.9.3 a DHT or relay failure also surfaces as no homeserver, and a failed
    /// lookup or an answer signed by another key counts the same, so this does not prove
    /// the user publishes none.
    Unresolved,
    /// The user is mapped to this processor's HS.
    Current { stale: bool },
    /// The user is mapped to a different HS.
    Other { hs_id: String },
}

impl HsMapping {
    /// Reads a user's `HOSTED_BY` mapping relative to the homeserver `hs_id` from the graph,
    /// or `None` if the user has no edge.
    pub(crate) async fn stored(user_id: &str, hs_id: &str) -> GraphResult<Option<Self>> {
        let query = queries::get::get_user_homeserver(user_id);
        let Some(row) = fetch_row_from_graph(query).await? else {
            return Ok(None);
        };
        let stored_hs_id: String = row.get("homeserver_id")?;
        let stale: bool = row.get("stale")?;

        Ok(Some(Self::relative_to(stored_hs_id, stale, hs_id)))
    }

    /// Classifies a stored mapping to `stored_hs_id` relative to the homeserver `hs_id`.
    fn relative_to(stored_hs_id: String, stale: bool, hs_id: &str) -> Self {
        if stored_hs_id == hs_id {
            Self::Current { stale }
        } else {
            Self::Other {
                hs_id: stored_hs_id,
            }
        }
    }

    /// Whether a per-user read of the homeserver this mapping is relative to applies the
    /// user's events: only when the stored mapping points there and is not stale, as its
    /// user listing requires. A user with no stored mapping is on no per-user read's list.
    pub(super) fn reads_here(mapping: Option<&Self>) -> bool {
        matches!(mapping, Some(Self::Current { stale: false }))
    }

    /// Whether a queued retry of an event read from the homeserver this mapping is relative
    /// to is still handled: unless the stored mapping points to another homeserver. That user
    /// is read there, and what they hold arrives through that homeserver's stream. A stale
    /// mapping still points here and a record naming it again resumes the read past the
    /// event, so it is retried. A user with no stored mapping is bound to no other
    /// homeserver, so their retry is handled too.
    ///
    /// Known limit: a dropped DEL of something the user did not take along is lost, and the
    /// item stays indexed, like anything else left on the homeserver they moved from.
    pub(crate) fn retries_here(mapping: Option<&Self>) -> bool {
        !matches!(mapping, Some(Self::Other { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::HsMapping;

    #[test]
    fn a_stored_mapping_is_current_only_for_its_own_homeserver() {
        assert_eq!(
            HsMapping::relative_to("hs-a".into(), false, "hs-a"),
            HsMapping::Current { stale: false }
        );
        assert_eq!(
            HsMapping::relative_to("hs-a".into(), true, "hs-a"),
            HsMapping::Current { stale: true }
        );
        assert_eq!(
            HsMapping::relative_to("hs-b".into(), false, "hs-a"),
            HsMapping::Other {
                hs_id: "hs-b".into()
            }
        );
    }

    #[test]
    fn a_per_user_read_applies_only_a_current_non_stale_mapping() {
        let other = HsMapping::Other {
            hs_id: "hs-b".into(),
        };
        let cases = [
            (Some(HsMapping::Current { stale: false }), true),
            (Some(HsMapping::Current { stale: true }), false),
            (Some(other), false),
            (Some(HsMapping::Unresolved), false),
            (None, false),
        ];

        for (mapping, read) in cases {
            assert_eq!(HsMapping::reads_here(mapping.as_ref()), read, "{mapping:?}");
        }
    }

    #[test]
    fn a_retry_is_dropped_only_for_a_mapping_to_another_homeserver() {
        let other = HsMapping::Other {
            hs_id: "hs-b".into(),
        };
        let cases = [
            (Some(HsMapping::Current { stale: false }), true),
            (Some(HsMapping::Current { stale: true }), true),
            (Some(HsMapping::Unresolved), true),
            (None, true),
            (Some(other), false),
        ];

        for (mapping, retried) in cases {
            assert_eq!(
                HsMapping::retries_here(mapping.as_ref()),
                retried,
                "{mapping:?}"
            );
        }
    }
}
