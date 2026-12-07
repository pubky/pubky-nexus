use super::utils::test_reach_filter_with_posts;
use crate::stream::post::TAG_LABEL_2;
use crate::stream::post::{AMSTERDAM, BOGOTA, ROOT_PATH};
use crate::utils::get_request;
use anyhow::Result;

// ›››››› THE BELLOW REQUESTS HITS THE GRAPH ‹‹‹‹‹‹‹

// ##### REACH: FOLLOWING ####

const START_SCORE: &str = "5";

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag() -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        None,
        None,
        None,
        None,
        &[
            "00000039YD99Y",
            "00000039YD9DP",
            "00000039YD9BM",
            "00000039YD9B2",
            "00000039YD9CE",
            "00000039YD9C0",
        ],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag_and_start() -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        Some(START_SCORE),
        None,
        None,
        None,
        &[
            "00000039YD9BM",
            "00000039YD9B2",
            "00000039YD9CE",
            "00000039YD9C0",
        ],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag_start_and_skip() -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        Some(START_SCORE),
        None,
        Some(2),
        None,
        &["00000039YD9CE", "00000039YD9C0"],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag_start_skip_and_limit(
) -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        Some(START_SCORE),
        None,
        Some(1),
        Some(1),
        // Under the start cursor Amsterdam's own 00000039YD9B2 ranks second, so
        // skip=1 returns it.
        &["00000039YD9B2"],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag_and_end() -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        None,
        Some("3"),
        None,
        None,
        &[
            "00000039YD99Y",
            "00000039YD9DP",
            "00000039YD9BM",
            "00000039YD9B2",
        ],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_following_with_tag_start_and_end() -> Result<()> {
    test_reach_filter_with_posts(
        AMSTERDAM,
        Some("total_engagement"),
        "following",
        Some(TAG_LABEL_2),
        Some("4"),
        Some("3"),
        None,
        None,
        &["00000039YD9BM", "00000039YD9B2"],
    )
    .await
}

// ##### REACH: FOLLOWERS ####

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag() -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        None,
        None,
        None,
        None,
        &[
            "00000039YD99Y",
            "00000039YD9BM",
            "00000039YD9B2",
            "00000039YD9DA",
            "00000039YD9CY",
            "00000039YD9CE",
            "00000039YD9C0",
        ],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag_and_start() -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        Some("5"),
        None,
        None,
        None,
        &[
            "00000039YD9BM",
            "00000039YD9B2",
            "00000039YD9DA",
            "00000039YD9CY",
            "00000039YD9CE",
            "00000039YD9C0",
        ],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag_start_and_skip() -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        Some("3"),
        None,
        Some(1),
        None,
        &["00000039YD9CY", "00000039YD9CE", "00000039YD9C0"],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag_start_skip_and_limit(
) -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        Some("3"),
        None,
        Some(1),
        Some(1),
        // Under the start cursor 00000039YD9DA, 00000039YD9CY, 00000039YD9CE and
        // 00000039YD9C0 all tie at engagement 2; the `p.id` tiebreaker (descending)
        // orders them that way, and skip=1 drops 00000039YD9DA.
        &["00000039YD9CY"],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag_and_end() -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        None,
        Some("3"),
        None,
        None,
        &["00000039YD99Y", "00000039YD9BM", "00000039YD9B2"],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_followers_with_tag_start_and_end() -> Result<()> {
    test_reach_filter_with_posts(
        BOGOTA,
        Some("total_engagement"),
        "followers",
        Some(TAG_LABEL_2),
        Some("5"),
        Some("4"),
        None,
        None,
        &["00000039YD9BM", "00000039YD9B2"],
    )
    .await
}

// ##### REACH: FRIENDS ####
// User from posts.cypher mock
const EIXAMPLE: &str = "8attbeo9ftu5nztqkcfw3gydksehr7jbspgfi64u4h8eo5e7dbiy";

// Post order by timeline
pub const POST_EA_FR: &str = "00000039YD9DA";
pub const POST_EB_FR: &str = "00000039YD9CY";

#[tokio_shared_rt::test(shared)]
async fn test_stream_posts_by_engagement_reach_friends_with_tag() -> Result<()> {
    test_reach_filter_with_posts(
        EIXAMPLE,
        Some("total_engagement"),
        "friends",
        Some(TAG_LABEL_2),
        None,
        None,
        None,
        None,
        &[POST_EA_FR, POST_EB_FR],
    )
    .await
}

#[tokio_shared_rt::test(shared)]
async fn test_stream_not_found_posts_by_engagement_reach_friends_with_tag() -> Result<()> {
    let path = format!("{ROOT_PATH}?sorting=total_engagement&tags=opensource&source=friends&observer_id={EIXAMPLE}&skip=2");
    let body = get_request(&path).await?;

    assert!(body.is_array());
    assert!(body.as_array().unwrap().is_empty());

    Ok(())
}
