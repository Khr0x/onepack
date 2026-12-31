//! Recovery (Phase 7, ADR-017, ADR-020): maintenance, backup, restore, integrity
//! check, and schema upgrade from the previous version.

use std::borrow::Cow;
use std::path::Path;

use onepack_core::{Feed, FeedName, NewVersion};
use onepack_storage::{OpsError, Store, backup, check, migrate, restore, schema_status};
use tempfile::TempDir;

async fn seeded() -> (TempDir, Feed) {
    let dir = TempDir::new().unwrap();
    migrate(dir.path()).await.unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    let feed = store
        .create_feed(&FeedName::parse("internal").unwrap(), "test")
        .await
        .unwrap();
    // Two versions with the same content and one different.
    for (id, v, content) in [
        ("Hemia.Core", "1.0.0", b"content A".as_slice()),
        ("Hemia.Core", "1.1.0", b"content B"),
        ("Hemia.Copy", "1.0.0", b"content A"),
    ] {
        let mut w = store.blobs().begin_staging(1 << 20).await.unwrap();
        w.write(content).await.unwrap();
        let staged = w.finish().await.unwrap();
        store
            .publish(&feed, &version(id, v), staged, Some("test"))
            .await
            .unwrap();
    }
    store.close().await;
    (dir, feed)
}

fn version(id: &str, v: &str) -> NewVersion {
    NewVersion {
        filename: format!("{id}.{v}.nupkg").to_ascii_lowercase(),
        file_kind: "package".into(),
        package_id: id.into(),
        package_key: id.to_lowercase(),
        version: v.into(),
        version_key: v.into(),
        full_version: v.into(),
        is_prerelease: false,
        is_semver2: false,
        metadata: "{}".into(),
        search_text: id.to_lowercase(),
    }
}

fn blob_files(dir: &Path) -> Vec<std::path::PathBuf> {
    fn walk(d: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                walk(&e.path(), out);
            } else {
                out.push(e.path());
            }
        }
    }
    let mut out = Vec::new();
    walk(&dir.join("blobs"), &mut out);
    out.sort();
    out
}

#[tokio::test]
async fn backup_and_restore_roundtrip() {
    let (src, feed) = seeded().await;
    let out = TempDir::new().unwrap();
    let manifest = backup(src.path(), out.path(), "test", 3600).await.unwrap();
    assert_eq!(manifest.versions, 3);
    assert_eq!(manifest.feeds, 1);
    assert_eq!(manifest.blobs.len(), 2, "shared content is copied once");
    assert_eq!(manifest.schema_version, 7);

    // Maintenance ends when the backup finishes.
    let store = Store::open(src.path()).await.unwrap();
    assert_eq!(store.maintenance().await.unwrap(), None);
    store.close().await;

    let dst = TempDir::new().unwrap();
    let target = dst.path().join("restored");
    let report = restore(out.path(), &target).await.unwrap();
    assert_eq!(report.versions, 3);
    assert_eq!(report.migrations_applied, 0);

    let restored = Store::open(&target).await.unwrap();
    assert_eq!(
        restored.maintenance().await.unwrap(),
        None,
        "the backup must not leave the restored registry read-only"
    );
    let v = restored
        .version(&feed, "hemia.core", "1.1.0")
        .await
        .unwrap()
        .unwrap();
    let bytes = std::fs::read(restored.blobs().path(&v.blob_sha256)).unwrap();
    assert_eq!(bytes, b"content B");
    restored.close().await;
    assert!(check(&target, true).await.unwrap().ok());
}

#[tokio::test]
async fn restore_requires_an_empty_target_and_a_valid_backup() {
    let (src, _) = seeded().await;
    let out = TempDir::new().unwrap();
    backup(src.path(), out.path(), "test", 3600).await.unwrap();

    // Destination occupied.
    assert!(matches!(
        restore(out.path(), src.path()).await,
        Err(OpsError::NotEmpty(_))
    ));
    // Backup to an occupied destination.
    assert!(matches!(
        backup(src.path(), out.path(), "test", 3600).await,
        Err(OpsError::NotEmpty(_))
    ));

    // An altered blob in the backup: nothing is restored.
    let tampered = blob_files(out.path()).pop().unwrap();
    std::fs::write(&tampered, b"tampered").unwrap();
    let dst = TempDir::new().unwrap();
    let err = restore(out.path(), dst.path()).await.unwrap_err();
    assert!(matches!(err, OpsError::InvalidBackup(_)), "{err}");
    assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 0);

    // Without a manifest either.
    std::fs::remove_file(out.path().join("manifest.json")).unwrap();
    assert!(matches!(
        restore(out.path(), dst.path()).await,
        Err(OpsError::InvalidBackup(_))
    ));
}

