use crate::db::graph::error::{GraphError, GraphResult};
use crate::db::graph::Query;
use crate::models::ResourceKey;
use crate::models::{file::FileDetails, post::PostDetails, user::UserDetails};
use pubky_social_specs::PubkyId;
use std::collections::HashMap;

/// Creates or overwrites a `User` node.
///
/// `uri` is the address the profile was read from (its event path). `None` keeps the stored
/// `uri`, so a tombstone retains it and a stub node gets none. The stored `epoch` is never
/// written here; the query returns it as `epoch`, `v0` when the node has none.
pub fn create_user(user: &UserDetails, uri: Option<&str>) -> GraphResult<Query> {
    let links = serde_json::to_string(&user.links)
        .map_err(|e| GraphError::SerializationFailed(Box::new(e)))?;

    let query = Query::new(
        "create_user",
        "MERGE (u:User {id: $id})
         SET u.name = $name, u.bio = $bio, u.status = $status, u.links = $links, u.image = $image, u.indexed_at = $indexed_at, u.deleted = $deleted,
             u.uri = coalesce($uri, u.uri)
         RETURN coalesce(u.epoch, 'v0') AS epoch;",
    )
    .param("id", user.id.to_string())
    .param("uri", uri.map(str::to_string))
    .param("name", user.name.clone())
    .param("bio", user.bio.clone())
    .param("status", user.status.clone())
    .param("links", links)
    .param("image", user.image.clone())
    .param("indexed_at", user.indexed_at)
    .param("deleted", user.deleted);

    Ok(query)
}

/// Moves a user to epoch `v1`. There is no write of `v0`, so the epoch only moves up. A
/// missing node is created from `stub`, a [`UserDetails::from_pubky`] of the user, with no
/// `uri`: the flip writes the epoch before the profile, so a user whose first event is their
/// `social/v1` profile has no node yet. The profile write that follows fills it in. Its links are
/// `'[]'`, as [`create_user`] stores a stub's empty list.
pub fn set_user_epoch_v1(stub: &UserDetails) -> Query {
    Query::new(
        "set_user_epoch_v1",
        "MERGE (u:User {id: $id})
         ON CREATE SET u.name = $name, u.indexed_at = $indexed_at, u.deleted = $deleted, u.links = '[]'
         SET u.epoch = 'v1'",
    )
    .param("id", stub.id.to_string())
    .param("name", stub.name.clone())
    .param("indexed_at", stub.indexed_at)
    .param("deleted", stub.deleted)
}

/// Creates the discovery stub of a user Nexus has no node for, from `stub`, a
/// [`UserDetails::from_pubky`] of the user, with no `uri`. An existing node is left as it is:
/// key discovery looks the homeserver up between its check and this write, and a profile
/// indexed during that lookup must survive it. The links are `'[]'`, as [`create_user`] stores
/// a stub's empty list.
pub fn create_user_stub(stub: &UserDetails) -> Query {
    Query::new(
        "create_user_stub",
        "MERGE (u:User {id: $id})
         ON CREATE SET u.name = $name, u.indexed_at = $indexed_at, u.deleted = $deleted, u.links = '[]'",
    )
    .param("id", stub.id.to_string())
    .param("name", stub.name.clone())
    .param("indexed_at", stub.indexed_at)
    .param("deleted", stub.deleted)
}

