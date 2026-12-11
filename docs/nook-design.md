# Nook design

The Nook is an always-on indexer for a few people with no database. It reads the people in each enrolled user's circle
and writes the user's index into the user's own homeserver, in the saved index format pubky-app reads. A device then
loads the user's feed from those files instead of asking an API or crawling the network itself.

This page is the full design, written for someone starting on the Nook: what it is, how each part works, how it meets
pubky-app and the homeserver, how to run and test it, and what's left. [`nook.md`](nook.md) is the one-page summary.
The crate is `nexus-nook`, on the `nook` branch.

- [What the Nook is, and what it is not](#what-the-nook-is-and-what-it-is-not)
- [Words used here](#words-used-here)
- [The parts](#the-parts)
- [The life of a user](#the-life-of-a-user)
- [Enrollment](#enrollment)
- [The index format and the folder](#the-index-format-and-the-folder)
- [Index store and circles](#index-store-and-circles)
- [Reader](#reader)
- [Scheduler and the indexer lock](#scheduler-and-the-indexer-lock)
- [Writer](#writer)
- [Inbox](#inbox)
- [The pubky-app side](#the-pubky-app-side)
- [Where state lives, and what happens when things fail](#where-state-lives-and-what-happens-when-things-fail)
- [Timings and limits](#timings-and-limits)
- [Configuration and running](#configuration-and-running)
- [Code map](#code-map)
- [Tests](#tests)
- [Dependencies and pins](#dependencies-and-pins)
- [Decisions](#decisions)
- [What's next](#whats-next)

## What the Nook is, and what it is not

The problem it solves: a pubky-app device that starts from nothing has to crawl the user's network to build their
feed, and a device that is away misses what happened. Nexus solves that by keeping everyone's graph in Neo4j and Redis
and serving it through an API. The Nook does it per user instead, and keeps the result with the user.

- **No database.** No Neo4j, no Redis, no `nexus-webapi`, no post content. Each user's index files, on their own
  homeserver, are the Nook's state. On its own disk it keeps only its key and the grants users gave it.
- **Pointers only.** Every entry is a path, a cursor and a content hash. A device fetches the file from its author's
  homeserver and checks it against the hash.
- **For a few people.** It indexes the users who enrolled with it, and reads only the people in their circles.
- **The same format as pubky-app.** It writes Chris's version 6 saved index format (pubky-app#3275), unchanged, so a
  file the Nook writes and a file a device writes are interchangeable.
- **Not built on the scoped indexing stack.** The scoped indexing PRs (#1142 to #1175) keep their scope in Neo4j, so
  the Nook takes their rules, not their code.

## Words used here

| Word | Meaning |
| --- | --- |
| Seed | The user whose index it is: hop 0 of their circle |
| Circle | The seed, the people they follow (hop 1), and the people those follow (hop 2). `HOPS = 2` |
| Member | A person in the circle. A file lists its members with their hop and homeserver |
| Group | A kind of data: `graph` (follows, profile) or `activity` (posts, tags). The social folder holds both |
| Scope | One author's data of one group, or a leaf (`post:<id>`, `profile`) |
| Run | A contiguous range of one scope's events, from a start cursor to an end cursor, with its entries |
| Entry | A record (a path written, with its content hash) or a tombstone (a path deleted) |
| Cursor | A position in a homeserver's event log. Higher is later |
| `hot` | The shared file every writer folds into: members, marks, the pack directory and recent activity |
| Pack | A shared file holding the scopes of authors whose keys fall in one range, once `hot` is too big |
| Delta | One writer's own file of changes the shared files don't hold yet: `d/<writer id>` |
| Fold | Merging the deltas into `hot` and the packs, under `hot`'s lock |
| Leaf | A post or profile of someone outside every circle, saved because it points at the seed or the circle points at it |
| Writer id | The name of a writer's delta. The Nook's is set in its config (`nook-demo`, `nook-local`) |
| Indexer lock | A WebDAV lock on `/priv/app.pubky/v1/index/indexer.lock`. Its holder is the user's indexer |
| Inbox | A homeserver feature (pubky-homeserver#890): anyone can send a small ping into a folder of the user's |
| Ping | An inbox message. pubky-app sends one with a new post's `pubky://` link to each person the post is aimed at |
| Grant | A scoped credential a user approves in Pubky Ring. The Nook's covers `/priv/app.pubky/v1/index/` read-write only |

## The parts

```
 pubky-app (Chris's local indexer)         nexus-nook
 ├─ signs the user in                      ├─ enroll: POST /enroll, grant flow, stored credentials
 ├─ "Connect a Nook": shows its link       ├─ store: each user's index in memory, circles, reverse map
 ├─ loads hot, packs and deltas            ├─ reader: one task per homeserver, up to 50 people a request
 ├─ reads only, while the Nook holds       ├─ scheduler: when to write each folder; holds indexer locks
 │  the indexer lock                       ├─ writer: d/<writer id>, folds hot and packs under the lock
 └─ pings the people a post is aimed at    └─ inbox: fetches and acknowledges pings while it holds the lock
               │                                        │
               └─────► the user's homeserver ◄──────────┘
                       /priv/app.pubky/v1/index/
                         6/gbb13a/hot, p/…, d/…   indexer.lock   .inbox
```

One process runs these tasks (`Nook::run` in `lib.rs`):

1. **Check the homeserver** named in the config (`GET /info`). It warns, without stopping, when the inbox or WebDAV
   locks are missing.
2. **Build the indexing**: the reader, the writer, the scheduler and the inbox receivers (`Indexing::new`).
3. **Open the credentials** in the data directory, then **restore** every stored user: each is loaded and indexed
   again from their stored grant.
4. **Serve `POST /enroll`** on the configured address, and retry failed users every minute.
5. Run until Ctrl-C, then stop every task.

## The life of a user

1. **Enroll.** The app asks the Nook for a link and shows it as a QR code. The user approves it in Pubky Ring. The
   Nook gets a session on the user's homeserver scoped to their index folder, stores it encrypted, and starts
   indexing them.
2. **Load.** The Nook reads the user's existing folder (`hot`, packs, every writer's delta) and merges it. A new
   user's folder is empty; a user a device has indexed before brings everything the device wrote.
3. **Circle.** From the follow records in the index it works out the circle and adds its people to the reverse map
   (person → the users whose circle holds them).
4. **Read.** It reads every person in the circle from their homeserver. A person seen for the first time is caught
   up; after that, new events come from the key-based loop. Each event goes into the index of every user whose circle
   holds its author. A person in two circles is read once.
5. **Write.** A few seconds after a change near the user, the scheduler has the writer save it: a delta, or a fold
   into `hot` and the packs.
6. **Lock.** The scheduler takes and refreshes the user's indexer lock. A device that sees it held only reads the
   folder.
7. **Inbox.** While it holds the lock, the Nook receives the user's pings: a stranger's reply, repost or mention is
   saved as a leaf.
8. **Restart.** The stored grant brings the user back with no new approval. Reading resumes from the cursors in the
   files; pings not yet acknowledged are fetched again.
9. **Revoke.** If the user revokes the grant, their homeserver answers 401 or 403. The Nook stops indexing them and
   deletes the credential. Their files stay theirs.

## Enrollment

Code: `enroll/mod.rs`, `enroll/http.rs`, `enroll/credentials.rs`.

- **The endpoint.** `POST /enroll` answers `{"url": "<pubkyauth link>"}`. Any origin may call it, since pubky-app runs
  in the browser on its own origin. Showing a link gives nothing away: it only asks the user for a grant to the Nook.
- **The link.** A `pubkyauth://signin_grant` request with the client id `nook`, the capability
  `/priv/app.pubky/v1/index/:rw`, a relay (`httprelay.pubky.app/inbox`, or the testnet's), the Nook's public key and a
  one-time secret that encrypts the answer. The one folder holds the index, the indexer lock and the inbox, so this one
  capability covers everything the Nook does.
- **Waiting.** The Nook waits on the relay for each link up to `APPROVAL_WAIT` (10 minutes), then drops it ("An
  enrollment link expired", at debug level). At most `MAX_PENDING` (32) links wait at once, and
  `MAX_PENDING_PER_CALLER` (4) per caller address. Behind a reverse proxy every caller counts as the proxy.
- **On approval.** The session is checked to belong to the user it names, the credential is stored, and the user is
  added to the indexing. Enrolling again only replaces the stored credential.
- **Credentials.** One file per user, `grants/<user>`, encrypted with the Nook's key `nook.key` (32 random bytes made
  at the first start), both readable by the Nook's OS user only. Losing either means users enroll again; their folders
  are not touched.
- **Restore and retry.** At start every stored user is indexed again (`Enroller::restore`, logged as `Nook ready
  restored=<n>`). A user whose indexing fails, at enrollment or at a restart, is retried every `RETRY_EVERY` (60 s).
- **Revocation.** A 401 or 403 from the user's homeserver drops the user at once (`Scheduler::take_revoked`) and
  deletes their credential.
- **Dev approval.** On a testnet, `nexus-nook approve --config <file> --secret-file <key> <link>` approves a link as
  the user whose secret key is in the file, standing in for Pubky Ring.

## The index format and the folder

Code: `index/`. The format is specified in pubky-app's `docs/saved-index-format.md` (pubky-app#3324); pubky-app's code
is the reference, and `index/` follows it check for check: `indexFile.ts` (`decode.rs`, `encode.rs`), `merge.ts`
(`merge.rs`) and `savedIndex.layout.ts` (`layout.rs`).

```
/priv/app.pubky/v1/index/
  indexer.lock          the indexer lock
  .inbox                the inbox marker, made when the inbox is opened
  6/gbb13a/             format version 6, the folder of the groups graph and activity
    hot                 shared by every writer
    p/<S>/<b>           shared: pack b of S
    d/<writer>          one per writer, written only by it
```

- **The folder name** is `g` plus a short hash of the sorted group names (`folder_of(["graph", "activity"])` gives
  `gbb13a`).
- **Decoding refuses the whole file** when any field is wrong, as pubky-app's `decodeIndexFile` does. A file any
  program may have written is never half-trusted.
- **Encoding** writes the positional layout pubky-app writes, key table in the same order, so the bytes match the
  app's for the same model. `tests/app_fixtures.rs` checks this against files pubky-app wrote.
- **Merging.** Every file is a set of valid runs, so any set of files merges into a truthful index: a missing or old
  file loses information, never makes the index wrong. Of two copies of an event the higher cursor wins, and a
  tombstone hides older records.
- **No record data.** The Nook writes pointers only. A record read with data keeps its hash and loses the data.
- **Leaves** sit in the same files as the circle: in `hot` while it holds the whole index, else in the pack of their
  author's key. Their authors are never written as members.

## Index store and circles

Code: `store/`.

- **Loading a user** (`UserIndex::load`, as pubky-app's `savedIndex.ts`): read `hot`, the packs its directory names,
  and every writer's delta, then merge. A missing file is skipped. A file that fails to fetch is left for the next
  load. A file that doesn't decode, belongs to another seed, holds other groups or contradicts what is already merged
  is refused whole, as the app refuses it. The load reports what it applied, refused and left pending.
- **Reaching the folder** (`store/files.rs`): through the user's session on their homeserver, or a map in memory in
  tests.
- **Circles** (`store/circles.rs`, as the app's crawl, `nextHop` and `linksOf`): hop 0 is the user, hop 1 whom they
  follow, hop 2 whom those follow, from the follow records in the index.
- **The reverse map** (`store/mod.rs`): each person → the users whose circle holds them. It tells the reader whose
  index an event goes into.

## Reader

Code: `reader/`. The largest part, about 3,500 lines.

- **The loop.** The key-based loop from `nexus-hs-reader`, the crate the watcher uses too: one task per homeserver, up
  to 50 people per request, quiet people read less often, a failing homeserver backed off. Its three lookups come from
  memory, filled from the users' saved indexes: who a homeserver serves (the circle members read there), where a
  person resumes (how far the runs of their scopes reach), and whether a person is still read there.
- **Catch-up.** A person seen for the first time is caught up before the loop reads them, as pubky-app's crawler
  does: follows and profile whole from the start of their stream, posts and tags newest first back to the window's
  start (30 days). Logged as `Caught a person up person=… graph_head=… activity_head=…`.
- **The window's start** (`reader/clock.rs`, as the app's `timeTable.ts`): each homeserver gets a clock built from the
  dates the posts read there claim, keeping the lower envelope of dates by cursor. A post with an old date written
  after the start is in the window, as the app keeps it. A burst of old dates can neither raise nor lower the start.
- **Events to runs** (`reader/runs.rs`): per group and per path, the event with the highest cursor. A PUT is a record
  with its content hash, a DEL a tombstone.
- **Urgency.** A change by the user or someone they follow is noted `Soon`; one further out, `Later`.
- **Aims (N7b).** After each round, the bodies of new posts and tags from people two hops or more out are read, and
  one that replies to, reposts or mentions the user is noted `Soon`, so it reaches the folder in seconds instead of
  minutes.
- **Leaves (N7c).** With `leaves` on (the default), when someone the user follows replies to or embeds a post of
  someone in no circle, that post is read with its author's profile into the user's leaves. Leaves are never read
  again: a device fetches a post's newer versions when it shows it. A leaf stays while the post pointing at it is in
  the 30-day window.
- **Pings (N9).** `NookReader::take_ping` reads the sender's 20 newest post events (`PING_POSTS`) and the post the
  ping names, and saves as leaves those that reply to, embed or mention the user, each with the sender's profile. A
  sender in the user's circle is skipped: the circle reads them anyway. Any failed read is an error, which leaves the
  ping to try again.

## Scheduler and the indexer lock

Code: `schedule.rs`.

- **When a folder is written.** The reader notes, per user, that their index gained entries and how soon the folder
  should have them. The scheduler flushes a user's folder 3 s after a `Soon` change, 5 minutes after a `Later` one,
  and otherwise only checks hourly whether their delta is due to fold, which writes nothing until it is. Up to 4
  flushes run at once, one per user at a time. With reading every 5 s, a change near a user reaches their folder
  within about 10 s of being written.
- **The indexer lock** is a WebDAV lock on `/priv/app.pubky/v1/index/indexer.lock`, 30 s, refreshed every 15 s. Its
  holder is the user's indexer: a device that sees it held reads the folder instead of crawling. Logged as `Indexer
  lock … state=Held`.
- **Letting go.** While reading the user's own homeserver fails, the Nook lets the lock go so a device takes over.
- **The lock is not needed to write.** The Nook's delta is its own, and a fold takes `hot`'s lock. The indexer lock
  says who indexes and who receives the inbox.

## Writer

Code: `writer/`.

- **The delta.** The Nook writes `d/<writer id>` with what the shared files lack (`writer/known.rs` tracks what they
  hold, by cursor range). Logged as `Folder written … flushed=Delta`.
- **The fold.** Once the delta outgrows 48 KB, its oldest change is a day old, or the folder has no `hot`, the writer
  folds: it locks `hot`, takes in `hot`, the packs the unfolded deltas touch and every other writer's delta, writes each
  pack under the pack's own lock, then `hot` naming the deltas it folded, and deletes deltas folded long ago. Logged as
  `Folded … shards=… bytes=… deltas=…` then `Folder written … flushed=Folded`.
- **Packs.** `hot` holds the whole index up to 1 MB; past that, authors spread over packs by key range, 4 at first.
  When packs average over 512 KB their number doubles; under 128 KB it halves, down to 4. With packs, `hot` still
  keeps the recent activity of hops 0 and 1, for a device's first screen.
- **Never write over what can't be read.** Every file is decoded again before it is written, and a file the Nook
  can't read is never written over: the fold stops and the delta keeps the changes. A bad `hot` would otherwise stop
  every fold of the folder for good.
- **Budget** (`writer/budget.rs`, as the app's `fitToBudget`): 8 MB per user. Over it, leaves go first, then each
  hop's windowed scopes lose their older half, farthest hop first, the seed's last. Follows and profiles are never
  trimmed. This trims what is written, never the index in memory.

## Inbox

Code: `inbox.rs`, plus `NookReader::take_ping`. Needs the homeserver inbox, pubky-homeserver#890.

- **Where.** The inbox is the index folder itself, `/priv/app.pubky/v1/index/`, so the Nook's one grant covers it.
  Opening it creates the `.inbox` marker. pubky-app's grant already lets every user send to it.
- **Who receives.** Whoever holds the indexer lock is the user's one receiver: the Nook while it runs, else the device
  holding the lock (A2b, after the MVP).
- **The loop**, per user, while the Nook holds their lock: open the inbox (`Inbox open`), long-poll for pings (25 s
  per fetch, the homeserver's maximum), hand each ping to `take_ping`, and acknowledge it once the folder holds what it
  saved (`Pings acknowledged … pings=<n>`). A ping with nothing behind it is acknowledged at once. A ping whose sender
  can't be read stays pending and is fetched again every 60 s. A user whose lock the Nook doesn't hold is looked at
  again every 5 s.
- **No cursor.** Pings not acknowledged are fetched again, after a restart too. Handling one twice saves nothing
  twice.
- **A ping is a hint.** Its payload is the new post's `pubky://` link, but a sender's newer ping replaces the older
  one, so the Nook reads the sender's 20 newest posts, not just the one named. A payload it can't parse is ignored and
  the ping still handled.

## The pubky-app side

pubky-app's work is on `kifen/nook-on-indexer`, built on Chris's local indexer (pubky-app#3275).

- **Connect a Nook** (Network page, the "Nook" card): asks the Nook (`PUBKY_RUNTIME_NOOK_URL`) for a link, shows it as
  a QR code with a copy button, and polls the folder until a Nook writer folded it: then the card shows "Nook on" and
  "<writer> keeps your saved copy".
- **Loading.** A device loads `hot`, the packs and the deltas and starts from them, then catches up on what changed.
- **Nook-aware sync (A1b).** When the indexer lock is held by someone else, the device only reads the folder and syncs
  nothing of its own. The Network page's status then reads "Up to date · Your Nook".
- **Sending pings (A2a, `services/inbox/inbox.ts`).** After a post is written, the app pings each person it is aimed
  at: the author of the post it replies to, of the post it reposts, and everyone it mentions (`pubky<key>` or
  `pk:<key>`), never the author. Per author and recipient, the first ping goes at once, then at most one every 15 s;
  posts made in between go in one trailing ping carrying the newest link. A failed send is tried 4 times in all, waiting 2,
  4 and 8 s between tries, and gives up early when a newer post already waits for the window's end. Each ping is bound to the session that wrote its post, so one queued before a sign-out or an account
  switch is dropped, never sent under another account. Sending never fails the post.
- **Showing strangers' posts (A2a).** The app's view builds replies, reposts and mentions from members' records, so a
  leaf alone would show nowhere. A non-member's post now links where it aims at the seed (a reply to or repost of the
  seed's post, or a mention of them). A device reading the Nook's files drops leaf runs on purpose (their marks could
  look like a restore), and instead fetches each leaf the files name once, as when a post is opened.
- **JS SDK.** Vendored as a tarball built from `nook-hs` at the pinned commit, until a release has the inbox.

## Where state lives, and what happens when things fail

| State | Where | If lost |
| --- | --- | --- |
| Pointers, members, hops | the user's index files on their homeserver | nothing: it is the source |
| Where to resume reading each person | run ends and homeserver marks in those files | nothing: reloaded with them |
| Circles and the reverse map | memory, rebuilt from the files | rebuilt at start |
| Grant credentials | `grants/<user>`, encrypted with `nook.key` | users enroll again |
| Pending pings | the user's inbox on their homeserver | nothing: fetched again |

| Failure | What happens |
| --- | --- |
| The Nook stops or crashes | Devices see the lock lapse and index themselves. At restart, stored users are restored and reading resumes from the files; missed posts and pings are picked up |
| A circle member's homeserver is down | That homeserver is backed off; everyone else keeps being read |
| The user's own homeserver fails | The Nook lets the indexer lock go so a device takes over |
| The user revokes the grant | 401 or 403: the user is dropped and the credential deleted |
| A file in the folder doesn't decode | Refused whole at load; never written over; a fold stops and the delta keeps the changes |
| A ping's sender can't be read | The ping stays pending and is fetched again every 60 s |
| The homeserver has no inbox (production today) | Logged at start; indexing works, opening the inbox fails and is retried |

## Timings and limits

| What | Value | Where |
| --- | --- | --- |
| Circle depth | 2 hops | `lib.rs` `HOPS` |
| Read round | every 5 s | `Indexing::options` |
| Write after a change near the user / further out | 3 s / 5 min | `Indexing::options`, `ScheduleOptions` |
| Idle fold check | hourly | `ScheduleOptions::idle` |
| Flushes at once | 4 | `ScheduleOptions::concurrency` |
| Indexer lock | 30 s, refreshed every 15 s | `ScheduleOptions` |
| History window | 30 days | `ReaderOptions::window_days` |
| Largest file fetched | 1 MB | `lib.rs` `MAX_FILE_BYTES` |
| Budget per user | 8 MB | `WriterOptions::budget` |
| `hot` before packs | 1 MB | `WriterOptions::hot_max_bytes` |
| Fold the delta at | 48 KB, or its oldest change a day old | `WriterOptions::delta_fold_bytes` |
| Enrollment link wait | 10 min | `enroll` `APPROVAL_WAIT` |
| Links waiting, total / per caller | 32 / 4 | `MAX_PENDING`, `MAX_PENDING_PER_CALLER` |
| Retry a failed user | every 60 s | `RETRY_EVERY` |
| Inbox fetch wait | 25 s | `inbox.rs` `FETCH_WAIT` |
| Posts read per ping | 20 | `PING_POSTS` |
| App: pings per author and recipient | 1 per 15 s, trailing ping | pubky-app `PING_WINDOW_MS` |

## Configuration and running

The Nook is one binary with two commands:

```bash
nexus-nook run --config <file>                                   # run until Ctrl-C
nexus-nook approve --config <file> --secret-file <key> <link>    # testnets: approve a link as a user
```

The config (`nexus-nook/nook.example.toml`):

| Field | Meaning |
| --- | --- |
| `writer_id` | The Nook's delta name, `d/<writer_id>`: 1 to 64 of `A-Z a-z 0-9 _ -` |
| `data_dir` | Where `nook.key` and `grants/` live |
| `homeserver` | The homeserver checked at start |
| `listen` | Where `POST /enroll` listens; default `127.0.0.1:7878` |
| `leaves` | Save outsiders' posts as leaves; default `true`. Off, inbox pings save nothing |
| `[net] testnet` | Join a local testnet (its pkarr relay, DHT bootstrap and HTTP relay) instead of mainnet |
| `[net] testnet_host` | The testnet's host; `localhost` when unset |

With no `[net]` section the Nook joins mainnet. Logs go through `tracing`: `RUST_LOG=warn,nexus_nook=debug` shows the
Nook's whole story (enrollment, catch-ups, writes, folds, locks, pings) without the SDK's chatter.

**Running locally**, everything on one machine:

1. A homeserver testnet with the inbox, from a `pubky-homeserver` checkout on `nook-hs`:
   `cargo run -p pubky-testnet -- persist ./nook-testnet-data` (it needs a Postgres, as the watcher's tests do).
2. The Nook: `cargo run -p nexus-nook -- run --config nexus-nook/nook.example.toml`.
3. pubky-app on `kifen/nook-on-indexer`, pointed at the testnet and at the Nook with `PUBKY_RUNTIME_NOOK_URL`, and
   `PUBKY_RUNTIME_INDEXER_SOURCES=local` to read no Nexus. Delete `.next` before building: a stale cache keeps an old
   SDK.
4. Enroll from the app's Network page ("Connect a Nook"), approving with `nexus-nook approve` since Pubky Ring only
   talks to mainnet.

**On mainnet** the same binary runs with a config naming the production homeserver and no `[net]` section. Production
homeservers have no inbox yet: the Nook warns at start and everything else works.

## Code map

```
nexus-nook/
  nook.example.toml        every config field
  src/
    main.rs                the CLI: run, approve
    lib.rs                 Nook::run, Indexing (reader + scheduler + inbox), the timings
    config.rs              the TOML config
    homeserver.rs          GET /info: the features the Nook relies on
    enroll/
      mod.rs               Enroller: links, approval, restore, retry, revocation
      http.rs              POST /enroll
      credentials.rs       nook.key and grants/<user>
    index/                 the version 6 format
      layout.rs            paths: the folder, hot, packs, deltas, leaf scopes
      model.rs             the file model: members, runs, entries
      decode.rs encode.rs  bytes ↔ model, as indexFile.ts
      merge.rs             combining runs, as merge.ts
      run.rs cursor.rs …   runs, cursors, hashes
    store/
      mod.rs               users' indexes, circles, the reverse map
      user_index.rs        loading one user's folder
      circles.rs           hops from follow records
      files.rs             the folder through a session, or in memory
    reader/
      mod.rs               NookReader: the loop, catch-up, aims, leaves, take_ping
      clock.rs             a homeserver's clock: the window's start
      runs.rs              events → runs
    schedule.rs            Scheduler: when to write, the indexer lock, revocations
    writer/
      mod.rs               Writer: delta, fold, packs
      known.rs             what the shared files already hold
      budget.rs            keeping files within the budget
    inbox.rs               inbox receivers
  tests/                   see Tests
```

## Tests

```bash
# All of them, as CI runs them (needs the Postgres the testnet uses):
TEST_PUBKY_CONNECTION_STRING=postgres://test_user:test_pass@localhost:55432/postgres \
  cargo nextest run -p nexus-nook
# One file, one test at a time (testnet tests share fixed resources):
cargo test -p nexus-nook --test loop_testnet -- --test-threads=1
```

CI runs `cargo nextest run -p nexus-nook` on every PR (`.github/workflows/test.yml`). Each testnet test starts a
homeserver that leaves a `pubky_test_*` database in that Postgres; drop them after local runs.

| File | Covers |
| --- | --- |
| `format.rs` | The codec against pubky-app's own vectors: the spec's example and `indexFile.test.ts`'s cases |
| `app_fixtures.rs` | Files pubky-app wrote, read here; files written here, saved for pubky-app to read (`--ignored`) |
| `index_store.rs`, `index_store_testnet.rs` | Loading folders: any subset of files, bad files refused whole, circles and the reverse map (N4) |
| `reader_testnet.rs` | A person in two circles read once, quiet people read less, a dead homeserver backed off (N5) |
| `writer.rs`, `writer_testnet.rs` | Deltas, folds, packs, files never written over; through a real session (N6) |
| `schedule.rs`, `schedule_testnet.rs` | Write soon, later or never; the indexer lock; dropping a revoked user (N7, N8b) |
| `aims_testnet.rs` | A reply from two hops out reaches the folder within about 15 s (N7b) |
| `leaves_testnet.rs` | An outsider's post the circle replies to, saved as a leaf with its author's profile (N7c) |
| `enroll_testnet.rs` | Enroll through `POST /enroll`, restore after a restart, retry, revocation (N8, N8b) |
| `inbox_testnet.rs` | A stranger's reply by ping saved and acknowledged; a device receives once the Nook stops (N9) |
| `loop_testnet.rs` | The whole MVP loop: sign in, enroll, write, a new device, a stranger by inbox, a restart losing nothing (N10) |
| `startup.rs`, `v6_testnet.rs` | Startup against a real homeserver; v6 files both ways through it (Stage 1) |
| `stage2_testnet.rs`, `stage3_testnet.rs` | Ignored cross-checks with pubky-app's `stage2.test.ts` and `stage3.test.ts`, run by hand |

On the pubky-app side, `cypress/e2e/local-index/nook.cy.ts` runs against a real Nook: enroll from the Network page and
a cleared device loading the feed from the Nook's files, then a stranger's reply, pinged by their app, saved and shown
in the thread. It is left out of the app's CI because it needs a running Nook.

## Dependencies and pins

- **`nexus-hs-reader`**: the key-based reader with no database that the watcher uses too (`HomeserverClient`,
  `HsStreamEvent`, the grouped read, the loop and its backoffs). The Nook answers its three lookups from memory.
- **`pubky-social-specs`**: to tell a follow, reply, mention or tag from its path and body.
- **The Rust SDK** (`pubky`, `pubky-common`, `pubky-testnet` and the test crates) comes from pubky-homeserver's
  `nook-hs` branch, pinned to commit `f5ed6cb`, through `[patch.crates-io]` in the workspace `Cargo.toml`. `nook-hs`
  is Sev's pubky-homeserver#890 (`feat/homeserver-inbox`) as of that commit, with nothing added; #890 has moved on since.
  It keeps version 0.18.0, so the rest of the workspace builds unchanged.
- **pubky-app's JS SDK** is a tarball built from the same commit, vendored in the app.

| Repo | Base branch | Made from |
| --- | --- | --- |
| pubky-nexus | `nook` | `main` |
| pubky-homeserver | `nook-hs` | Sev's `feat/homeserver-inbox` (pubky-homeserver#890) |
| pubky-app | `kifen/nook-on-indexer` | Chris's `feat/indexer` (pubky-app#3275) |

## Decisions

The reasoning behind the choices a newcomer is most likely to question.

- **Pointers, not content.** A Nook that kept content would be a small Nexus. Pointers with hashes are enough for a
  device to fetch and verify, and keep the user's folder small.
- **The app's format, unchanged.** The Nook and devices write the same folder, merged by the same rules, so either can
  index and the other picks up where it left off. The Rust code mirrors the app's TypeScript check for check, and
  cross-check tests hold them together.
- **Every file is a set of valid runs.** Any subset of files merges into a truthful index, so a missing, stale or
  refused file can lose information but never make the index wrong. Locks keep work from being lost, never truth.
- **One grant, one folder.** The index, the indexer lock and the inbox all live under `/priv/app.pubky/v1/index/`, so
  the Nook asks for read-write there and nothing else.
- **The indexer lock picks the receiver.** No separate receiver lock: whoever indexes the user receives their pings.
  The inbox spec advises one receiver per inbox.
- **A ping is a hint.** Senders can be throttled and a newer ping replaces an older one, so the receiver reads the
  sender's recent posts and keeps what points at the user, instead of trusting the payload alone.
- **Acknowledge once saved, keep no cursor.** A ping is acknowledged only once its posts are in the folder. Anything
  not acknowledged comes back, so a crash loses nothing and nothing is saved twice.
- **Pings for replies, reposts and mentions only.** Follows and tags from strangers wait: nothing on the receiving side
  would show them yet.
- **Strangers stay out of the circle.** Their posts are leaves: no member entry, read once, trimmed first, gone after
  30 days.
- **Pings are not cancelled at sign-out.** Each ping is bound to its session and dropped when that session ends; a
  sign-out hook that cancelled them broke sign-in (pubky-app#3371).
- **The demo runs the inbox on a testnet.** Production homeservers don't have the inbox until #890 ships.

## What's next

| Item | Why it matters |
| --- | --- |
| A2b: a device receives pings when no Nook runs | Today only the Nook receives; the app checks the indexer lock but doesn't take it |
| Stage 6: encryption (pubky-app A3, Nook N11) | The index files are private-path but unencrypted. Sealing needs `e` in both grants and the SDK's per-path keys |
| Move to a released SDK | Once #890 ships. #890 has since merged SDK 0.19 and 0.20, which remove cookie sign-in (#870) and rename child grants to parent app (#893, #895): re-pinning means adopting those changes, in the Nook and the app |
| Re-pin pubky-app's session-store contract | The vendored JS SDK's session database is version 2, so 5 cases of `session-store.contract.test.ts` are skipped |
| Pings from child grants | Senders on a child grant can't ping yet (pubky-homeserver#887) |
| Follows and tags from strangers | Not pinged yet; the app has nothing to show them with |
| App pings survive a reload | Failed sends retry in memory only |
| Running a Nook as a service | One process, a small data folder, a public `POST /enroll` behind a proxy: per-caller limits count the proxy as one caller |
