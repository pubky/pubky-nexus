use crate::models::{PubkyId, RequestPubkyId};
use crate::routes::v0::endpoints::RELATIONSHIP_ROUTE;
use crate::routes::Path;
use crate::{Error, Result};
use axum::Json;
use nexus_common::models::user::Relationship;
use serde::Deserialize;
use tracing::debug;
use utoipa::OpenApi;

#[derive(Deserialize)]
pub struct RelationshipPath {
    pub user_id: RequestPubkyId,
    pub viewer_id: RequestPubkyId,
}

#[utoipa::path(
    get,
    path = RELATIONSHIP_ROUTE,
    description = "User <> Viewer Relationship",
    tag = "User",
    params(
        ("user_id" = PubkyId, Path, description = "User Pubky ID"),
        ("viewer_id" = PubkyId, Path, description = "Viewer Pubky ID")
    ),
    responses(
        (status = 200, description = "User relationship", body = Relationship),
        (status = 400, description = "Invalid parameters"),
        (status = 404, description = "User not found"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn user_relationship_handler(
    Path(RelationshipPath { user_id, viewer_id }): Path<RelationshipPath>,
) -> Result<Json<Relationship>> {
    debug!("GET {RELATIONSHIP_ROUTE}");

    match Relationship::get_by_id(user_id.expose(), Some(viewer_id.expose())).await? {
        Some(relationship) => Ok(Json(relationship)),
        None => Err(Error::user_not_found(user_id)),
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(user_relationship_handler),
    components(schemas(Relationship, PubkyId))
)]
pub struct RelationshipApiDoc;