/// Creates a Cypher query to add or edit a post to the graph database and handles its relationships.
/// # Arguments
/// * `post` - A reference to a `PostDetails` struct containing information about the post to be created or edited
/// * `replied` - The key of the post this one replies to, if any
/// * `reposted` - The key of the post this one reposts, if any
pub fn create_post(
    post: &PostDetails,
    replied: Option<&ResourceKey>,
    reposted: Option<&ResourceKey>,
) -> GraphResult<Query> {
    let mut cypher = String::new();
    let mut new_relationships = Vec::new();

    // Check if all the dependencies are consistent in the graph
    if replied.is_some() {
        cypher.push_str("
            MATCH (reply_parent_author:User {id: $reply_parent_author_id})-[:AUTHORED]->(reply_parent_post:Post {id: $reply_parent_post_id})
        ");
        new_relationships.push("MERGE (new_post)-[:REPLIED]->(reply_parent_post)");
    };
    if reposted.is_some() {
        cypher.push_str("
            MATCH (repost_parent_author:User {id: $repost_parent_author_id})-[:AUTHORED]->(repost_parent_post:Post {id: $repost_parent_post_id})
        ");
        new_relationships.push("MERGE (new_post)-[:REPOSTED]->(repost_parent_post)");
    }
    // Create the new post
    cypher.push_str(
        "
        MATCH (author:User {id: $author_id})
        OPTIONAL MATCH (author)-[:AUTHORED]->(existing_post:Post {id: $post_id})
        MERGE (author)-[:AUTHORED]->(new_post:Post {id: $post_id})
    ",
    );

    // Add relationships to the query
    cypher.push_str(&new_relationships.join("\n"));

    cypher.push_str(
        "
        // Set indexed_at only on creation
        ON CREATE SET
            new_post.indexed_at = $indexed_at
        SET new_post.uri = $uri,
            new_post.content = $content,
            new_post.kind = $kind,
            new_post.attachments = $attachments,
            new_post.lock = $lock,
            new_post.deleted = $deleted
        RETURN existing_post IS NOT NULL AS flag",
    );

    let kind = serde_json::to_string(&post.kind)
        .map_err(|e| GraphError::SerializationFailed(Box::new(e)))?;

    let mut cypher_query = Query::new("create_post", &cypher)
        .param("author_id", post.author.to_string())
        .param("post_id", post.id.to_string())
        .param("uri", post.uri.to_string())
        .param("content", post.content.to_string())
        .param("indexed_at", post.indexed_at)
        .param("kind", kind.trim_matches('"'))
        .param("attachments", post.attachments.clone())
        // Pass Option directly so None clears the property; "" would read back as Some("").
        .param("lock", post.lock.clone())
        .param("deleted", post.deleted);

    if let Some(parent) = replied {
        cypher_query = cypher_query
            .param("reply_parent_author_id", parent.owner_id.as_ref())
            .param("reply_parent_post_id", parent.resource_id.as_str());
    }
    if let Some(parent) = reposted {
        cypher_query = cypher_query
            .param("repost_parent_author_id", parent.owner_id.as_ref())
            .param("repost_parent_post_id", parent.resource_id.as_str());
    }

    Ok(cypher_query)
}

/// Claims the steps of a post's delete that must run once, the parent's score and the "a reply
/// was deleted" notifications: `first` is true for the first claim of the post node and false for
/// every later one. The claim is a property of the node, so it goes with the node's graph delete,
/// and no other writer sets or clears it: a PUT handled between a delete that stopped half-way and
/// its retry leaves it. No row when the graph has no such post. The first `SET` takes the node's
/// write lock before the claim is read, so two writers cannot both read it unset.
pub fn claim_post_delete(author_id: &str, post_id: &str) -> Query {
    Query::new(
        "claim_post_delete",
        "MATCH (:User {id: $author_id})-[:AUTHORED]->(p:Post {id: $post_id})
         SET p.delete_claiming = true
         WITH p, p.delete_claimed IS NULL AS first
         SET p.delete_claimed = true
         REMOVE p.delete_claiming
         RETURN first",
    )
    .param("author_id", author_id)
    .param("post_id", post_id)
}

/// Creates a `MENTIONED` relationship between a post and a user
/// # Arguments
/// * `author_id` - The unique identifier of the user who authored the post
/// * `post_id` - The unique identifier of the post where the mention occurs
/// * `mentioned_user_id` - The unique identifier of the user being mentioned in the post
pub fn create_mention_relationship(
    author_id: &str,
    post_id: &str,
    mentioned_user_id: &str,
) -> Query {
    Query::new(
        "create_mention_relationship",
        "MATCH (author:User {id: $author_id})-[:AUTHORED]->(post:Post {id: $post_id}),
              (mentioned_user:User {id: $mentioned_user_id})
         MERGE (post)-[:MENTIONED]->(mentioned_user)",
    )
    .param("author_id", author_id)
    .param("post_id", post_id)
    .param("mentioned_user_id", mentioned_user_id)
}

/// Reconciles the `COLLECTED` edges of a Collection post with its item list:
/// every existing edge is dropped and one is merged per item that exists in
/// the graph. Items that are not indexed get no edge. Returns `touched`, the
/// `[author_id, post_id]` pairs whose edges were removed or merged (a key may
/// repeat), so the caller can invalidate those post counts without knowing the
/// old envelope. Idempotent. Removed edges are only reported by the run that
/// removes them, so a failure between this query and the caller's invalidation
/// leaves the removed items' cached counts stale until the `PostCounts` TTL.
/// # Arguments
/// * `author_id` - The unique identifier of the user who authored the collection
/// * `post_id` - The unique identifier of the collection post
/// * `items` - `(author_id, post_id)` of the posts the collection curates
/// * `derived_from` - The post state `items` were parsed from; the reconcile is
///   a no-op when the graph holds a different kind or content, so a stale reader
///   (a backfill, a retried event) never overwrites a newer write. `None` skips
///   the check.
pub fn sync_collection_items(
    author_id: &str,
    post_id: &str,
    items: &[(PubkyId, String)],
    derived_from: Option<&PostDetails>,
) -> Query {
    let mut items: Vec<Vec<String>> = items
        .iter()
        .map(|(item_author_id, item_post_id)| {
            vec![item_author_id.to_string(), item_post_id.clone()]
        })
        .collect();
    // MERGE locks the item nodes in list order; a global order avoids deadlocks
    // between collections that share items.
    items.sort();
    items.dedup();
    Query::new(
        "sync_collection_items",
        "
        MATCH (:User {id: $author_id})-[:AUTHORED]->(c:Post {id: $post_id})
        WHERE $kind IS NULL OR (c.kind = $kind AND c.content = $content)
        OPTIONAL MATCH (c)-[old:COLLECTED]->(prev:Post)<-[:AUTHORED]-(prev_author:User)
        DELETE old
        // collect() drops nulls but keeps [null, null], so map a miss to a bare null.
        WITH c, collect(CASE WHEN prev IS NULL THEN NULL ELSE [prev_author.id, prev.id] END) AS previous
        // Aggregating subquery: yields one row even when $items is empty, so
        // `previous` survives a teardown.
        CALL {
            WITH c
            UNWIND $items AS item
            MATCH (:User {id: item[0]})-[:AUTHORED]->(p:Post {id: item[1]})
            // The spec validates URI shape only; a collection may list itself.
            WHERE p <> c
            MERGE (c)-[:COLLECTED]->(p)
            RETURN collect(item) AS current
        }
        RETURN previous + current AS touched
        ",
    )
    .param("author_id", author_id)
    .param("post_id", post_id)
    .param("items", items)
    .param("kind", derived_from.map(|post| post.kind.to_string()))
    .param("content", derived_from.map(|post| post.content.clone()))
}

/// Create a follows relationship between two users. Before creating the relationship,
/// it validates that both users exist in the database
/// Validates that both users exist before creating the relationship
/// # Arguments
/// * `follower_id` - The unique identifier of the user who will follow another user.
/// * `followee_id` - The unique identifier of the user to be followed.
/// * `indexed_at` - When the relationship is indexed. Stored only when this write creates the
///   relationship: a follow written again keeps the time of the first write.
pub fn create_follow(follower_id: &str, followee_id: &str, indexed_at: i64) -> Query {
    Query::new(
        "create_follow",
        "MATCH (follower:User {id: $follower_id}), (followee:User {id: $followee_id})
         // Check if follow already existed
         OPTIONAL MATCH (follower)-[existing:FOLLOWS]->(followee)
         MERGE (follower)-[r:FOLLOWS]->(followee)
         ON CREATE SET r.indexed_at = $indexed_at
         // Returns true if the follow relationship already existed
         RETURN existing IS NOT NULL AS flag;",
    )
    .param("follower_id", follower_id.to_string())
    .param("followee_id", followee_id.to_string())
    .param("indexed_at", indexed_at)
}

/// Creates a "BOOKMARKED" relationship between a user and a post authored by another user
/// # Arguments
/// * `user_id` - The unique identifier of the user bookmarking the post.
/// * `author_id` - The unique identifier of the user who authored the post.
/// * `post_id` - The unique identifier of the post being bookmarked.
/// * `bookmark_id` - A unique identifier for the bookmark relationship.
/// * `indexed_at` - When the bookmark is indexed. Stored only when this write creates the
///   relationship: a bookmark written again keeps the time of the first write.
///
/// Returns the relationship as `b`, with the time it holds after the write, and no row when the
/// user or the post is missing.
pub fn create_post_bookmark(
    user_id: &str,
    author_id: &str,
    post_id: &str,
    bookmark_id: &str,
    indexed_at: i64,
) -> Query {
    Query::new(
        "create_post_bookmark",
        "MATCH (u:User {id: $user_id})
        // We assume these nodes are already created. If not we would not be able to add a bookmark
        MATCH (author:User {id: $author_id})-[:AUTHORED]->(p:Post {id: $post_id})
        MERGE (u)-[b:BOOKMARKED]->(p)
        ON CREATE SET b.indexed_at = $indexed_at
        SET b.id = $bookmark_id
        RETURN b;",
    )
    .param("user_id", user_id)
    .param("author_id", author_id)
    .param("post_id", post_id)
    .param("bookmark_id", bookmark_id)
    .param("indexed_at", indexed_at)
}

/// Creates a `TAGGED` relationship between a user and a post authored by another user. The tag is uniquely
/// identified by a `label` and is associated with the post
/// # Arguments
/// * `user_id` - The unique identifier of the user tagging the post.
/// * `author_id` - The unique identifier of the user who authored the post.
/// * `post_id` - The unique identifier of the post being tagged.
/// * `tag_id` - A unique identifier for the tagging relationship.
/// * `tag_uri` - The address of the tag file (its event path), stored as the edge `uri`.
/// * `label` - A string representing the label of the tag.
/// * `indexed_at` - A timestamp representing when the tagging relationship was created or last updated.
///
pub fn create_post_tag(
    user_id: &str,
    author_id: &str,
    post_id: &str,
    tag_id: &str,
    tag_uri: &str,
    label: &str,
    indexed_at: i64,
) -> Query {
    Query::new(
        "create_post_tag",
        "MATCH (user:User {id: $user_id})
        // We assume these nodes are already created. If not we would not be able to add a tag
        MATCH (author:User {id: $author_id})-[:AUTHORED]->(post:Post {id: $post_id})
        // Check if tag already existed
        OPTIONAL MATCH (user)-[existing:TAGGED {label: $label}]->(post)
        MERGE (user)-[t:TAGGED {label: $label}]->(post)
        ON CREATE SET t.indexed_at = $indexed_at,
                      t.id = $tag_id
        SET t.uri = $tag_uri
        // Returns true if the post tag relationship already existed
        RETURN existing IS NOT NULL AS flag;",
    )
    .param("user_id", user_id)
    .param("author_id", author_id)
    .param("post_id", post_id)
    .param("tag_id", tag_id)
    .param("tag_uri", tag_uri)
    .param("label", label)
    .param("indexed_at", indexed_at)
}

/// Creates a `TAGGED` relationship between two users. The relationship is uniquely identified by a `label`
/// # Arguments
/// * `tagger_user_id` - The unique identifier of the user creating the tag.
/// * `tagged_user_id` - The unique identifier of the user being tagged.
/// * `tag_id` - A unique identifier for the tagging relationship.
/// * `tag_uri` - The address of the tag file (its event path), stored as the edge `uri`.
/// * `label` - A string representing the label of the tag.
/// * `indexed_at` - A timestamp indicating when the tagging relationship was created or last updated.
pub fn create_user_tag(
    tagger_user_id: &str,
    tagged_user_id: &str,
    tag_id: &str,
    tag_uri: &str,
    label: &str,
    indexed_at: i64,
) -> Query {
    Query::new(
        "create_user_tag",
        "MATCH (tagged_used:User {id: $tagged_user_id})
        MATCH (tagger:User {id: $tagger_user_id})
        // Check if tag already existed
        OPTIONAL MATCH (tagger)-[existing:TAGGED {label: $label}]->(tagged_used)
        MERGE (tagger)-[t:TAGGED {label: $label}]->(tagged_used)
        ON CREATE SET t.indexed_at = $indexed_at,
                      t.id = $tag_id
        SET t.uri = $tag_uri
        // Returns true if the user tag relationship already existed
        RETURN existing IS NOT NULL AS flag;",
    )
    .param("tagger_user_id", tagger_user_id)
    .param("tagged_user_id", tagged_user_id)
    .param("tag_id", tag_id)
    .param("tag_uri", tag_uri)
    .param("label", label)
    .param("indexed_at", indexed_at)
}

/// Creates a `TAGGED` relationship between a user and a generic Resource node.
/// The Resource is created (MERGE) if it does not already exist.
///
/// A resource tag is one edge per tagger, target and label, whichever app's folder wrote it,
/// as post and user tags are. Edges written before that still carry an `app` property: nothing
/// reads it, and the `MERGE` on `{label}` matches such an edge too, so a replay reuses it.
/// # Arguments
/// * `tagger_id` - The user creating the tag.
/// * `resource_id` - The deterministic 32-char hex Resource ID.
/// * `uri` - The normalized URI of the resource.
/// * `scheme` - The URI scheme (https, pubky, nostr, etc.)
/// * `tag_id` - A unique identifier for the tagging relationship.
/// * `tag_uri` - The address of the tag file (its event path), stored as the edge `uri`.
/// * `label` - The tag label.
/// * `indexed_at` - Timestamp when the tag was indexed.
#[allow(clippy::too_many_arguments)]
pub fn create_resource_tag(
    tagger_id: &str,
    resource_id: &str,
    uri: &str,
    scheme: &str,
    tag_id: &str,
    tag_uri: &str,
    label: &str,
    indexed_at: i64,
) -> Query {
    Query::new(
        "create_resource_tag",
        "MATCH (tagger:User {id: $tagger_id})
        MERGE (resource:Resource {id: $resource_id})
        ON CREATE SET
            resource.uri = $uri,
            resource.scheme = $scheme,
            resource.indexed_at = $indexed_at
        WITH tagger, resource
        OPTIONAL MATCH (tagger)-[existing:TAGGED {label: $label}]->(resource)
        MERGE (tagger)-[t:TAGGED {label: $label}]->(resource)
        ON CREATE SET t.id = $tag_id, t.indexed_at = $indexed_at
        SET t.uri = $tag_uri
        // Returns true if the edge already existed, and the time of the put that created it
        RETURN existing IS NOT NULL AS flag, t.indexed_at AS indexed_at;",
    )
    .param("tagger_id", tagger_id)
    .param("resource_id", resource_id)
    .param("uri", uri)
    .param("scheme", scheme)
    .param("tag_id", tag_id)
    .param("tag_uri", tag_uri)
    .param("label", label)
    .param("indexed_at", indexed_at)
}

/// Create a file node, or overwrite it: a file written again keeps the `indexed_at` of the
/// first write. Its variant URLs are not stored: they are rebuilt on read.
pub fn create_file(file: &FileDetails) -> GraphResult<Query> {
    let query = Query::new(
        "create_file",
        "MERGE (f:File {id: $id, owner_id: $owner_id})
         ON CREATE SET f.indexed_at = $indexed_at
         SET f.uri = $uri, f.created_at = $created_at, f.size = $size,
            f.src = $src, f.name = $name, f.content_type = $content_type;",
    )
    .param("id", file.id.to_string())
    .param("owner_id", file.owner_id.to_string())
    .param("uri", file.uri.to_string())
    .param("indexed_at", file.indexed_at)
    .param("created_at", file.created_at)
    .param("size", file.size)
    .param("src", file.src.to_string())
    .param("name", file.name.to_string())
    .param("content_type", file.content_type.to_string());

    Ok(query)
}

/// Create a homeserver
pub fn create_homeserver(homeserver_id: &str) -> Query {
    Query::new(
        "create_homeserver",
        "MERGE (hs:Homeserver {
          id: $id
        })
        RETURN hs;",
    )
    .param("id", homeserver_id)
}

