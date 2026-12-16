# Homeservers: configuration reference

How the watcher finds and indexes homeservers, and the config fields that drive it: the per-user tasks that read every homeserver, the user → homeserver resolution and the event retries.

---

## 1. Background

Nexus indexes every user by their key: each user it reads has a task of their
own, which pulls the user's events from their HS's user-events endpoint,
starting from the user's own cursor. A separate task resolves each user's
currently-published HS from PKDNS/DHT and records it as a
`(:User)-[:HOSTED_BY]->(:Homeserver)` edge, so the indexer knows which users to
pull from which HS.

These run as parallel tasks started in `NexusWatcher::start`; the sections below
group each config field under the task it drives:

- [Section 2: Key-based indexing of every homeserver](#2-indexing-homeservers-key-based)
- [Section 3: User → HS resolution](#3-user--hs-resolution)
- [Section 4: Event retry & backoff](#4-event-retry--backoff--watcherretry)
- [Section 5: Quick reference](#5-quick-reference)

---

## 2. Indexing homeservers (key-based)

Every homeserver is read the same way, including the one that hosts most users:
there is no primary homeserver and no rule that pins one first. Each user's
events are pulled from their HS's `/events-stream` endpoint, from that user's own
cursor (hence "key-based": keyed on each user's pubky). Only the events under
`/pub/pubky.app/` and `/pub/social/` are asked for: what a user's other apps
write is not sent, and costs no read.

A homeserver older than 0.10 reads one path filter of a request, and would send
the events of one of the two folders alone. A homeserver does not publish its
version, so the watcher asks its `GET /info` first: one that answers with its
features is 0.11 or later and is asked for the two folders. Any other is asked
for everything under `/pub/`, the events of other apps being skipped as
received, and is asked `/info` again every 5 minutes. Such a homeserver is
logged once, as a warning.

Each user is read by **their own task**. A user with a lot of new content, or
whose HS is slow or down, holds up nobody else. `UserTaskSupervisor` (task
`user-tasks`) keeps one task running for every user with a `HOSTED_BY` mapping
that is not stale, to an HS that is not blacklisted. There is no limit on the
number of HSs read.

By default there is no limit on how many users are read either. Every bound user
has a task, and a user with a backlog is read again as soon as a read fills
`key_based_events_limit`. A read that finds nothing is one request to the user's
HS. A read that finds events also fetches each event's content from the HS, and
a file's blob, so a full read costs the HS about `key_based_events_limit` + 1
requests, more with files, and each event its Neo4j and Redis writes, on the
connection pools the API shares under `nexusd run`. Anyone can have a key read, by publishing an HS record for it and
calling `PUT /v0/ingest/{user_id}`, so the load on Nexus and on an HS grows with
the number of keys ingested. An HS that abuses this is stopped with
[`external_hs_pk_blacklist`](#external_hs_pk_blacklist--hs-public-key-blacklist),
and the number of users read can be limited with
[`max_user_tasks`](#max_user_tasks).

**The moderator** (`moderation_id`) is read like any other user. A moderator
Nexus does not know is ingested when the watcher starts: its HS is looked up and
the moderator bound to it. When that fails (no HS record, a blacklisted HS, a
failed lookup) the start logs an error and goes on, no takedown is applied, and
the next start tries again. Once bound, a moderator who has been quiet is read
every `user_idle_poll_interval_ms` (5 minutes by default), so a takedown can
wait that long to be applied, and up to `max_backoff_secs` when the reads of the
moderator fail.

Only bound users are read. A user is bound when the resolver
([Section 3](#3-user--hs-resolution)) or the user ingestor (an event referencing
the user, or `PUT /v0/ingest/{user_id}`) records their `HOSTED_BY` edge.

One read of a user fetches at most `key_based_events_limit` events past their
cursor, handles them in order, and stores the cursor of the last one handled.
When the user is read next depends on how that read went:

| The read | Next read |
| --- | --- |
| filled `key_based_events_limit` | at once: more events are waiting |
| found events | after `user_poll_interval_ms` |
| found none | after a wait that doubles with every such read, from `user_poll_interval_ms` up to `user_idle_poll_interval_ms`; any event resets it |
| failed | after a backoff, see [below](#initial_backoff_secs--max_backoff_secs--failed-read-backoff) |

Every wait is made up to a tenth longer, at random, and a task's first read comes
somewhere within one `user_poll_interval_ms`, so users are not all read at the
same moment.

The `homeserver`, `events_limit`, `primary_hs_monitoring_interval_ms` (alias
`watcher_sleep`), `external_hs_monitoring_interval_ms` and
`monitored_homeservers_limit` fields are no longer read: a config file that still
sets them loads, and they are ignored.

**Upgrading from a build that read a homeserver's `/events/` feed.** That build
kept one position for the whole homeserver; this one keeps a cursor per user, and
reads a user with none from their first event. In this order
([migrations.md](migrations.md)):

1. Call `PUT /v0/ingest/{moderation_id}`. The feed applied the moderator's tags
   whether or not Nexus had a user row for the moderator. A moderator with no
   row gets no cursor in step 3 and is then read from their first event: every
   takedown they ever made is applied again, a profile takedown included, which
   removes the profile of a user who has written a new one since. The call does
   nothing for a moderator Nexus already knows.
2. Stop the watcher. A watcher left running moves the feed's position after
   step 3 has read it, and the events it handles from there are handled again by
   the new one: their lines are appended to `/v0/events` a second time and their
   notifications sent again.
3. Run `nexusd db migration run`. The `PrimaryUserCursorsSeed` migration picks
   the homeserver whose bound users have the most trust in sum, then the most
   bound users, gives that homeserver's feed position to every user bound to
   it, then deletes the feed's position. A user bound to no homeserver, or whose
   mapping is stale, gets none: they are read from their first event once they
   are bound.
4. Check in the migration's log that the homeserver it names is the one the
   feed read. If it names another homeserver, it picked that one and still
   counts as done. Do not start the new watcher then: it would read the feed's
   users from their first event. The feed's own position is untouched in that
   case, so the build that reads the feed can be started again and goes on from
   where it stopped.
5. Start the new watcher.

There is no way back once the log says `batch cursor of` the feed's homeserver
`deleted`: a build that reads the feed would then read that homeserver's whole
history again.

*Monitoring:* `watcher.user_tasks.running` (gauge) is the number of user tasks
after the last sync with the graph, the ones told to stop and still finishing a
read included.

### `user_tasks_sync_interval_ms`

> Scheduling interval[^1] at which the users' tasks are brought in line with the
> graph: a task is started for every user newly read (ingested, bound to an HS, or
> whose mapping is live again) and stopped for every user no longer read on its HS
> (mapping stale, moved to another HS, HS blacklisted).

A task told to stop ends after the read it is in. A user is never read by two
tasks from one HS at once: one who comes back before their stopped task has ended
gets a new task at a later sync. A read that panics is logged and counts as a
failed read, see [below](#initial_backoff_secs--max_backoff_secs--failed-read-backoff).

*Tuning:* lower → a newly ingested user is read sooner, at the cost of the graph
queries listing the users (one per HS) more often.

### `max_user_tasks`

> Most users read, each by their own task. Not set by default: every bound user is
> read.

A task takes memory for as long as its user is read, and an account costs nothing
to make, so without a limit the watcher grows with the keys ingested. With
`max_user_tasks` set, at most that many of the users described above are read:

1. the moderator (`moderation_id`) first, whatever its trust: its takedowns are
   events of a user like any other, and stop if it is not read. It takes one of
   the places,
2. then the most trusted (the `trust` the trust rank gives a user, none counting
   as 0),
3. then by user id.

A newly made account has no trust, so it takes no task from a user who is trusted,
until a trusted user follows it: the trust rank gives some trust to every key a
trusted user follows, at its next run. One trusted account can so give a place
ahead of every user without trust to any number of keys. Nothing else gives a
place. The HS a user is on does not: a user is bound to the
HS their own record names, and a record can name any HS. Nor does the age of an
account: the graph keeps no time of a user that a profile write does not move.

Among the users without trust the order is therefore arbitrary but stable: it
favours no account that is older or more used, and a key can be made to come
early in it. **Set a `[trust_rank] seed` with the limit.** Without one no user
carries trust, and the users read are simply the first `max_user_tasks` by id.

The users beyond the limit are **not read**: nothing they write is indexed until
a task is theirs. The tasks follow the order at every sync
(`user_tasks_sync_interval_ms`). A user who drops out of the first
`max_user_tasks` is told to stop, and the user who takes their place gets a task
once that read has ended, so the tasks never outnumber the limit. A user who gets
a task again is read on from their cursor.

`0` reads no user.

*Monitoring:* `watcher.user_tasks.trusted_without_task` (gauge) is the number of
users who carry trust and are beyond the limit, as of the last sync. The moderator
counts as one of them, and is beyond the limit only at `0`. It is 0 with
no limit set, and should stay 0 with one: the limit is meant to leave out
accounts nobody trusts. When it is above 0, look at who the trusted users beyond
the limit are before raising `max_user_tasks`: the keys one trusted account
follows are counted too, and raising the limit for them hands them the tasks.

The watcher also logs `More users to read than max_user_tasks` at WARN once,
when the limit starts to leave any user out. From then on
`watcher.user_tasks.running` stays at the limit, below
`nexus.task.hs-resolver.mapped_users` minus `nexus.task.hs-resolver.stale_users`.

*Tuning:* lower → less memory and fewer requests, more users whose content is
not indexed. Keep it above the number of users who carry trust, or trusted users
go unread too, which the gauge above shows.

### `user_poll_interval_ms`

> Wait before a user is read again after a read that found events, and the first
> wait of a user with none.

*Tuning:* lower → fresher data from active users, more requests to their HSs.
Higher → fewer requests, more lag.

### `user_idle_poll_interval_ms`

> Longest wait between the reads of a user with no new events.

Most users have nothing new most of the time, so this sets the request rate a
quiet HS sees: about `users / user_idle_poll_interval_ms`. It is also the longest
a quiet user's first new event waits to be read. A value below
`user_poll_interval_ms` counts as `user_poll_interval_ms`.

*Tuning:* lower → a quiet user's new content shows up sooner, more requests to
every HS. Higher → fewer requests, more lag on the first event after a pause.

### `key_based_events_limit`

> Maximum events **per read of a user** when pulling from an HS.

Validated at deserialize time (`deserialize_key_based_events_limit`).

*Why the ceiling is low:* this limit is *per user*, not *per HS*. Many users are
read side by side, so the per-user batch is kept small to bound the work of one
read and the size of one request.

### `initial_backoff_secs` / `max_backoff_secs` — failed-read backoff

> Per-user exponential backoff after a **failed read**. The wait doubles with
> every read that fails in a row, capped at `max_backoff_secs`, and one read that
> succeeds resets it.

Where the backoff starts depends on whose failure it was:

- **The HS's or the user's**: the `/events-stream` request answered a 429, a 5xx,
  a 404 or another rejection, did not answer, or sent events out of cursor order
  or of another user; or the read panicked. The first wait is
  `initial_backoff_secs`.
- **Ours**: Neo4j or Redis failed, or the fetch of an event's content was rate
  limited. The read is tried again soon: the first wait is
  `user_poll_interval_ms`.

No backoff is shorter than `user_poll_interval_ms`, whatever the two keys are set
to, and an `initial_backoff_secs` above `max_backoff_secs` waits
`max_backoff_secs`.

**A rate limit that says how long to wait is obeyed instead.** When the
`/events-stream` request answers a 429 with a `Retry-After` in seconds, the user
is read again after that wait, not after a backoff: it does not double however
often the HS repeats it, and it does not count as a failure for the backoff of
the failures around it. The wait is never shorter than the wait the user would
have had after a read that found nothing, which is `user_poll_interval_ms` for a
user with new events and up to `user_idle_poll_interval_ms` for a quiet one. So
a refusal never has a user ask sooner than an answer would have. It is never
longer than `max_backoff_secs`, unless that wait of the user's is longer. A 429
without the header, or with a date in it, backs off as above.

A failed read never moves the cursor past the event it failed on, so the next
read starts from that event. After a read that panicked, or whose cursor could
not be stored, the cursor is where that read began: the next read handles again
the events it had handled, and their lines are stored again. The backoff is each user's own: an HS that is down
fails every one of its users' reads, and each of them backs off.

A rate-limited fetch of an event's content ends the read at that event instead of
queueing it for retry, so the user's events stay in order. After 5 such reads in a
row for one event, the event goes to the retry queue
([Section 4](#4-event-retry--backoff--watcherretry)) and the read moves on: a file
can point at any host, and one that always answers 429 must not hold up its user
for good.

*Tuning:* larger initial/cap → fewer wasted requests to dead HSs, but slower to
notice one coming back. Smaller → faster recovery, more retry traffic.

> ⚠️ **Do not confuse these with `[watcher.retry].initial_backoff_secs` /
> `max_backoff_secs`.** Same names, different mechanism — see
> [Section 4](#4-event-retry--backoff--watcherretry).

### `external_hs_pk_blacklist` — HS public-key blacklist

> Configured in `[stack.net]`. List of HS PKs from which new events
> are not being indexed, for as long as they are on this list. Consulted when
> listing the users to read, and also checked when ingesting new users (e.g. via
> the Nexus REST API).

Each entry is parsed as a `PubkyId` at deserialize time, so an invalid pubky in
the list fails config load rather than being silently ignored
(`test_external_hs_pk_blacklist_rejects_invalid_pk`).

*Effect on existing data:* existing events from users pointing to a listed HS are
not affected. New users pointing to a listed HS will not be ingested.
Already-ingested users who now point to a blacklisted HS keep their old data;
only new events from the blacklisted HS are not indexed.

*Effect on dependencies:* events depending on a not-yet-ingested user hosted by a
blacklisted HS (a follow, a tag, a reply or repost referencing their posts) are
dropped rather than queued for retry, since the dependency cannot be ingested
while blacklisted. Removing the HS from the list later does not recover these
dropped events. Posts that merely mention such a user are still indexed; only the
mention relationship is not materialized.

---

## 3. User → HS resolution

Driven by `UserHsResolverRunner`. For each user it resolves the currently
published HS from PKDNS/DHT and persists/refreshes the
`(:User)-[:HOSTED_BY]->(:Homeserver)` edge with a `resolved_at` timestamp.
This is what tells the key-based indexer
([Section 2](#2-indexing-homeservers-key-based)) which users
belong to which HS.

The edge also keeps the PKDNS record the mapping was last applied from:
`record`, the user's signed PKARR packet as hex, and `record_ts`, the packet's
timestamp in microseconds. The packet carries the key, the signature, the
timestamp and the encoded DNS records, so anyone can verify that the key holder
published it (`StoredRecord::verify` in nexus-common does). The record need
not back its edge: a mapping marked stale by a record keeps that record, which
names another homeserver than the edge points to, or none. A lookup that finds
no record leaves the stored one; the ingestor binds a newly seen user from the
record it resolved, so the edge carries it from the start. A packet whose
timestamp does not fit `record_ts`, a signed 64-bit integer, counts as no
record. pkarr reads a DHT item's `seq` as a `u64`, so an item signed with a
negative `seq` arrives with such a timestamp; its signature does not verify as a
pkarr packet, so it could not be kept as proof either.

### `hs_resolver_interval_ms`

> Scheduling interval[^1] for triggering runs of the resolver task.

**Independent** of the users' reads — resolution and indexing tick on separate clocks.

*Tuning:* lower → mappings react faster to users migrating HSs, more PKDNS/DHT
traffic. Higher → less traffic, slower to notice a user's HS change.

### `hs_resolver_ttl`

> Minimum age before a user's HS mapping is considered stale and eligible for
> re-resolution.

A user whose `HOSTED_BY.resolved_at` is newer than this TTL is **skipped** on a
resolver run, preventing redundant PKDNS lookups.

*Tuning:* lower → mappings stay fresher at the cost of far more PKDNS lookups.
Higher → cheaper, but Nexus may keep pulling a user's events from an HS they have
already left for up to ~`hs_resolver_ttl`.

### Record order

A bound user whose record names another homeserver, or none, keeps the mapping,
which is marked `stale`: the user is indexed nowhere until a record names the
stored homeserver again. The mapping is never switched.

A record older than the one the mapping was applied from, by its timestamp
against the edge's `record_ts`, is ignored: it is a replay or a lagging node's
answer and changes nothing, whatever it names. The same record seen again is
applied again. No record at all says nothing: the mapping, its flag and its
record stand and only `resolved_at` moves.

### Monitoring stale mappings

When a user's record names another homeserver or none, the resolver marks the
`HOSTED_BY` edge `stale` and the watcher **stops indexing that user** until a
record names the stored homeserver again. A resolution outage (DHT/relay
unreachable, PKARR records not resolvable) marks nothing: a lookup that finds no
record leaves the mapping as it is, and shows up as `unresolved` resolutions on
active mappings for as long as it lasts. The resolver exports these metrics to
catch both:

| Metric | Type | Meaning |
| --- | --- | --- |
| `nexus.task.hs-resolver.resolutions` | counter, labels `outcome`, `mapping` | One per user the resolver handled. `outcome`: `resolved` (PKDNS returned a HS), `unresolved` (PKDNS returned none; on pubky 0.9.3 DHT and relay failures also surface this way), `error` (the lookup failed: a transport error on pubky 0.10+, or an answer signed by another key, refused on any version; or the graph read/update failed). `mapping`: the stored mapping's state before the resolution, `unbound` / `active` / `stale`, or `unknown` when a graph read or write failed (a Neo4j problem, also visible via `neo4j.query.errors`; deliberately outside the `mapping="active"` onset ratio). |
| `nexus.task.hs-resolver.marked_stale` | counter, label `reason` | Users whose mapping flipped from active to stale. `unresolved`: a record the key holder signed names no homeserver. `hs_changed`: it names a different HS. Already-stale users are not counted again. |
| `nexus.task.hs-resolver.ignored_older_record` | counter | PKDNS records older than the one the mapping was applied from: replays or lagging answers, never applied. A steady trickle is normal on a DHT; a burst points at a node or relay serving old packets. |
| `nexus.task.hs-resolver.mapped_users` | gauge | Users with a `HOSTED_BY` mapping, deleted ones included. Recorded on the first run after startup, then refreshed after every run that processed users. |
| `nexus.task.hs-resolver.stale_users` | gauge | Subset of `mapped_users` whose mapping is currently stale. |
| `nexus.task.hs-resolver.heartbeat_timestamp` | gauge, unit `s` | Unix time of the resolver's most recent progress: a user handled or a run finished. |

> ⚠️ **No resolver alert ships yet.** [`docker/otel/alerts.yaml`](../../docker/otel/alerts.yaml),
> which the local [observability stack](observability.md) loads, holds only the
> Neo4j query error rule. A resolver outage raises no alert
> until you add rules for these metrics yourself.

The three alerts below are the ones these metrics are built for. Write them
against the metric names as the Prometheus exporter translates them (under
SigNoz, drop the `_total` / `_seconds` suffixes):

- `NexusHsResolverUnresolvedRatio` — most previously-active mappings the
  resolver touched recently could not be resolved. Scoped to `mapping="active"`
  because unbound users with no published record are re-resolved on every tick
  and would otherwise dominate the ratio. Active mappings stay active through
  an outage and count as `unresolved` on every visit, so the alert holds for as
  long as the outage lasts and clears as PKDNS recovers.
- `NexusHsResolverStaleRatio` — a meaningful share of mapped users is not being
  indexed because their records name another homeserver or none; an outage
  does not move it. Clears only as stale users are re-resolved, up to
  `hs_resolver_ttl` after their records name the stored homeserver again.
- `NexusHsResolverSilent` — no resolver progress. Gauges keep exporting their
  last value while the process is alive, so only the heartbeat reveals a task
  that hangs or stops ticking; the `absent` half covers a dead process. The
  threshold assumes the default `hs_resolver_interval_ms`; scale it if you
  raise the interval.

Give the two ratio alerts an absolute floor as well, so they need no retuning
as the user base grows and stay quiet on tiny deployments.

A burst of `marked_stale`, with either reason, is users changing their records,
never an outage, and is worth a lower-severity notification.

---

## 4. Event retry & backoff — `[watcher.retry]`

Cross-cutting: applies to **all** indexing, driven by `RetryProcessor`. Backoff
parameters and retry limits are selected per error via
`RetryProcessor::backoff_params_for` / `max_retries_for`: *transient*
errors and *missing-dependency* errors use separate values.

### `max_retries` / `max_dependency_retries` — retry limits

> Maximum retry attempts before an event is dead-lettered. `max_retries` applies to
> **transient** errors; `max_dependency_retries` applies to `MissingDependency`.

`max_dependency_retries` is higher than `max_retries` because it is a safety net
for HSs that disappear silently (content gone, no DEL event) — the missing
dependency may still arrive, so it is worth polling for longer.

### `initial_backoff_secs` / `max_backoff_secs` — transient-error backoff

> Exponential backoff for re-trying an **individual event** that hit a **transient**
> processing error: `initial_backoff_secs` is the base delay, doubling on each
> attempt, capped at `max_backoff_secs`.

### `initial_missing_dep_backoff_secs` / `max_missing_dep_backoff_secs` — missing-dependency backoff

> Exponential backoff for polling a `MissingDependency`: `initial_missing_dep_backoff_secs`
> is the base delay, doubling on each attempt, capped at `max_missing_dep_backoff_secs`.

Kept separate from the transient-error backoff above because a missing dependency
is waited-on rather than retried-against — it starts slower (`60` s vs `10` s) to
avoid hammering an HS for content that may not exist yet.

> ⚠️ **Two distinct "backoff" systems — do not conflate them:**
>
> - **`[watcher].initial_backoff_secs` / `max_backoff_secs`**
>   ([Section 2](#2-indexing-homeservers-key-based)) — delays the
>   next **read of a user** whose last read **failed**.
> - **`[watcher.retry].initial_backoff_secs` / `max_backoff_secs`** — retries an
>   **individual event** that hit a **transient processing error**.
>
> They share field names but operate at different granularities (user vs. event)
> and on different triggers (failed read vs. transient failure).

---

## 5. Quick reference

| Field | TOML path | Type | Default |
|---|---|---|---|
| `user_tasks_sync_interval_ms` | `[watcher]` | `u64` ms | `10000` |
| `max_user_tasks` | `[watcher]` | `usize` | not set (no limit) |
| `user_poll_interval_ms` | `[watcher]` | `u64` ms | `5000` |
| `user_idle_poll_interval_ms` | `[watcher]` | `u64` ms | `300000` |
| `key_based_events_limit` | `[watcher]` | `u16` | `50` (max `100`) |
| `initial_backoff_secs` | `[watcher]` | `u64` s | `60` |
| `max_backoff_secs` | `[watcher]` | `u64` s | `3600` |
| `hs_resolver_interval_ms` | `[watcher]` | `u64` ms | `10000` |
| `hs_resolver_ttl` | `[watcher]` | `u64` ms | `3_600_000` |
| `max_retries` | `[watcher.retry]` | `u32` | `10` |
| `max_dependency_retries` | `[watcher.retry]` | `u32` | `50` |
| `initial_backoff_secs` | `[watcher.retry]` | `u64` s | `10` |
| `max_backoff_secs` | `[watcher.retry]` | `u64` s | `3600` |
| `initial_missing_dep_backoff_secs` | `[watcher.retry]` | `u64` s | `60` |
| `max_missing_dep_backoff_secs` | `[watcher.retry]` | `u64` s | `3600` |
| `external_hs_pk_blacklist` | `[stack.net]` | `Vec<PubkyId>` | `[]` |


[^1]: This is the *interval* at which runs are *triggered*, not a sleep duration
that starts only after a run finishes. If a run takes longer than the interval,
the next run starts right after it returns.
