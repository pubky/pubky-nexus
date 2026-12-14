use anyhow::Result;
use nexus_common::{
    db::{
        exec_single_row, fetch_key_from_graph, fetch_row_from_graph, graph::Query, queries,
        RedisOps,
    },
    models::user::{
        UserCounts, UserDetails, UserStream, USER_INFLUENCERS_KEY_PARTS,
        USER_MOSTFOLLOWED_KEY_PARTS,
    },
};

pub async fn check_member_most_followed(user_id: &str) -> Result<Option<isize>> {
    let most_followed_score =
        UserStream::check_sorted_set_member(None, &USER_MOSTFOLLOWED_KEY_PARTS, &[user_id])
            .await
            .unwrap();
    Ok(most_followed_score)
}

pub async fn check_member_influencer(user_id: &str) -> Result<Option<isize>> {
    let influencer_score =
        UserStream::check_sorted_set_member(None, &USER_INFLUENCERS_KEY_PARTS, &[user_id])
            .await
            .unwrap();
    Ok(influencer_score)
}

/// The counts the API serves, read from the graph.
pub async fn find_user_counts(user_id: &str) -> UserCounts {
    UserCounts::get_by_id(user_id)
        .await
        .expect("User count not found with that ID")
        .expect("User count not found with that ID")
}

pub async fn find_user_details(user_id: &str) -> Result<UserDetails> {
    let query = queries::get::get_users_details_by_ids(&[user_id]);

    // We always expect a row, even if no UserDetails are found
    // The row contains: id (user_id), record (optional UserDetails)
    let row = fetch_row_from_graph(query).await.unwrap().unwrap();

    if let Ok(result) = row.get::<UserDetails>("record") {
        return Ok(result);
    }
    anyhow::bail!("User node not found in Nexus graph");
}

/// The user's details as the API reads them, through `UserDetails::get_by_id`.
pub async fn find_api_user_details(user_id: &str) -> Result<UserDetails> {
    let user = UserDetails::get_by_id(user_id)
        .await?
        .expect("the user has a node");
    Ok(user)
}

/// The `uri` property stored on the `User` node, `None` when it is unset.
pub async fn find_user_uri(user_id: &str) -> Option<String> {
    let query = Query::new(
        "find_user_uri",
        "MATCH (u:User {id: $user_id}) RETURN u.uri AS uri",
    )
    .param("user_id", user_id);
    fetch_key_from_graph::<Option<String>>(query, "uri")
        .await
        .unwrap()
        .flatten()
}

/// Overwrite (or remove, with `None`) the `uri` property of a `User` node.
pub async fn set_user_uri(user_id: &str, uri: Option<&str>) -> Result<()> {
    let query = Query::new(
        "set_user_uri",
        "MATCH (u:User {id: $user_id}) SET u.uri = $uri",
    )
    .param("user_id", user_id)
    .param("uri", uri.map(str::to_string));
    exec_single_row(query).await?;
    Ok(())
}

/// The `epoch` property stored on the `User` node, `None` when it is unset.
pub async fn find_user_epoch(user_id: &str) -> Option<String> {
    let query = Query::new(
        "find_user_epoch",
        "MATCH (u:User {id: $user_id}) RETURN u.epoch AS epoch",
    )
    .param("user_id", user_id);
    fetch_key_from_graph::<Option<String>>(query, "epoch")
        .await
        .unwrap()
        .flatten()
}

/// Overwrite the `epoch` property of a `User` node, standing in for the flip.
pub async fn set_user_epoch(user_id: &str, epoch: &str) -> Result<()> {
    let query = Query::new(
        "set_user_epoch",
        "MATCH (u:User {id: $user_id}) SET u.epoch = $epoch",
    )
    .param("user_id", user_id)
    .param("epoch", epoch);
    exec_single_row(query).await?;
    Ok(())
}

/// The `social/v1` profile address of `user_id`: the one a flipped user's profile is indexed
/// under.
pub fn v1_profile_uri(user_id: &str) -> String {
    format!("pubky://{user_id}/pub/social/v1/profile.json")
}

/// Asserts `user_id` has flipped: `v1` in the graph, with the `social/v1` profile indexed.
pub async fn assert_flipped(user_id: &str) {
    assert_eq!(
        find_user_epoch(user_id).await.as_deref(),
        Some("v1"),
        "{user_id} must be at v1"
    );
    assert_eq!(
        find_user_uri(user_id).await,
        Some(v1_profile_uri(user_id)),
        "{user_id}'s indexed profile must be the social/v1 one"
    );
}

/// Removes `user_id`'s `HOSTED_BY` mapping, leaving a user Nexus knows but reads nowhere: the
/// only kind that can have no relationship at all, since reading a user takes a mapping.
pub async fn unbind_user(user_id: &str) -> Result<()> {
    let query = Query::new(
        "unbind_user",
        "MATCH (:User {id: $user_id})-[r:HOSTED_BY]->(:Homeserver) DELETE r",
    )
    .param("user_id", user_id);
    exec_single_row(query).await?;
    Ok(())
}