/// Records an address the moderator took down, and the moderator tag that took it down;
/// see [`crate::models::takedown`]. A second tag on the same address keeps the first.
pub fn record_takedown(uri: &str, tag_uri: &str) -> Query {
    Query::new(
        "record_takedown",
        "MERGE (t:Takedown {uri: $uri})
         ON CREATE SET t.tag_uri = $tag_uri, t.indexed_at = timestamp()",
    )
    .param("uri", uri.to_string())
    .param("tag_uri", tag_uri.to_string())
}

/// Sets the `HOSTED_BY` relationship between a user and a homeserver.
///
/// If the user is already on the target homeserver, refreshes `resolved_at`.
/// If the user is on a different homeserver, replaces the old relationship.
/// MERGEs the target homeserver node if it doesn't exist yet.
///
/// `record` is the PKDNS record the binding is applied from, kept on the edge
/// as `record` (the signed packet, hex) and `record_ts` (its timestamp). `None`
/// (only tests bind without one) leaves the stored one; a replaced edge starts
/// without one.
pub fn set_user_homeserver(
    user_id: &str,
    homeserver_id: &str,
    record: Option<&crate::models::user::StoredRecord>,
) -> Query {
    Query::new(
        "set_user_homeserver",
        "MATCH (u:User {id: $user_id})

         // Remove existing HOSTED_BY only if homeserver changed
         OPTIONAL MATCH (u)-[old:HOSTED_BY]->(old_hs:Homeserver)
         WHERE old_hs.id <> $hs_id
         DELETE old

         WITH u

         // Ensure target homeserver and relationship exist
         MERGE (hs:Homeserver {id: $hs_id})
         MERGE (u)-[r:HOSTED_BY]->(hs)
         SET r.resolved_at = timestamp(),
             r.record = coalesce($record, r.record),
             r.record_ts = coalesce($record_ts, r.record_ts)",
    )
    .param("user_id", user_id.to_string())
    .param("hs_id", homeserver_id.to_string())
    .param("record", record.map(|record| record.packet.clone()))
    .param("record_ts", record.map(|record| record.timestamp))
}

