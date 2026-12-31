//! Persistence: metadata in SQLite and blobs addressed by SHA-256 (ADR-004, ADR-005).

mod admin;
pub mod blobs;
mod catalog;
mod files;
pub use files::VersionFile;
mod identity;
mod tags;
pub use tags::PublicationTags;
pub mod ops;
pub mod tokens;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use onepack_core::{
    Feed, FeedFormat, FeedName, FeedQuota, FeedUsage, NewVersion, PublishError, PublishedVersion,
    QuotaKind,
};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

pub use admin::{
    AuditQuery, AuditRow, DisableOutcome, FeedDetails, GrantRow, PackageRow, PrincipalRow, TokenRow,
};
pub use blobs::{BlobStore, StagedBlob, StagingError, StagingWriter};
pub use catalog::{MissingMetadata, VersionChange};
pub use identity::{AuthFailure, AuthOutcome, IssuedToken};
pub use ops::{
    BackupManifest, BlobProblem, CheckReport, Maintenance, OpsError, RestoreReport, backup, check,
    restore, verify_backup,
};

/// The adapter chooses the immutable identity before any quota or conflict check.
#[derive(Clone, Copy)]
enum Publication<'a> {
    Version(&'a PublicationTags<'a>),
    File,
}

enum Insert {
    Added,
    Quota(QuotaKind),
    Existing(bool),
}

static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

const DB_FILE: &str = "metadata.sqlite";

#[derive(Debug)]
pub enum StoreError {
    /// There is no database in the data directory.
    NotInitialized(PathBuf),
    /// There are unapplied migrations: `onepackd migrate` must be run.
    PendingMigrations(usize),
    /// The database was migrated by a newer version of onepackd.
    SchemaTooNew {
        version: i64,
    },
    Io(io::Error),
    Database(sqlx::Error),
    Migrate(sqlx::migrate::MigrateError),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInitialized(p) => write!(
                f,
                "{} does not exist; run `onepackd migrate` to initialize the data directory",
                p.display()
            ),
            Self::PendingMigrations(n) => write!(
                f,
                "there are {n} pending migration(s); run `onepackd migrate` (it takes a backup first)"
            ),
            Self::SchemaTooNew { version } => write!(
                f,
                "the database has migration {version}, newer than this onepackd version"
            ),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Database(e) => write!(f, "database error: {e}"),
            Self::Migrate(e) => write!(f, "migration error: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub applied: usize,
    /// Copy of the database before migrating, if there was data (ADR-020).
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub staging_removed: usize,
    pub orphan_blobs_removed: usize,
}

pub struct Store {
    /// A single writer: SQLite allows only one writer at a time (ADR-004).
    writer: SqlitePool,
    reader: SqlitePool,
    data_dir: PathBuf,
    blobs: BlobStore,
}

/// Read-only and without writing pragmas (WAL mode is set when opening for writing).
fn read_only_options(db: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5))
}

fn connect_options(db: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(db)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
}

/// Applies pending migrations. If the database already had a schema, it first stores a
/// consistent copy in `backups/` with `VACUUM INTO`.
pub async fn migrate(data_dir: &Path) -> Result<MigrationReport, StoreError> {
    tokio::fs::create_dir_all(data_dir).await?;
    let db = data_dir.join(DB_FILE);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(connect_options(&db).create_if_missing(true))
        .await?;

    let applied = applied_versions(&pool).await?;
    check_not_newer(&applied)?;
    let pending = MIGRATOR
        .iter()
        .filter(|m| !applied.contains(&m.version))
        .count();
    let mut report = MigrationReport::default();
    if pending == 0 {
        pool.close().await;
        return Ok(report);
    }

    if let Some(current) = applied.iter().max() {
        let dir = data_dir.join("backups");
        tokio::fs::create_dir_all(&dir).await?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let backup = dir.join(format!("metadata-pre-migrate-v{current}-{stamp}.sqlite"));
        sqlx::query("VACUUM INTO ?")
            .bind(backup.to_string_lossy().into_owned())
            .execute(&pool)
            .await?;
        report.backup = Some(backup);
    }

    MIGRATOR.run(&pool).await.map_err(StoreError::Migrate)?;
    report.applied = pending;
    pool.close().await;
    Ok(report)
}

