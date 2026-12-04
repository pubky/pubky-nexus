//! The Nook against a real homeserver from the pinned `nook-hs` SDK. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`, as the watcher's tests do.

use nexus_nook::{Config, Nook};
use pubky_testnet::Testnet;

#[tokio_shared_rt::test(shared)]
async fn sees_the_inbox_and_locks_on_a_testnet_homeserver() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let config = Config::from_toml(&format!(
        "writer_id = \"nook-test\"\ndata_dir = \"./nook-data\"\nhomeserver = \"{}\"\n",
        homeserver.z32()
    ))?;

    let features = Nook::with_pubky(config, testnet.sdk()?)
        .check_homeserver()
        .await?;

    assert!(features.inbox(), "{:?}", features.all());
    assert!(features.webdav_locks(), "{:?}", features.all());
    Ok(())
}