/// Toggles the `stale` flag on a user's existing `HOSTED_BY` relationship and
/// refreshes `resolved_at`.
///
/// Homeserver switching is not fully implemented, so the bound homeserver is
/// never changed. Instead, when the published homeserver diverges (changed or
/// removed) the mapping is marked stale to pause indexing; when it realigns the
/// flag is cleared to resume.
///
/// `record` is the PKDNS record the flag is applied from, kept on the edge as
/// [`set_user_homeserver`] keeps it; `None`, when no record was found, leaves
/// the stored one.
pub fn set_user_homeserver_stale(
    user_id: &str,
    stale: bool,
    record: Option<&crate::models::user::StoredRecord>,
) -> Query {
    Query::new(
        "set_user_homeserver_stale",
        "MATCH (u:User {id: $user_id})-[r:HOSTED_BY]->(:Homeserver)
         SET r.stale = $stale,
             r.resolved_at = timestamp(),
             r.record = coalesce($record, r.record),
             r.record_ts = coalesce($record_ts, r.record_ts)",
    )
    .param("user_id", user_id.to_string())
    .param("stale", stale)
    .param("record", record.map(|record| record.packet.clone()))
    .param("record_ts", record.map(|record| record.timestamp))
}

/// Clears the post's reference outbox if it is still `outbox`: an append whose graph write
/// committed acknowledges only what it published.
pub fn resource_references_ack(author_id: &str, post_id: &str, outbox: &str) -> Query {
    Query::new(
        "resource_references_ack",
        r"
        MATCH (p:Post {id: $id}) WHERE EXISTS { (:User {id: $author})-[:AUTHORED]->(p) }
          AND p.resource_ref_outbox = $outbox
        REMOVE p.resource_ref_outbox
    ",
    )
    .param("author", author_id)
    .param("id", post_id)
    .param("outbox", outbox)
}

