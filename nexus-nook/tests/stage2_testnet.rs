//! Stage 2 check, Nook side: on the static testnet (fixed ports, so pubky-app's crawler can reach it), seeds a small
//! social graph, reads it with the Nook's reader for one seed, and saves what the Nook holds, for pubky-app's
//! `stage2.test.ts` to compare with what its own crawler builds for the same seed. Ignored: run it by hand with
//!
//! ```text
//! NOOK_STAGE2_DIR=<dir> cargo nextest run -p nexus-nook --test stage2_testnet --run-ignored only
//! ```
//!
//! It writes `<dir>/seed.json` (who is who) and `<dir>/nook.json` (members; per scope its coverage and, per path, the
//! entry with the highest cursor), then keeps the testnet up until `<dir>/done` exists. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`, and ports 6881, 6286-6288 and 15411-15412 free.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nexus_hs_reader::homeserver::PubkyHomeserverClient;
use nexus_nook::reader::{NookReader, ReaderOptions};
use nexus_nook::store::UserIndex;
use pubky::ClientId;
use pubky_testnet::StaticTestnet;
use serde_json::json;
use tokio::sync::watch;

#[path = "support/graph.rs"]
mod graph;

#[tokio::test]
#[ignore = "run by hand for the Stage 2 check, with NOOK_STAGE2_DIR"]
async fn stage2_reads_a_seed_for_comparison_with_pubky_app() -> anyhow::Result<()> {
    let dir =
        PathBuf::from(std::env::var("NOOK_STAGE2_DIR").expect("NOOK_STAGE2_DIR names a directory"));
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::remove_file(dir.join("done"));

    let testnet = StaticTestnet::start().await?;
    let homeserver = testnet.homeserver_app().public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.stage2").expect("static client id is valid");

    let (keys, _sessions, _) =
        graph::seed_graph(&pubky, &homeserver, &client_id, "Stage 2").await?;

    std::fs::write(
        dir.join("seed.json"),
        serde_json::to_vec_pretty(&json!({
            "seed": keys["S"],
            "homeserver": hs,
            "hops": 2,
            "window_days": 30,
            "users": keys,
        }))?,
    )?;

    let client = Arc::new(PubkyHomeserverClient::new(
        Arc::new(pubky.clone()),
        1024 * 1024,
    ));
    let reader = NookReader::new(client, ReaderOptions::default(), 2);
    reader.add_user(UserIndex::empty(&keys["S"])).await;
    let (_stop, shutdown) = watch::channel(false);
    for _ in 0..3 {
        let outcomes = reader.round(&shutdown).await;
        assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");
    }

    let dump = reader.with_store(|store| graph::dump(store, &keys["S"]));
    std::fs::write(dir.join("nook.json"), serde_json::to_vec_pretty(&dump)?)?;
    eprintln!(
        "Stage 2: wrote {}; waiting for {}",
        dir.join("nook.json").display(),
        dir.join("done").display()
    );

    // Keep the testnet up for pubky-app's crawler.
    for _ in 0..1800 {
        if dir.join("done").exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("pubky-app's side did not finish within 30 minutes");
}
