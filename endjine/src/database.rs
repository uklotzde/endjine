// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use sqlx::{SqliteExecutor, SqlitePool};

use crate::{DbUuid, Information, UnixTimestamp};

pub async fn open_database(
    file_path: impl AsRef<Path>,
    db_uuid: Option<&DbUuid>,
) -> anyhow::Result<(SqlitePool, Information)> {
    let database_url = format!(
        "sqlite:{file_path}",
        file_path = file_path.as_ref().display()
    );
    let pool = SqlitePool::connect(&database_url).await?;
    let info = if let Some(db_uuid) = db_uuid {
        let Some(info) = Information::try_load_by_uuid(&pool, db_uuid).await? else {
            bail!("found no database information record with UUID {db_uuid}");
        };
        info
    } else {
        Information::load(&mut *pool.acquire().await?)
            .await
            .context("load database information record")?
    };
    if !info.schema_version().is_supported() {
        bail!(
            "found database {uuid} with unsupported schema version {schema_version}",
            uuid = info.uuid(),
            schema_version = info.schema_version()
        );
    }
    Ok((pool, info))
}

pub async fn optimize_database(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(r"VACUUM").execute(pool).await?;
    sqlx::query(r"ANALYZE").execute(pool).await?;
    Ok(())
}

/// Writes a consistent copy of the database into a new file.
///
/// The file must not exist yet.
pub async fn backup_database(pool: &SqlitePool, file_path: &Path) -> anyhow::Result<()> {
    let Some(file_path) = file_path.to_str() else {
        bail!("unsupported backup file path");
    };
    sqlx::query(r"VACUUM INTO ?1")
        .bind(file_path)
        .execute(pool)
        .await?;
    log::info!("Backed up database into \"{file_path}\"");
    Ok(())
}

/// Begins an exclusive transaction for modifying the database.
///
/// Fails if another application like Engine DJ is accessing the database.
/// The database is backed up before into the given file, if any, because
/// a backup cannot be created within a transaction.
#[cfg(any(feature = "batch", feature = "playlist-sync"))]
pub(crate) async fn begin_exclusive(
    pool: &SqlitePool,
    backup_file_path: Option<&Path>,
) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    if let Some(backup_file_path) = backup_file_path {
        backup_database(pool, backup_file_path)
            .await
            .context("back up database")?;
    }
    pool.begin_with("BEGIN EXCLUSIVE")
        .await
        .context("lock the database for writing, make sure that Engine DJ is closed")
}

/// A new timestamped file next to the database file.
///
/// The timestamp only has a resolution of seconds. A numeric suffix is
/// appended if a backup file with that timestamp already exists, because
/// the backup would fail otherwise.
pub fn new_backup_file_path(db_file_path: &Path) -> anyhow::Result<PathBuf> {
    let mut backup_file_name = db_file_path
        .file_name()
        .context("missing database file name")?
        .to_os_string();
    backup_file_name.push(format!(
        ".backup-{timestamp}",
        timestamp = UnixTimestamp::now().seconds_since_epoch_origin
    ));
    let mut backup_file_path = db_file_path.with_file_name(&backup_file_name);
    let mut suffix = 0_u32;
    while backup_file_path.try_exists().context("check backup file")? {
        suffix += 1;
        let mut unique_file_name = backup_file_name.clone();
        unique_file_name.push(format!("-{suffix}"));
        backup_file_path = db_file_path.with_file_name(unique_file_name);
    }
    Ok(backup_file_path)
}

/// Checks if a table exists in the database.
pub(crate) async fn table_exists(
    executor: impl SqliteExecutor<'_>,
    table_name: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "sqlite_master" WHERE "type"='table' AND "name"=?1)"#,
    )
    .bind(table_name)
    .fetch_one(executor)
    .await
}
