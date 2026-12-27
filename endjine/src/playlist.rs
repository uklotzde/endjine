// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    borrow::{Borrow, Cow},
    collections::HashSet,
};

use anyhow::{Context as _, anyhow, bail, ensure};
use futures_util::{
    TryStreamExt as _,
    stream::{BoxStream, FuturesOrdered},
};
use itertools::Itertools;
use relative_path::RelativePath;
use sqlx::{
    FromRow, SqliteConnection, SqliteExecutor, SqlitePool, sqlite::SqliteQueryResult,
    types::time::PrimitiveDateTime,
};

use crate::{
    DbUuid, FilePath, OriginTrackRef, Smartlist, Track, TrackFileResolver, TrackId,
    import_track_file_path,
};

crate::db_id!(PlaylistId);

/// Membership reference of new entries.
///
/// The semantics of this column are unknown. It is not related to the
/// position in the playlist, which is solely determined by the linked list.
/// 0 is the most common value in existing databases.
const NEW_MEMBERSHIP_REFERENCE: i64 = 0;

/// Condition for empty playlists without children.
macro_rules! empty_without_children {
    () => {
        r#""id" NOT IN (SELECT "listId" FROM "PlaylistEntity")
        AND "id" NOT IN (SELECT "parentListId" FROM "Playlist")"#
    };
}

/// Condition for playlists that no smartlist refers to.
///
/// Smartlists refer to their parent and to their successor by its path.
/// The separator that terminates the path is ignored.
macro_rules! without_smartlists {
    () => {
        r#""id" NOT IN (
            SELECT "id" FROM "PlaylistPath" WHERE RTRIM("path",';') IN (
                SELECT RTRIM("parentPlaylistPath",';') FROM "Smartlist"
                UNION ALL
                SELECT RTRIM("nextPlaylistPath",';') FROM "Smartlist"
            )
        )"#
    };
}

/// SQL for all empty playlists without children.
///
/// Older databases do not contain smartlists.
macro_rules! empty_playlists_sql {
    ($connection:expr, $prefix:literal, $suffix:literal) => {
        if Smartlist::is_available(&mut *$connection).await? {
            concat!(
                $prefix,
                empty_without_children!(),
                " AND ",
                without_smartlists!(),
                $suffix
            )
        } else {
            concat!($prefix, empty_without_children!(), $suffix)
        }
    };
}

#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct Playlist {
    pub id: PlaylistId,
    pub title: String,
    pub parent_list_id: PlaylistId,
    pub is_persisted: bool,
    pub next_list_id: PlaylistId,
    /// UTC timestamp encoded as plain date/time.
    pub last_edit_time: PrimitiveDateTime,
    pub is_explicitly_exported: bool,
}

