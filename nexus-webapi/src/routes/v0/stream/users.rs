use crate::models::{
    BoundedLimit, BoundedPagination, BoundedSkip, PostId, PubkyId, RequestPubkyId, TagLabels,
    UserIds, UsernamePrefix,
};
use crate::routes::v0::endpoints::{
    STREAM_USERS_BY_IDS_ROUTE, STREAM_USERS_DETAILS_BY_IDS_ROUTE, STREAM_USERS_ROUTE,
    STREAM_USERS_USERNAME_SEARCH_ROUTE, STREAM_USER_IDS_ROUTE,
};
use crate::routes::v0::version::{versioned_handlers, ApiVersion};
use crate::routes::Json as RequestJson;
use crate::routes::Query;
use crate::{Error, Result};
use axum::Json;
use nexus_common::config::watcher::MODERATED_TAGS;
use nexus_common::models::user::{
    UserDetails, UserIdStream, UserStream, UserStreamInput, UserStreamSource,
    GLOBAL_INFLUENCERS_CACHE_SIZE, STARTER_PACK_MAX_SKIP,
};
use nexus_common::types::{StreamReach, Timeframe};
use serde::Deserialize;
use tracing::debug;
use utoipa::{OpenApi, ToSchema};

/// The query of `GET /stream/users` and `GET /stream/users/ids`, with the labels of `tags`
/// folded by version `V`'s rule. Every other parameter is the same on both.
#[derive(Deserialize)]
#[serde(bound(deserialize = ""))]
pub struct UserStreamQuery<V: ApiVersion> {
    user_id: Option<RequestPubkyId>,
    viewer_id: Option<RequestPubkyId>,
    #[serde(flatten)]
    pagination: BoundedPagination<10_000, 5, 20>,
    source: Option<UserStreamSource>,
    reach: Option<StreamReach>,
    author_id: Option<RequestPubkyId>,
    post_id: Option<PostId>,
    depth: Option<u8>,
    timeframe: Option<Timeframe>,
    preview: Option<bool>,
    tags: Option<V::Tags>,
}

/// The one body behind `stream_users_handler_v0` and `stream_users_handler_v1`: the page in
/// the version's shape, the interest labels folded as the version folds them.
pub async fn stream_users<V: ApiVersion>(
    Query(query): Query<UserStreamQuery<V>>,
) -> Result<Json<V::UserStream>> {
    debug!(
        "GET {STREAM_USERS_ROUTE} viewer_id: {:?} source: {:?}",
        query.viewer_id, query.source
    );

    let (input, viewer_id, depth) = build_user_stream_input(query)?;

    let stream = UserStream::get_by_id(input, viewer_id, depth)
        .await?
        .unwrap_or_default();
    Ok(Json(V::UserStream::from(stream)))
}

