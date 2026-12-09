//! N8 on a testnet homeserver: a user enrolls through `POST /enroll` and the dev approval, the Nook folds their
//! folder with the grant it got, and after a restart it indexes them again from the stored credential. A user whose
//! indexing fails, at enrollment or at a restart, is tried again until it works. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexus_nook::enroll::credentials::Credentials;
use nexus_nook::enroll::{http, Enroller};
use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::schedule::LockState;
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles};
use nexus_nook::Indexing;
use pubky::{ClientId, Keypair, Pubky};
use pubky_testnet::Testnet;
use tokio::sync::watch;
use tokio::task::JoinHandle;

async fn until<F: std::future::Future<Output = bool>>(
    what: &str,
    limit: Duration,
    mut check: impl FnMut() -> F,
) {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < limit, "{what} within {limit:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A Nook as `nexus-nook run` starts one: indexing, the stored users restored, and the endpoint on a free port.
struct Running {
    indexing: Arc<Indexing>,
    enroller: Arc<Enroller>,
    restored: usize,
    url: String,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

async fn start(pubky: &Pubky, data_dir: &Path) -> anyhow::Result<Running> {
    let (reader_options, schedule_options) = Indexing::options();
    let indexing = Arc::new(Indexing::new(
        pubky,
        "nook-test",
        reader_options,
        schedule_options,
    ));
    let enroller = Arc::new(
        Enroller::new(
            pubky.clone(),
            indexing.clone(),
            Credentials::open(data_dir)?,
        )
        .with_retry_every(Duration::from_secs(1)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/enroll", listener.local_addr()?);
    let (stop, shutdown) = watch::channel(false);
    let mut tasks = vec![tokio::spawn({
        let (indexing, shutdown) = (indexing.clone(), shutdown.clone());
        async move { indexing.run(shutdown).await }
    })];
    let restored = enroller.restore().await?;
    tasks.push(tokio::spawn({
        let (enroller, shutdown) = (enroller.clone(), shutdown.clone());
        async move { enroller.run(shutdown).await }
    }));
    tasks.push(tokio::spawn({
        let enroller = enroller.clone();
        async move { http::serve(listener, enroller, shutdown).await.unwrap() }
    }));
    Ok(Running {
        indexing,
        enroller,
        restored,
        url,
        stop,
        tasks,
    })
}

impl Running {
    /// Asks for a link as the app does.
    async fn link(&self) -> anyhow::Result<String> {
        let answer: serde_json::Value = serde_json::from_slice(
            &reqwest::Client::new()
                .post(&self.url)
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?,
        )?;
        let link = answer["url"].as_str().expect("the answer holds a link");
        assert!(link.starts_with("pubkyauth://"), "{link}");
        Ok(link.to_owned())
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            task.await.unwrap();
        }
    }
}

#[tokio_shared_rt::test(shared)]
async fn a_user_enrolls_and_is_indexed_again_after_a_restart() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let keypair = Keypair::random();
    let user = keypair.public_key().z32();
    let signer = pubky.signer(keypair);
    signer.signup(&homeserver, None).await?;
    let own = SessionFiles::new(signer.signin(ClientId::new("nexus-nook.test")?).await?);
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));

    let data_dir = std::env::temp_dir().join(format!("nook-enroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let nook = start(&pubky, &data_dir).await?;
    assert_eq!(nook.restored, 0);

    // The app asks for a link; the user approves it (here, as the dev helper does).
    signer.approve_auth(nook.link().await?).await?;

    // The user is indexed with the Nook's grant: their folder had no `hot`, so the first write folds it.
    until(
        "the enrolled user's first fold",
        Duration::from_secs(30),
        || {
            let (own, hot) = (&own, hot.clone());
            async move { own.read(&hot).await.ok().flatten().is_some() }
        },
    )
    .await;
    assert_eq!(nook.enroller.users(), vec![user.clone()]);
    nook.stop().await;
    let stored = std::fs::read(data_dir.join("grants").join(&user))?;
    assert!(!stored.is_empty());

    // After a restart the stored credential opens a session again: the Nook takes the user's indexer lock with it.
    let nook = start(&pubky, &data_dir).await?;
    assert_eq!(nook.restored, 1);
    let scheduler = nook.indexing.scheduler.clone();
    until(
        "the indexer lock after the restart",
        Duration::from_secs(30),
        || {
            let held = scheduler.lock_state(&user) == Some(LockState::Held);
            async move { held }
        },
    )
    .await;
    nook.stop().await;
    std::fs::remove_dir_all(&data_dir)?;
    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn a_user_whose_indexing_fails_is_tried_again() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let keypair = Keypair::random();
    let user = keypair.public_key().z32();
    let signer = pubky.signer(keypair);
    signer.signup(&homeserver, None).await?;
    let own = SessionFiles::new(signer.signin(ClientId::new("nexus-nook.test")?).await?);
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));

    // A `hot` of a later format version: the Nook must not fold over it, so indexing the user fails.
    let mut later = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    later.write_all(b"[7]")?;
    own.write(&hot, later.finish()?).await?;

    let data_dir = std::env::temp_dir().join(format!("nook-enroll-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let nook = start(&pubky, &data_dir).await?;
    signer.approve_auth(nook.link().await?).await?;
    let enroller = nook.enroller.clone();
    until(
        "the failed enrollment kept for a retry",
        Duration::from_secs(30),
        || {
            let retrying = enroller.retrying() == vec![user.clone()];
            async move { retrying }
        },
    )
    .await;
    assert!(nook.enroller.users().is_empty());
    nook.stop().await;

    // A restart fails the same way and keeps trying; once the file is gone, the user is indexed and folded.
    let nook = start(&pubky, &data_dir).await?;
    assert_eq!(nook.restored, 0);
    assert_eq!(nook.enroller.retrying(), vec![user.clone()]);
    own.delete(&hot).await?;
    let enroller = nook.enroller.clone();
    until(
        "the retried user's first fold",
        Duration::from_secs(30),
        || {
            let (own, hot, enroller, user) = (&own, hot.clone(), enroller.clone(), user.clone());
            async move {
                enroller.users() == vec![user]
                    && enroller.retrying().is_empty()
                    && own.read(&hot).await.ok().flatten().is_some()
            }
        },
    )
    .await;
    nook.stop().await;
    std::fs::remove_dir_all(&data_dir)?;
    Ok(())
}
