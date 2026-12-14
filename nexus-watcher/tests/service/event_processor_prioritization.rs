use crate::service::utils::setup;

use anyhow::Result;
use chrono::Utc;
use nexus_common::db::graph::exec::exec_single_row;
use nexus_common::db::graph::Query;
use nexus_common::models::homeserver::Homeserver;
use nexus_common::models::user::{set_user_homeserver, Epoch, UserDetails};
use nexus_common::types::DynError;
use nexus_common::utils::test_utils::random_pubky_id;
use pubky_social_specs::PubkyId;

/// Ordering is by aggregate hosted trust, so a homeserver hosting a couple of
/// well-connected users must outrank one hosting a crowd of unranked keys —
/// otherwise minting keys buys polling priority, which is the whole point of
/// ranking here.
///
/// The shared fixture cannot cover this: no fixture user has a `HOSTED_BY` edge,
/// so every homeserver in it aggregates to 0.0 trust. This test builds its own
/// graph on two fresh random homeservers instead.
#[tokio_shared_rt::test(shared)]
async fn test_event_processor_runner_orders_homeservers_by_hosted_trust() -> Result<(), DynError> {
    setup().await?;

    let trusted_hs = random_pubky_id();
    let crowded_hs = random_pubky_id();
    Homeserver::new(trusted_hs.clone()).put_to_graph().await?;
    Homeserver::new(crowded_hs.clone()).put_to_graph().await?;

    // Two ranked users against eight unranked ones: the crowded HS wins on raw
    // count, so if it still sorts first the trust term is not being applied.
    // Values deliberately far below the fixture's top score: these users are
    // deleted below, but while they exist they must not reorder the shared
    // ranking that other suites assert on.
    let mut created = vec![
        create_active_user_on_homeserver_with_trust(&trusted_hs, Some(0.05)).await?,
        create_active_user_on_homeserver_with_trust(&trusted_hs, Some(0.02)).await?,
    ];
    for _ in 0..8 {
        created.push(create_active_user_on_homeserver_with_trust(&crowded_hs, None).await?);
    }

    // Clean up before the `?` and before asserting: a failed read would otherwise
    // skip cleanup and leak scored users into the shared graph, which is the one
    // thing this test must not do.
    let hs_ids = Homeserver::get_all_active_from_graph().await;
    delete_users(&created).await?;
    let hs_ids = hs_ids?;
    let rank = |id: &PubkyId| {
        hs_ids
            .iter()
            .position(|hs| hs == id.as_ref())
            .unwrap_or_else(|| panic!("{id} should be active, got {hs_ids:?}"))
    };

    assert!(
        rank(&trusted_hs) < rank(&crowded_hs),
        "the HS hosting trust should be polled before the one hosting more keys, got {hs_ids:?}"
    );

    Ok(())
}

/// Creates a user node with a `HOSTED_BY` edge to `hs_id`, making the HS
/// "active" for `get_all_active_from_graph`, and optionally scores the user.
///
/// `None` leaves `trust` unset rather than writing 0.0, which is what an
/// unranked account actually looks like: absent from the ranking, not scored
/// zero. The query under test coalesces the two, and this keeps the test honest
/// about which case it is exercising.
async fn create_active_user_on_homeserver_with_trust(
    hs_id: &PubkyId,
    trust: Option<f64>,
) -> Result<PubkyId, DynError> {
    let user_id = random_pubky_id();
    let user = UserDetails {
        id: user_id.clone(),
        name: "prioritization-test-user".into(),
        bio: None,
        status: None,
        links: Vec::new(),
        image: None,
        indexed_at: Utc::now().timestamp_millis(),
        deleted: false,
        epoch: Epoch::V0,
    };

    user.put_to_graph().await?;
    set_user_homeserver(&user_id, hs_id).await?;

    if let Some(trust) = trust {
        let query = Query::new(
            "prioritization_test_set_trust",
            "MATCH (u:User {id: $id}) SET u.trust = $trust",
        )
        .param("id", user_id.to_string())
        .param("trust", trust);
        exec_single_row(query).await?;
    }

    Ok(user_id)
}

/// Removes users this file created, so a scored test user cannot leak into the
/// global trust ranking. `Sorted:Users:SocialGraph` is one shared key built from
/// `MATCH (u:User) WHERE u.trust > 0`, and `nexus-webapi`'s
/// `test_social_graph_status` asserts on positions in it.
///
/// At the scores this file writes (0.05 and 0.02, both below the fixture's lowest
/// score of 0.1) a leak would not break that test today: the leaked users would
/// rank below every user it asserts on, and the
/// fixture's top user keeps it. The cleanup is here because that safety is a
/// coincidence of the current values, not a property — a future score at or above
/// the fixture's top of 0.4 would tie it and win the `id ASC` tiebreak, and one at
/// or above 0.1 would reorder the ranks the test asserts on. Keeping the graph
/// clean is cheaper than re-deriving that argument every time a value changes.
async fn delete_users(user_ids: &[PubkyId]) -> Result<(), DynError> {
    let ids: Vec<String> = user_ids.iter().map(ToString::to_string).collect();
    let query = Query::new(
        "prioritization_test_delete_users",
        "MATCH (u:User) WHERE u.id IN $ids DETACH DELETE u",
    )
    .param("ids", ids);
    exec_single_row(query).await?;
    Ok(())
}
