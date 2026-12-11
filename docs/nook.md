# Nook

A Nook is an always-on indexer for a few people. It reads the people in each user's circle and writes pointers into
each user's own index, on the user's own homeserver. A client loads that index instead of asking an API or crawling the
network itself.

This page is the short version kept next to the code. [`nook-design.md`](nook-design.md) is the full design, for
anyone starting on the Nook: every part, how it meets pubky-app and the homeserver, running, tests and what's next.
The plan behind the stages is the
[Nook MVP: end-to-end plan](https://claude.ai/artifact/SKo7RR98swpMwM1sftwK7k); when the two disagree, the plan wins and
this page gets fixed.

## What it is, and what it is not

- **A new crate, `nexus-nook`**, in this workspace, built on the `nook` branch.
- **No database.** No Neo4j, no Redis, no `nexus-webapi`, and no post content. A global Nexus already keeps all of
  that. The Nook keeps nothing global: each user's index files are its state.
- **Pointers only.** Every entry is a path, a cursor and a content hash. A client fetches the file from its author's
  homeserver and checks it against the hash.
- **Not built on the scoped stack.** The scoped indexing PRs (#1142 to #1175) keep their scope in Neo4j, so the Nook
  takes their rules, not their code. They stay open as drafts; whether they are reworked on top of the Nook is a later
  decision.

## How the parts fit

```
 pubky-app (Chris's local index)          nexus-nook
 ├─ signs the user in                     ├─ enrollment: its own grant flow, one per user
 ├─ offers the Nook, shows its link       ├─ index store: each user's files, in memory
 ├─ loads hot, packs and deltas           ├─ circles: 2 hops of follows, plus a reverse map
 ├─ writes d/<device>                     ├─ reader: one task per homeserver, 50 people a request
 ├─ pings the people it replies to        ├─ writer: d/nook-<name>, folds hot and packs under the lock
 └─ receives pings when no Nook runs      └─ inbox: fetches and acknowledges pings while it holds the lock
               │                                       │
               └────► the user's homeserver ◄──────────┘
                      /priv/app.pubky/v1/index/  6/gbb13a/, indexer.lock, .inbox
```

1. **Enroll.** After sign-in, the app asks the Nook for an enrollment link (`POST /enroll`). The user approves it in
   Pubky Ring (on a testnet, `nexus-nook approve` does). The Nook gets `rw` on the user's index folder, which holds the
   indexer lock and the inbox too. If the user revokes that grant, their homeserver refuses it (401 or 403) and the
   Nook stops indexing them and deletes the credential; their files stay theirs.
2. **Read.** The Nook loads the user's index, works out their circle from its follow records, and reads those people's
   events. A person in two users' circles is read once.
3. **Write.** The Nook writes its own delta and folds `hot` and the packs, in the version 6 format. With `leaves = true`,
   when someone the user follows replies to or embeds a post of someone in no circle, the Nook reads that post and
   its author's profile and saves them as pubky-app's leaf scopes (`post:<id>`, `profile`), so a device shows the
   reply with what it answers. A leaf stays while the post pointing at it is inside the 30-day window. Leaves are on
   by default since pubky-app's loader takes them (A1b).
4. **Load.** A device loads the files and fetches what it shows. A device that can't take the indexer lock
   (`indexer.lock`, held by the Nook) only reads the files; one that gets it crawls as it does today.
5. **Strangers.** Someone outside the circle who replies to, reposts or mentions the user pings the user's inbox,
   `/priv/app.pubky/v1/index/` (its marker `.inbox`), with the new post's `pubky://` link as the payload. Whoever
   holds the indexer lock is the one receiver: the Nook long-polls the inbox, reads the sender's 20 newest posts and
   the linked one, saves those that point at the user as leaves (with the sender's profile), and acknowledges the
   ping once the folder holds them. A ping is only a hint (a sender's newer ping replaces the older one). A ping whose
   sender can't be read stays pending and is fetched again, as are pings not acknowledged before a restart.

## The index format

The Nook writes Chris's version 6 format, unchanged, specified in pubky-app's `docs/saved-index-format.md`
([pubky-app#3324](https://github.com/pubky/pubky-app/pull/3324)):

```
/priv/app.pubky/v1/index/6/gbb13a/
  hot           shared: members, homeserver marks, pack directory, recent activity
  p/<S>/<b>     shared: pack b of S
  d/<writer>    one per writer; the Nook's is d/<nook id>
```

- It writes only its own delta freely. `hot` and the packs change by a fold, under the homeserver's WebDAV lock on
  `hot`.
- Two copies of an entry combine as pubky-app's `merge.ts` does: the higher cursor wins, and a tombstone hides older
  records.
- Records carry a 16-byte hash and no `data`. The budget is 8 MB per user; over it, leaves go first.
- Leaves sit in the same files as the circle: in `hot` while it holds the whole index, else in the pack of their
  author's key. Their authors are never written as members.
- Encryption is the last stage: it needs `e` in both grants and the SDK's per-path keys on both sides.

## Where state lives

| State                               | Where                                          | If lost                     |
| ----------------------------------- | ---------------------------------------------- | --------------------------- |
| Pointers, members, hops             | the user's index files on their homeserver     | nothing: it is the source   |
| Where to resume reading each person | run heads and homeserver marks in those files  | nothing: reloaded with them |
| Circles and the reverse map         | memory, rebuilt from the files                 | rebuilt at start            |
| Grant credentials                   | a file per user, encrypted with the Nook's key | users enroll again          |

## What it takes from Nexus

- The key-based reader in `nexus-hs-reader`, a crate with no database that the watcher reads through too:
  `HomeserverClient` and `HsStreamEvent` for `/events-stream`, a grouped read of up to 50 users per request, the
  key-based loop, and the user and homeserver backoffs. The loop's three lookups (who a homeserver serves, where each
  user resumes, whether a user is still read there) are traits: the watcher answers them from Neo4j and Redis, the Nook
  from its users' index files.
- `pubky-social-specs`, to tell a follow, reply, mention or tag from its path.
- The `[stack.net]` config and testnet wiring.

## Repos and branches

| Repo             | Base branch             | Made from                                            |
| ---------------- | ----------------------- | ---------------------------------------------------- |
| pubky-nexus      | `nook`                  | `main`                                               |
| pubky-homeserver | `nook-hs`               | Sev's `feat/homeserver-inbox` (pubky-homeserver#890) |
| pubky-app        | `kifen/nook-on-indexer` | Chris's `feat/indexer` (pubky-app#3275)              |

Every PR targets its repo's base branch, one PR open at a time per repo. The Rust SDK (`pubky`, `pubky-common`,
`pubky-testnet`) is pinned to a commit of `nook-hs`, the only branch with the inbox, until it is released. pubky-app
needs the JavaScript SDK built from the same commit for the inbox.

## Stages

Each stage ends with something that runs. The first demo is the end of stage 4, the full demo the end of stage 5.

| Stage        | PRs                                                            | Done when                                                           |
| ------------ | -------------------------------------------------------------- | ------------------------------------------------------------------- |
| 1 Foundation | N1 this page; N2 crate skeleton; N3 version 6 format in Rust   | the Nook runs on a testnet and reads and writes files the app reads |
| 2 Read       | N4 index store and circles; N5 grouped reader                  | its index matches what the app's indexer builds for the same user   |
| 3 Write      | N6 writer and fold; N7 scheduler; N7b aims; N7c leaves         | a cleared device loads the user's feed from the Nook's files        |
| 4 Enroll     | N8 enrollment; pubky-app A1 enrollment and A1b Nook-aware sync | sign-in, approval and loading run end to end                        |
| 5 Inbox      | pubky-app A2 inbox; N9 inbox source; N10 full-loop test        | a stranger's reply reaches the user and survives a Nook restart     |
| 6 Encryption | pubky-app A3 sealing; N11 Nook sealing                         | the full demo runs with every file sealed                           |

## Running it locally

1. A homeserver testnet from a `nook-hs` checkout:
   `PUBKY_TESTNET_DATABASE_URL=<postgres url> cargo run -p pubky-testnet -- persist ./nook-testnet-data`.
2. The Nook: `cargo run -p nexus-nook -- run --config nexus-nook/nook.example.toml`.
3. pubky-app on `kifen/nook-on-indexer`, pointed at the testnet and at the Nook (`PUBKY_RUNTIME_NOOK_URL`).
4. Enroll from the app's Network page, approving with `nexus-nook approve` on a testnet. See
   [`nook-design.md`](nook-design.md#configuration-and-running) for the details.

No Neo4j or Redis is needed for the Nook.