/// Marks that the post's references were retracted on the feed: the next reconcile puts them all.
pub fn resource_references_retracted(author_id: &str, post_id: &str) -> Query {
    Query::new(
        "resource_references_retracted",
        r"
        MATCH (p:Post {id: $id}) WHERE EXISTS { (:User {id: $author})-[:AUTHORED]->(p) }
        SET p.resource_ref_retracted = true
    ",
    )
    .param("author", author_id)
    .param("id", post_id)
}

/// The arguments of [`sync_resource_references`].
pub struct ResourceReferenceWrite<'a> {
    pub author_id: &'a str,
    pub post_id: &'a str,
    /// The content and kind the write was computed for: it runs only while the post has them.
    pub content: &'a str,
    pub kind: &'a str,
    /// The revision the write was computed from, and the one it writes.
    pub previous: &'a str,
    pub revision: &'a str,
    /// The lines to publish, saved on the post until their append is acknowledged.
    pub outbox: Option<String>,
    /// The indexed time of a new edge.
    pub at: i64,
    /// The Resources the post referenced before: one left with no relationship is deleted.
    pub old_targets: Vec<String>,
    /// Per edge type (`REPLIED`, `EMBEDS`, `COLLECTED`), the targets as maps of `id`, `uri`,
    /// `scheme` and `path` (the path of the post's address).
    pub groups: Vec<(&'static str, Vec<HashMap<String, String>>)>,
}

