// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use sqlx::{SqliteExecutor, SqlitePool, sqlite::SqliteConnectOptions};

use crate::{Information, UnixTimestamp};

pub async fn open_database(
    file_path: impl AsRef<Path>,
) -> anyhow::Result<(SqlitePool, Information)> {
    // Special characters in the path would need to be escaped in a URL.
    let options = SqliteConnectOptions::new().filename(file_path);
    let pool = SqlitePool::connect_with(options).await?;
    let info = Information::load(&mut *pool.acquire().await?)
        .await
        .context("load database information record")?;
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

/// How to run an operation that modifies the database.
#[cfg(any(feature = "batch", feature = "playlist-sync"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMode {
    /// Only report what would be changed without modifying or backing up anything.
    DryRun,

    /// Apply the changes.
    Apply {
        /// Back up the database into this new file before modifying it.
        ///
        /// See also: [`new_backup_file_path()`]
        backup_file_path: Option<PathBuf>,
    },
}

#[cfg(any(feature = "batch", feature = "playlist-sync"))]
impl RunMode {
    #[must_use]
    pub const fn is_dry_run(&self) -> bool {
        matches!(self, Self::DryRun)
    }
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

/// Begins a transaction for a batch operation.
///
/// The transaction is [exclusive](begin_exclusive()), except for a dry run
/// that only reads the database and creates no backup.
#[cfg(feature = "batch")]
pub(crate) async fn begin_exclusive_unless_dry_run(
    pool: &SqlitePool,
    run_mode: &RunMode,
) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    match run_mode {
        // Deferred transaction that only acquires a shared lock for reading.
        RunMode::DryRun => Ok(pool.begin().await?),
        RunMode::Apply { backup_file_path } => {
            begin_exclusive(pool, backup_file_path.as_deref()).await
        }
    }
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

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        SCHEMA_VERSION_MAJOR, SCHEMA_VERSION_MINOR, SCHEMA_VERSION_PATCH,
        test_db::{create_schema, execute},
        test_dir::TestDir,
    };

    use super::*;

    #[tokio::test]
    async fn open_database_with_special_characters_in_path() {
        let dir = TestDir::new("open");
        let options = SqliteConnectOptions::new()
            .filename(dir.join("source.db"))
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        create_schema(&pool).await;
        execute(
            &pool,
            &format!(
                r#"INSERT INTO "Information" ("uuid","schemaVersionMajor","schemaVersionMinor","schemaVersionPatch","currentPlayedIndiciator","lastRekordBoxLibraryImportReadCounter")
                VALUES ('00000000-0000-0000-0000-000000000001',{SCHEMA_VERSION_MAJOR},{SCHEMA_VERSION_MINOR},{SCHEMA_VERSION_PATCH},0,0)"#
            ),
        )
        .await;
        // Question marks are not supported on Windows.
        let dir_names: &[_] = if cfg!(windows) {
            &["My%20Drive", "a#b"]
        } else {
            &["My%20Drive", "a#b", "What?", "a?mode=ro"]
        };
        for dir_name in dir_names {
            let db_file_path = dir.join(dir_name).join("m.db");
            fs::create_dir_all(dir.join(dir_name)).unwrap();
            assert!(open_database(&db_file_path).await.is_err());
            assert!(!db_file_path.exists());
            backup_database(&pool, &db_file_path).await.unwrap();
            assert!(db_file_path.exists());
            let (opened, _) = open_database(&db_file_path).await.unwrap();
            opened.close().await;
        }
        pool.close().await;
    }
}
