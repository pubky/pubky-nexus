# pubky-watcher examples

Each example builds a `WatcherClient` for mainnet and reads the public staging Homeserver:

```text
ufibwbmed6jeq9k4p583go95wofakh9fwpp4k734trq79pd9u1uy
```

## `feed_consumer`

The quick path: a Feed consumer, built with `Watcher::feed` and given an `EventHandler`. It
runs over the Homeserver's Events feed (`/events/`) while the Checkpoint moves, at most five
times, and reads each `PUT`'s Resource through `ResourceReader`.

```bash
cargo run -p pubky-watcher --example feed_consumer
```

## `stream_consumer`

Per User pubkey: a Stream consumer, built once with `Watcher::stream` and given a Budget. It
runs over the Event streams (`/events-stream`) of three User pubkeys while a Checkpoint
moves, at most three times, giving each Run the last one's `next_users()`. It prints each
user whose Batch ended early, and the user a Run stopped at, and why.

```bash
cargo run -p pubky-watcher --example stream_consumer
```

## `run_under_cycle`

The low-level path: an Indexer's own `Run`, built and run by a `Cycle` once per Turn. The Run
checks each Batch with the Protocol checks `FeedBatch::check_limit` and
`FeedBatch::closing_cursor` before it handles any Event, and fails on a Protocol violation.

```bash
cargo run -p pubky-watcher --example run_under_cycle
```

## `stream_run_under_cycle`

The low-level path over Event streams: an Indexer's own `Run` under a `Cycle`, which reads
one Batch of the Event stream of each of three User pubkeys per Turn. It applies the same
Protocol checks as the Stream consumer (`check_stream_limit`, `check_stream_cursors`,
`check_stream_user_pubkey`), but where the Stream consumer stops the Run on a violation, this
Run goes on to the next user.

```bash
cargo run -p pubky-watcher --example stream_run_under_cycle
```
