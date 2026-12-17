use crate::models::{PubkyId, RequestPubkyId};
use crate::routes::v0::endpoints::USER_DETAILS_ROUTE;
use crate::routes::Path;
use crate::{Error, Result};
use axum::Json;
use nexus_common::models::user::UserDetails;
use nexus_common::models::user::UserLink;
use tracing::debug;
use utoipa::OpenApi;

#[utoipa::path(
    get,
    path = USER_DETAILS_ROUTE,
    description = "User details",
    tag = "User",
    params(
        ("user_id" = PubkyId, Path, description = "User Pubky ID")
    ),
    responses(
        (status = 200, description = "User details", body = UserDetails),
        (status = 400, description = "Invalid parameters"),
        (status = 404, description = "User not found"),
        (status = 429, description = "Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn user_details_handler(
    Path(user_id): Path<RequestPubkyId>,
) -> Result<Json<UserDetails>> {
    debug!("GET {USER_DETAILS_ROUTE}");

    match UserDetails::get_by_id(user_id.expose()).await? {
        Some(details) => Ok(Json(details)),
        None => Err(Error::user_not_found(user_id)),
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(user_details_handler),
    components(schemas(UserDetails, UserLink, PubkyId))
)]
pub struct UserDetailsApiDoc;
