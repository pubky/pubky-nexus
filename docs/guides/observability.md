# Observability

Nexus exports telemetry over OTLP. For local development, use either the bundled observability stack or a separately installed SigNoz instance.

Configure the OTLP endpoint in _config.toml_:

```toml
[stack.otlp]
name = "nexusd"
endpoint = "http://localhost:4317"
```

OTLP export is disabled when `endpoint` is omitted. When configured, Nexus exports logs, traces, and metrics using `name` as the OpenTelemetry `service.name`.

## The API does not log who is asking

The API's log lines and spans never hold the pubky id a client names as itself, at any log level: a `viewer_id`, an `observer_id`, the `user_id` a reach is based on, and the id in the path of the bootstrap, notification, ingest and reach-set routes. Next to the ids a request asks about, that id would make the logs a record of who looked at what. In the handlers it is a `RequesterId`, which prints as `<redacted>` and cannot be formatted any other way.

The ids a request asks about, such as a profile, a post's author or a file's owner, are logged as before. Without the requester they say that public data was read, not by whom.

What still names the requester:

- **Ingest.** `PUT /v0/ingest/{user_id}` and `PUT /v1/ingest/{user_id}` run the watcher's indexing step. It names a user when it first adds that user to the index, and each time adding it fails. A request for a user already known, or for a key with no homeserver, names nobody.
- **Trace level.** At `trace`, a cache write logs its key, and the key of a view read for a viewer holds the viewer's id.
- **Slow queries.** With `slow_query_logging_include_cypher` on, a slow query is logged with its parameters.
- **Unreadable notifications.** A stored notification the API cannot parse is logged whole, and most notifications hold an address under their owner's id. This takes an API older than the watcher that wrote the notification.

## Local observability stack

The bundled stack runs independently of the database services and combines the OpenTelemetry Collector with Grafana, Tempo, Prometheus, and Loki.

```bash
docker compose -f docker/docker-compose.observability.yml up -d
```

### Alerting rules

Prometheus loads alerting rules from `docker/otel/alerts.yaml`, which is mounted into the container at `/etc/prometheus/alerts.yaml`. To use your own rules file, set `PROMETHEUS_ALERTS_FILE` in `docker/.env` (paths are resolved relative to the `docker/` folder):

```bash
PROMETHEUS_ALERTS_FILE=./otel/my-alerts.yaml
```

After editing the rules, reload Prometheus without restarting the stack:

```bash
curl -X POST http://localhost:9090/-/reload
```

Validate a rules file before mounting it:

```bash
docker run --rm -v "$PWD/docker/otel:/rules:ro" --entrypoint promtool prom/prometheus:v2.55.1 check rules /rules/alerts.yaml
```

Active alerts are listed at [http://localhost:9090/alerts](http://localhost:9090/alerts). Grafana also shows them under **Alerting > Alert rules** as data source-managed rules of the Prometheus datasource.

## SigNoz

SigNoz remains supported as an alternative OpenTelemetry backend. Follow the [SigNoz installation guide](https://signoz.io/docs/install), then replace the local endpoint above with the SigNoz OTLP endpoint. Its local dashboard is available at [http://localhost:3301](http://localhost:3301).
