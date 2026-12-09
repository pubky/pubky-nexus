//! The Nook's one HTTP endpoint: `POST /enroll` answers `{"url": "<pubkyauth link>"}` for the app to show.
//!
//! Any origin may ask, since pubky-app runs in the browser on its own origin. A link only asks the user for a grant to
//! the Nook: whoever shows it never gets the credential. Each caller is counted by the address it connects from, so
//! behind a reverse proxy every caller counts as the proxy.

use std::sync::Arc;

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower_http::cors::{Any, CorsLayer};
use tracing::warn;

use super::{EnrollError, Enroller};

/// The routes, over `enroller`.
pub fn router(enroller: Arc<Enroller>) -> Router {
    Router::new()
        .route("/enroll", post(enroll))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::POST])
                .allow_headers(Any),
        )
        .with_state(enroller)
}

/// Serves the routes on `listener` until `shutdown` turns true.
pub async fn serve(
    listener: TcpListener,
    enroller: Arc<Enroller>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        router(enroller).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = shutdown.wait_for(|stop| *stop).await;
    })
    .await
}

async fn enroll(
    State(enroller): State<Arc<Enroller>>,
    ConnectInfo(caller): ConnectInfo<SocketAddr>,
) -> Response {
    match enroller.start(caller.ip()) {
        Ok(url) => Json(json!({ "url": url })).into_response(),
        Err(EnrollError::Busy) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many enrollments are waiting for approval",
        )
            .into_response(),
        Err(EnrollError::Flow(error)) => {
            warn!(%error, "Starting an enrollment failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the enrollment could not start",
            )
                .into_response()
        }
    }
}
