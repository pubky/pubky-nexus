//! The error of every Pubky SDK call Nexus and the Nook make, classified by what a caller does about it.

use pubky::errors::{AuthError, BuildError, PkarrError, RequestError};
use pubky::{CredentialRefreshError, StatusCode};
use thiserror::Error;

pub type PubkyClientResult<T> = std::result::Result<T, PubkyClientError>;

#[derive(Debug, Error)]
pub enum PubkyClientError {
    #[error("PubkyClient not initialized")]
    NotInitialized,

    #[error("404: {message}")]
    NotFound404 { message: String },

    #[error("429: {message}")]
    TooManyRequests429 { message: String },

    #[error("Server error (5xx): {message}")]
    ServerError5xx { message: String },

    /// A 4xx other than 404, 408 and 429: the server refused this request, so a retry
    /// gets the same answer.
    #[error("Request rejected ({status}): {message}")]
    RequestRejected { status: u16, message: String },

    #[error("Request failed: {message}")]
    RequestFailed { message: String },

    #[error("Pkarr failed: {0}")]
    PkarrFailed(#[from] PkarrError),

    #[error("Authentication failed: {0}")]
    AuthenticationFailed(#[from] AuthError),

    /// The SDK failed to refresh a grant credential. Only a signed-in client has one,
    /// and Nexus signs in only in tests, so a retry would not help.
    #[error("Credential refresh failed: {0}")]
    CredentialRefreshFailed(#[from] CredentialRefreshError),

    #[error("Build failed: {0}")]
    BuildFailed(#[from] BuildError),

    #[error("Parse failed: {0}")]
    ParseFailed(#[from] url::ParseError),
}

impl From<pubky::Error> for PubkyClientError {
    fn from(err: pubky::Error) -> Self {
        match err {
            pubky::Error::Request(RequestError::Server {
                status, message, ..
            }) => match status {
                StatusCode::NOT_FOUND => Self::NotFound404 { message },
                StatusCode::TOO_MANY_REQUESTS => Self::TooManyRequests429 { message },
                s if s.is_server_error() => Self::ServerError5xx { message },
                s if s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT => {
                    Self::RequestRejected {
                        status: s.as_u16(),
                        message,
                    }
                }
                _ => Self::RequestFailed { message },
            },
            pubky::Error::Request(RequestError::Transport(e)) => Self::RequestFailed {
                message: e.to_string(),
            },
            pubky::Error::Request(
                RequestError::Validation { message } | RequestError::DecodeJson { message },
            ) => Self::RequestFailed { message },
            // A body over one of the SDK's own size caps (nook-hs only), handled as a decode failure is.
            pubky::Error::Request(e @ RequestError::Oversized { .. }) => Self::RequestFailed {
                message: e.to_string(),
            },

            pubky::Error::Pkarr(e) => e.into(),
            pubky::Error::Authentication(e) => e.into(),
            pubky::Error::CredentialRefresh(e) => e.into(),
            pubky::Error::Build(e) => e.into(),
            pubky::Error::Parse(e) => e.into(),
        }
    }
}
