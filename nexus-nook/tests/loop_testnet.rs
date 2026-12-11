//! N10, the Nook MVP's whole loop on a testnet homeserver, as `nexus-nook run` and pubky-app meet in it: a user signs
//! in, follows someone and posts; they enroll through `POST /enroll`; the Nook writes their circle into their folder; a
//! new device loads the folder and finds it; a stranger's reply reaches it by inbox; and across a restart of the Nook
//! nothing is lost, a post and a ping that came while it was down included. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`.

#[path = "support/graph.rs"]
mod graph;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use graph::{follow_path, now_micros, put, timestamp_id};
use nexus_nook::enroll::credentials::Credentials;
use nexus_nook::enroll::{http, Enroller};
use nexus_nook::inbox::INBOX_DIR;
use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::schedule::LockState;
use nexus_nook::store::{IndexFiles, SessionFiles, UserIndex};
use nexus_nook::Indexing;
use pubky::{ClientId, FetchOptions, Keypair, OutgoingPing, Pubky, PubkySession};
use pubky_social_specs::traits::HasPath;
use pubky_social_specs::{post_uri_builder, PubkySocialFollow, PubkySocialUser};
use pubky_testnet::Testnet;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(30);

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

/// A Nook as `nexus-nook run` starts one: indexing with leaves, the stored users restored, the endpoint on a free port.
struct Running {
    indexing: Arc<Indexing>,
    restored: usize,
    url: String,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

async fn start(pubky: &Pubky, data_dir: &Path) -> anyhow::Result<Running> {
    let (mut reader_options, schedule_options) = Indexing::options();
    reader_options.leaves = true;
    let indexing = Arc::new(Indexing::new(
        pubky,
        "nook-loop",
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
        restored,
        url,
        stop,
        tasks,
    })
}

impl Running {
    /// Asks for an enrollment link as pubky-app does.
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
        Ok(answer["url"]
            .as_str()
            .expect("the answer holds a link")
            .to_owned())
    }

    async fn holds_lock(&self, user: &str) -> bool {
        self.indexing.scheduler.lock_state(user) == Some(LockState::Held)
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            task.await.unwrap();
        }
    }
}

/// A post id dated now, as pubky-app mints them.
fn post_id() -> String {
    timestamp_id(now_micros())
}

fn version_path(id: &str) -> String {
    format!("/pub/social/v1/posts/{id}/{id}.json")
}

/// Writes a short post, a reply when `parent` names one; its id.
async fn post(
    session: &PubkySession,
    content: &str,
    parent: Option<String>,
) -> anyhow::Result<String> {
    let id = post_id();
    let mut body = serde_json::json!({"content": content, "kind": "short"});
    if let Some(parent) = parent {
        body["parent"] = parent.into();
    }
    put(session, &version_path(&id), &body).await?;
    Ok(id)
}

/// Whether the folder, loaded as a new device loads it, holds `path` in a run of `author`'s `group`.
async fn holds(files: &SessionFiles, seed: &str, author: &str, group: &str, path: &str) -> bool {
    let (index, _) = UserIndex::load(files, seed).await;
    index
        .scopes
        .iter()
        .filter(|(key, _)| key.author == author && key.group == group)
        .flat_map(|(_, runs)| runs)
        .flat_map(|run| &run.entries)
        .any(|entry| entry.path() == path)
}

/// Waits until the folder holds `path` in `author`'s `group`.
async fn arrives(files: &SessionFiles, seed: &str, author: &str, group: &str, path: &str) {
    until(
        &format!("{author}'s {path} in the folder"),
        WAIT,
        || async { holds(files, seed, author, group, path).await },
    )
    .await;
}

/// The pings waiting in the user's index inbox.
async fn pending(session: &PubkySession) -> usize {
    session
        .inbox()
        .fetch(FetchOptions {
            inbox: Some(INBOX_DIR.to_owned()),
            ..FetchOptions::default()
        })
        .await
        .map_or(usize::MAX, |pings| pings.len())
}

/// Replies to `parent` as `from` and pings its author, as pubky-app does after a reply; the reply's id.
async fn reply_and_ping(
    from: &PubkySession,
    to: &PubkySession,
    parent: &str,
    content: &str,
) -> anyhow::Result<String> {
    let author = from.info().public_key().z32();
    let seed = to.info().public_key().z32();
    let reply = post(
        from,
        content,
        Some(post_uri_builder(seed, parent.to_owned())),
    )
    .await?;
    from.inbox()
        .send(&OutgoingPing {
            recipient: to.info().public_key().clone(),
            inbox: INBOX_DIR.to_owned(),
            payload: Some(post_uri_builder(author, reply.clone())),
            ttl: None,
        })
        .await?;
    Ok(reply)
}