/// Schema state without modifying anything (for `onepackd migrate --check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaStatus {
    /// Last applied migration; `None` if the directory is not initialized.
    pub current: Option<i64>,
    /// Last migration known to this version of onepackd.
    pub latest: i64,
    /// Pending migrations, in order.
    pub pending: Vec<i64>,
}

pub async fn schema_status(data_dir: &Path) -> Result<SchemaStatus, StoreError> {
    let latest = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
    let db = data_dir.join(DB_FILE);
    if !tokio::fs::try_exists(&db).await? {
        return Ok(SchemaStatus {
            current: None,
            latest,
            pending: MIGRATOR.iter().map(|m| m.version).collect(),
        });
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(read_only_options(&db))
        .await?;
    let applied = applied_versions(&pool).await?;
    pool.close().await;
    check_not_newer(&applied)?;
    Ok(SchemaStatus {
        current: applied.iter().max().copied(),
        latest,
        pending: MIGRATOR
            .iter()
            .map(|m| m.version)
            .filter(|v| !applied.contains(v))
            .collect(),
    })
}

async fn applied_versions(pool: &SqlitePool) -> Result<Vec<i64>, StoreError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await?;
    if !exists {
        return Ok(Vec::new());
    }
    Ok(
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success = 1")
            .fetch_all(pool)
            .await?,
    )
}

fn check_not_newer(applied: &[i64]) -> Result<(), StoreError> {
    match applied.iter().find(|v| !MIGRATOR.version_exists(**v)) {
        Some(&version) => Err(StoreError::SchemaTooNew { version }),
        None => Ok(()),
    }
}

