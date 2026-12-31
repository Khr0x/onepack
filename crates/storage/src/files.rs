//! File-level reads for adapters with multiple artifacts per release.
use crate::{Feed, Store, StoreError};
use sqlx::Row;

pub struct VersionFile {
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub blocked: bool,
    pub metadata: String,
}
fn file(row: sqlx::sqlite::SqliteRow) -> VersionFile {
    VersionFile {
        filename: row.get("filename"),
        sha256: row.get("sha256"),
        size: row.get::<i64, _>("size") as u64,
        blocked: row.get::<&str, _>("availability") == "blocked",
        metadata: row.get("file_metadata"),
    }
}

impl Store {
    pub async fn project_names(&self, feed: &Feed) -> Result<Vec<String>, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT normalized_package_id FROM package_version
            WHERE feed_id=? AND availability!='blocked' ORDER BY normalized_package_id",
        )
        .bind(feed.id)
        .fetch_all(&self.reader)
        .await?)
    }
    pub async fn project_files(
        &self,
        feed: &Feed,
        key: &str,
    ) -> Result<Vec<VersionFile>, StoreError> {
        Ok(sqlx::query(
            r#"SELECT f.filename,f.sha256,f.size,v.availability,
    coalesce(json_extract(v.metadata, '$."' || f.filename || '"'), '{}') AS file_metadata
    FROM package_version v JOIN version_file f ON v.id=f.version_id
    WHERE v.feed_id=? AND v.normalized_package_id=? ORDER BY f.filename"#,
        )
        .bind(feed.id)
        .bind(key)
        .fetch_all(&self.reader)
        .await?
        .into_iter()
        .map(file)
        .collect())
    }
    pub async fn version_file(
        &self,
        feed: &Feed,
        key: &str,
        version: &str,
        filename: &str,
    ) -> Result<Option<VersionFile>, StoreError> {
        Ok(sqlx::query(
            r#"SELECT f.filename,f.sha256,f.size,v.availability,
    coalesce(json_extract(v.metadata, '$."' || f.filename || '"'), '{}') AS file_metadata
    FROM package_version v JOIN version_file f ON v.id=f.version_id
    WHERE v.feed_id=? AND v.normalized_package_id=? AND v.normalized_version=? AND f.filename=?"#,
        )
        .bind(feed.id)
        .bind(key)
        .bind(version)
        .bind(filename)
        .fetch_optional(&self.reader)
        .await?
        .map(file))
    }
}