#[tokio_shared_rt::test(shared)]
async fn the_whole_mvp_loop_runs_on_a_testnet() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.loop")?;

    // Sign in: Alice, Bob and Dave each sign up and in, as the app does. Alice follows Bob; Dave is in no circle of hers.
    let mut signers = Vec::new();
    let mut sessions = Vec::new();
    for name in ["Alice", "Bob", "Dave"] {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        let session = signer.signin(client_id.clone()).await?;
        put(
            &session,
            &PubkySocialUser::create_path(),
            &PubkySocialUser::new(format!("Loop {name}"), None, None, None, None),
        )
        .await?;
        signers.push(signer);
        sessions.push(session);
    }
    let (alice, bob, dave) = (&sessions[0], &sessions[1], &sessions[2]);
    let [seed, bobs, daves] = [alice, bob, dave].map(|session| session.info().public_key().z32());
    put(alice, &follow_path(&bobs), &PubkySocialFollow::new()).await?;
    let hers = post(alice, "hello from Alice", None).await?;
    let bob_first = post(bob, "Bob's first", None).await?;

    // Enroll: the app asks the Nook for a link, and Alice approves it.
    let data_dir = std::env::temp_dir().join(format!("nook-loop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let nook = start(&pubky, &data_dir).await?;
    assert_eq!(nook.restored, 0);
    signers[0].approve_auth(nook.link().await?).await?;

    // Write: the Nook reads her circle and saves it in her folder, Bob's post with it.
    let files = SessionFiles::new(alice.clone());
    arrives(&files, &seed, &bobs, "activity", &version_path(&bob_first)).await;
    until("the Nook's indexer lock", WAIT, || nook.holds_lock(&seed)).await;

    // A new device: another session of Alice's loads the folder alone, and finds her post and Bob's.
    let device = SessionFiles::new(signers[0].signin(client_id.clone()).await?);
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    assert!(device.read(&hot).await?.is_some(), "the folder has a hot");
    assert!(holds(&device, &seed, &seed, "activity", &version_path(&hers)).await);
    assert!(holds(&device, &seed, &bobs, "activity", &version_path(&bob_first)).await);

    // A stranger's reply by inbox: Dave replies to her post and pings her; the reply and his profile are saved as
    // leaves, and the ping acknowledged.
    let marker = format!("{INBOX_DIR}.inbox");
    until("her inbox to open", WAIT, || async {
        files.read(&marker).await.ok().flatten().is_some()
    })
    .await;
    let reply = reply_and_ping(dave, alice, &hers, "hi Alice, from Dave").await?;
    arrives(
        &device,
        &seed,
        &daves,
        &format!("post:{reply}"),
        &version_path(&reply),
    )
    .await;
    assert!(
        holds(
            &device,
            &seed,
            &daves,
            "profile",
            &PubkySocialUser::create_path()
        )
        .await
    );
    until("the ping acknowledged", WAIT, || async {
        pending(alice).await == 0
    })
    .await;

    // Restart: while the Nook is down Bob posts and Dave replies again; the restarted Nook takes Alice's lock again from
    // her stored grant, and saves both, the earlier records still there.
    nook.stop().await;
    let bob_second = post(bob, "Bob's second, while the Nook is down", None).await?;
    let second_reply = reply_and_ping(dave, alice, &hers, "Dave again, while it is down").await?;
    assert_eq!(pending(alice).await, 1, "the ping waits for the Nook");

    let nook = start(&pubky, &data_dir).await?;
    assert_eq!(nook.restored, 1);
    until("the indexer lock after the restart", WAIT, || {
        nook.holds_lock(&seed)
    })
    .await;
    arrives(
        &device,
        &seed,
        &bobs,
        "activity",
        &version_path(&bob_second),
    )
    .await;
    arrives(
        &device,
        &seed,
        &daves,
        &format!("post:{second_reply}"),
        &version_path(&second_reply),
    )
    .await;
    until("the waiting ping acknowledged", WAIT, || async {
        pending(alice).await == 0
    })
    .await;
    for (author, group, path) in [
        (&seed, "activity".to_owned(), version_path(&hers)),
        (&bobs, "activity".to_owned(), version_path(&bob_first)),
        (&daves, format!("post:{reply}"), version_path(&reply)),
    ] {
        assert!(
            holds(&device, &seed, author, &group, &path).await,
            "{path} kept across the restart"
        );
    }

    nook.stop().await;
    std::fs::remove_dir_all(&data_dir)?;
    Ok(())
}
