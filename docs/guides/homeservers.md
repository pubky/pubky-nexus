# Homeservers: configuration reference

How the watcher finds and indexes homeservers, and the config fields that drive it: the key-based indexing of every homeserver, the user → homeserver resolution and the event retries.

---

## 1. Background

Nexus indexes every user by their key: for each homeserver it knows, the
watcher pulls each hosted user's events from that HS's user-events endpoint,
starting from the user's own cursor. A separate task resolves each user's
currently-published HS from PKDNS/DHT and records it as a
`(:User)-[:HOSTED_BY]->(:Homeserver)` edge, so the indexer knows which users to
pull from which HS.

These run as parallel tasks started in `NexusWatcher::start`, each driving one
runner; the sections below group each config field under the runner it drives:

- [Section 2: Key-based indexing of every homeserver](#2-indexing-homeservers-key-based)
- [Section 3: User → HS resolution](#3-user--hs-resolution)
- [Section 4: Event retry & backoff](#4-event-retry--backoff--watcherretry)
- [Section 5: Quick reference](#5-quick-reference)

---

## 2. Indexing homeservers (key-based)

Driven by `KeyBasedEventProcessorRunner` (task `external-homeservers`),
configured in `KeyBasedEventProcessorRunner::new`. Every homeserver is read the
same way, including the one that hosts most users: there is no primary
homeserver and no rule that pins one first.

On each run the runner lists the HSs that host at least one user with a
non-stale `HOSTED_BY` edge (`Homeserver::get_all_active_from_graph`), ordered by
the hosted trust of those users, then by their number. It drops blacklisted HSs,
skips those in backoff, and indexes the rest in that order up to
`monitored_homeservers_limit`. HSs are read one after another, each within an
8-minute budget per run, and so are the users of each HS: each user's events are
pulled from the HS `/events-stream` endpoint from that user's own cursor (hence
"key-based": keyed on each user's pubky).

Only bound users are read. A user is bound when the resolver
([Section 3](#3-user--hs-resolution)) or the user ingestor (an event referencing
the user, or `PUT /v0/ingest/{user_id}`) records their `HOSTED_BY` edge.

The `homeserver`, `events_limit` and `primary_hs_monitoring_interval_ms` (alias
`watcher_sleep`) fields are no longer read: a config file that still sets them
loads, and they are ignored.

### `monitored_homeservers_limit`

> Bounds the number of HSs indexed per run.

`0` disables indexing; `1` indexes only the first eligible HS in priority order.

*Tuning:* each additional monitored HS adds HS requests (and, upstream, PKDNS
resolutions) per tick. Raise deliberately as the network of indexed HSs grows.

*Monitoring:* the runner exports two gauges on every run
(`external_hs_monitoring_interval_ms`). Their `external_hs` names predate the
key-based read of every HS; they cover all of them:

| Metric | Type | Meaning |
| --- | --- | --- |
| `watcher.external_hs.monitored_limit` | gauge | The cap in force. |
| `watcher.external_hs.indexed` | gauge | HSs the last run selected for indexing: the active HSs, minus blacklisted ones and ones in backoff, truncated to the limit. |

`indexed / monitored_limit` is the saturation ratio: it reaches `1` when the
eligible HSs fill the cap, which is when the limit binds coverage. It
does not separate a set that exactly fills the cap from one truncated by it, so
treat `1` as "at capacity, raise the limit deliberately" rather than proof that
homeservers were dropped. Gauges keep their last value while the process is
alive, so a `monitored_homeservers_limit` of `0` exports a zero denominator.

### `external_hs_monitoring_interval_ms`

> Scheduling interval[^1] for this `KeyBasedEventProcessorRunner` (the
> `external-homeservers` task), the only indexing tick.

*Tuning:* lower → fresher data, more load on HSs and the DBs. Higher → less
load, more lag between an event being published and indexed.

### `key_based_events_limit`

> Maximum events **per user, per run** when pulling from an HS.

Validated at deserialize time (`deserialize_key_based_events_limit`).

*Why the ceiling is low:* this limit is *per user*, not *per HS*. A run may
touch many users across many HSs, so the per-user batch is kept small to bound
total work and per-HS request size.

### `initial_backoff_secs` / `max_backoff_secs` — offline-HS backoff

> Per-HS exponential backoff for HSs found to be **offline/unreachable**
> (`HomeserverBackoff`). After a failure the HS is skipped for `initial_backoff_secs`;
> the skip interval doubles on each consecutive failure, capped at `max_backoff_secs`.
> A skipped HS does not count towards `monitored_homeservers_limit`, so the next
> eligible HS in priority order takes its slot.
> A run that spends its 8-minute budget counts as a failure too, so a homeserver whose
> pass keeps needing more than one budget is indexed about once per `max_backoff_secs`;
> a larger cap slows it further.

*Constraint:* `initial_backoff_secs` must not exceed `max_backoff_secs`
(`HomeserverBackoff::new`).

*Tuning:* larger initial/cap → fewer wasted requests to dead HSs, but slower to
notice one coming back. Smaller → faster recovery, more retry traffic.

> ⚠️ **Do not confuse these with `[watcher.retry].initial_backoff_secs` /
> `max_backoff_secs`.** Same names, different mechanism — see
> [Section 4](#4-event-retry--backoff--watcherretry).

### `external_hs_pk_blacklist` — HS public-key blacklist

> Configured in `[stack.net]`. List of HS PKs from which new events
> are not being indexed, for as long as they are on this list. Consulted when
> listing the HSs to index, and also checked when ingesting new users (e.g. via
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

**Independent** of `external_hs_monitoring_interval_ms` — resolution and indexing tick on separate clocks.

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
>   ([Section 2](#2-indexing-homeservers-key-based)) — skips
>   an **entire HS** found to be **offline/unreachable**, or whose run spent its 8-minute
>   budget: a homeserver whose pass keeps needing more than one budget is indexed about
>   once per `max_backoff_secs`, and a larger cap slows it further.
> - **`[watcher.retry].initial_backoff_secs` / `max_backoff_secs`** — retries an
>   **individual event** that hit a **transient processing error**.
>
> They share field names but operate at different granularities (HS vs. event)
> and on different triggers (unreachable vs. transient failure).

---

## 5. Quick reference

| Field | TOML path | Type | Default |
|---|---|---|---|
| `external_hs_monitoring_interval_ms` | `[watcher]` | `u64` ms | `5000` |
| `monitored_homeservers_limit` | `[watcher]` | `usize` | `50` |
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