versioned_handlers! {
    stream_users_handler_v0 / stream_users_handler_v1 => stream_users(query: Query<shapes::UserStreamQuery>) -> shapes::UserStream;
    #[utoipa::path(
        get,
        path = STREAM_USERS_ROUTE,
        operation_id = "stream_users_handler",
        tag = "Stream",
        params(
            ("source" = Option<UserStreamSource>, Query, description = "Source of users for streams (followers, following, friends, most_followed, influencers, recommended, post_replies, starter_pack)"),
            ("user_id" = Option<PubkyId>, Query, description = "User ID to use for streams with source 'following', 'followers', 'friends', 'influencers' and 'recommended'. Optional for 'starter_pack', where it is the subject whose self and follows are excluded; 'viewer_id' stands in as that subject only when 'user_id' is absent."),
            ("viewer_id" = Option<PubkyId>, Query, description = "Viewer Pubky ID"),
            ("author_id" = Option<PubkyId>, Query, description = "Author ID when source is 'post_replies'"),
            ("post_id" = Option<PostId>, Query, description = "Post ID when source is 'post_replies'"),
            ("reach" = Option<String>, Query, example = "wot_2", description = "The target reach of the 'influencers' source: `followers` | `following` | `friends` | `wot` | `wot_1`..`wot_3`. Bare `wot` defaults to depth 2."),
            ("timeframe" = Option<Timeframe>, Query, description = "Timeframe for sources supporting a range"),
            ("preview" = Option<bool>, Query, description = "Provide a random selection of size 3 for sources supporting preview. Passing preview ignores skip and limit parameters."),
            ("depth" = Option<u8>, Query, description = "User trusted network depth, user following users distance. Numbers bigger than 3 will be ignored"),
            ("tags" = Option<shapes::Tags>, Query, example = "bitcoin,travel,music", description = "Comma-separated interest labels (1-5) for source 'starter_pack'. Rejected with 400 for every other source, and for moderation labels."),
            ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N users (max 10000; 100 for source 'starter_pack', and for global 'influencers' with a timeframe other than 'all_time')"),
            ("limit" = Option<BoundedLimit<5, 20>>, Query, description = "Retrieve N users (1–20, default 5)")
        ),
        description = r#"Stream Users: Retrieve a stream of users.

The `source` parameter determines the type of stream. Depending on the `source`, certain parameters are required:
- *following*, *followers*, *friends*, *recommended*: Requires **user_id**.
- *influencers*: When **user_id** is provided with a **timeframe** (not 'all_time'), **reach** determines the network scope for finding influencers.The **reach** parameter can be: 'followers', 'following', 'friends', 'wot' (defaults to depth 2), or 'wot_1', 'wot_2', 'wot_3'. Defaults to 'wot_2' if not specified. If **user_id** is not provided, returns global influencers.
- *post_replies*: Requires **author_id** and **post_id** to filter replies to a specific post.
- *most_followed*: Does not require **user_id**.
- *starter_pack*: Requires **tags** (1-5 comma-separated interest labels) and nothing else, so it works for a brand new account with no follows. Returns one deduplicated list ranked by the summed TrustRank of the people who tagged each candidate, either on their profile or on a post they wrote. Labels are ranked separately and interleaved in the order given, so a popular interest does not crowd out a niche one. Passing **user_id** additionally drops that user and everyone they already follow, and **viewer_id** does the same when **user_id** is absent. When both are given, **user_id** is the one excluded and **viewer_id** only shapes the relationship flags, as on every other source. An id that is not indexed yet excludes nothing. **timeframe** gates on the candidate having posted within it; the default 'all_time' only requires that they have ever posted. Moderation labels are rejected, as is a **skip** above 100, which is past the point the ranking can be paged accurately.

Ensure that you provide the necessary parameters based on the selected `source`. If the required parameter is not provided, an error will be returned."#
    )]
    responses(
        (status = 200, description = "Users stream"),
        (status = 400, description = "Invalid parameters"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
}

/// The one body behind `stream_user_ids_handler_v0` and `stream_user_ids_handler_v1`: the ids
/// of the page, the interest labels folded as the version folds them.
pub async fn stream_user_ids<V: ApiVersion>(
    Query(query): Query<UserStreamQuery<V>>,
) -> Result<Json<UserIdStream>> {
    debug!(
        "GET {STREAM_USER_IDS_ROUTE} viewer_id: {:?} source: {:?}",
        query.viewer_id, query.source
    );

    let (input, _, _) = build_user_stream_input(query)?;

    match UserStream::get_user_list_from_source(input).await? {
        Some(user_ids) => Ok(Json(UserIdStream::new(user_ids))),
        None => Ok(Json(UserIdStream::default())),
    }
}

versioned_handlers! {
    stream_user_ids_handler_v0 / stream_user_ids_handler_v1 => stream_user_ids(query: Query<shapes::UserStreamQuery>) -> UserIdStream;
    #[utoipa::path(
        get,
        path = STREAM_USER_IDS_ROUTE,
        operation_id = "stream_user_ids_handler",
        tag = "Stream",
        params(
            ("source" = Option<UserStreamSource>, Query, description = "Source of users for streams (followers, following, friends, most_followed, influencers, recommended, post_replies, starter_pack)"),
            ("user_id" = Option<PubkyId>, Query, description = "User ID to use for streams with source 'following', 'followers', 'friends', 'influencers' and 'recommended'. Optional for 'starter_pack', where it is the subject whose self and follows are excluded; 'viewer_id' stands in as that subject only when 'user_id' is absent."),
            ("viewer_id" = Option<PubkyId>, Query, description = "Viewer Pubky ID"),
            ("author_id" = Option<PubkyId>, Query, description = "Author ID when source is 'post_replies'"),
            ("post_id" = Option<PostId>, Query, description = "Post ID when source is 'post_replies'"),
            ("reach" = Option<String>, Query, example = "wot_2", description = "The target reach of the 'influencers' source: `followers` | `following` | `friends` | `wot` | `wot_1`..`wot_3`. Bare `wot` defaults to depth 2."),
            ("timeframe" = Option<Timeframe>, Query, description = "Timeframe for sources supporting a range"),
            ("preview" = Option<bool>, Query, description = "Provide a random selection of size 3 for sources supporting preview. Passing preview ignores skip and limit parameters."),
            ("depth" = Option<u8>, Query, description = "User trusted network depth, user following users distance. Numbers bigger than 3 will be ignored"),
            ("tags" = Option<shapes::Tags>, Query, example = "bitcoin,travel,music", description = "Comma-separated interest labels (1-5) for source 'starter_pack'. Rejected with 400 for every other source, and for moderation labels."),
            ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N users (max 10000; 100 for source 'starter_pack', and for global 'influencers' with a timeframe other than 'all_time')"),
            ("limit" = Option<BoundedLimit<5, 20>>, Query, description = "Retrieve N users (1–20, default 5)")
        ),
        description = r#"Stream User IDs: Retrieve a stream of user identifiers.

The `source` parameter determines the type of stream. Depending on the `source`, certain parameters are required:
- *following*, *followers*, *friends*, *recommended*: Requires **user_id**.
- *influencers*: When **user_id** is provided with a **timeframe** (not 'all_time'), **reach** determines the network scope for finding influencers.The **reach** parameter can be: 'followers', 'following', 'friends', 'wot' (defaults to depth 2), or 'wot_1', 'wot_2', 'wot_3'. Defaults to 'wot_2' if not specified. If **user_id** is not provided, returns global influencers.
- *post_replies*: Requires **author_id** and **post_id** to filter replies to a specific post.
- *most_followed*: Does not require **user_id**.
- *starter_pack*: Requires **tags** (1-5 comma-separated interest labels) and nothing else, so it works for a brand new account with no follows. Returns one deduplicated list ranked by the summed TrustRank of the people who tagged each candidate, either on their profile or on a post they wrote. Labels are ranked separately and interleaved in the order given, so a popular interest does not crowd out a niche one. Passing **user_id** additionally drops that user and everyone they already follow, and **viewer_id** does the same when **user_id** is absent. When both are given, **user_id** is the one excluded and **viewer_id** only shapes the relationship flags, as on every other source. An id that is not indexed yet excludes nothing. **timeframe** gates on the candidate having posted within it; the default 'all_time' only requires that they have ever posted. Moderation labels are rejected, as is a **skip** above 100, which is past the point the ranking can be paged accurately.

Ensure that you provide the necessary parameters based on the selected `source`. If the required parameter is not provided, an error will be returned."#
    )]
    responses(
        (status = 200, description = "User IDs stream"),
        (status = 400, description = "Invalid parameters"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
}

#[derive(Deserialize)]
pub struct UserStreamSearchQuery {
    username: UsernamePrefix,
    viewer_id: Option<RequestPubkyId>,
    #[serde(flatten)]
    pagination: BoundedPagination<10_000, 20, 20>,
}

/// The one body behind `stream_username_search_handler_v0` and
/// `stream_username_search_handler_v1`: the page in the version's shape.
pub async fn stream_username_search<V: ApiVersion>(
    Query(query): Query<UserStreamSearchQuery>,
) -> Result<Json<V::UserStream>> {
    let skip = query.pagination.skip_value();
    let limit = query.pagination.limit_value();

    debug!(
        "GET {STREAM_USERS_USERNAME_SEARCH_ROUTE}?username={}",
        query.username
    );

    let stream = UserStream::get_from_username_search(
        &query.username,
        query.viewer_id.as_ref().map(RequestPubkyId::expose),
        Some(skip),
        Some(limit),
    )
    .await?
    .unwrap_or_default();
    Ok(Json(V::UserStream::from(stream)))
}

versioned_handlers! {
    stream_username_search_handler_v0 / stream_username_search_handler_v1 => stream_username_search(query: Query<UserStreamSearchQuery>) -> shapes::UserStream;
    #[utoipa::path(
        get,
        path = STREAM_USERS_USERNAME_SEARCH_ROUTE,
        operation_id = "stream_username_search_handler",
        tag = "Stream",
        description = "Stream of user from username search result",
        params(
            ("username" = UsernamePrefix, Query, description = "Username to search for"),
            ("viewer_id" = Option<PubkyId>, Query, description = "Viewer Pubky ID"),
            ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N users (max 10000)"),
            ("limit" = Option<BoundedLimit<20, 20>>, Query, description = "Retrieve N users (1–20, default 20)")
        )
    )]
    responses(
        (status = 200, description = "Username search stream"),
        (status = 400, description = "Bad Request"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
}

// This is a POST request because we're passing a potentially large list of user IDs in the request body,
// which could exceed the URL length limits imposed by some servers and browsers if passed as query parameters.
// Although we're retrieving data, using POST for this type of batch query is a common practice when dealing
// with large request payloads.
#[derive(ToSchema, Deserialize)]
pub struct UserStreamByIdsRequest {
    pub user_ids: UserIds,
    pub viewer_id: Option<RequestPubkyId>,
    depth: Option<u8>,
}

/// The one body behind `stream_users_by_ids_handler_v0` and `stream_users_by_ids_handler_v1`:
/// the listed users in the version's shape.
pub async fn stream_users_by_ids<V: ApiVersion>(
    RequestJson(request): RequestJson<UserStreamByIdsRequest>,
) -> Result<Json<V::UserStream>> {
    debug!(
        "POST {} user_ids: {:?}",
        STREAM_USERS_BY_IDS_ROUTE, request.user_ids
    );

    let user_ids = request.user_ids.to_string_vec();

    let stream = UserStream::from_listed_user_ids(
        &user_ids,
        request.viewer_id.as_ref().map(RequestPubkyId::expose),
        request.depth,
    )
    .await?
    .unwrap_or_default();
    Ok(Json(V::UserStream::from(stream)))
}

versioned_handlers! {
    stream_users_by_ids_handler_v0 / stream_users_by_ids_handler_v1 => stream_users_by_ids(request: RequestJson<UserStreamByIdsRequest>) -> shapes::UserStream;
    #[utoipa::path(
        post,
        path = STREAM_USERS_BY_IDS_ROUTE,
        operation_id = "stream_users_by_ids_handler",
        tag = "Stream",
        description = "Stream users by ID. This is a POST request because we're passing a potentially large list of user IDs in the request body.",
        request_body = UserStreamByIdsRequest
    )]
    responses(
        (status = 200, description = "Users stream"),
        (status = 400, description = "Invalid request body"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
}

#[derive(ToSchema, Deserialize)]
pub struct UserDetailsByIdsRequest {
    pub user_ids: UserIds,
}

/// `/v1` only (`V1::own_routes`): `/v0` takes no new routes.
#[utoipa::path(
    post,
    path = STREAM_USERS_DETAILS_BY_IDS_ROUTE,
    tag = "Stream",
    description = "User details by ID, without tags, counts or relationship. Ids with no user in Nexus are left out of the response, so it can be shorter than the request. A user Nexus knows only by key, with no profile yet, comes back named after the key; a deleted user comes back with `deleted: true`.",
    request_body = UserDetailsByIdsRequest,
    responses(
        (status = 200, description = "User details, in request order", body = Vec<UserDetails>),
        (status = 400, description = "Invalid request body"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn stream_users_details_by_ids_handler(
    RequestJson(request): RequestJson<UserDetailsByIdsRequest>,
) -> Result<Json<Vec<UserDetails>>> {
    debug!(
        "POST {} user_ids: {:?}",
        STREAM_USERS_DETAILS_BY_IDS_ROUTE, request.user_ids
    );

    let user_ids = request.user_ids.to_string_vec();
    let details = UserDetails::get_by_ids(&user_ids).await?;

    Ok(Json(details.into_iter().flatten().collect()))
}

fn build_user_stream_input<V: ApiVersion>(
    query: UserStreamQuery<V>,
) -> Result<(UserStreamInput, Option<String>, Option<u8>)> {
    let UserStreamQuery {
        user_id,
        viewer_id,
        pagination,
        source,
        reach,
        author_id,
        post_id,
        depth,
        timeframe,
        preview,
        tags,
    } = query;

    let source = source.unwrap_or(UserStreamSource::Followers);
    let skip = pagination.skip_value();
    let limit = pagination.limit_value();
    let timeframe = timeframe.unwrap_or(Timeframe::AllTime);

    let tags = match (&source, tags) {
        (UserStreamSource::StarterPack, Some(tags)) => {
            // Beyond this the graph query cannot fetch enough candidates to fill the page, and
            // would return a short one rather than an error.
            if skip > STARTER_PACK_MAX_SKIP {
                return Err(Error::invalid_input(format!(
                    "skip must be at most {STARTER_PACK_MAX_SKIP} for source 'starter_pack'"
                )));
            }
            Some(validate_interest_tags(&tags)?)
        }
        (UserStreamSource::StarterPack, None) => {
            return Err(Error::invalid_input(
                "tags query param must be provided for source 'starter_pack'",
            ));
        }
        // Ignoring it would answer a different question than the caller asked.
        (source, Some(_)) => {
            return Err(Error::invalid_input(format!(
                "tags query param is only supported for source 'starter_pack', not '{}'",
                source_name(source)
            )));
        }
        (_, None) => None,
    };

    // Global influencers for a ranged timeframe come from a fixed-size cache, so any page
    // past its end is empty by construction. Preview ignores skip, so it is exempt.
    if source == UserStreamSource::Influencers
        && user_id.is_none()
        && timeframe != Timeframe::AllTime
        && preview != Some(true)
        && skip > GLOBAL_INFLUENCERS_CACHE_SIZE
    {
        return Err(Error::invalid_input(format!(
            "skip must be at most {GLOBAL_INFLUENCERS_CACHE_SIZE} for source 'influencers' without user_id and a timeframe other than 'all_time'"
        )));
    }

    if user_id.is_none() {
        match source {
            UserStreamSource::Followers
            | UserStreamSource::Following
            | UserStreamSource::Friends
            | UserStreamSource::Recommended => {
                return Err(Error::invalid_input(format!(
                    "user_id query param must be provided for source '{}'",
                    source_name(&source)
                )));
            }
            UserStreamSource::Influencers if reach.is_some() => {
                return Err(Error::invalid_input(
                    "user_id query param must be provided for source 'influencers' when reach is specified",
                ));
            }
            UserStreamSource::PostReplies => {
                if author_id.is_none() {
                    return Err(Error::invalid_input(
                        "author_id query param must be provided for source 'post_replies'",
                    ));
                }
                if post_id.is_none() {
                    return Err(Error::invalid_input(
                        "post_id query param must be provided for source 'post_replies'",
                    ));
                }
            }
            _ => (),
        }
    }

    let viewer_id = viewer_id.map(|id| id.expose().to_string());
    let user_id = user_id.map(|id| id.expose().to_string());

    // No subject here, only a caller, so a client sending just viewer_id must still get exclusion.
    let excluded_id = match source {
        UserStreamSource::StarterPack => user_id.clone().or_else(|| viewer_id.clone()),
        _ => user_id,
    };

    let input = UserStreamInput {
        user_id: excluded_id,
        skip: Some(skip),
        limit: Some(limit),
        source: source.clone(),
        reach,
        timeframe: Some(timeframe),
        preview,
        author_id: author_id.map(|id| id.expose().to_string()),
        post_id: post_id.map(|id| id.to_string()),
        tags,
    };

    Ok((input, viewer_id, depth))
}

/// Rejects moderation labels.
///
/// Load-bearing: the watcher only deletes on sight for the configured moderator's tags, so
/// anyone can put `hatespeech` on a profile. Uses the compile-time list, not watcher config.
fn validate_interest_tags(tags: &impl TagLabels) -> Result<Vec<String>> {
    let labels = tags.to_string_vec();

    if let Some(label) = labels.iter().find(|l| MODERATED_TAGS.contains(&l.as_str())) {
        return Err(Error::invalid_input(format!(
            "tag label '{label}' is a moderation label and cannot be used with source 'starter_pack'"
        )));
    }

    Ok(labels)
}

/// Returns the snake_case name of the source for error messages.
fn source_name(source: &UserStreamSource) -> &'static str {
    match source {
        UserStreamSource::Followers => "followers",
        UserStreamSource::Following => "following",
        UserStreamSource::Friends => "friends",
        UserStreamSource::MostFollowed => "most_followed",
        UserStreamSource::Influencers => "influencers",
        UserStreamSource::Recommended => "recommended",
        UserStreamSource::PostReplies => "post_replies",
        UserStreamSource::StarterPack => "starter_pack",
    }
}

/// The schemas the user streams share; the streams of user views and the id stream, whose
/// label list is the version's, come with the version's document.
#[derive(OpenApi)]
#[openapi(components(schemas(
    UserIdStream,
    UserStreamSource,
    UserStreamByIdsRequest,
    UserIds,
    UsernamePrefix,
    StreamReach,
    Timeframe,
    PubkyId,
    PostId,
)))]
pub struct StreamUsersApiDocs;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::v0::version::{V0, V1};

    fn parse<V: ApiVersion>(query: &str) -> UserStreamQuery<V> {
        serde_urlencoded::from_str(query).expect(query)
    }

    /// The interest labels fold by the version's rule: `/v1` trims and lowercases ASCII only,
    /// so a non-ASCII capital stays; `/v0` lowercases every letter. Pinned here because the
    /// two versions document the same `Tags` schema, so the documents would not tell.
    #[test]
    fn starter_pack_tags_fold_by_the_versions_rule() {
        let query = "source=starter_pack&tags=%C3%84rger,%20Dev%20";
        let v1 = parse::<V1>(query);
        assert_eq!(
            v1.tags.as_ref().map(TagLabels::to_string_vec),
            Some(vec!["Ärger".to_string(), "dev".to_string()])
        );
        let v0 = parse::<V0>(query);
        assert_eq!(
            v0.tags.as_ref().map(TagLabels::to_string_vec),
            Some(vec!["ärger".to_string(), "dev".to_string()])
        );
    }
}
