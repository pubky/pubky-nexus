use crate::migrations::manager::Migration;
use async_trait::async_trait;
use nexus_common::db::graph::Query;
use nexus_common::db::kv::sorted_key;
use nexus_common::db::{fetch_all_rows_from_graph, fetch_row_from_graph, get_redis_conn};
use nexus_common::models::user::user_hs_cursor_key;
use nexus_common::types::DynError;
use serde_json::Value;
use tracing::info;

/// Hand the retired `/events/` batch feed's cursor to every user, so the per-user reads pick
/// up where the batch feed stopped instead of reading the primary homeserver's users from 0,
/// then delete the batch cursor, so nothing of the batch feed is left in Redis.
///
/// # What this does
/// 1. Picks the homeserver its bound users trust the most: the users with a non-stale
///    `HOSTED_BY` edge to it (an edge without `stale` is not stale), stubs and deleted users
///    among them, ordered by the sum of their `trust` (0 when unset), then by their count, as
///    the watcher orders homeservers. Stubs carry no trust, so binding fresh keys to another
///    homeserver can't make that one the pick. A tie isn't broken.
/// 2. Reads that homeserver's batch cursor from its RedisJSON key `Homeserver:<pk>`,
///    `{"id": <pk>, "cursor": <cursor>}`, where the cursor is a JSON number or a digit string
///    (see [`parse_batch_cursor`]). No other key is read and the keyspace is not scanned.
/// 3. For every user with a non-stale `HOSTED_BY` edge to that homeserver, stub or deleted,
///    sends `ZADD Sorted:Users:Homeservers:<user_id> GT <cursor> <pk>`: a missing cursor is
///    added, a lower one raised, a higher one kept. Users with no edge, or bound to another
///    homeserver, get nothing. Users are read in keyset pages, one Redis pipeline per page.
/// 4. Once the last page has been written, deletes `Homeserver:<pk>`. No other key is deleted.
///
/// With no bound user, or no `Homeserver:<pk>` key, it writes nothing and succeeds. A key of
/// any other shape, or one naming another homeserver, fails the migration.
///
/// The batch cursor and the per-user cursors count the same thing, the homeserver's global
/// event id, so the batch cursor is a valid per-user cursor for every user of that homeserver.
///
/// # Idempotency
/// `GT` never lowers a score, and `Homeserver:<pk>` is deleted only after the last page has
/// been written. A run that fails before the delete keeps the key and is simply run again; it
/// writes the same cursors. A run after the delete finds no key, writes nothing and succeeds.
/// `is_multi_staged()` is `false`, so the manager marks this Done after one run.
///
/// # Deploy ordering
/// Stop the watcher while this runs: a watcher left running would move the batch cursor after
/// it was read. The deploy workflow runs `nexusd db migration run` before the watcher that
/// reads every homeserver per user starts, and this migration ships in the same release as
/// that watcher.
///
/// After this has run, no release that still reads the `/events/` batch feed can be rolled
/// back to: with `Homeserver:<pk>` gone, the old batch feed would store cursor 0 and read the
/// homeserver's whole history again.
///
/// # Accepted gap
/// A user who first enters the graph after this migration starts at cursor 0 on that
/// homeserver, as ingest seeds every discovered user. The batch feed created a `:User` with
/// each user's first indexed event, so this only affects a user whose every event failed into
/// the retry queue. So does a user who, at migration time, has no edge to that homeserver or
/// is bound to another one, and binds to it later, like any newly bound user.
pub struct PrimaryUserCursorsSeed1796922675;

/// User ids read, and cursors written, per keyset page.
const USER_PAGE_SIZE: i64 = 1_000;

/// The RedisJSON key of `homeserver_id`'s batch cursor.
fn batch_cursor_key(homeserver_id: &str) -> String {
    format!("Homeserver:{homeserver_id}")
}

/// Why a stored `Homeserver:<pk>` value can't be read as a batch cursor.
#[derive(Debug, thiserror::Error)]
enum BatchCursorError {
    #[error("Homeserver:{homeserver_id} holds no valid JSON: {source}")]
    NotJson {
        homeserver_id: String,
        source: serde_json::Error,
    },
    #[error("Homeserver:{homeserver_id} holds no JSON object: {stored}")]
    NotAnObject {
        homeserver_id: String,
        stored: String,
    },
    #[error("Homeserver:{homeserver_id} holds the id {id}, not its own")]
    IdMismatch { homeserver_id: String, id: String },
    #[error(
        "Homeserver:{homeserver_id} holds the cursor {cursor}, neither a whole number nor a digit string"
    )]
    BadCursor {
        homeserver_id: String,
        cursor: String,
    },
}

