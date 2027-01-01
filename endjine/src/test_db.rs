// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! In-memory databases for tests.

use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

use crate::{SCHEMA_VERSION_MAJOR, SCHEMA_VERSION_MINOR, SCHEMA_VERSION_PATCH};

/// The statement that prevents executing the schema dump as is.
///
/// The table is created implicitly and its name is reserved.
const CREATE_SQLITE_SEQUENCE: &str = "CREATE TABLE sqlite_sequence(name,seq);";

/// Creates an empty database with the current schema.
pub(crate) async fn empty_database() -> SqlitePool {
    // Each connection would open a separate in-memory database.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    create_schema(&pool).await;
    pool
}

/// Creates all tables, views, and triggers in an empty database.
pub(crate) async fn create_schema(pool: &SqlitePool) {
    let schema = include_str!("../test-data/schema_v3.0.3.sql").replace(CREATE_SQLITE_SEQUENCE, "");
    execute(pool, &schema).await;
}

/// Executes multiple statements.
pub(crate) async fn execute(pool: &SqlitePool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// Inserts the database information with the current schema version.
pub(crate) async fn insert_information(pool: &SqlitePool, uuid: &str) {
    sqlx::query(
        r#"INSERT INTO "Information" ("uuid","schemaVersionMajor","schemaVersionMinor","schemaVersionPatch","currentPlayedIndiciator","lastRekordBoxLibraryImportReadCounter")
        VALUES (?1,?2,?3,?4,0,0)"#,
    )
    .bind(uuid)
    .bind(SCHEMA_VERSION_MAJOR)
    .bind(SCHEMA_VERSION_MINOR)
    .bind(SCHEMA_VERSION_PATCH)
    .execute(pool)
    .await
    .unwrap();
}

/// Inserts a track with a path.
pub(crate) async fn insert_track(pool: &SqlitePool, id: i64, path: &str) {
    sqlx::query(
        r#"INSERT INTO "Track" ("id","path","originDatabaseUuid","originTrackId","isPlayed","isAnalyzed","dateCreated","dateAdded","isAvailable","isMetadataOfPackedTrackChanged","isPerfomanceDataOfPackedTrackChanged","isMetadataImported","isBeatGridLocked","streamingFlags","explicitLyrics","lastEditTime")
        VALUES (?1,?2,?3,?1,0,0,0,0,1,0,0,0,0,0,0,0)"#,
    )
    .bind(id)
    .bind(path)
    .bind(crate::DbUuid::nil())
    .execute(pool)
    .await
    .unwrap();
}
