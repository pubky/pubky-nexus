use crate::models::{BoundedLimit, BoundedPagination, BoundedSkip, PubkyId, RequestPubkyId};
use crate::routes::v0::endpoints::{TAGS_HOT_ROUTE, TAG_TAGGERS_ROUTE};
use crate::routes::v0::version::{versioned_handlers, ApiVersion};
use crate::routes::Path;
use crate::routes::Query;
use crate::{Error, Result};
use axum::Json;
use nexus_common::models::tag::global::Taggers;
use nexus_common::models::tag::stream::{HotTag, HotTags};
use nexus_common::models::tag::TaggedType;
use nexus_common::models::tag::Taggers as TaggersType;
use nexus_common::types::routes::HotTagsInputDTO;
use nexus_common::types::{StreamReach, Timeframe};
use serde::Deserialize;
use tracing::debug;
use utoipa::OpenApi;

#[derive(Deserialize, Debug)]
pub struct HotTagsQuery {
    user_id: Option<RequestPubkyId>,
    reach: Option<StreamReach>,
    taggers_limit: Option<BoundedLimit<20, 20>>,
    timeframe: Option<Timeframe>,
    #[serde(flatten)]
    pagination: BoundedPagination<10_000, 40, 40>,
}

#[derive(Deserialize, Debug)]
pub struct TagTaggersQuery {
    #[serde(flatten)]
    pagination: BoundedPagination<10_000, 20, 20>,
    user_id: Option<RequestPubkyId>,
    reach: Option<StreamReach>,
    timeframe: Option<Timeframe>,
}

/// The one body behind `tag_taggers_handler_v0` and `tag_taggers_handler_v1`: the global
/// taggers of the label as the version folds it.
pub async fn tag_taggers<V: ApiVersion>(
    Path(label): Path<V::TagLabel>,
    Query(query): Query<TagTaggersQuery>,
) -> Result<Json<TaggersType>> {
    debug!("GET {TAG_TAGGERS_ROUTE} label:{label}, query: {query:?}");

    // Check if user_id and reach are provided together
    if query.user_id.is_some() ^ query.reach.is_some() {
        return Err(Error::invalid_input(
            "user_id and reach should be both provided together",
        ));
    }

    let skip = query.pagination.skip_value();
    let limit = query.pagination.limit_value();
    let timeframe = query.timeframe.unwrap_or(Timeframe::AllTime);

    match Taggers::get_global_taggers(
        label.to_string(),
        query.user_id.map(|id| id.expose().to_string()),
        query.reach,
        skip,
        limit,
        timeframe,
    )
    .await?
    {
        Some(post) => Ok(Json(post)),
        None => Ok(Json(vec![])),
    }
}

versioned_handlers! {
    tag_taggers_handler_v0 / tag_taggers_handler_v1 => tag_taggers(path: Path<shapes::TagLabel>, query: Query<TagTaggersQuery>) -> TaggersType;
    #[utoipa::path(
        get,
        path = TAG_TAGGERS_ROUTE,
        operation_id = "tag_taggers_handler",
        description = "Global tag Taggers",
        tag = "Tags",
        params(
            ("label" = shapes::TagLabel, Path, description = "Tag name"),
            ("reach" = Option<String>, Query, example = "wot_2", description = "Reach type: `followers` | `following` | `friends` | `wot` | `wot_1`..`wot_3`. To apply that, user_id is required. Bare `wot` defaults to depth 2."),
            ("user_id" = Option<PubkyId>, Query, description = "User ID to base reach on"),
            ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N taggers (0–10 000, **default** 0)"),
            ("limit" = Option<BoundedLimit<20, 20>>, Query, description = "Retrieve N tagggers. Defaults to `20`"),
            ("timeframe" = Option<Timeframe>, Query, description = "Retrieve taggers for this specific timeframe (not applied for reach). Defaults to `all_time`"),
        )
    )]
    responses(
        (status = 200, description = "Taggers"),
        (status = 400, description = "Invalid parameters"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
}

#[utoipa::path(
    get,
    path = TAGS_HOT_ROUTE,
    description = "Global Tags by reach",
    tag = "Tags",
    params(
        ("user_id" = Option<PubkyId>, Query, description = "User Pubky ID"),
        ("reach" = Option<String>, Query, example = "wot_2", description = "Reach type: `followers` | `following` | `friends` | `wot` | `wot_1`..`wot_3`. To apply that, user_id is required. Bare `wot` defaults to depth 2."),
        ("taggers_limit" = Option<BoundedLimit<20, 20>>, Query, description = "Retrieve N user_id for each tag. Defaults to `20`"),
        ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N tags (0–10 000, **default** 0)"),
        ("limit" = Option<BoundedLimit<40, 40>>, Query, description = "Retrieve N tag. Defaults to `40`"),
        ("timeframe" = Option<Timeframe>, Query, description = "Retrieve hot tags for this specific timeframe. Defaults to `all_time`"),
    ),
    responses(
        (status = 400, description = "Invalid parameters"),
        (status = 200, description = "Retrieve tags by reach cluster", body = Vec<HotTag>),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn hot_tags_handler(Query(query): Query<HotTagsQuery>) -> Result<Json<HotTags>> {
    debug!("GET {TAGS_HOT_ROUTE}, query: {:?}", query);

    // Check if user_id and reach are provided together
    if query.user_id.is_some() ^ query.reach.is_some() {
        return Err(Error::invalid_input(
            "user_id and reach should be both provided together",
        ));
    }

    let skip = query.pagination.skip_value();
    let limit = query.pagination.limit_value();
    let taggers_limit = query.taggers_limit.unwrap_or_default().value();
    let timeframe = query.timeframe.unwrap_or(Timeframe::AllTime);

    let input = HotTagsInputDTO {
        timeframe,
        skip,
        limit,
        taggers_limit,
        tagged_type: Some(TaggedType::Post),
    };

    match HotTags::get_hot_tags(
        query.user_id.map(|id| id.expose().to_string()),
        query.reach,
        &input,
    )
    .await?
    {
        Some(hot_tags) => Ok(Json(hot_tags)),
        None => Ok(Json(HotTags::default())),
    }
}

/// The hot tags and the schemas both routes share; the global taggers route, whose label is
/// the version's, comes with the version's document.
#[derive(OpenApi)]
#[openapi(
    paths(hot_tags_handler),
    components(schemas(HotTags, HotTag, Taggers, StreamReach, Timeframe, PubkyId))
)]
pub struct TagGlobalApiDoc;
