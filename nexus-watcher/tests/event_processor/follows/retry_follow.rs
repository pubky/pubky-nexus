use crate::event_processor::utils::watcher::{assert_eventually_exists, WatcherTest};
use anyhow::Result;
use nexus_watcher::events::retry::{IndexKey, RetryEvent};
use pubky::Keypair;
use pubky_social_specs::legacy_v0::{follow_uri_builder, PubkyAppUser};

/// The user profile is stored in the homeserver. Missing the followee to connect with follower
#[tokio_shared_rt::test(shared)]
async fn test_homeserver_follow_cannot_index() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;

    let followee_keypair = Keypair::random();
    let followee_id = followee_keypair.public_key().to_z32();
    // In that case, that user will act as a NotSyncUser or user not registered in pubky.app
    // It will not have a profile.json
    test.register_user_unknown_to_nexus(&followee_keypair)
        .await?;

    let follower_kp = Keypair::random();
    let follower_user = PubkyAppUser {
        bio: Some("test_homeserver_follow_cannot_index".to_string()),
        image: None,
        links: None,
        name: "Watcher:IndexFail:Follower".to_string(),
        status: None,
    };
    let follower_id = test.create_user(&follower_kp, &follower_user).await?;

    let _follow_path = test.create_follow(&follower_kp, &followee_id).await?;
    let follow_absolute_url = follow_uri_builder(follower_id, followee_id.clone());

    let index_key = IndexKey::for_uri(&follow_absolute_url);
    assert_eventually_exists(&index_key).await;

    assert!(RetryEvent::check_index_key(&index_key).await.unwrap());

    let event_retry = RetryEvent::get_from_index(&index_key).await.unwrap();
    assert!(event_retry.is_some());

    let event_state = event_retry.unwrap();

    assert_eq!(event_state.retry_count, 0);

    Ok(())
}
