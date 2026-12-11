//! A DEL event tells of the state its path was in when it was written. When the path holds
//! an object again by the time the event is read, a later PUT wrote it there. The DEL is then
//! not applied, and the object is left to that PUT's own event.
//!
//! It happens whenever a history is read again: a user read per user from their first event,
//! on the homeserver they moved to or on the primary once its bulk read left them. Applying
//! the DEL would remove what is there, and the PUT after it would add it again as new, with
//! its notifications.

use crate::event_processor::follows::utils::find_follow_relationship;
use crate::event_processor::tags::utils::find_post_tag;
use crate::event_processor::utils::watcher::{HomeserverHashIdPath, WatcherTest};
use anyhow::Result;
use chrono::Utc;
use nexus_common::models::notification::Notification;
use nexus_common::models::post::PostDetails;
use nexus_common::types::Pagination;
use pubky::Keypair;
use pubky_social_specs::legacy_v0::{
    post_uri_builder, PubkyAppPost, PubkyAppPostKind, PubkyAppTag, PubkyAppUser,
};
use serde_json::{json, Value};

fn profile(name: &str) -> PubkyAppUser {
    PubkyAppUser {
        bio: None,
        image: None,
        links: None,
        name: format!("Watcher:DelOfRewrittenPath:{name}"),
        status: None,
    }
}

fn post(content: &str, parent: Option<String>) -> PubkyAppPost {
    PubkyAppPost {
        content: content.to_string(),
        kind: PubkyAppPostKind::Short,
        parent,
        embed: None,
        attachments: None,
        lock: None,
    }
}

/// What `user_id` was told, with the time of each notification: one issued again keeps its
/// place in the list but takes a newer time.
async fn told(user_id: &str) -> Result<Value> {
    let notifications = Notification::get_by_id(user_id, Pagination::default()).await?;
    Ok(json!(notifications))
}

/// Friends. The follower unfollows and follows again, and the watcher reads both events
/// after the second. The follow is left as it is, and the followee hears of no friend lost
/// and of no new one.
#[tokio_shared_rt::test(shared)]
async fn test_an_unfollow_read_once_the_follow_is_back_tells_the_followee_nothing() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;
    let (follower_kp, followee_kp) = (Keypair::random(), Keypair::random());
    let follower_id = test.create_user(&follower_kp, &profile("Follower")).await?;
    let followee_id = test.create_user(&followee_kp, &profile("Followee")).await?;
    let follow_path = test.create_follow(&follower_kp, &followee_id).await?;
    let follow_back_path = test.create_follow(&followee_kp, &follower_id).await?;
    let told_before = told(&followee_id).await?;

    test.ensure_event_processing = false;
    test.del(&follower_kp, &follow_path).await?;
    test.create_follow(&follower_kp, &followee_id).await?;
    test.ensure_event_processing = true;
    test.ensure_event_processing_complete().await?;

    assert!(find_follow_relationship(&follower_id, &followee_id).await?);
    assert_eq!(told(&followee_id).await?, told_before);

    // A DEL of a path that holds nothing is applied as ever.
    test.del(&follower_kp, &follow_path).await?;
    assert!(!find_follow_relationship(&follower_id, &followee_id).await?);

    test.del(&followee_kp, &follow_back_path).await?;
    test.cleanup_user(&follower_kp).await?;
    test.cleanup_user(&followee_kp).await?;
    Ok(())
}

/// The tagger removes their tag from a post and puts it back, and the watcher reads both
/// events after the second. The tag is left as it is, and the post's author hears of no tag
/// removed and of no new one.
#[tokio_shared_rt::test(shared)]
async fn test_an_untag_read_once_the_tag_is_back_tells_the_author_nothing() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;
    let (author_kp, tagger_kp) = (Keypair::random(), Keypair::random());
    let author_id = test.create_user(&author_kp, &profile("Author")).await?;
    let tagger_id = test.create_user(&tagger_kp, &profile("Tagger")).await?;
    let (post_id, post_path) = test.create_post(&author_kp, &post("tagged", None)).await?;
    let tag = PubkyAppTag {
        uri: post_uri_builder(author_id.clone(), post_id.clone()),
        label: "rewritten".to_string(),
        created_at: Utc::now().timestamp_millis(),
    };
    let tag_path = tag.hs_path();
    test.put(&tagger_kp, &tag_path, tag.clone()).await?;
    let told_before = told(&author_id).await?;

    test.ensure_event_processing = false;
    test.del(&tagger_kp, &tag_path).await?;
    test.put(&tagger_kp, &tag_path, tag).await?;
    test.ensure_event_processing = true;
    test.ensure_event_processing_complete().await?;

    let taggers = find_post_tag(&author_id, &post_id, "rewritten")
        .await?
        .map(|tag| tag.taggers);
    assert_eq!(taggers, Some(vec![tagger_id]));
    assert_eq!(told(&author_id).await?, told_before);

    test.del(&tagger_kp, &tag_path).await?;
    test.cleanup_post(&author_kp, &post_path).await?;
    test.cleanup_user(&author_kp).await?;
    test.cleanup_user(&tagger_kp).await?;
    Ok(())
}