impl Store {
    /// Opens an already migrated data directory. It does not create or migrate the database.
    pub async fn open(data_dir: &Path) -> Result<Self, StoreError> {
        let db = data_dir.join(DB_FILE);
        if !tokio::fs::try_exists(&db).await? {
            return Err(StoreError::NotInitialized(db));
        }
        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(connect_options(&db))
            .await?;
        let reader = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(connect_options(&db))
            .await?;

        let applied = applied_versions(&reader).await?;
        check_not_newer(&applied)?;
        let pending = MIGRATOR
            .iter()
            .filter(|m| !applied.contains(&m.version))
            .count();
        if pending > 0 {
            return Err(StoreError::PendingMigrations(pending));
        }

        Ok(Self {
            writer,
            reader,
            blobs: BlobStore::open(data_dir).await?,
            data_dir: data_dir.to_owned(),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    pub async fn close(&self) {
        self.writer.close().await;
        self.reader.close().await;
    }

    pub async fn create_feed(&self, name: &FeedName, actor: &str) -> Result<Feed, StoreError> {
        self.create_feed_with_format(name, FeedFormat::NuGet, actor)
            .await
    }

    pub async fn create_feed_with_format(
        &self,
        name: &FeedName,
        format: FeedFormat,
        actor: &str,
    ) -> Result<Feed, StoreError> {
        let mut tx = self.writer.begin().await?;
        let id: i64 =
            sqlx::query_scalar("INSERT INTO feed (name, format) VALUES (?, 'nuget') RETURNING id")
                .bind(name.as_str())
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query("INSERT INTO feed_format (feed_id, format) VALUES (?, ?)")
            .bind(id)
            .bind(format.as_str())
            .execute(&mut *tx)
            .await?;
        identity::audit(
            &mut tx,
            "feed.create",
            Some(actor),
            Some(id),
            Some(name.as_str()),
            "success",
            Some(serde_json::json!({"format":format.as_str()}).to_string()),
        )
        .await?;
        tx.commit().await?;
        Ok(Feed {
            id,
            name: name.clone(),
            format,
        })
    }

    pub async fn feed(&self, name: &str) -> Result<Option<Feed>, StoreError> {
        let row = sqlx::query(
            "SELECT f.id, f.name, ff.format FROM feed f
             LEFT JOIN feed_format ff ON ff.feed_id = f.id WHERE f.name = ?",
        )
        .bind(name)
        .fetch_optional(&self.reader)
        .await?;
        row.as_ref().map(feed_row).transpose()
    }

    pub async fn feeds(&self) -> Result<Vec<Feed>, StoreError> {
        let rows = sqlx::query(
            "SELECT f.id, f.name, ff.format FROM feed f
             LEFT JOIN feed_format ff ON ff.feed_id = f.id ORDER BY f.name",
        )
        .fetch_all(&self.reader)
        .await?;
        rows.iter().map(feed_row).collect()
    }

    /// Publishes a version following ADR-006: the blob becomes durable before committing the
    /// metadata, and metadata + audit are committed in a single short transaction.
    pub async fn publish(
        &self,
        feed: &Feed,
        version: &NewVersion,
        staged: StagedBlob,
        actor: Option<&str>,
    ) -> Result<(), PublishError> {
        self.publish_with_tags(feed, version, staged, actor, &PublicationTags::default())
            .await
    }

    pub async fn publish_with_tags(
        &self,
        feed: &Feed,
        version: &NewVersion,
        staged: StagedBlob,
        actor: Option<&str>,
        tags: &PublicationTags<'_>,
    ) -> Result<(), PublishError> {
        self.publish_inner(feed, version, staged, actor, Publication::Version(tags))
            .await
    }

    /// File-scoped immutability. The first file remains the primary artifact.
    pub async fn publish_file(
        &self,
        feed: &Feed,
        version: &NewVersion,
        staged: StagedBlob,
        actor: &str,
    ) -> Result<(), PublishError> {
        self.publish_inner(feed, version, staged, Some(actor), Publication::File)
            .await
    }

    async fn publish_inner(
        &self,
        feed: &Feed,
        version: &NewVersion,
        staged: StagedBlob,
        actor: Option<&str>,
        publication: Publication<'_>,
    ) -> Result<(), PublishError> {
        // Cheap preflight. A serialized writer rechecks both uniqueness and quotas.
        // Read usage first so a concurrent first file cannot be counted as an
        // additional version if it commits between the two preflight reads.
        let usage = self.feed_usage(feed).await.map_err(db_err)?;
        let mut quota = self.feed_quota(feed).await.map_err(db_err)?;
        if let Some(existing) = self
            .version(feed, &version.package_key, &version.version_key)
            .await
            .map_err(db_err)?
        {
            if matches!(publication, Publication::Version(_)) {
                let identical = existing.blob_sha256 == staged.sha256();
                self.audit_conflict(feed, version, identical, actor).await;
                return Err(PublishError::Conflict { identical });
            }
            if let Some(file) = self
                .version_file(
                    feed,
                    &version.package_key,
                    &version.version_key,
                    &version.filename,
                )
                .await
                .map_err(db_err)?
            {
                return Err(PublishError::Conflict {
                    identical: file.sha256 == staged.sha256(),
                });
            }
            quota.max_versions = None;
        }
        if let Some(kind) = quota.exceeded_by(usage, staged.size()) {
            self.audit_quota(feed, version, kind, actor).await;
            return Err(PublishError::QuotaExceeded(kind));
        }

        let sha256 = staged.sha256().to_owned();
        let size = staged.size() as i64;
        self.blobs.persist(staged).await?;

        #[cfg(feature = "fault-injection")]
        if std::env::var_os("ONEPACK_FAULT_ABORT_AFTER_BLOB_PERSIST").is_some() {
            std::process::abort();
        }

        match self
            .insert_version(feed, version, &sha256, size, actor, publication)
            .await
        {
            Ok(Insert::Added) => Ok(()),
            Ok(Insert::Existing(identical)) => Err(PublishError::Conflict { identical }),
            // The blob becomes orphaned and cleanup picks it up (ADR-006).
            Ok(Insert::Quota(kind)) => {
                self.audit_quota(feed, version, kind, actor).await;
                Err(PublishError::QuotaExceeded(kind))
            }
            Err(e)
                if matches!(publication, Publication::Version(_))
                    && e.as_database_error()
                        .is_some_and(|d| d.is_unique_violation()) =>
            {
                // Race with another publication of the same identity: the other one won.
                let existing = self
                    .version(feed, &version.package_key, &version.version_key)
                    .await
                    .map_err(db_err)?;
                let identical = existing.is_some_and(|v| v.blob_sha256 == sha256);
                self.audit_conflict(feed, version, identical, actor).await;
                Err(PublishError::Conflict { identical })
            }
            Err(e) => Err(sqlx_to_publish(e)),
        }
    }

    async fn insert_version(
        &self,
        feed: &Feed,
        v: &NewVersion,
        sha256: &str,
        size: i64,
        actor: Option<&str>,
        publication: Publication<'_>,
    ) -> Result<Insert, sqlx::Error> {
        let mut tx = self.writer.begin().await?;
        // Inside the single writer's transaction: two concurrent publications cannot
        // exceed the quota together.
        let mut quota = quota_row(
            &sqlx::query("SELECT max_storage_bytes, max_versions FROM feed WHERE id = ?")
                .bind(feed.id)
                .fetch_one(&mut *tx)
                .await?,
        );
        let existing_id = if matches!(publication, Publication::File) {
            sqlx::query_scalar::<_, i64>(
                "SELECT id FROM package_version
                 WHERE feed_id=? AND normalized_package_id=? AND normalized_version=?",
            )
            .bind(feed.id)
            .bind(&v.package_key)
            .bind(&v.version_key)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        if let Some(id) = existing_id {
            let hash: Option<String> = sqlx::query_scalar(
                "SELECT sha256 FROM version_file WHERE version_id=? AND filename=?",
            )
            .bind(id)
            .bind(&v.filename)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(hash) = hash {
                return Ok(Insert::Existing(hash == sha256));
            }
            quota.max_versions = None;
        }
        let usage = usage_row(
            &sqlx::query(USAGE_SQL)
                .bind(feed.id)
                .fetch_one(&mut *tx)
                .await?,
        );
        if let Some(kind) = quota.exceeded_by(usage, size as u64) {
            return Ok(Insert::Quota(kind));
        }
        sqlx::query(
            "INSERT INTO blob (sha256, size) VALUES (?, ?) ON CONFLICT (sha256) DO NOTHING",
        )
        .bind(sha256)
        .bind(size)
        .execute(&mut *tx)
        .await?;
        let version_id = if let Some(id) = existing_id {
            id
        } else {
            sqlx::query(
                "INSERT INTO package (feed_id, normalized_package_id, package_id) VALUES (?, ?, ?)
             ON CONFLICT (feed_id, normalized_package_id) DO NOTHING",
            )
            .bind(feed.id)
            .bind(&v.package_key)
            .bind(&v.package_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO package_version (feed_id, normalized_package_id, normalized_version, package_id,
                     version, full_version, is_prerelease, is_semver2, blob_sha256, metadata, search_text)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            )
            .bind(feed.id)
            .bind(&v.package_key)
            .bind(&v.version_key)
            .bind(&v.package_id)
            .bind(&v.version)
            .bind(&v.full_version)
            .bind(v.is_prerelease)
            .bind(v.is_semver2)
            .bind(sha256)
            .bind(&v.metadata)
            .bind(&v.search_text)
            .fetch_one(&mut *tx)
            .await?
        };
        if matches!(publication, Publication::File) {
            // The metadata of each distribution stays independent of the primary blob.
            sqlx::query(
                "UPDATE package_version
                 SET metadata=json_set(CASE WHEN ? THEN '{}' ELSE metadata END, ?, json(?))
                 WHERE id=?",
            )
            .bind(existing_id.is_none())
            .bind(format!(r#"$."{}""#, v.filename))
            .bind(&v.metadata)
            .bind(version_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO version_file (version_id, filename, kind, sha256, size)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(version_id)
        .bind(&v.filename)
        .bind(&v.file_kind)
        .bind(sha256)
        .bind(size)
        .execute(&mut *tx)
        .await?;
        if let Publication::Version(tags) = publication {
            tags::publish(&mut tx, feed, &v.package_key, &v.version_key, tags).await?;
        }
        sqlx::query(
            "INSERT INTO audit_event (action, actor, feed_id, resource, outcome, detail)
             VALUES ('package.publish', ?, ?, ?, 'success', json_object('sha256', ?, 'size', ?))",
        )
        .bind(actor)
        .bind(feed.id)
        .bind(match publication {
            Publication::File => v.filename.clone(),
            Publication::Version(_) => v.resource(),
        })
        .bind(sha256)
        .bind(size)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Insert::Added)
    }

    async fn audit_quota(&self, feed: &Feed, v: &NewVersion, kind: QuotaKind, actor: Option<&str>) {
        let result = sqlx::query(
            "INSERT INTO audit_event (action, actor, feed_id, resource, outcome, detail)
             VALUES ('package.publish', ?, ?, ?, 'denied', json_object('code', ?))",
        )
        .bind(actor)
        .bind(feed.id)
        .bind(v.resource())
        .bind(kind.code())
        .execute(&self.writer)
        .await;
        if let Err(e) = result {
            tracing::error!(error = %e, "could not audit the exceeded quota");
        }
    }

    pub async fn feed_quota(&self, feed: &Feed) -> Result<FeedQuota, StoreError> {
        let row = sqlx::query("SELECT max_storage_bytes, max_versions FROM feed WHERE id = ?")
            .bind(feed.id)
            .fetch_one(&self.reader)
            .await?;
        Ok(quota_row(&row))
    }

    pub async fn feed_usage(&self, feed: &Feed) -> Result<FeedUsage, StoreError> {
        let row = sqlx::query(USAGE_SQL)
            .bind(feed.id)
            .fetch_one(&self.reader)
            .await?;
        Ok(usage_row(&row))
    }

    /// Sets a feed's quotas. It does not affect what is already published even if that exceeds them.
    pub async fn set_feed_quota(
        &self,
        feed: &Feed,
        quota: FeedQuota,
        actor: &str,
    ) -> Result<(), StoreError> {
        let as_i64 = |v: Option<u64>| v.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let mut tx = self.writer.begin().await?;
        sqlx::query("UPDATE feed SET max_storage_bytes = ?, max_versions = ? WHERE id = ?")
            .bind(as_i64(quota.max_storage_bytes))
            .bind(as_i64(quota.max_versions))
            .bind(feed.id)
            .execute(&mut *tx)
            .await?;
        identity::audit(
            &mut tx,
            "feed.quota",
            Some(actor),
            Some(feed.id),
            Some(feed.name.as_str()),
            "success",
            Some(
                serde_json::json!({
                    "max_storage_bytes": quota.max_storage_bytes,
                    "max_versions": quota.max_versions,
                })
                .to_string(),
            ),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn audit_conflict(
        &self,
        feed: &Feed,
        v: &NewVersion,
        identical: bool,
        actor: Option<&str>,
    ) {
        let result = sqlx::query(
            "INSERT INTO audit_event (action, actor, feed_id, resource, outcome, detail)
             VALUES ('package.publish', ?, ?, ?, 'conflict', json_object('identical', json(?)))",
        )
        .bind(actor)
        .bind(feed.id)
        .bind(v.resource())
        .bind(if identical { "true" } else { "false" })
        .execute(&self.writer)
        .await;
        if let Err(e) = result {
            tracing::error!(error = %e, "could not audit the publish conflict");
        }
    }

    /// Audit of a denied attempt. A failure to audit is logged and does not
    /// change the response.
    pub async fn record_denied(
        &self,
        action: &str,
        actor: &str,
        feed: Option<&Feed>,
        resource: Option<&str>,
        code: &str,
    ) {
        let result = async {
            let mut conn = self.writer.acquire().await?;
            identity::audit(
                &mut conn,
                action,
                Some(actor),
                feed.map(|f| f.id),
                resource,
                "denied",
                Some(format!(r#"{{"code":"{code}"}}"#)),
            )
            .await
        }
        .await;
        if let Err(e) = result {
            tracing::error!(error = %e, "could not audit the denial");
        }
    }

    pub async fn version(
        &self,
        feed: &Feed,
        package_key: &str,
        version_key: &str,
    ) -> Result<Option<PublishedVersion>, StoreError> {
        let row = sqlx::query(
            "SELECT v.package_id, v.normalized_package_id, v.version, v.normalized_version, v.full_version,
                    v.is_prerelease, v.is_semver2, v.blob_sha256, b.size, v.listed, v.availability,
                    v.published_at, v.metadata, v.search_text
             FROM package_version v JOIN blob b ON b.sha256 = v.blob_sha256
             WHERE v.feed_id = ? AND v.normalized_package_id = ? AND v.normalized_version = ?",
        )
        .bind(feed.id)
        .bind(package_key)
        .bind(version_key)
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(|r| to_published(&r)))
    }

    /// Versions of a package, with no guaranteed order: the order depends on the format.
    pub async fn versions(
        &self,
        feed: &Feed,
        package_key: &str,
    ) -> Result<Vec<PublishedVersion>, StoreError> {
        Self::read_versions(&mut *self.reader.acquire().await?, feed, package_key).await
    }

    /// A packument must never mix a new tag with a previous version list.
    pub async fn versions_and_tags(
        &self,
        feed: &Feed,
        key: &str,
    ) -> Result<
        (
            Vec<PublishedVersion>,
            std::collections::BTreeMap<String, String>,
        ),
        StoreError,
    > {
        let mut tx = self.reader.begin().await?;
        let versions = Self::read_versions(&mut tx, feed, key).await?;
        let tags = Self::read_tags(&mut tx, feed, key).await?;
        tx.commit().await?;
        Ok((versions, tags))
    }

    async fn read_versions(
        conn: &mut sqlx::SqliteConnection,
        feed: &Feed,
        package_key: &str,
    ) -> Result<Vec<PublishedVersion>, StoreError> {
        let rows = sqlx::query(
            "SELECT v.package_id, v.normalized_package_id, v.version, v.normalized_version, v.full_version,
                    v.is_prerelease, v.is_semver2, v.blob_sha256, b.size, v.listed, v.availability,
                    v.published_at, v.metadata, v.search_text
             FROM package_version v JOIN blob b ON b.sha256 = v.blob_sha256
             WHERE v.feed_id = ? AND v.normalized_package_id = ? ORDER BY v.id",
        )
        .bind(feed.id)
        .bind(package_key)
        .fetch_all(conn)
        .await?;
        Ok(rows.iter().map(to_published).collect())
    }

    /// Deletes abandoned uploads and blobs that no version references, with a grace
    /// period so as not to compete with ongoing publications (ADR-006).
    pub async fn gc(&self, grace: Duration) -> Result<GcReport, StoreError> {
        let mut report = GcReport {
            staging_removed: self.blobs.clean_staging(grace).await?,
            ..Default::default()
        };
        for sha256 in self.blobs.list_older_than(grace).await? {
            let referenced: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM package_version WHERE blob_sha256 = ?1)
                     OR EXISTS (SELECT 1 FROM version_file WHERE sha256 = ?1)",
            )
            .bind(&sha256)
            .fetch_one(&self.writer)
            .await?;
            if referenced {
                continue;
            }
            sqlx::query("DELETE FROM blob WHERE sha256 = ?")
                .bind(&sha256)
                .execute(&self.writer)
                .await?;
            self.blobs.remove(&sha256).await?;
            tracing::info!(sha256, "orphaned blob deleted");
            report.orphan_blobs_removed += 1;
        }
        Ok(report)
    }

    /// Startup checks: the data directory is writable and there is free space.
    pub async fn check_data_dir(data_dir: &Path, min_free_bytes: u64) -> Result<u64, StoreError> {
        let probe = data_dir.join("staging").join(".write-probe");
        tokio::fs::write(&probe, b"ok").await?;
        tokio::fs::remove_file(&probe).await?;
        let free = fs4::available_space(data_dir)?;
        if free < min_free_bytes {
            tracing::warn!(
                free_bytes = free,
                min_free_bytes,
                "low free space in the data directory"
            );
        }
        Ok(free)
    }
}

const USAGE_SQL: &str =
    "SELECT count(DISTINCT v.id) AS versions, coalesce(sum(f.size), 0) AS storage_bytes
     FROM package_version v JOIN version_file f ON f.version_id = v.id WHERE v.feed_id = ?";

fn feed_row(row: &sqlx::sqlite::SqliteRow) -> Result<Feed, StoreError> {
    let format = row
        .try_get::<Option<&str>, _>("format")?
        .unwrap_or("nuget")
        .parse()
        .map_err(|e: &str| sqlx::Error::Protocol(e.into()))?;
    Ok(Feed {
        id: row.try_get("id")?,
        name: FeedName::parse(row.try_get("name")?)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        format,
    })
}

fn usage_row(r: &sqlx::sqlite::SqliteRow) -> FeedUsage {
    FeedUsage {
        versions: r.get::<i64, _>("versions") as u64,
        storage_bytes: r.get::<i64, _>("storage_bytes") as u64,
    }
}

fn quota_row(r: &sqlx::sqlite::SqliteRow) -> FeedQuota {
    FeedQuota {
        max_storage_bytes: r
            .get::<Option<i64>, _>("max_storage_bytes")
            .map(|v| v as u64),
        max_versions: r.get::<Option<i64>, _>("max_versions").map(|v| v as u64),
    }
}

pub(crate) fn to_published(r: &sqlx::sqlite::SqliteRow) -> PublishedVersion {
    PublishedVersion {
        package_id: r.get("package_id"),
        package_key: r.get("normalized_package_id"),
        version: r.get("version"),
        version_key: r.get("normalized_version"),
        full_version: r.get("full_version"),
        is_prerelease: r.get("is_prerelease"),
        is_semver2: r.get("is_semver2"),
        blob_sha256: r.get("blob_sha256"),
        size: r.get::<i64, _>("size") as u64,
        listed: r.get("listed"),
        blocked: r.get::<&str, _>("availability") == "blocked",
        published_at: r.get("published_at"),
        metadata: r.get("metadata"),
        search_text: r.get("search_text"),
    }
}

fn db_err(e: StoreError) -> PublishError {
    match e {
        StoreError::Io(e) => PublishError::from(e),
        other => PublishError::Database(other.to_string()),
    }
}

fn sqlx_to_publish(e: sqlx::Error) -> PublishError {
    match e {
        sqlx::Error::Io(io) => PublishError::from(io),
        // SQLITE_FULL (13): database or disk full.
        e if e
            .as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|c| c == "13") =>
        {
            PublishError::StorageFull
        }
        e => PublishError::Database(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrating_existing_schema_takes_a_backup_first() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILE);
        // Simulates an earlier installation with only the first migration applied.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(connect_options(&db).create_if_missing(true))
            .await
            .unwrap();
        MIGRATOR.run_to(1, &pool).await.unwrap();
        sqlx::query("INSERT INTO feed (name, format) VALUES ('legacy', 'nuget')")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let report = migrate(dir.path()).await.unwrap();
        assert_eq!(report.applied, MIGRATOR.iter().count() - 1);
        let backup = report.backup.expect("a pre-migration backup must exist");

        let old = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&backup))
            .await
            .unwrap();
        let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(&old)
            .await
            .unwrap();
        assert_eq!(versions, [1], "the backup keeps the previous schema");
        let feeds: i64 = sqlx::query_scalar("SELECT count(*) FROM feed")
            .fetch_one(&old)
            .await
            .unwrap();
        assert_eq!(feeds, 1, "the backup keeps the data");

        assert!(
            Store::open(dir.path())
                .await
                .unwrap()
                .feed("legacy")
                .await
                .unwrap()
                .is_some()
        );
    }
}
