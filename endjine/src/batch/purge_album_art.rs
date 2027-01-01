// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use sqlx::SqliteTransaction;

use crate::{AlbumArt, album_art::NULL_ALBUM_ART_ID};

/// Purge album art from all tracks.
///
/// Album art could be restored by re-importing track metadata from files.
///
/// Returns the number of rows deleted from `AlbumArt` (excluding the NULL
/// album art).
pub async fn purge_album_art(tx: &mut SqliteTransaction<'_>) -> sqlx::Result<u64> {
    // Although the albumArtId column is nullable in the database schema
    // Engine DJ chokes up when encountering NULL values. All tracks must
    // at least reference the NULL album art.
    sqlx::query(
        r#"INSERT INTO "AlbumArt" ("id","hash","albumArt") VALUES (?1,NULL,NULL)
           ON CONFLICT ("id") DO UPDATE SET "hash"=NULL,"albumArt"=NULL"#,
    )
    .bind(NULL_ALBUM_ART_ID)
    .execute(&mut **tx)
    .await?;

    // Reset album art of all tracks to the NULL album art. This is required
    // before deleting the referenced album art (ON DELETE RESTRICT).
    sqlx::query(r#"UPDATE "Track" SET "albumArtId"=?1 WHERE "albumArtId" IS NOT ?1"#)
        .bind(NULL_ALBUM_ART_ID)
        .execute(&mut **tx)
        .await?;

    let purged_count = AlbumArt::delete_unused(&mut **tx).await?;

    // Reset AUTOINCREMENT primary key sequence of AlbumArt.
    sqlx::query(r#"UPDATE "sqlite_sequence" SET "seq"=?1 WHERE "name"='AlbumArt'"#)
        .bind(NULL_ALBUM_ART_ID)
        .execute(&mut **tx)
        .await?;

    Ok(purged_count)
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt as _;

    use crate::{
        Track,
        test_db::{empty_database, execute, insert_track},
    };

    use super::*;

    #[tokio::test]
    async fn purge_keeps_only_null_album_art() {
        let pool = empty_database().await;
        for (id, path) in [(1, "../a.mp3"), (2, "../b.mp3"), (3, "../c.mp3")] {
            insert_track(&pool, id, path).await;
        }
        // Used, unused, and missing album art.
        execute(
            &pool,
            r#"INSERT INTO "AlbumArt" ("id") VALUES (1),(2),(3),(4);
            UPDATE "Track" SET "albumArtId"="id" WHERE "id"<3"#,
        )
        .await;

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(purge_album_art(&mut tx).await.unwrap(), 3);
        tx.commit().await.unwrap();

        let ids = AlbumArt::fetch_all(&pool)
            .map_ok(|album_art| album_art.id())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(ids, [NULL_ALBUM_ART_ID]);
        let album_art_ids = Track::fetch_all(&pool)
            .map_ok(|track| track.album_art_id)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(album_art_ids, [NULL_ALBUM_ART_ID; 3]);
    }
}
