use crate::event_processor::users::utils::{find_user_details, unbind_user};
use crate::event_processor::utils::watcher::{retrieve_and_handle_event_line, WatcherTest};
use anyhow::Result;
use nexus_common::models::user::{UserSearch, UserView};
use pubky::Keypair;
use pubky_social_specs::legacy_v0::PubkyAppUser;

#[tokio_shared_rt::test(shared)]
async fn test_delete_user_without_relationships() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;

    // Create a new user without any relationships
    let user_kp = Keypair::random();
    let username = "Watcher:UserDel:User";
    let user = PubkyAppUser {
        bio: Some("test_delete_user_with_relationships".to_string()),
        image: None,
        links: None,
        name: username.to_string(),
        status: None,
    };
    let user_id = test.create_user(&user_kp, &user).await?;

    // Sanity check: user appears in both search indexes after creation
    let by_name_before = UserSearch::get_by_name(username, None, None).await?;
    assert!(
        by_name_before.is_some_and(|s| s.0.contains(&user_id)),
        "User should be findable by name in search index before deletion"
    );
    let by_id_before = UserSearch::get_by_id(&user_id, None, None).await?;
    assert!(
        by_id_before.is_some_and(|s| !s.0.is_empty()),
        "User should be findable by ID in search index before deletion"
    );

    // A user Nexus reads keeps their homeserver mapping, which is a relationship. Only one
    // with no mapping has none at all, and such a user is read nowhere, so their profile is
    // deleted on the homeserver and the DEL handed to the handler.
    unbind_user(&user_id).await?;
    test.cleanup_user(&user_kp).await?;
    retrieve_and_handle_event_line(
        &format!("DEL pubky://{user_id}/pub/pubky.app/profile.json"),
        &test.homeserver_id,
        test.event_processor_runner.event_handler.clone(),
    )
    .await?;

    // Attempt to find user details; should not exist
    let user_details_result = find_user_details(&user_id).await;
    assert!(
        user_details_result.is_err(),
        "User details should not be found after deletion"
    );

    // Attempt to get user view; should not exist
    let user_view = UserView::get_by_id(&user_id, None, None).await.unwrap();
    assert!(
        user_view.is_none(),
        "User view should not be found after deletion"
    );

    // Search indexes should be cleared after deletion
    let by_id_after = UserSearch::get_by_id(&user_id, None, None).await?;
    assert!(
        by_id_after.is_none_or(|s| s.0.is_empty()),
        "User should NOT be findable by ID in search index after deletion"
    );

    let by_name_after = UserSearch::get_by_name(username, None, None).await?;
    assert!(
        by_name_after.is_none_or(|s| s.0.is_empty()),
        "User should NOT be findable by name in search index after deletion"
    );

    Ok(())
}