/// The author deletes a post someone replied to and writes it again at the same id, and the
/// watcher reads both events after the second. The post is left as it is, its time included,
/// and the replier hears of no deletion and of no edit.
#[tokio_shared_rt::test(shared)]
async fn test_a_post_del_read_once_the_post_is_back_tells_its_replier_nothing() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;
    let (author_kp, replier_kp) = (Keypair::random(), Keypair::random());
    let author_id = test.create_user(&author_kp, &profile("PostAuthor")).await?;
    let replier_id = test.create_user(&replier_kp, &profile("Replier")).await?;
    let parent = post("replied to", None);
    let (post_id, post_path) = test.create_post(&author_kp, &parent).await?;
    let parent_uri = post_uri_builder(author_id.clone(), post_id.clone());
    let (_, reply_path) = test
        .create_post(&replier_kp, &post("reply", Some(parent_uri)))
        .await?;
    let details_before = PostDetails::get_by_id(&author_id, &post_id).await?;
    let told_before = told(&replier_id).await?;

    test.ensure_event_processing = false;
    test.del(&author_kp, &post_path).await?;
    test.put(&author_kp, &post_path, parent).await?;
    test.ensure_event_processing = true;
    test.ensure_event_processing_complete().await?;

    let details = PostDetails::get_by_id(&author_id, &post_id).await?;
    assert_eq!(json!(details), json!(details_before));
    assert_eq!(told(&replier_id).await?, told_before);

    test.cleanup_post(&replier_kp, &reply_path).await?;
    test.cleanup_post(&author_kp, &post_path).await?;
    test.cleanup_user(&author_kp).await?;
    test.cleanup_user(&replier_kp).await?;
    Ok(())
}

/// A post at the id of another with a different parent is not an edit of it: an edit may not
/// move a post's parent, so no PUT turns the one into the other. The author deletes a root
/// post and writes a reply at its id, and the watcher reads both events after the second. The
/// DEL finds an object on its path and is not applied, and the PUT of the reply is refused:
/// the root post stays indexed. An accepted limit of asking only whether the path is held.
#[tokio_shared_rt::test(shared)]
async fn test_a_post_del_read_once_another_post_is_at_its_id_keeps_the_first() -> Result<()> {
    let mut test = WatcherTest::setup(None).await?;
    let (author_kp, parent_kp) = (Keypair::random(), Keypair::random());
    let author_id = test.create_user(&author_kp, &profile("Rewriter")).await?;
    let parent_author_id = test
        .create_user(&parent_kp, &profile("ParentAuthor"))
        .await?;
    let (parent_id, parent_path) = test.create_post(&parent_kp, &post("parent", None)).await?;
    let (post_id, post_path) = test.create_post(&author_kp, &post("a root", None)).await?;
    assert!(!PostDetails::is_reply_in_graph(&author_id, &post_id).await?);

    let parent_uri = post_uri_builder(parent_author_id, parent_id);
    test.ensure_event_processing = false;
    test.del(&author_kp, &post_path).await?;
    test.put(&author_kp, &post_path, post("a reply", Some(parent_uri)))
        .await?;
    test.ensure_event_processing = true;
    test.ensure_event_processing_complete().await?;

    let content = PostDetails::get_by_id(&author_id, &post_id)
        .await?
        .map(|details| details.content);
    assert_eq!(content.as_deref(), Some("a root"));
    assert!(!PostDetails::is_reply_in_graph(&author_id, &post_id).await?);

    test.cleanup_post(&author_kp, &post_path).await?;
    test.cleanup_post(&parent_kp, &parent_path).await?;
    test.cleanup_user(&author_kp).await?;
    test.cleanup_user(&parent_kp).await?;
    Ok(())
}