impl Playlist {
    /// Fetches all [`Playlist`]s.
    ///
    /// Unfiltered and in no particular order.
    pub fn fetch_all<'a>(
        executor: impl SqliteExecutor<'a> + 'a,
    ) -> BoxStream<'a, sqlx::Result<Self>> {
        sqlx::query_as(r#"SELECT * FROM "Playlist" ORDER BY "id""#).fetch(executor)
    }

    /// Fetches all empty [`Playlist`]s without children.
    ///
    /// Both playlists and smartlists are considered as children.
    ///
    /// In no particular order.
    pub async fn fetch_all_empty_without_children(
        connection: &mut SqliteConnection,
    ) -> sqlx::Result<BoxStream<'_, sqlx::Result<Self>>> {
        let query = empty_playlists_sql!(
            connection,
            r#"SELECT * FROM "Playlist" WHERE "#,
            r#" ORDER BY "id""#
        );
        Ok(sqlx::query_as(query).fetch(connection))
    }

    /// Deletes a playlist from the database.
    pub async fn delete(&self, executor: impl SqliteExecutor<'_>) -> sqlx::Result<bool> {
        sqlx::query(r#"DELETE FROM "Playlist" WHERE "id"=?1"#)
            .bind(self.id)
            .execute(executor)
            .await
            .map(|result| {
                debug_assert!(result.rows_affected() <= 1);
                result.rows_affected() > 0
            })
    }

    /// Deletes all empty [`Playlist`]s.
    ///
    /// Parents whose children are all empty are deleted as well. Parents
    /// and successors of smartlists are kept. The successor cannot be replaced
    /// reliably, because it is unknown how Engine DJ sorts smartlists among
    /// playlists.
    ///
    /// Returns the total number of deleted playlists.
    ///
    /// Should run within a transaction.
    pub async fn delete_all_empty(connection: &mut SqliteConnection) -> sqlx::Result<u64> {
        let query = empty_playlists_sql!(connection, r#"DELETE FROM "Playlist" WHERE "#, "");
        let mut deleted_count = 0;
        loop {
            // Deleting empty leaves might turn their parents into empty leaves.
            let rows_affected = sqlx::query(query)
                .execute(&mut *connection)
                .await?
                .rows_affected();
            if rows_affected == 0 {
                return Ok(deleted_count);
            }
            deleted_count += rows_affected;
        }
    }

    /// Loads a single [`Playlist`] by ID.
    ///
    /// Returns `Ok(None)` if the requested [`Playlist`] has not been found.
    pub async fn try_load(
        executor: impl SqliteExecutor<'_>,
        id: PlaylistId,
    ) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(r#"SELECT * FROM "Playlist" WHERE "id"=?1"#)
            .bind(id)
            .fetch_optional(executor)
            .await
    }

    pub async fn find_id_by_path(
        executor: impl SqliteExecutor<'_>,
        path: &str,
    ) -> sqlx::Result<Option<PlaylistId>> {
        let path = if path.ends_with(PLAYLIST_PATH_SEGMENT_SEPARATOR) {
            Cow::Borrowed(path)
        } else {
            // Terminate the path.
            Cow::Owned([path, PLAYLIST_PATH_SEGMENT_SEPARATOR].concat())
        };
        sqlx::query_scalar(r#"SELECT "id" FROM "PlaylistPath" WHERE "path"=?1"#)
            .bind(path)
            .fetch_optional(executor)
            .await
    }

    /// Finds the ID of a [`Playlist`] by its path.
    ///
    /// Fails if the playlist does not exist.
    pub async fn load_id_by_path(
        executor: impl SqliteExecutor<'_>,
        path: &str,
    ) -> anyhow::Result<PlaylistId> {
        Self::find_id_by_path(executor, path)
            .await
            .context("find playlist by path")?
            .with_context(|| format!("playlist \"{path}\" not found"))
    }

    /// Appends tracks to a playlist.
    ///
    /// Fails if the linked list of the playlist has no unambiguous last entry.
    /// Use [`Self::replace_tracks()`] for repairing it.
    ///
    /// Returns all duplicate tracks that have been ignored.
    ///
    /// Must run within a transaction in isolation.
    pub async fn append_tracks(
        connection: &mut SqliteConnection,
        id: PlaylistId,
        track_refs: impl IntoIterator<Item = OriginTrackRef>,
    ) -> anyhow::Result<Vec<OriginTrackRef>> {
        let last_entity = PlaylistEntity::try_load_last_of_list(connection, id).await?;

        let mut prev_entity_id =
            last_entity.map_or(PlaylistEntityId::INVALID_ZERO, |entity| entity.id);

        // Append each track as a new playlist entry.
        let mut ignored_track_refs = Vec::new();
        for track_ref in track_refs {
            let OriginTrackRef {
                id: track_id,
                db_uuid,
            } = &track_ref;
            let query_result = sqlx::query(
                r#"INSERT OR IGNORE INTO "PlaylistEntity"
                   ("listId", "trackId", "databaseUuid", "nextEntityId", "membershipReference")
                   VALUES (?1, ?2, ?3, ?4, ?5)"#,
            )
            .bind(id)
            .bind(track_id)
            .bind(db_uuid)
            .bind(PlaylistEntityId::INVALID_ZERO)
            .bind(NEW_MEMBERSHIP_REFERENCE)
            .execute(&mut *connection)
            .await?;

            debug_assert!(query_result.rows_affected() <= 1);
            if query_result.rows_affected() == 0 {
                // Ignore duplicate tracks.
                ignored_track_refs.push(track_ref);
                continue;
            }

            let new_entity_id = PlaylistEntityId::new(query_result.last_insert_rowid());

            // Update the previous entry to point to this new entry.
            if prev_entity_id.is_valid() {
                // Maintain the linked list structure.
                sqlx::query(r#"UPDATE "PlaylistEntity" SET "nextEntityId"=?1 WHERE "id"=?2"#)
                    .bind(new_entity_id)
                    .bind(prev_entity_id)
                    .execute(&mut *connection)
                    .await?;
            }

            // Set up for next iteration.
            prev_entity_id = new_entity_id;
        }

        Ok(ignored_track_refs)
    }

    /// Replaces all tracks in a playlist.
    ///
    /// This method replaces all existing tracks in the playlist.
    /// It reuses existing entries where possible. Entries that are not
    /// reachable due to a broken linked list are deleted.
    ///
    /// Returns all duplicate tracks that have been ignored.
    ///
    /// Must run within a transaction in isolation.
    pub async fn replace_tracks(
        connection: &mut SqliteConnection,
        id: PlaylistId,
        track_refs: impl IntoIterator<Item = OriginTrackRef>,
    ) -> anyhow::Result<Vec<OriginTrackRef>> {
        // Delete invalid entries first, which must not be reused and would
        // violate the uniqueness constraint below.
        PlaylistEntity::delete_invalid(connection, id).await?;
        let existing_entries = PlaylistEntity::load_list(&mut *connection, id).await?;
        // Only reuse entries that are linked consecutively. The linked list
        // might be broken, i.e. contain cycles or multiple first entries.
        let mut seen_entry_ids = HashSet::new();
        let mut next_entry_id = None;
        let mut reusable_entry_ids = existing_entries
            .into_iter()
            .take_while(|entry| {
                next_entry_id
                    .replace(entry.next_entity_id)
                    .is_none_or(|next_entry_id| next_entry_id == entry.id)
                    && seen_entry_ids.insert(entry.id)
            })
            .map(|entry| entry.id)
            .peekable();
        let mut track_refs = track_refs.into_iter();
        let mut last_reused_entry_id = None;
        let mut ignored_track_refs = Vec::new();

        // Prevent uniqueness constraint violations between replaced and
        // remaining existing entries. This works, because the trackId
        // is not defined as a foreign key.
        let query_result = sqlx::query(
            r#"UPDATE "PlaylistEntity"
                    SET "trackId"=-"trackId"
                    WHERE "listId"=?1 AND "trackId">0"#,
        )
        .bind(id)
        .execute(&mut *connection)
        .await?;
        log::debug!(
            "Replacing {} entry(ies) in playlist {id}",
            query_result.rows_affected()
        );

        // Reuse existing entries in order. An entry is only consumed after
        // it has been updated successfully. This ensures that the reused
        // entries form a contiguous prefix of the existing linked list.
        while let Some(&entry_id) = reusable_entry_ids.peek() {
            let Some(track_ref) = track_refs.next() else {
                break;
            };
            let OriginTrackRef {
                id: track_id,
                db_uuid,
            } = &track_ref;
            debug_assert!(*track_id > TrackId::INVALID_ZERO);
            let query_result = sqlx::query(
                r#"UPDATE OR IGNORE "PlaylistEntity"
                    SET "trackId"=?1, "databaseUuid"=?2
                    WHERE "id"=?3"#,
            )
            .bind(track_id)
            .bind(db_uuid)
            .bind(entry_id)
            .execute(&mut *connection)
            .await?;

            debug_assert!(query_result.rows_affected() <= 1);
            if query_result.rows_affected() == 0 {
                // Ignore duplicate tracks.
                ignored_track_refs.push(track_ref);
                continue;
            }

            reusable_entry_ids.next();
            last_reused_entry_id = Some(entry_id);
        }

        if let Some(last_reused_entry_id) = last_reused_entry_id {
            // Terminate linked list.
            sqlx::query(
                r#"UPDATE "PlaylistEntity"
                   SET "nextEntityId"=?1
                   WHERE "id"=?2"#,
            )
            .bind(PlaylistEntityId::INVALID_ZERO)
            .bind(last_reused_entry_id)
            .execute(&mut *connection)
            .await?;
        }

        // Delete all entries that have not been reused.
        PlaylistEntity::delete_invalid(connection, id).await?;

        // The remaining tracks need to be added as new entries,
        // if all existing entries have been reused.
        let remaining_ignored_tracks_refs = Self::append_tracks(connection, id, track_refs).await?;
        ignored_track_refs.extend(remaining_ignored_tracks_refs);
        Ok(ignored_track_refs)
    }
}

/// Determines the track path in the database of a file path.
///
/// Relative paths refer to the library directory.
fn resolve_track_path<'p>(
    resolver: &TrackFileResolver,
    file_path: FilePath<'p>,
) -> anyhow::Result<Cow<'p, RelativePath>> {
    if file_path.is_relative() {
        import_track_file_path(resolver.library_path(), file_path)
    } else {
        resolver.track_path(&file_path.to_path()).map(Cow::Owned)
    }
}

/// Finds the tracks of files in the library.
///
/// Absolute file paths are converted by [`TrackFileResolver::track_path()`].
/// Fails if any of the tracks is not found.
pub async fn resolve_playlist_track_refs_from_file_paths<'p>(
    pool: &SqlitePool,
    local_db_uuid: DbUuid,
    resolver: &TrackFileResolver,
    track_paths: impl IntoIterator<Item = FilePath<'p>>,
) -> anyhow::Result<Vec<OriginTrackRef>> {
    let track_refs_fut = track_paths
        .into_iter()
        .map(|track_path| {
            resolve_track_path(resolver, track_path.clone())
                .map(|track_path| async move {
                    let track_ref = Track::find_ref_by_path(pool, &track_path)
                        .await
                        .with_context(|| {
                            format!("find reference of track path \"{track_path}\"")
                        })?;
                    let Some(track_ref) = track_ref else {
                        bail!("unknown track path \"{track_path}\"");
                    };
                    track_ref.to_origin(local_db_uuid)
                })
                .with_context(|| format!("import track file path \"{track_path}\""))
        })
        .collect::<anyhow::Result<FuturesOrdered<_>>>()?;
    track_refs_fut.try_collect::<Vec<_>>().await
}