#[tokio::test]
async fn maintenance_is_exclusive_and_expires() {
    let (src, _) = seeded().await;
    let store = Store::open(src.path()).await.unwrap();
    store
        .begin_maintenance("manual", 3600, "test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.maintenance().await.unwrap().unwrap().reason, "manual");

    // A backup cannot start while there is another maintenance.
    let out = TempDir::new().unwrap();
    assert!(matches!(
        backup(src.path(), out.path(), "test", 3600).await,
        Err(OpsError::MaintenanceActive(_))
    ));
    assert!(store.end_maintenance("test").await.unwrap());
    assert!(!store.end_maintenance("test").await.unwrap());

    // An expired one (e.g. from an interrupted backup) does not block.
    store
        .begin_maintenance("old", 0, "test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.maintenance().await.unwrap(), None);
    assert!(
        store
            .begin_maintenance("new", 60, "test")
            .await
            .unwrap()
            .is_ok()
    );
    store.close().await;
}

#[tokio::test]
async fn check_detects_missing_corrupt_and_orphan_blobs() {
    let (src, _) = seeded().await;
    assert!(check(src.path(), true).await.unwrap().ok());

    let files = blob_files(src.path());
    // Blob shared by two versions, deleted by hand.
    let shared = files
        .iter()
        .find(|p| std::fs::read(p).unwrap() == b"content A")
        .unwrap()
        .clone();
    std::fs::remove_file(&shared).unwrap();
    // The other one, altered with the same size: only hash verification detects it.
    let other = files.iter().find(|p| **p != shared).unwrap().clone();
    std::fs::write(&other, b"content X").unwrap();
    // And a file that nobody references.
    let orphan = "f".repeat(64);
    let orphan_path = src.path().join("blobs/sha256/ff/ff").join(&orphan);
    std::fs::create_dir_all(orphan_path.parent().unwrap()).unwrap();
    std::fs::write(&orphan_path, b"orphan").unwrap();

    let quick = check(src.path(), false).await.unwrap();
    assert_eq!(quick.missing.len(), 1);
    assert_eq!(quick.missing[0].versions.len(), 2);
    assert!(quick.corrupt.is_empty(), "without hashes it goes unnoticed");

    let full = check(src.path(), true).await.unwrap();
    assert!(!full.ok());
    assert_eq!(full.missing.len(), 1);
    assert_eq!(full.corrupt.len(), 1);
    assert_eq!(full.corrupt[0].versions, ["internal/Hemia.Core@1.1.0"]);
    assert_eq!(full.orphan_files, [orphan]);

    // With a damaged blob, the backup refuses instead of copying garbage.
    let out = TempDir::new().unwrap();
    assert!(matches!(
        backup(src.path(), out.path(), "test", 3600).await,
        Err(OpsError::CorruptSource { .. })
    ));
    let store = Store::open(src.path()).await.unwrap();
    assert_eq!(
        store.maintenance().await.unwrap(),
        None,
        "it ends even on failure"
    );
    store.close().await;
}

/// N-1 → N upgrade: a directory created with all migrations except the last one
/// is upgraded while preserving the data and leaving a previous backup.
#[tokio::test]
async fn upgrade_from_previous_schema_keeps_data_and_backs_up_first() {
    let dir = TempDir::new().unwrap();
    let mut previous = sqlx::migrate!("../../migrations");
    let latest = previous.iter().map(|m| m.version).max().unwrap();
    previous.migrations = Cow::Owned(
        previous
            .iter()
            .filter(|m| m.version < latest)
            .cloned()
            .collect(),
    );
    let db = dir.path().join("metadata.sqlite");
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    previous.run(&pool).await.unwrap();
    sqlx::query("INSERT INTO feed (name, format) VALUES ('legacy', 'nuget')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO feed_format (feed_id, format) SELECT id,format FROM feed")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let status = schema_status(dir.path()).await.unwrap();
    assert_eq!(status.current, Some(latest - 1));
    assert_eq!(status.pending, [latest]);
    assert!(matches!(
        Store::open(dir.path()).await,
        Err(onepack_storage::StoreError::PendingMigrations(1))
    ));

    let report = migrate(dir.path()).await.unwrap();
    assert_eq!(report.applied, 1);
    let backup_file = report.backup.expect("backup before migrating");
    assert!(backup_file.exists());

    let store = Store::open(dir.path()).await.unwrap();
    assert!(store.feed("legacy").await.unwrap().is_some(), "data intact");
    store.close().await;
    assert!(schema_status(dir.path()).await.unwrap().pending.is_empty());
}

/// Exercise the actual v1 schema even after more migrations are added.
async fn v1_database(dir: &Path) -> sqlx::SqlitePool {
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.join("metadata.sqlite"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate!("../../migrations")
        .run_to(5, &pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO feed (id, name, format, max_versions) VALUES (7, 'legacy', 'nuget', 2);
         INSERT INTO principal (id, name, kind) VALUES (8, 'ci', 'service');
         INSERT INTO feed_grant (principal_id, feed_id, role) VALUES (8, 7, 'publisher');
         INSERT INTO grant_publish_pattern VALUES (8, 7, 'hemia.*');
         INSERT INTO audit_event (action, feed_id, outcome) VALUES ('feed.create', 7, 'success');",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

#[tokio::test]
async fn v1_upgrade_preserves_nuget_artifacts_grants_and_quotas() {
    use onepack_core::{Access, FeedFormat};
    use onepack_storage::{AuthOutcome, BlobStore, tokens};

    let dir = TempDir::new().unwrap();
    let pool = v1_database(dir.path()).await;
    let token = tokens::generate().unwrap();
    sqlx::query(
        "INSERT INTO token (id, principal_id, verifier, expires_at)
                 VALUES (?, 8, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 hour'))",
    )
    .bind(&token.id)
    .bind(&token.verifier)
    .execute(&pool)
    .await
    .unwrap();
    let blobs = BlobStore::open(dir.path()).await.unwrap();
    let mut writer = blobs.begin_staging(1024).await.unwrap();
    writer.write(b"v1 bytes").await.unwrap();
    let staged = writer.finish().await.unwrap();
    let sha = staged.sha256().to_owned();
    blobs.persist(staged).await.unwrap();
    sqlx::query("INSERT INTO blob (sha256, size) VALUES (?, 8)")
        .bind(&sha)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO package (feed_id, normalized_package_id, package_id)
                 VALUES (7, 'hemia.lib', 'Hemia.Lib')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO package_version
        (id, feed_id, normalized_package_id, normalized_version, package_id, version,
         full_version, is_prerelease, is_semver2, blob_sha256, listed)
        VALUES (9, 7, 'hemia.lib', '1.0.0-rc.1', 'Hemia.Lib', '1.0.0-RC.1',
                '1.0.0-RC.1+build', 1, 1, ?, 0)",
    )
    .bind(&sha)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let report = migrate(dir.path()).await.unwrap();
    let before = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(report.backup.unwrap())
            .read_only(true),
    )
    .await
    .unwrap();
    let old_schema: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&before)
        .await
        .unwrap();
    assert_eq!(old_schema, 5);
    before.close().await;
    let store = Store::open(dir.path()).await.unwrap();
    let feed = store.feed("legacy").await.unwrap().unwrap();
    assert_eq!(feed.id, 7);
    assert_eq!(feed.format, FeedFormat::NuGet);
    assert_eq!(store.feed_quota(&feed).await.unwrap().max_versions, Some(2));
    let usage = store.feed_usage(&feed).await.unwrap();
    assert_eq!((usage.versions, usage.storage_bytes), (1, 8));
    let AuthOutcome::Valid(ctx) = store.authenticate(&token.token).await.unwrap() else {
        panic!("v1 credential no longer works");
    };
    assert!(ctx.check_publish(feed.id, "hemia.lib").is_ok());
    assert!(ctx.check_publish(feed.id, "other.lib").is_err());
    assert!(ctx.check_feed(feed.id, Access::Maintain).is_err());
    let v = store
        .version(&feed, "hemia.lib", "1.0.0-rc.1")
        .await
        .unwrap()
        .unwrap();
    assert!(!v.listed);
    assert_eq!(v.blob_sha256, sha);
    assert_eq!(std::fs::read(blobs.path(&sha)).unwrap(), b"v1 bytes");
    let mut writer = blobs.begin_staging(1024).await.unwrap();
    writer.write(b"v1 bytes").await.unwrap();
    store
        .publish(
            &feed,
            &version("Hemia.Lib", "1.0.0"),
            writer.finish().await.unwrap(),
            Some("ci"),
        )
        .await
        .unwrap();
    let usage = store.feed_usage(&feed).await.unwrap();
    assert_eq!((usage.versions, usage.storage_bytes), (2, 16));
    store.close().await;

    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("metadata.sqlite")),
    )
    .await
    .unwrap();
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT filename FROM version_file
        WHERE sha256 = ? AND kind = 'package' AND size = 8 ORDER BY version_id",
    )
    .bind(&sha)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        names,
        ["hemia.lib.1.0.0-rc.1.nupkg", "hemia.lib.1.0.0.nupkg"]
    );
    let events: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_event WHERE feed_id = 7 ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(events, ["feed.create", "package.publish"]);
    db.close().await;
    assert!(check(dir.path(), true).await.unwrap().ok());
}

