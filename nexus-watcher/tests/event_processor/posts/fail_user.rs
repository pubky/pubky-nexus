use crate::event_processor::utils::watcher::{retrieve_and_handle_event_line, WatcherTest};
use anyhow::Result;
use nexus_watcher::errors::EventProcessorError;
use pubky::Keypair;
use pubky_social_specs::legacy_v0::{post_uri_builder, PubkyAppPost, PubkyAppPostKind};

/// A post whose author Nexus does not know cannot be indexed: the handler reports the author
/// as a missing dependency. Nothing such an author writes is read, so the post's PUT is
/// handed to the handler.
#[tokio_shared_rt::test(shared)]
async fn test_homeserver_post_without_user() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;

    let user_kp = Keypair::random();
    let user_id = user_kp.public_key().to_z32();

    // In that case, that user will act as a NotSyncUser or user not registered in pubky.app
    // It will not have a profile.json
    test.register_user_unknown_to_nexus(&user_kp).await?;

    let post = PubkyAppPost {
        content: "Watcher:PostEvent:PostWithoutUser".to_string(),
        kind: PubkyAppPostKind::Short,
        parent: None,
        embed: None,
        attachments: None,
        lock: None,
    };

    let (post_id, post_path) = test.create_post(&user_kp, &post).await?;

    let handled = retrieve_and_handle_event_line(
        &format!("PUT {}", post_uri_builder(user_id, post_id)),
        &test.homeserver_id,
        test.event_processor_runner.event_handler.clone(),
    )
    .await;
    assert!(
        matches!(handled, Err(EventProcessorError::MissingDependency { .. })),
        "a post whose author is unknown must be a missing dependency, got {handled:?}"
    );

    // Delete the post from the homeserver
    test.cleanup_post(&user_kp, &post_path).await?;

    Ok(())
}