/// Reconciles the post's external reference edges with `write.groups` and saves its revision
/// and outbox, in one statement, only while the post is live with the content, kind and
/// revision the write was computed from; it returns a row then. A new edge and Resource take
/// `at`; an existing edge keeps its time and takes the write's path, which changes only when the
/// post's address does (the flip). Edges the groups no longer name are deleted, then each old
/// target left with no relationship.
pub fn sync_resource_references(write: ResourceReferenceWrite) -> Query {
    let mut cypher = String::from(
        r"
        MATCH (p:Post {id: $id}) WHERE EXISTS { (:User {id: $author})-[:AUTHORED]->(p) }
          AND p.content = $content AND p.kind = $kind AND NOT coalesce(p.deleted, false)
          AND coalesce(p.resource_ref_revision, '') = $previous
        SET p.resource_ref_revision = $revision, p.resource_ref_outbox = $outbox
        REMOVE p.resource_ref_retracted
        WITH p
    ",
    );
    for (n, (edge, _)) in write.groups.iter().enumerate() {
        cypher.push_str(&format!(
            r"
            FOREACH (item IN $targets_{n} |
                MERGE (r:Resource {{id: item.id}})
                ON CREATE SET r.uri = item.uri, r.scheme = item.scheme, r.indexed_at = $at
                MERGE (p)-[e:{edge}]->(r)
                ON CREATE SET e.indexed_at = $at
                SET e.object_path = item.path
            )
            WITH p
            CALL (p) {{ MATCH (p)-[e:{edge}]->(r:Resource)
                WHERE NOT r.id IN [item IN $targets_{n} | item.id] DELETE e }}
        "
        ));
    }
    // Orphans go in the edge transaction: a retry cannot forget an old target.
    cypher.push_str(
        r"
        CALL () {
            UNWIND $old_targets AS id MATCH (r:Resource {id: id})
            WITH DISTINCT r WHERE NOT EXISTS { (r)--() } DELETE r
        }
        RETURN p.id AS id
    ",
    );
    let mut query = Query::new("resource_references_sync", cypher)
        .param("author", write.author_id)
        .param("id", write.post_id)
        .param("content", write.content)
        .param("kind", write.kind)
        .param("old_targets", write.old_targets)
        .param("previous", write.previous)
        .param("revision", write.revision)
        .param("outbox", write.outbox)
        .param("at", write.at);
    for (n, (_, targets)) in write.groups.into_iter().enumerate() {
        query = query.param(&format!("targets_{n}"), targets);
    }
    query
}
