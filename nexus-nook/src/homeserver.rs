//! What the Nook asks a homeserver before it relies on it.

use anyhow::{bail, Context};
use pubky::{Method, Pubky, PublicKey};
use pubky_common::constants::features::{INBOX, WEBDAV_LOCKS};
use serde::Deserialize;

/// The most of an `/info` answer the Nook reads.
const MAX_INFO_BYTES: usize = 64 * 1024;

/// What a homeserver says it supports, from its `/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Features(Vec<String>);

impl Features {
    /// Whether the homeserver lists `feature`.
    pub fn has(&self, feature: &str) -> bool {
        self.0.iter().any(|f| f == feature)
    }

    /// Strangers can reach its users through their inbox (pubky-homeserver#890).
    pub fn inbox(&self) -> bool {
        self.has(INBOX)
    }

    /// It honours WebDAV locks, which a fold of `hot` and the packs takes.
    pub fn webdav_locks(&self) -> bool {
        self.has(WEBDAV_LOCKS)
    }

    /// Every feature listed, in the homeserver's order.
    pub fn all(&self) -> &[String] {
        &self.0
    }
}

#[derive(Deserialize)]
struct InfoResponse {
    features: Vec<String>,
}

/// Reads `homeserver`'s `/info`, reached through its PKARR record as Nexus reaches a homeserver.
pub async fn features(pubky: &Pubky, homeserver: &PublicKey) -> anyhow::Result<Features> {
    let url = format!("https://{}/info", homeserver.z32())
        .parse()
        .context("building the /info URL")?;
    let response = pubky
        .client()
        .request_async(Method::GET, url)
        .await
        .context("resolving the homeserver")?
        .send()
        .await
        .context("asking for /info")?;
    let status = response.status();
    if !status.is_success() {
        bail!("/info answered {status}");
    }
    let body = response.bytes().await.context("reading /info")?;
    if body.len() > MAX_INFO_BYTES {
        bail!(
            "/info answered {} bytes, more than {MAX_INFO_BYTES}",
            body.len()
        );
    }
    let info: InfoResponse = serde_json::from_slice(&body).context("parsing /info")?;
    Ok(Features(info.features))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_features_it_relies_on() {
        let features = Features(vec!["webdav-locks".into(), "inbox".into()]);
        assert!(features.inbox());
        assert!(features.webdav_locks());
        assert!(!Features(vec!["websites".into()]).inbox());
    }
}
