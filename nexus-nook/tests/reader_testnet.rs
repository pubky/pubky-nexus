//! N5b on a testnet homeserver: the reader folds what circle members write into every index whose circle holds them,
//! reads a person in two circles once, reads a quiet person less, and backs off a homeserver that stops answering.
//! Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nexus_hs_reader::homeserver::{
    GroupedEvents, HomeserverClient, HsError, HsErrorKind, HsOp, HsStreamEvent,
    PubkyHomeserverClient,
};
use nexus_hs_reader::pkdns::{PkdnsHomeserverResolver, PkdnsRecord};
use nexus_hs_reader::{HomeserverBackoff, PubkyClientResult};
use nexus_nook::index::merge::coverage_of_runs;
use nexus_nook::index::Entry;
use nexus_nook::reader::{NookReader, ReaderOptions, ACTIVITY_GROUP, SOCIAL_PATHS};
use nexus_nook::store::{ScopeKey, UserIndex, FOLLOWS_PREFIX, GRAPH_GROUP};
use pubky::{ClientId, Keypair, PubkyResource, PubkySession, PublicKey};
use pubky_social_specs::{validate_timestamp_id_format, PubkyId};
use pubky_testnet::Testnet;
use tokio::sync::watch;

/// A timestamp id for `micros`: its 64 bits in 13 Crockford base32 digits, most significant first, the 65th bit
/// left unset.
fn timestamp_id(micros: u64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bits = u128::from(micros) << 1;
    let id: String = (0..13)
        .rev()
        .map(|i| DIGITS[((bits >> (5 * i)) & 31) as usize] as char)
        .collect();
    assert_eq!(validate_timestamp_id_format(&id), Ok(micros as i64), "{id}");
    id
}

const PROFILE: &str = "/pub/social/v1/profile.json";

fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

fn post_path(micros: u64) -> String {
    let id = timestamp_id(micros);
    format!("/pub/social/v1/posts/{id}/{id}.json")
}

/// The homeserver client, counting whose events each stream request asks for, and failing them while `down`.
struct Watched {
    inner: PubkyHomeserverClient,
    asked: Mutex<Vec<Vec<PublicKey>>>,
    /// The paths each stream request asked for: `/pub/` for a read without a filter.
    paths: Mutex<Vec<Vec<String>>>,
    down: AtomicBool,
    /// Whose next newest-first read of posts and tags loses its oldest event, as a stream cut short does.
    cut: Mutex<Option<PublicKey>>,
}

impl Watched {
    fn fail_if_down(&self, hs: &PubkyId) -> Result<(), HsError> {
        if self.down.load(Ordering::SeqCst) {
            let kind = HsErrorKind::ServerError(503, "stopped".into());
            return Err(HsError::new(hs, HsOp::UserEvents, kind));
        }
        Ok(())
    }

    /// How many requests since the last call asked for `user`.
    fn take_asks_for(&self, user: &PublicKey) -> usize {
        std::mem::take(&mut *self.asked.lock().unwrap())
            .iter()
            .filter(|users| users.contains(user))
            .count()
    }