/// The batch cursor in `stored`, the JSON of `Homeserver:<homeserver_id>`: `{"id": <pk>,
/// "cursor": <cursor>}`, with `<pk>` equal to `homeserver_id` and the cursor a non-negative
/// whole JSON number or a string of ASCII digits.
fn parse_batch_cursor(stored: &str, homeserver_id: &str) -> Result<u64, BatchCursorError> {
    let value: Value =
        serde_json::from_str(stored).map_err(|source| BatchCursorError::NotJson {
            homeserver_id: homeserver_id.to_string(),
            source,
        })?;
    let Value::Object(fields) = value else {
        return Err(BatchCursorError::NotAnObject {
            homeserver_id: homeserver_id.to_string(),
            stored: stored.to_string(),
        });
    };

    let id = fields.get("id").unwrap_or(&Value::Null);
    if id.as_str() != Some(homeserver_id) {
        return Err(BatchCursorError::IdMismatch {
            homeserver_id: homeserver_id.to_string(),
            id: id.to_string(),
        });
    }

    let cursor = fields.get("cursor").unwrap_or(&Value::Null);
    let parsed = match cursor {
        Value::Number(number) => number.as_u64(),
        Value::String(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => digits.parse().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| BatchCursorError::BadCursor {
        homeserver_id: homeserver_id.to_string(),
        cursor: cursor.to_string(),
    })
}

/// The homeserver its bound users trust the most, and the number of its bound users: ordered
/// by the summed `trust` of the users with a non-stale `HOSTED_BY` edge to it, then by their
/// count, as `get_all_homeservers_with_active_users` orders them. `None` when no user is bound.
async fn most_trusted_homeserver() -> Result<Option<(String, i64)>, DynError> {
    let query = Query::new(
        "primary_user_cursors_seed_most_trusted_homeserver",
        "MATCH (u:User)-[r:HOSTED_BY]->(hs:Homeserver)
         WHERE NOT coalesce(r.stale, false)
         WITH hs.id AS id,
              sum(coalesce(u.trust, 0.0)) AS hosted_trust,
              count(u) AS users
         ORDER BY hosted_trust DESC, users DESC
         LIMIT 1
         RETURN id, users",
    );
    let Some(row) = fetch_row_from_graph(query).await? else {
        return Ok(None);
    };
    Ok(Some((row.get("id")?, row.get("users")?)))
}

/// The batch cursor stored for `homeserver_id`, or `None` when it has no key.
async fn batch_cursor(homeserver_id: &str) -> Result<Option<u64>, DynError> {
    let mut conn = get_redis_conn().await?;
    let stored: Option<String> = redis::cmd("JSON.GET")
        .arg(batch_cursor_key(homeserver_id))
        .query_async(&mut conn)
        .await?;
    match stored {
        Some(stored) => Ok(Some(parse_batch_cursor(&stored, homeserver_id)?)),
        None => Ok(None),
    }
}

/// One keyset page of the ids of the users with a non-stale `HOSTED_BY` edge to
/// `homeserver_id`, ordered by `id`, strictly after `after_id` (`""` for the first page). An
/// empty page is the end.
async fn bound_user_ids_page(homeserver_id: &str, after_id: &str) -> Result<Vec<String>, DynError> {
    let query = Query::new(
        "primary_user_cursors_seed_bound_user_ids_page",
        "MATCH (u:User)-[r:HOSTED_BY]->(:Homeserver {id: $homeserver_id})
         WHERE NOT coalesce(r.stale, false) AND u.id > $after_id
         RETURN u.id AS id
         ORDER BY u.id ASC
         LIMIT $limit",
    )
    .param("homeserver_id", homeserver_id)
    .param("after_id", after_id)
    .param("limit", USER_PAGE_SIZE);

    let mut user_ids = Vec::new();
    for row in fetch_all_rows_from_graph(query).await? {
        user_ids.push(row.get("id")?);
    }
    Ok(user_ids)
}

/// Deletes `homeserver_id`'s batch cursor key, and no other key.
async fn delete_batch_cursor(homeserver_id: &str) -> Result<(), DynError> {
    let mut conn = get_redis_conn().await?;
    redis::cmd("DEL")
        .arg(batch_cursor_key(homeserver_id))
        .query_async::<()>(&mut conn)
        .await?;
    Ok(())
}

/// Raises each user's cursor for `homeserver_id` to `cursor`, adding it where missing and
/// never lowering it, in one pipeline.
async fn raise_cursors(
    user_ids: &[String],
    homeserver_id: &str,
    cursor: u64,
) -> Result<(), DynError> {
    let mut pipe = redis::pipe();
    for user_id in user_ids {
        pipe.cmd("ZADD")
            .arg(sorted_key(&user_hs_cursor_key(user_id)))
            .arg("GT")
            .arg(cursor)
            .arg(homeserver_id)
            .ignore();
    }
    let mut conn = get_redis_conn().await?;
    pipe.query_async::<()>(&mut conn).await?;
    Ok(())
}

#[async_trait]
impl Migration for PrimaryUserCursorsSeed1796922675 {
    fn id(&self) -> &'static str {
        "PrimaryUserCursorsSeed1796922675"
    }

    fn is_multi_staged(&self) -> bool {
        false
    }

    async fn dual_write(_data: Box<dyn std::any::Any + Send + 'static>) -> Result<(), DynError> {
        Ok(())
    }

    async fn backfill(&self) -> Result<(), DynError> {
        let Some((homeserver_id, bound_users)) = most_trusted_homeserver().await? else {
            info!("PrimaryUserCursorsSeed migration: no user is bound to a homeserver, nothing to switch over");
            return Ok(());
        };
        let Some(cursor) = batch_cursor(&homeserver_id).await? else {
            info!("PrimaryUserCursorsSeed migration: no batch cursor for {homeserver_id}, nothing to switch over");
            return Ok(());
        };
        info!(
            "PrimaryUserCursorsSeed migration: seeding the cursors of the {bound_users} users \
             bound to homeserver {homeserver_id} with batch cursor {cursor}"
        );

        let mut after_id = String::new();
        let mut seeded: usize = 0;
        loop {
            let user_ids = bound_user_ids_page(&homeserver_id, &after_id).await?;
            let Some(last_id) = user_ids.last() else {
                break;
            };
            after_id = last_id.clone();
            raise_cursors(&user_ids, &homeserver_id, cursor).await?;
            seeded += user_ids.len();
        }
        delete_batch_cursor(&homeserver_id).await?;

        info!(
            "PrimaryUserCursorsSeed migration: complete — cursors of {seeded} bound users \
             raised to at least {cursor}, batch cursor of {homeserver_id} deleted"
        );
        Ok(())
    }

    async fn cutover(&self) -> Result<(), DynError> {
        Ok(())
    }

    async fn cleanup(&self) -> Result<(), DynError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_common::models::user::UserHsCursor;
    use nexus_common::utils::test_utils::random_pubky_id;
    use nexus_common::{StackConfig, StackManager};

    const HS: &str = "8rsrmfrn1anbrzuxiffwy1174o58emf4qgbfk5h7s8a33r3bd8dy";
    const OTHER: &str = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";

    fn stored(id: &str, cursor: &str) -> String {
        format!(r#"{{"id": "{id}", "cursor": {cursor}}}"#)
    }

    #[test]
    fn a_cursor_stored_as_a_number_is_read() {
        assert!(matches!(parse_batch_cursor(&stored(HS, "0"), HS), Ok(0)));
        assert!(matches!(
            parse_batch_cursor(&stored(HS, "4217"), HS),
            Ok(4217)
        ));
    }

    #[test]
    fn a_cursor_stored_as_a_digit_string_is_read() {
        assert!(matches!(
            parse_batch_cursor(&stored(HS, r#""4217""#), HS),
            Ok(4217)
        ));
    }

    #[test]
    fn a_cursor_of_any_other_shape_is_rejected() {
        for cursor in [
            r#""abc""#,
            r#""""#,
            r#""+5""#,
            r#""-5""#,
            r#""4.5""#,
            "-5",
            "4.5",
            "1e3",
            "null",
            "true",
            "[1]",
            r#"{"n": 1}"#,
            "18446744073709551616",
        ] {
            assert!(
                matches!(
                    parse_batch_cursor(&stored(HS, cursor), HS),
                    Err(BatchCursorError::BadCursor { .. })
                ),
                "{cursor}"
            );
        }
        assert!(matches!(
            parse_batch_cursor(&format!(r#"{{"id": "{HS}"}}"#), HS),
            Err(BatchCursorError::BadCursor { .. })
        ));
    }

    #[test]
    fn an_id_other_than_the_key_is_rejected() {
        for stored in [
            stored(OTHER, "4217"),
            r#"{"id": null, "cursor": 4217}"#.to_string(),
            r#"{"cursor": 4217}"#.to_string(),
        ] {
            assert!(
                matches!(
                    parse_batch_cursor(&stored, HS),
                    Err(BatchCursorError::IdMismatch { .. })
                ),
                "{stored}"
            );
        }
    }

    #[test]
    fn a_value_that_is_no_json_object_is_rejected() {
        for stored in ["4217", r#""4217""#, "[]"] {
            assert!(
                matches!(
                    parse_batch_cursor(stored, HS),
                    Err(BatchCursorError::NotAnObject { .. })
                ),
                "{stored}"
            );
        }
        assert!(matches!(
            parse_batch_cursor("not json", HS),
            Err(BatchCursorError::NotJson { .. })
        ));
    }

    /// The id is what the manager records as Done.
    #[test]
    fn the_migration_keeps_its_id_and_its_single_stage() {
        let migration = PrimaryUserCursorsSeed1796922675;
        assert_eq!(migration.id(), "PrimaryUserCursorsSeed1796922675");
        assert!(!migration.is_multi_staged());
    }

    /// Writes `Homeserver:<homeserver_id>` as the batch feed's `Homeserver` model did: a
    /// RedisJSON document at `$`.
    async fn plant_batch_cursor(homeserver_id: &str, cursor: u64) -> Result<(), DynError> {
        let document = serde_json::json!({ "id": homeserver_id, "cursor": cursor });
        let mut conn = get_redis_conn().await?;
        redis::cmd("JSON.SET")
            .arg(batch_cursor_key(homeserver_id))
            .arg("$")
            .arg(document.to_string())
            .query_async::<()>(&mut conn)
            .await?;
        Ok(())
    }

    /// `ZADD GT`: a missing cursor is added, a lower one raised, a higher one kept.
    #[tokio_shared_rt::test(shared)]
    async fn raise_cursors_adds_raises_and_never_lowers() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver_id = random_pubky_id().to_string();
        let missing = random_pubky_id().to_string();
        let lower = random_pubky_id().to_string();
        let higher = random_pubky_id().to_string();
        UserHsCursor::write(&lower, &homeserver_id, 10).await?;
        UserHsCursor::write(&higher, &homeserver_id, 900).await?;

        let users = [missing, lower, higher];
        raise_cursors(&users, &homeserver_id, 500).await?;
        let ids: Vec<&str> = users.iter().map(String::as_str).collect();
        let cursors = UserHsCursor::read(&ids, &homeserver_id).await?;

        let mut conn = get_redis_conn().await?;
        for user_id in &ids {
            redis::cmd("DEL")
                .arg(sorted_key(&user_hs_cursor_key(user_id)))
                .query_async::<()>(&mut conn)
                .await?;
        }
        assert_eq!(cursors, vec![500, 500, 900]);
        Ok(())
    }

    /// A key the old `Homeserver` model wrote is read back; no key reads as `None`.
    #[tokio_shared_rt::test(shared)]
    async fn batch_cursor_reads_the_old_models_key() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver_id = random_pubky_id().to_string();
        plant_batch_cursor(&homeserver_id, 4217).await?;

        let planted = batch_cursor(&homeserver_id).await;
        delete_batch_cursor(&homeserver_id).await?;

        assert_eq!(planted?, Some(4217));
        assert_eq!(batch_cursor(&random_pubky_id()).await?, None);
        Ok(())
    }

    /// Only the named homeserver's batch cursor key is deleted.
    #[tokio_shared_rt::test(shared)]
    async fn delete_batch_cursor_deletes_only_its_key() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver_id = random_pubky_id().to_string();
        let other = random_pubky_id().to_string();
        plant_batch_cursor(&homeserver_id, 4217).await?;
        plant_batch_cursor(&other, 99).await?;

        delete_batch_cursor(&homeserver_id).await?;
        let deleted = batch_cursor(&homeserver_id).await?;
        let kept = batch_cursor(&other).await;
        delete_batch_cursor(&other).await?;

        assert_eq!(deleted, None);
        assert_eq!(kept?, Some(99));
        Ok(())
    }
}
