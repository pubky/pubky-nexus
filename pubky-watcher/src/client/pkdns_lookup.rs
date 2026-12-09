use pubky::pkarr::dns::rdata::RData;
use pubky::pkarr::SignedPacket;
use pubky::PublicKey;

/// Why a PKDNS lookup through a [`PkdnsLookup`] failed: no DHT node or relay gave a usable
/// answer, or the answer is a packet signed by another key than the User pubkey's. The
/// underlying error, e.g. pkarr's, is its [`source`](std::error::Error::source).
#[derive(Debug, thiserror::Error)]
#[error("Failed to resolve the DHT record: {source}")]
pub struct PkdnsLookupError {
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl PkdnsLookupError {
    /// A PKDNS lookup that failed because of `source`. An implementation of [`PkdnsLookup`]
    /// other than [`WatcherClient`](super::WatcherClient) builds its failures with it.
    pub fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self {
            source: source.into(),
        }
    }
}

/// The PKDNS lookup: the Read that finds the Homeserver record a User pubkey publishes.
///
/// The record is returned as the DHT or a relay answered it, so that the caller can keep it
/// as proof and refuse an older answer that is replayed or lagging
/// ([`SignedPacket::more_recent_than`]). [`published_homeserver`] reads the Homeserver pubkey
/// it names.
#[async_trait::async_trait]
pub trait PkdnsLookup: Send + Sync {
    /// The Homeserver record `user_pubkey` publishes, as its signed packet, or `None` when no
    /// packet is found. A DHT or relay failure, or a packet signed by another key than
    /// `user_pubkey`, is a [`PkdnsLookupError`], so `None` means no record, not an unknown.
    async fn lookup_homeserver_record(
        &self,
        user_pubkey: &PublicKey,
    ) -> Result<Option<SignedPacket>, PkdnsLookupError>;
}

/// `packet`, unless another key than `user_pubkey` signed it. The SDK's DHT path checks this
/// too; this holds whatever route (DHT, relay, cache) the answer took.
pub(crate) fn own_record(
    user_pubkey: &PublicKey,
    packet: SignedPacket,
) -> Result<SignedPacket, PkdnsLookupError> {
    let signer = packet.public_key();
    if signer != *user_pubkey.as_inner() {
        return Err(PkdnsLookupError::new(format!(
            "the answer for {} is signed by another key, {}",
            user_pubkey.z32(),
            signer.to_z32()
        )));
    }
    Ok(packet)
}

/// The Homeserver pubkey a Homeserver record names: the target of its `_pubky` SVCB/HTTPS
/// record, if there is one and it is a public key. Mirrors `Pubky::get_homeserver_of`, whose
/// parsing the SDK does not export.
/// Takes the packet [`PkdnsLookup::lookup_homeserver_record`] returns.
pub fn published_homeserver(packet: &SignedPacket) -> Option<PublicKey> {
    let target = packet
        .resource_records("_pubky")
        .find_map(|rr| match &rr.rdata {
            RData::SVCB(svcb) => Some(svcb.target.to_string()),
            RData::HTTPS(https) => Some(https.0.target.to_string()),
            _ => None,
        })?;
    PublicKey::try_from_z32(&target).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pubky::pkarr::dns::{rdata::SVCB, Name};
    use pubky::Keypair;

    /// The user's own packet passes; one signed by another key fails the lookup.
    #[test]
    fn own_record_refuses_another_keys_packet() {
        let user = Keypair::random();
        let packet = |signer: &Keypair| SignedPacket::builder().sign(signer).expect("signed");

        let own = packet(&user);
        assert_eq!(own_record(&user.public_key(), own.clone()).ok(), Some(own));
        assert!(own_record(&user.public_key(), packet(&Keypair::random())).is_err());
    }

    /// The `_pubky` target is read from HTTPS and SVCB records the way the SDK reads it; a
    /// packet without one, or with a target that is no key, names none.
    #[test]
    fn published_homeserver_reads_the_pubky_target() {
        let user = Keypair::random();
        let homeserver = Keypair::random().public_key();
        let name = || Name::try_from("_pubky").expect("valid name");
        fn svcb(target: &str) -> SVCB<'_> {
            SVCB::new(0, target.try_into().expect("valid target"))
        }

        let https = SignedPacket::builder()
            .https(name(), svcb(&homeserver.to_z32()), 3600)
            .sign(&user)
            .expect("signed");
        assert_eq!(published_homeserver(&https), Some(homeserver.clone()));

        let svcb_record = SignedPacket::builder()
            .svcb(name(), svcb(&homeserver.to_z32()), 3600)
            .sign(&user)
            .expect("signed");
        assert_eq!(published_homeserver(&svcb_record), Some(homeserver.clone()));

        // A key as the target, so only the name filter can make this `None`.
        let other_name = SignedPacket::builder()
            .https(
                Name::try_from("_other").expect("valid name"),
                svcb(&homeserver.to_z32()),
                3600,
            )
            .sign(&user)
            .expect("signed");
        assert_eq!(published_homeserver(&other_name), None);

        let domain_target = SignedPacket::builder()
            .https(name(), svcb("example.com"), 3600)
            .sign(&user)
            .expect("signed");
        assert_eq!(published_homeserver(&domain_target), None);
    }
}