    /// Every request since the last call, by the users it asked for.
    fn take_requests(&self) -> Vec<Vec<PublicKey>> {
        self.paths.lock().unwrap().clear();
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for Watched {
    async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
        self.inner.resolve_record(user_pk).await
    }
}

#[async_trait::async_trait]
impl HomeserverClient for Watched {
    async fn poll_events(
        &self,
        hs: &PubkyId,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<String>, HsError> {
        self.inner.poll_events(hs, cursor, limit).await
    }

    async fn user_events(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<HsStreamEvent>, HsError> {
        self.fail_if_down(hs)?;
        self.asked.lock().unwrap().push(vec![user.clone()]);
        self.inner.user_events(hs, user, cursor, limit).await
    }

    async fn user_events_grouped(
        &self,
        hs: &PubkyId,
        users: &[(PublicKey, u64)],
        limit: u16,
    ) -> Result<GroupedEvents, HsError> {
        self.fail_if_down(hs)?;
        self.asked
            .lock()
            .unwrap()
            .push(users.iter().map(|(user, _)| user.clone()).collect());
        self.paths.lock().unwrap().push(vec!["/pub/".into()]);
        self.inner.user_events_grouped(hs, users, limit).await
    }

    async fn events_under(
        &self,
        hs: &PubkyId,
        users: &[(PublicKey, Option<u64>)],
        paths: &[&str],
        limit: u16,
        reverse: bool,
    ) -> Result<GroupedEvents, HsError> {
        self.fail_if_down(hs)?;
        self.asked
            .lock()
            .unwrap()
            .push(users.iter().map(|(user, _)| user.clone()).collect());
        self.paths
            .lock()
            .unwrap()
            .push(paths.iter().map(|path| path.to_string()).collect());
        let mut read = self
            .inner
            .events_under(hs, users, paths, limit, reverse)
            .await?;
        if reverse && paths.contains(&"/pub/social/v1/posts/") {
            let mut cut = self.cut.lock().unwrap();
            for (user, events) in &mut read.users {
                if cut.as_ref() == Some(user) {
                    if let Ok(events) = events {
                        events.pop();
                        *cut = None;
                    }
                }
            }
        }
        Ok(read)
    }

    async fn get_resource(
        &self,
        hs: &PubkyId,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.get_resource(hs, resource).await
    }

    async fn get_blob(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.get_blob(hs, resource).await
    }
}

async fn put(session: &PubkySession, path: &str) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, "{}")
        .await?
        .error_for_status()?;
    Ok(())
}

async fn delete(session: &PubkySession, path: &str) -> anyhow::Result<()> {
    session.storage().delete(path).await?.error_for_status()?;
    Ok(())
}

/// The live entries of `author`'s `group` in `seed`'s index, by path.
fn live(reader: &NookReader, seed: &str, author: &str, hs: &str, group: &str) -> Vec<Entry> {
    reader.with_index(seed, |index| {
        let key = ScopeKey {
            author: author.into(),
            homeserver: hs.into(),
            group: group.into(),
        };
        index.map(|index| index.live(&key)).unwrap_or_default()
    })
}

/// Whether `seed`'s index keeps a tombstone for `author`'s `path`: a delete, which `live` leaves out.
fn tombstoned(reader: &NookReader, seed: &str, author: &str, path: &str) -> bool {
    reader.with_index(seed, |index| {
        index.is_some_and(|index| {
            index.runs_of(author).any(|(_, runs)| {
                runs.iter().flat_map(|run| &run.entries).any(
                    |entry| matches!(entry, Entry::Tombstone { path: gone, .. } if gone == path),
                )
            })
        })
    })
}

fn paths(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(Entry::path).collect()
}

#[tokio_shared_rt::test(shared)]
async fn reads_circle_members_once_backs_off_quiet_people_and_stopped_homeservers(
) -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.test").expect("static client id is valid");

