//! Stage 3 check, Nook side: on the static testnet (fixed ports, so pubky-app can check marks there), seeds the Stage 2
//! graph and runs the Nook (reader and scheduler) for S through S's session. Once the first fold lands, C (two hops)
//! replies to S's post, then A (one hop) posts; each must reach S's folder within 15 s. Then it saves what the Nook
//! holds and a copy of S's folder, for pubky-app's `stage3.test.ts` to load as a new device. Ignored: run it by hand with
//!
//! ```text
//! NOOK_STAGE3_DIR=<dir> cargo nextest run -p nexus-nook --test stage3_testnet --run-ignored only
//! ```
//!
//! It writes `<dir>/seed.json`, `<dir>/nook.json` (as Stage 2's) and `<dir>/folder/<path under the index root>`, then
//! keeps the testnet up until `<dir>/done` exists. Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`, and
//! ports 6881, 6286-6288 and 15411-15412 free.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexus_nook::index::layout::{folder_of, full_path, hot_path, INDEX_ROOT, SOCIAL_GROUPS};
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles, UserIndex};
use nexus_nook::Indexing;
use pubky::ClientId;
use pubky_social_specs::traits::HasIdPath;
use pubky_social_specs::{PubkySocialPost, PubkySocialPostKind};
use pubky_testnet::StaticTestnet;
use serde_json::json;
use tokio::sync::watch;

#[path = "support/graph.rs"]
mod graph;

async fn until<F: std::future::Future<Output = bool>>(
    what: &str,
    limit: Duration,
    mut check: impl FnMut() -> F,
) -> Duration {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < limit, "{what} within {limit:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    start.elapsed()
}

async fn holds(files: &SessionFiles, seed: &str, path: &str) -> bool {
    let (index, _) = UserIndex::load(files, seed).await;
    index
        .scopes
        .values()
        .flatten()
        .flat_map(|run| &run.entries)
        .any(|entry| entry.path() == path)
}

fn note(content: &str, parent: Option<String>) -> PubkySocialPost {
    PubkySocialPost::new(
        content.into(),
        PubkySocialPostKind::Note,
        parent,
        None,
        Vec::new(),
    )
}

#[tokio::test]
#[ignore = "run by hand for the Stage 3 check, with NOOK_STAGE3_DIR"]
async fn stage3_writes_a_seeds_folder_for_pubky_app_to_load() -> anyhow::Result<()> {
    let dir =
        PathBuf::from(std::env::var("NOOK_STAGE3_DIR").expect("NOOK_STAGE3_DIR names a directory"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;

    let testnet = StaticTestnet::start().await?;
    let homeserver = testnet.homeserver_app().public_key();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.stage3").expect("static client id is valid");
    let (keys, sessions, recent) =
        graph::seed_graph(&pubky, &homeserver, &client_id, "Stage 3").await?;
    let seed = keys["S"].clone();

    let (reader_options, schedule_options) = Indexing::options();
    let indexing = Arc::new(Indexing::new(
        &pubky,
        "nook-stage3",
        reader_options,
        schedule_options,
    ));
    let files = Arc::new(SessionFiles::new(sessions["S"].clone()));
    indexing.add_user(&seed, files.clone()).await?;
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn({
        let indexing = indexing.clone();
        async move { indexing.run(shutdown).await }
    });

    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    let first = until("the first fold", Duration::from_secs(60), || {
        let files = files.clone();
        let hot = hot.clone();
        async move { files.read(&hot).await.ok().flatten().is_some() }
    })
    .await;
    until("startup to settle", Duration::from_secs(60), || {
        let settled =
            !indexing.reader.reading_fails(&keys["C"]) && !indexing.scheduler.writing_soon(&seed);
        async move { settled }
    })
    .await;

    // Live changes after the fold, one at a time so each needs its own write: C (two hops) replies to S's post, which
    // only the reply's body makes soon; then A (one hop) posts.
    let now = graph::now_micros();
    let by_c = PubkySocialPost::create_path(&graph::timestamp_id(now));
    let parent = format!("pubky://{seed}{}", recent["S"]);
    let by_a = PubkySocialPost::create_path(&graph::timestamp_id(now + 1));
    let mut landed = Vec::new();
    for (who, path) in [("C's reply", &by_c), ("A's post", &by_a)] {
        if path == &by_c {
            graph::put(
                &sessions["C"],
                &by_c,
                &note("C: reply", Some(parent.clone())),
            )
            .await?;
        } else {
            graph::put(&sessions["A"], &by_a, &note("A: new", None)).await?;
        }
        let took = until(who, Duration::from_secs(15), || {
            let files = files.clone();
            let (seed, path) = (seed.clone(), path.clone());
            async move { holds(&files, &seed, &path).await }
        })
        .await;
        landed.push(json!({ "what": who, "path": path, "within_ms": took.as_millis() as u64 }));
    }

    stop.send(true)?;
    running.await?;

    let paths = files.list_all(INDEX_ROOT).await?;
    for path in &paths {
        let relative = path
            .strip_prefix(INDEX_ROOT)
            .expect("listed under the index root");
        let bytes = files.read(path).await?.expect("a listed file reads");
        let to = dir.join("folder").join(relative);
        std::fs::create_dir_all(to.parent().expect("a file has a folder"))?;
        std::fs::write(to, bytes)?;
    }
    std::fs::write(
        dir.join("seed.json"),
        serde_json::to_vec_pretty(&json!({
            "seed": seed,
            "homeserver": homeserver.z32(),
            "hops": 2,
            "window_days": 30,
            "users": keys,
            "first_fold_ms": first.as_millis() as u64,
            "landed": landed,
            "files": paths.iter().map(|path| path.strip_prefix(INDEX_ROOT).unwrap()).collect::<Vec<_>>(),
        }))?,
    )?;
    let dump = indexing
        .reader
        .with_store(|store| graph::dump(store, &seed));
    std::fs::write(dir.join("nook.json"), serde_json::to_vec_pretty(&dump)?)?;
    eprintln!(
        "Stage 3: wrote {} files under {}; waiting for {}",
        paths.len(),
        dir.join("folder").display(),
        dir.join("done").display()
    );

    // Keep the testnet up for pubky-app's mark checks.
    for _ in 0..1800 {
        if dir.join("done").exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("pubky-app's side did not finish within 30 minutes");
}