crate::db_id!(PlaylistEntityId);

/// Entry in a [`Playlist`].
///
/// The terminology used in the schema is confusing and the table
/// should have been named `PlaylistEntry` instead of `PlaylistEntity`.
#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct PlaylistEntity {
    pub id: PlaylistEntityId,
    pub list_id: PlaylistId,
    pub track_id: TrackId,
    pub database_uuid: DbUuid,
    pub next_entity_id: PlaylistEntityId,
    pub membership_reference: i64,
}

impl PlaylistEntity {
    #[must_use]
    pub const fn track_ref(&self) -> OriginTrackRef {
        let Self {
            track_id,
            database_uuid,
            ..
        } = self;
        OriginTrackRef {
            id: *track_id,
            db_uuid: *database_uuid,
        }
    }

    /// Fetches all [`PlaylistEntity`]s.
    ///
    /// Unfiltered and in no particular order.
    pub fn fetch_all<'a>(
        executor: impl SqliteExecutor<'a> + 'a,
    ) -> BoxStream<'a, sqlx::Result<Self>> {
        sqlx::query_as(r#"SELECT * FROM "PlaylistEntity" ORDER BY "id""#).fetch(executor)
    }

    /// Fetches all entries of a [`Playlist`].
    ///
    /// Ordered by position in the playlist, i.e. by following the linked list
    /// from the first entry, which is not referenced by any other entry.
    ///
    /// Entries that are not reachable from the first entry are omitted.
    pub fn fetch_list<'a>(
        executor: impl SqliteExecutor<'a> + 'a,
        list_id: PlaylistId,
    ) -> BoxStream<'a, sqlx::Result<Self>> {
        sqlx::query_as(
            r#"WITH RECURSIVE "chain"("id", "position") AS (
                SELECT "id", 0 FROM "PlaylistEntity" AS "first"
                WHERE "listId"=?1 AND NOT EXISTS (
                    SELECT 1 FROM "PlaylistEntity"
                    WHERE "listId"=?1 AND "nextEntityId"="first"."id"
                )
                UNION ALL
                SELECT "PlaylistEntity"."nextEntityId", "chain"."position"+1
                FROM "chain" JOIN "PlaylistEntity" ON "PlaylistEntity"."id"="chain"."id"
                WHERE "PlaylistEntity"."nextEntityId"<>0
                -- Terminate on cycles.
                AND "chain"."position"<(SELECT COUNT(*) FROM "PlaylistEntity" WHERE "listId"=?1)
            )
            SELECT "PlaylistEntity".* FROM "chain"
            JOIN "PlaylistEntity" ON "PlaylistEntity"."id"="chain"."id"
            WHERE "PlaylistEntity"."listId"=?1
            ORDER BY "chain"."position""#,
        )
        .bind(list_id)
        .fetch(executor)
    }

    /// Loads all entries of a [`Playlist`].
    ///
    /// Ordered by the canonical position in the playlist.
    pub async fn load_list<'a>(
        executor: impl SqliteExecutor<'a> + 'a,
        list_id: PlaylistId,
    ) -> sqlx::Result<Vec<Self>> {
        Self::fetch_list(executor, list_id).try_collect().await
    }

    /// Deletes all entries of a [`Playlist`].
    pub async fn delete_list(
        executor: impl SqliteExecutor<'_>,
        list_id: PlaylistId,
    ) -> sqlx::Result<SqliteQueryResult> {
        sqlx::query(r#"DELETE FROM "PlaylistEntity" WHERE "listId"=?1"#)
            .bind(list_id)
            .execute(executor)
            .await
    }

    /// Deletes all entries of a [`Playlist`] without a valid track id.
    async fn delete_invalid(
        connection: &mut SqliteConnection,
        list_id: PlaylistId,
    ) -> sqlx::Result<()> {
        sqlx::query(
            r#"DELETE FROM "PlaylistEntity"
            WHERE "listId"=?1 AND ("trackId" IS NULL OR "trackId"<=0)"#,
        )
        .bind(list_id)
        .execute(connection)
        .await?;
        Ok(())
    }

    pub async fn count_list(
        executor: impl SqliteExecutor<'_>,
        list_id: PlaylistId,
    ) -> sqlx::Result<u64> {
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM "PlaylistEntity" WHERE "listId"=?1"#)
            .bind(list_id)
            .fetch_one(executor)
            .await
    }

    /// Reads the (unambiguous) database UUID for this playlist's entries.
    ///
    /// Returns `Ok(None)` if the requested [`Playlist`] has no entries.
    pub async fn try_load_db_uuid_of_list(
        connection: &mut SqliteConnection,
        list_id: PlaylistId,
    ) -> anyhow::Result<Option<DbUuid>> {
        let uuid = sqlx::query_scalar(
            r#"SELECT DISTINCT "databaseUuid" FROM "PlaylistEntity" WHERE "listId"=?1 LIMIT 2"#,
        )
        .bind(list_id)
        .fetch_all(&mut *connection)
        .await?
        .into_iter()
        .at_most_one()
        .map_err(|_| anyhow!("playlist entries reference multiple database UUIDs"))?;

        let Some(uuid) = uuid else {
            // Playlist is empty.
            debug_assert_eq!(
                PlaylistEntity::count_list(&mut *connection, list_id)
                    .await
                    .ok(),
                Some(0)
            );
            return Ok(None);
        };
        Ok(Some(uuid))
    }

    /// Loads the last item of a list.
    ///
    /// Returns `Ok(None)` if the list is empty. Fails if the last item
    /// is ambiguous or missing, i.e. if the linked list is broken.
    pub async fn try_load_last_of_list(
        connection: &mut SqliteConnection,
        list_id: PlaylistId,
    ) -> anyhow::Result<Option<Self>> {
        let last_entity = sqlx::query_as::<_, Self>(
            r#"SELECT * FROM "PlaylistEntity"
               WHERE "nextEntityId"=0 AND "listId"=?1
               LIMIT 2"#,
        )
        .bind(list_id)
        .fetch_all(&mut *connection)
        .await?
        .into_iter()
        .at_most_one()
        .map_err(|_| anyhow!("playlist with multiple last entries"))?;

        let Some(last_entity) = last_entity else {
            // The linked list might be broken, e.g. contain a cycle.
            let count = Self::count_list(&mut *connection, list_id).await?;
            ensure!(
                count == 0,
                "playlist {list_id} with {count} entry(ies) has no last entry"
            );
            return Ok(None);
        };
        Ok(Some(last_entity))
    }

    /// Loads a single [`PlaylistEntity`] by ID.
    ///
    /// Returns `Ok(None)` if the requested [`PlaylistEntity`] has not been found.
    pub async fn try_load(
        executor: impl SqliteExecutor<'_>,
        id: PlaylistEntityId,
    ) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(r#"SELECT * FROM "PlaylistEntity" WHERE "id"=?1"#)
            .bind(id)
            .fetch_optional(executor)
            .await
    }
}