    // Alice and Bob use the Nook; both follow Carol, who follows Dave.
    let mut sessions = Vec::new();
    for _ in 0..4 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client_id.clone()).await?);
    }
    let keys: Vec<PublicKey> = sessions
        .iter()
        .map(|session| session.info().public_key().clone())
        .collect();
    let ids: Vec<String> = keys.iter().map(PublicKey::z32).collect();
    let (alice, bob, carol, dave) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    put(&sessions[0], &format!("{FOLLOWS_PREFIX}{carol}.json")).await?;
    put(&sessions[1], &format!("{FOLLOWS_PREFIX}{carol}.json")).await?;
    put(&sessions[2], &format!("{FOLLOWS_PREFIX}{dave}.json")).await?;
    put(&sessions[2], PROFILE).await?;

    // Carol posted 40 days ago, outside the window, then twice inside it, and wrote a tag; then deleted the newer post.
    let day = 86_400_000_000;
    let old_post = post_path(now_micros() - 40 * day);
    let kept_post = post_path(now_micros() - 2 * day);
    let gone_post = post_path(now_micros() - day);
    let tag = "/pub/social/v1/tags/TAGID0000001";
    put(&sessions[2], &old_post).await?;
    put(&sessions[2], &kept_post).await?;
    put(&sessions[2], &gone_post).await?;
    put(&sessions[2], tag).await?;
    delete(&sessions[2], &gone_post).await?;

    let watched = Arc::new(Watched {
        inner: PubkyHomeserverClient::new(Arc::new(pubky.clone()), 1024 * 1024),
        asked: Mutex::new(Vec::new()),
        paths: Mutex::new(Vec::new()),
        down: AtomicBool::new(false),
        cut: Mutex::new(None),
    });
    let options = ReaderOptions {
        interval: Duration::from_millis(10),
        ..ReaderOptions::default()
    };
    let reader = NookReader::new(watched.clone(), options, 2)
        .with_homeserver_backoff(HomeserverBackoff::new(1, 2));
    reader.add_user(UserIndex::empty(alice)).await;
    reader.add_user(UserIndex::empty(bob)).await;
    let (_stop, shutdown) = watch::channel(false);

    // Catch-up: both circles reach Dave through Carol, and both indexes hold what Carol wrote.
    let outcomes = reader.round(&shutdown).await;
    assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");
    for seed in [alice, bob] {
        let circle: Vec<String> =
            reader.with_store(|store| store.get(seed).unwrap().circle.keys().cloned().collect());
        assert!(
            circle.contains(carol) && circle.contains(dave),
            "{seed}: {circle:?}"
        );

        let graph = live(&reader, seed, carol, &hs, GRAPH_GROUP);
        assert_eq!(
            paths(&graph),
            [format!("{FOLLOWS_PREFIX}{dave}.json").as_str(), PROFILE]
        );
        for entry in &graph {
            let Entry::Record { hash, .. } = entry else {
                panic!("{graph:?}");
            };
            assert!(hash.is_some(), "a PUT keeps the stream's content hash");
        }

        let activity = live(&reader, seed, carol, &hs, ACTIVITY_GROUP);
        assert!(
            !paths(&activity).contains(&old_post.as_str()),
            "{activity:?}: outside the window"
        );
        assert!(
            paths(&activity).contains(&kept_post.as_str()),
            "{activity:?}"
        );
        assert!(paths(&activity).contains(&tag), "{activity:?}");
        assert!(
            !paths(&activity).contains(&gone_post.as_str()),
            "{activity:?}"
        );
        assert!(
            tombstoned(&reader, seed, carol, &gone_post),
            "the delete is kept as a tombstone"
        );
    }
    watched.take_requests();

    // A new post and an unfollow reach both indexes; Carol is asked for once, in one grouped request.
    let new_post = post_path(now_micros());
    put(&sessions[2], &new_post).await?;
    delete(&sessions[2], &format!("{FOLLOWS_PREFIX}{dave}.json")).await?;
    // The quiet backoff may skip Carol for a round after the catch-up brought nothing new.
    let mut asks = Vec::new();
    for _ in 0..4 {
        reader.round(&shutdown).await;
        asks.push(watched.take_asks_for(&keys[2]));
        let arrived = [alice, bob].into_iter().all(|seed| {
            paths(&live(&reader, seed, carol, &hs, ACTIVITY_GROUP)).contains(&new_post.as_str())
        });
        if arrived {
            break;
        }
    }
    assert!(
        asks.iter().all(|asks| *asks <= 1),
        "Carol asked for twice in a round: {asks:?}"
    );
    assert_eq!(asks.iter().sum::<usize>(), 1, "{asks:?}");
    // The rounds ask homeservers only for what the indexes keep.
    let filters = std::mem::take(&mut *watched.paths.lock().unwrap());
    assert!(!filters.is_empty());
    assert!(
        filters.iter().all(|asked| asked.as_slice() == SOCIAL_PATHS),
        "{filters:?}"
    );
    for seed in [alice, bob] {
        let activity = live(&reader, seed, carol, &hs, ACTIVITY_GROUP);
        assert!(
            paths(&activity).contains(&new_post.as_str()),
            "{activity:?}"
        );
        let graph = live(&reader, seed, carol, &hs, GRAPH_GROUP);
        assert_eq!(paths(&graph), [PROFILE], "only the profile is left live");
        assert!(tombstoned(
            &reader,
            seed,
            carol,
            &format!("{FOLLOWS_PREFIX}{dave}.json")
        ));
        let circle: Vec<String> =
            reader.with_store(|store| store.get(seed).unwrap().circle.keys().cloned().collect());
        assert!(
            !circle.contains(dave),
            "{seed}: Dave left with the unfollow: {circle:?}"
        );
    }

    // Nobody writes: Carol is asked for in fewer and fewer rounds.
    let mut asks = 0;
    for _ in 0..8 {
        reader.round(&shutdown).await;
        asks += watched.take_asks_for(&keys[2]);
    }
    assert!(
        asks < 5,
        "a quiet person was asked for in {asks} of 8 rounds"
    );

    // The homeserver stops: one failed run, then rounds skip it until the backoff runs out, and it is read again
    // once it answers.
    watched.down.store(true, Ordering::SeqCst);
    let mut failed = 0;
    for _ in 0..20 {
        let outcomes = reader.round(&shutdown).await;
        failed += outcomes.values().filter(|outcome| outcome.is_err()).count();
        if failed > 0 && outcomes.is_empty() {
            break;
        }
    }
    assert!(failed > 0, "a stopped homeserver fails its run");
    let skipped = reader.round(&shutdown).await;
    assert!(
        skipped.is_empty(),
        "a failed homeserver is skipped while it backs off: {skipped:?}"
    );

    watched.down.store(false, Ordering::SeqCst);
    let back = post_path(now_micros());
    put(&sessions[2], &back).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let outcomes = reader.round(&shutdown).await;
    assert!(outcomes.get(&hs).is_some_and(Result::is_ok), "{outcomes:?}");
    // The quiet backoff may still skip Carol for a few rounds.
    for _ in 0..20 {
        if paths(&live(&reader, alice, carol, &hs, ACTIVITY_GROUP)).contains(&back.as_str()) {
            return Ok(());
        }
        reader.round(&shutdown).await;
    }
    panic!("the post written while the homeserver was down never arrived");
}