#[tokio::test]
async fn failed_v1_upgrade_rolls_back_the_entire_migration() {
    let dir = TempDir::new().unwrap();
    let pool = v1_database(dir.path()).await;
    // Fail after feed_format is populated, before the second table is created.
    sqlx::query("CREATE TABLE version_file (unexpected INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(matches!(
        migrate(dir.path()).await,
        Err(onepack_storage::StoreError::Migrate(_))
    ));
    assert_eq!(schema_status(dir.path()).await.unwrap().current, Some(5));
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("metadata.sqlite")),
    )
    .await
    .unwrap();
    let tables: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name = 'feed_format'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(tables, 0);
    let role: String =
        sqlx::query_scalar("SELECT role FROM feed_grant WHERE feed_id = 7 AND principal_id = 8")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(role, "publisher");
}

#[tokio::test]
async fn secondary_files_survive_gc_backup_and_restore() {
    let (src, feed) = seeded().await;
    let store = Store::open(src.path()).await.unwrap();
    let usage = store.feed_usage(&feed).await.unwrap();
    let mut writer = store.blobs().begin_staging(1024).await.unwrap();
    writer.write(b"extra file").await.unwrap();
    let staged = writer.finish().await.unwrap();
    let sha = staged.sha256().to_owned();
    store.blobs().persist(staged).await.unwrap();
    // Simulate a future adapter adding a second file to one version.
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(src.path().join("metadata.sqlite")),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO blob (sha256, size) VALUES (?, 10)")
        .bind(&sha)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO version_file (version_id, filename, kind, sha256, size)
                 SELECT min(id), 'extra.json', 'metadata', ?, 10 FROM package_version",
    )
    .bind(&sha)
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let after = store.feed_usage(&feed).await.unwrap();
    assert_eq!(after.versions, usage.versions);
    assert_eq!(after.storage_bytes, usage.storage_bytes + 10);
    assert_eq!(
        store
            .gc(std::time::Duration::ZERO)
            .await
            .unwrap()
            .orphan_blobs_removed,
        0
    );
    store.close().await;

    let out = TempDir::new().unwrap();
    let manifest = backup(src.path(), out.path(), "test", 3600).await.unwrap();
    assert_eq!(manifest.blobs.len(), 3);
    let dst = TempDir::new().unwrap();
    restore(out.path(), dst.path()).await.unwrap();
    let report = check(dst.path(), true).await.unwrap();
    assert!(report.ok());
    assert!(report.orphan_files.is_empty());
    assert_eq!((report.versions, report.blobs_checked), (3, 3));
    let restored = Store::open(dst.path()).await.unwrap();
    assert_eq!(
        std::fs::read(restored.blobs().path(&sha)).unwrap(),
        b"extra file"
    );
    restored.close().await;
}