crate::db_id!(PlaylistAllChildrenId);

#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct PlaylistAllChildren {
    pub id: PlaylistAllChildrenId,
    pub child_list_id: PlaylistId,
}

crate::db_id!(PlaylistAllParentId);

#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct PlaylistAllParent {
    pub id: PlaylistAllParentId,
    pub parent_list_id: PlaylistId,
}

crate::db_id!(PlaylistPathId);

#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct PlaylistPath {
    pub id: i64,
    pub path: String,
    pub position: i64,
}

pub const PLAYLIST_PATH_SEGMENT_SEPARATOR: &str = ";";

#[must_use]
pub fn is_valid_playlist_path_segment(segment: &str) -> bool {
    !segment.is_empty() && !segment.contains(PLAYLIST_PATH_SEGMENT_SEPARATOR)
}

#[must_use]
pub fn concat_playlist_path_segments_to_string<'s, S>(
    segments: impl IntoIterator<Item = &'s S>,
) -> String
where
    S: Borrow<str> + ?Sized + 's,
{
    #[expect(unstable_name_collisions, reason = "itertools")]
    segments
        .into_iter()
        .map(Borrow::borrow)
        .inspect(|segment| {
            debug_assert!(is_valid_playlist_path_segment(segment));
        })
        .intersperse(PLAYLIST_PATH_SEGMENT_SEPARATOR)
        .chain(std::iter::once(PLAYLIST_PATH_SEGMENT_SEPARATOR))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use futures_util::TryStreamExt as _;

    use crate::{
        DbUuid, FilePath, OriginTrackRef, TrackFileResolver, TrackId,
        test_db::{empty_database, execute, insert_track},
        tests::{library_path, root_path},
    };

    use super::{
        Playlist, PlaylistEntity, PlaylistId, resolve_playlist_track_refs_from_file_paths,
    };

    #[tokio::test]
    async fn replace_tracks_of_broken_lists() {
        const LIST_ID: PlaylistId = PlaylistId::new(1);
        // Tuples of (id, trackId, nextEntityId).
        for entries in [
            &[][..],
            &[(1, 11, 2), (2, 12, 3), (3, 13, 0)],
            // Cycle without a first entry.
            &[(1, 11, 2), (2, 12, 1)],
            // Cycle after the first entry.
            &[(1, 11, 2), (2, 12, 3), (3, 13, 2)],
            // Multiple lists.
            &[(1, 11, 2), (2, 12, 0), (3, 13, 4), (4, 14, 0)],
            // Valid list with an unreachable cycle.
            &[(1, 11, 0), (2, 12, 3), (3, 13, 2)],
            // Leftovers of replaced entries.
            &[(1, 11, 2), (2, 12, 0), (3, -11, 4), (4, -12, 3)],
            &[(1, -11, 2), (2, 12, 3), (3, 0, 4), (4, 13, 0)],
        ] {
            for track_ids in [&[][..], &[12], &[21, 12, 11], &[21, 22, 23, 24, 25, 26]] {
                let pool = empty_database().await;
                let mut connection = pool.acquire().await.unwrap();
                sqlx::query(r#"INSERT INTO "Playlist" ("id") VALUES (?1)"#)
                    .bind(LIST_ID)
                    .execute(&mut *connection)
                    .await
                    .unwrap();
                for (id, track_id, next_entity_id) in entries {
                    sqlx::query(
                        r#"INSERT INTO "PlaylistEntity" ("id","listId","trackId","databaseUuid","nextEntityId","membershipReference") VALUES (?1,?2,?3,?4,?5,0)"#,
                    )
                    .bind(id)
                    .bind(LIST_ID)
                    .bind(track_id)
                    .bind(DbUuid::nil())
                    .bind(next_entity_id)
                    .execute(&mut *connection)
                    .await
                    .unwrap();
                }
                let track_refs = track_ids
                    .iter()
                    .map(|id| OriginTrackRef {
                        id: TrackId::new(*id),
                        db_uuid: DbUuid::nil(),
                    })
                    .collect::<Vec<_>>();

                let ignored =
                    Playlist::replace_tracks(&mut connection, LIST_ID, track_refs.clone())
                        .await
                        .unwrap();

                assert_eq!(ignored, []);
                let replaced = PlaylistEntity::load_list(&mut *connection, LIST_ID)
                    .await
                    .unwrap()
                    .iter()
                    .map(PlaylistEntity::track_ref)
                    .collect::<Vec<_>>();
                assert_eq!(replaced, track_refs, "{entries:?}");
                let count = PlaylistEntity::count_list(&mut *connection, LIST_ID)
                    .await
                    .unwrap();
                assert_eq!(count, track_refs.len() as u64, "{entries:?}");
            }
        }
    }

    #[tokio::test]
    async fn resolve_track_refs_in_music_dir() {
        let root_path = root_path();
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Music/a.mp3").await;
        let resolver = TrackFileResolver::new(library_path(&root_path.join("DJ")));
        let resolve = async |resolver: &TrackFileResolver, path: &Path| {
            resolve_playlist_track_refs_from_file_paths(
                &pool,
                DbUuid::nil(),
                resolver,
                [FilePath::import_path(path).unwrap()],
            )
            .await
        };
        let library_file = root_path.join("DJ").join("Music").join("a.mp3");
        let mounted_file = root_path.join("mnt").join("a.mp3");
        assert_eq!(resolve(&resolver, &library_file).await.unwrap().len(), 1);
        assert!(resolve(&resolver, &mounted_file).await.is_err());

        let resolver = resolver.with_music_dir(root_path.join("mnt"));
        assert_eq!(resolve(&resolver, &mounted_file).await.unwrap().len(), 1);
        assert!(resolve(&resolver, &library_file).await.is_err());
        // Relative to the library.
        let track_path = Path::new("../Music/a.mp3");
        assert_eq!(resolve(&resolver, track_path).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn append_tracks_fails_for_broken_list() {
        const LIST_ID: PlaylistId = PlaylistId::new(1);
        let pool = empty_database().await;
        execute(
            &pool,
            r#"INSERT INTO "Playlist" ("id") VALUES (1);
            INSERT INTO "PlaylistEntity" ("id","listId","trackId","nextEntityId") VALUES (1,1,11,2),(2,1,12,99);"#,
        )
        .await;
        let mut connection = pool.acquire().await.unwrap();
        let track_ref = OriginTrackRef {
            id: TrackId::new(13),
            db_uuid: DbUuid::nil(),
        };

        assert!(
            Playlist::append_tracks(&mut connection, LIST_ID, [track_ref])
                .await
                .is_err()
        );
        let count = PlaylistEntity::count_list(&mut *connection, LIST_ID)
            .await
            .unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn keep_parents_of_smartlists() {
        let pool = empty_database().await;
        execute(
            &pool,
            r#"INSERT INTO "Playlist" ("id","title","parentListId","isPersisted","nextListId","lastEditTime","isExplicitlyExported") VALUES
            (1,'Parent',0,1,0,'2026-01-01 00:00:00',0),
            (2,'Smart',1,1,0,'2026-01-01 00:00:00',0),
            (3,'Empty',0,1,1,'2026-01-01 00:00:00',0),
            (4,'Child',3,1,0,'2026-01-01 00:00:00',0),
            (5,'Tracks',0,1,3,'2026-01-01 00:00:00',0),
            (6,'Smart',0,1,5,'2026-01-01 00:00:00',0);
            INSERT INTO "PlaylistEntity" ("listId","trackId","nextEntityId") VALUES (5,1,0);
            INSERT INTO "Smartlist" ("listUuid","title","parentPlaylistPath") VALUES
            ('a','A','Parent;Smart;'),('b','B','');"#,
        )
        .await;
        let mut connection = pool.acquire().await.unwrap();

        let empty = Playlist::fetch_all_empty_without_children(&mut connection)
            .await
            .unwrap()
            .map_ok(|playlist| playlist.id)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(empty, [4, 6].map(PlaylistId::new));

        assert_eq!(
            Playlist::delete_all_empty(&mut connection).await.unwrap(),
            3
        );
        let remaining = Playlist::fetch_all(&mut *connection)
            .map_ok(|playlist| playlist.id)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(remaining, [1, 2, 5].map(PlaylistId::new));

        // Without smartlists.
        sqlx::query(r#"DROP TABLE "Smartlist""#)
            .execute(&mut *connection)
            .await
            .unwrap();
        assert_eq!(
            Playlist::delete_all_empty(&mut connection).await.unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn keep_successors_of_smartlists() {
        let pool = empty_database().await;
        execute(
            &pool,
            r#"INSERT INTO "Playlist" ("id","title","parentListId","isPersisted","nextListId","lastEditTime","isExplicitlyExported") VALUES
            (1,'Next',0,1,0,'2026-01-01 00:00:00',0),
            (2,'Empty',0,1,1,'2026-01-01 00:00:00',0);
            INSERT INTO "Smartlist" ("listUuid","title","parentPlaylistPath","nextPlaylistPath") VALUES
            ('a','A','','Next;'),('b','B','','');"#,
        )
        .await;
        let mut connection = pool.acquire().await.unwrap();

        assert_eq!(
            Playlist::delete_all_empty(&mut connection).await.unwrap(),
            1
        );
        let remaining = Playlist::fetch_all(&mut *connection)
            .map_ok(|playlist| playlist.id)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(remaining, [PlaylistId::new(1)]);
    }

    #[test]
    fn concat_playlist_path_segments_to_string() {
        assert_eq!(
            super::concat_playlist_path_segments_to_string({
                let empty_array: [&str; 0] = [];
                empty_array
            }),
            ";"
        );
        assert_eq!(
            super::concat_playlist_path_segments_to_string(["foo"]),
            "foo;"
        );
        assert_eq!(
            super::concat_playlist_path_segments_to_string(["foo", "bar"]),
            "foo;bar;"
        );
        assert_eq!(
            super::concat_playlist_path_segments_to_string(["foo bar"]),
            "foo bar;"
        );
    }
}
