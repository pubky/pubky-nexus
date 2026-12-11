//! Concrete migrations the daemon can register. The manager does not depend on these types.

use super::manager::{Migration, MigrationManager};
use resource_changes_seed_1792071211::ResourceChangesSeed1792071211;

use collected_edges_backfill_1789344000::CollectedEdgesBackfill1789344000;
use event_line_homeserver_backfill_1794005092::EventLineHomeserverBackfill1794005092;
use file_details_keys_retire_1792145757::FileDetailsKeysRetire1792145757;
use overwritten_profile_restore_1795036051::OverwrittenProfileRestore1795036051;
use post_content_index_author_setup_1780531200::PostContentIndexAuthorSetup1780531200;
use post_content_index_setup_1780444800::PostContentIndexSetup1780444800;
use post_content_index_sort_setup_1795086590::PostContentIndexSortSetup1795086590;
use post_deleted_flag_1790899200::PostDeletedFlag1790899200;
use primary_user_cursors_seed_1796922675::PrimaryUserCursorsSeed1796922675;
use remove_muted_1771718400::RemoveMuted1771718400;
use resource_node_setup_1774000000::ResourceNodeSetup1774000000;
use resource_stream_keys_retire_1790208000::ResourceStreamKeysRetire1790208000;
use resource_tag_keys_retire_1792076035::ResourceTagKeysRetire1792076035;
use uri_backfill_1791196997::UriBackfill1791196997;
use user_counts_keys_retire_1792418266::UserCountsKeysRetire1792418266;
use user_deleted_flag_1780617600::UserDeletedFlag1780617600;
use user_details_cache_retire_1792160000::UserDetailsCacheRetire1792160000;
use user_epoch_backfill_1791812997::UserEpochBackfill1791812997;
use user_search_state_backfill_1792157548::UserSearchStateBackfill1792157548;
use users_by_pk_reindex_1751635096::UsersByPkReindex1751635096;
use users_by_tags_index_backfill_1786924800::UsersByTagsIndexBackfill1786924800;

/// Registers this daemon's migrations with the manager.
///
/// After `db migration new`, add `Box::new(YourMigration)` here.
pub fn import_migrations(migration_manager: &mut MigrationManager) {
    let migrations: Vec<Box<dyn Migration>> = vec![
        // Note: Add your migrations here to be picked up by the manager
        Box::new(UsersByPkReindex1751635096),
        Box::new(RemoveMuted1771718400),
        Box::new(ResourceNodeSetup1774000000),
        Box::new(PostContentIndexSetup1780444800),
        Box::new(PostContentIndexAuthorSetup1780531200),
        // UserDeletedFlag must precede the users-by-tags backfill: the backfill
        // filters tombstones by `deleted`, which only this migration sets.
        Box::new(UserDeletedFlag1780617600),
        Box::new(UsersByTagsIndexBackfill1786924800),
        Box::new(CollectedEdgesBackfill1789344000),
        Box::new(PostDeletedFlag1790899200),
        Box::new(UriBackfill1791196997),
        Box::new(ResourceStreamKeysRetire1790208000),
        Box::new(UserEpochBackfill1791812997),
        Box::new(ResourceTagKeysRetire1792076035),
        Box::new(FileDetailsKeysRetire1792145757),
        Box::new(UserCountsKeysRetire1792418266),
        // OverwrittenProfileRestore must precede both: the search backfill indexes the
        // names it restores, from the documents the retire migration deletes.
        Box::new(OverwrittenProfileRestore1795036051),
        Box::new(UserSearchStateBackfill1792157548),
        Box::new(UserDetailsCacheRetire1792160000),
        Box::new(PostContentIndexSortSetup1795086590),
        Box::new(EventLineHomeserverBackfill1794005092),
        Box::new(ResourceChangesSeed1792071211),
        Box::new(PrimaryUserCursorsSeed1796922675),
    ];
    for migration in migrations {
        migration_manager.register(migration);
    }
}

// `db migration new` appends `pub mod …;` here.
// pub mod tag_counts_reset_1739459180;
pub mod collected_edges_backfill_1789344000;
pub mod event_line_homeserver_backfill_1794005092;
pub mod file_details_keys_retire_1792145757;
pub mod overwritten_profile_restore_1795036051;
pub mod post_content_index_author_setup_1780531200;
pub mod post_content_index_setup_1780444800;
pub mod post_content_index_sort_setup_1795086590;
pub mod post_deleted_flag_1790899200;
pub mod remove_muted_1771718400;
pub mod resource_node_setup_1774000000;
pub mod resource_stream_keys_retire_1790208000;
pub mod resource_tag_keys_retire_1792076035;
pub mod uri_backfill_1791196997;
pub mod user_counts_keys_retire_1792418266;
pub mod user_deleted_flag_1780617600;
pub mod user_details_cache_retire_1792160000;
pub mod user_epoch_backfill_1791812997;
pub mod user_search_state_backfill_1792157548;
pub mod users_by_pk_reindex_1751635096;
pub mod users_by_tags_index_backfill_1786924800;

pub mod primary_user_cursors_seed_1796922675;
pub mod resource_changes_seed_1792071211;