/// Where `seed`'s index holds `author`'s activity from, exclusive: the tail of its newest range.
fn activity_tail(reader: &NookReader, seed: &str, author: &str) -> Option<u64> {
    reader.with_index(seed, |index| {
        let (_, runs) = index?
            .runs_of(author)
            .find(|(key, _)| key.group == ACTIVITY_GROUP)?;
        coverage_of_runs(runs)
            .ok()?
            .last()
            .map(|range| range.tail.0)
    })
}

#[tokio_shared_rt::test(shared)]
async fn the_window_starts_where_the_homeservers_clock_places_it() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.test").expect("static client id is valid");
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client_id.clone()).await?);
    }
    let ids: Vec<String> = sessions
        .iter()
        .map(|session| session.info().public_key().z32())
        .collect();
    let (seed, ann, ben) = (&ids[0], &ids[1], &ids[2]);
    // The seed follows Ann, who follows Ben: read in that order, one hop after the other.
    put(&sessions[0], &format!("{FOLLOWS_PREFIX}{ann}.json")).await?;
    put(&sessions[1], &format!("{FOLLOWS_PREFIX}{ben}.json")).await?;

    // In the homeserver's log, in this order: the seed's post 50 days old, Ann's tag, Ben's post 2 days old, the
    // seed's post 40 days old written now, the seed's post a day old, and Ann's copy of a post 45 days old.
    let day = 86_400_000_000;
    let now = now_micros();
    let ancient = post_path(now - 50 * day);
    let tag = "/pub/social/v1/tags/TAGID0000002";
    let ben_post = post_path(now - 2 * day);
    let backdated = post_path(now - 40 * day);
    let recent = post_path(now - day);
    let copy = post_path(now - 45 * day);
    put(&sessions[0], &ancient).await?;
    put(&sessions[1], tag).await?;
    put(&sessions[2], &ben_post).await?;
    put(&sessions[0], &backdated).await?;
    put(&sessions[0], &recent).await?;
    put(&sessions[1], &copy).await?;

    let client = Arc::new(PubkyHomeserverClient::new(
        Arc::new(pubky.clone()),
        1024 * 1024,
    ));
    let reader = NookReader::new(client, ReaderOptions::default(), 2);
    reader.add_user(UserIndex::empty(seed)).await;
    let (_stop, shutdown) = watch::channel(false);
    let outcomes = reader.round(&shutdown).await;
    assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");

    // Read first, the seed's own dates place the start at their 40-day-old post. Once the start moves lower, they are
    // read on from it, so the post the start sat on is read too.
    let seed_posts = live(&reader, seed, seed, &hs, ACTIVITY_GROUP);
    assert_eq!(paths(&seed_posts), [backdated.as_str(), recent.as_str()]);
    // Ann, read down to that start, keeps the copy written above it, an old date at a new cursor.
    // Ben's post, 2 days old below it, proves the log there is inside the window: the start moves down to the
    // 50-day-old post, and Ann is read on below the old start to it, which brings her tag.
    let ann_activity = live(&reader, seed, ann, &hs, ACTIVITY_GROUP);
    assert!(
        paths(&ann_activity).contains(&copy.as_str()),
        "{ann_activity:?}"
    );
    assert!(paths(&ann_activity).contains(&tag), "{ann_activity:?}");
    let ben_posts = live(&reader, seed, ben, &hs, ACTIVITY_GROUP);
    assert_eq!(paths(&ben_posts), [ben_post.as_str()]);
    // Everyone stopping at the start stops at the same cursor; Ben, whose own dates are inside the window, reads on
    // to his stream start.
    let start = activity_tail(&reader, seed, seed);
    assert!(start.is_some_and(|start| start > 0), "{start:?}");
    assert_eq!(activity_tail(&reader, seed, ann), start);
    assert_eq!(activity_tail(&reader, seed, ben), Some(0));
    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn a_window_read_cut_short_is_read_on() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.test").expect("static client id is valid");
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client_id.clone()).await?);
    }
    let keys: Vec<PublicKey> = sessions
        .iter()
        .map(|session| session.info().public_key().clone())
        .collect();
    let (seed, ann) = (keys[0].z32(), keys[1].z32());
    put(&sessions[0], &format!("{FOLLOWS_PREFIX}{ann}.json")).await?;
    // Ann's tag, then two posts inside the window: her dates keep her read going to her stream start.
    let day = 86_400_000_000;
    let tag = "/pub/social/v1/tags/TAGID0000003";
    let posts = [
        post_path(now_micros() - 3 * day),
        post_path(now_micros() - day),
    ];
    put(&sessions[1], tag).await?;
    for post in &posts {
        put(&sessions[1], post).await?;
    }

    // Her first read loses its oldest event, the tag: the page is short, and the forward check finds the tag below
    // what was read, so her window stops above it.
    let watched = Arc::new(Watched {
        inner: PubkyHomeserverClient::new(Arc::new(pubky.clone()), 1024 * 1024),
        asked: Mutex::new(Vec::new()),
        paths: Mutex::new(Vec::new()),
        down: AtomicBool::new(false),
        cut: Mutex::new(Some(keys[1].clone())),
    });
    let reader = NookReader::new(watched.clone(), ReaderOptions::default(), 2);
    reader.add_user(UserIndex::empty(&seed)).await;
    let (_stop, shutdown) = watch::channel(false);
    let outcomes = reader.round(&shutdown).await;
    assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");
    assert!(
        watched.cut.lock().unwrap().is_none(),
        "the cut read happened"
    );

    // Read on below where it stopped, her window holds the tag and reaches her stream start.
    let activity = live(&reader, &seed, &ann, &hs, ACTIVITY_GROUP);
    assert!(paths(&activity).contains(&tag), "{activity:?}");
    assert_eq!(activity_tail(&reader, &seed, &ann), Some(0));
    Ok(())
}
