use std::borrow::Cow;
use std::fmt;

use pubky_social_specs::PubkyId;
use serde::Deserialize;
use utoipa::openapi::{RefOr, Schema};
use utoipa::{PartialSchema, ToSchema};

/// The pubky id a client names as itself: a `viewer_id`, an `observer_id`, the user a reach is
/// based on, or the id in the path of a route a client calls about itself.
///
/// Next to the ids a request asks about, it says who looked at what, so it must reach no log
/// line and no span. `Debug` prints a placeholder, and the type has no `Display` and no
/// `Deref`: formatting it shows nothing or does not compile. [`RequesterId::expose`] and
/// [`RequesterId::expose_id`] are the only ways to the value.
///
/// It parses and documents as a [`PubkyId`], so the API reads the same.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct RequesterId(PubkyId);

impl RequesterId {
    /// The id as a string, for a query or a response body. Never for a log line or a span
    /// field.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The id as the typed [`PubkyId`], for the calls that take one. The rule of
    /// [`RequesterId::expose`] holds.
    pub fn expose_id(&self) -> &PubkyId {
        &self.0
    }
}

impl From<PubkyId> for RequesterId {
    fn from(id: PubkyId) -> Self {
        Self(id)
    }
}

impl fmt::Debug for RequesterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl PartialSchema for RequesterId {
    fn schema() -> RefOr<Schema> {
        PubkyId::schema()
    }
}

impl ToSchema for RequesterId {
    fn name() -> Cow<'static, str> {
        PubkyId::name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    const ID: &str = "y4euc58gnmxun9wo87gwmanu6kztt9pgw1zz1yp1azp7trrsjamy";

    fn request_id() -> RequesterId {
        serde_json::from_value(json!(ID)).expect("a valid pubky id")
    }

    #[test]
    fn debug_never_shows_the_id() {
        // What a handler would log: the id alone, an optional one, and a whole query.
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Query {
            viewer_id: Option<RequesterId>,
            depth: Option<u8>,
        }
        let query: Query = serde_json::from_value(json!({ "viewer_id": ID, "depth": 2 })).unwrap();

        let printed = [
            format!("{:?}", request_id()),
            format!("{:#?}", request_id()),
            format!("{:?}", Some(request_id())),
            format!("{query:?}"),
        ];

        for line in printed {
            assert!(!line.contains(ID), "the id is printed in {line}");
            assert!(line.contains("<redacted>"), "no placeholder in {line}");
        }
    }

    #[test]
    fn expose_returns_the_id_as_sent() {
        assert_eq!(request_id().expose(), ID);
        assert_eq!(request_id().expose_id(), &PubkyId::try_from(ID).unwrap());
    }

    #[test]
    fn rejects_what_a_pubky_id_rejects() {
        assert!(serde_json::from_value::<RequesterId>(json!("not-a-pubky-id")).is_err());
    }

    #[test]
    fn documents_as_a_pubky_id() {
        assert_eq!(RequesterId::name(), PubkyId::name());
        assert!(RequesterId::schema() == PubkyId::schema());
    }
}
