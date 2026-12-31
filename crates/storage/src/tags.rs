//! Mutable labels over immutable package identities.
use crate::{Store, StoreError, identity};
use onepack_core::Feed;
use sqlx::SqliteConnection;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct PublicationTags<'a> {
    /// Keys are labels, values are adapter-normalized versions.
    pub targets: BTreeMap<String, String>,
    /// Assigned only when neither the publication nor the package has labels.
    pub initial: Option<&'a str>,
}

const SET: &str = "INSERT INTO package_tag (feed_id,normalized_package_id,tag,normalized_version)
    VALUES (?,?,?,?) ON CONFLICT (feed_id,normalized_package_id,tag)
    DO UPDATE SET normalized_version=excluded.normalized_version";

pub(super) async fn publish(
    conn: &mut SqliteConnection,
    feed: &Feed,
    key: &str,
    version: &str,
    tags: &PublicationTags<'_>,
) -> Result<(), sqlx::Error> {
    if tags.targets.is_empty()
        && let Some(initial) = tags.initial
    {
        sqlx::query("INSERT INTO package_tag (feed_id,normalized_package_id,tag,normalized_version)
          SELECT ?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM package_tag WHERE feed_id=? AND normalized_package_id=?)")
          .bind(feed.id).bind(key).bind(initial).bind(version).bind(feed.id).bind(key).execute(&mut *conn).await?;
    }
    for (tag, target) in &tags.targets {
        sqlx::query(SET)
            .bind(feed.id)
            .bind(key)
            .bind(tag)
            .bind(target)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

impl Store {
    pub async fn tags(
        &self,
        feed: &Feed,
        key: &str,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        Self::read_tags(&mut *self.reader.acquire().await?, feed, key).await
    }

    pub(super) async fn read_tags(
        conn: &mut SqliteConnection,
        feed: &Feed,
        key: &str,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT tag,normalized_version FROM package_tag
            WHERE feed_id=? AND normalized_package_id=?",
        )
        .bind(feed.id)
        .bind(key)
        .fetch_all(conn)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// A missing target or a missing label on deletion returns false.
    pub async fn change_tag(
        &self,
        feed: &Feed,
        key: &str,
        tag: &str,
        version: Option<&str>,
        actor: &str,
    ) -> Result<bool, StoreError> {
        let mut tx = self.writer.begin().await?;
        if let Some(version) = version {
            let target=sqlx::query(
                "SELECT 1 FROM package_version WHERE feed_id=? AND normalized_package_id=? AND normalized_version=?"
            ).bind(feed.id).bind(key).bind(version).fetch_optional(&mut *tx).await?;
            if target.is_none() {
                return Ok(false);
            }
            sqlx::query(SET)
                .bind(feed.id)
                .bind(key)
                .bind(tag)
                .bind(version)
                .execute(&mut *tx)
                .await?;
        } else if sqlx::query(
            "DELETE FROM package_tag WHERE feed_id=? AND normalized_package_id=? AND tag=?",
        )
        .bind(feed.id)
        .bind(key)
        .bind(tag)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 0
        {
            return Ok(false);
        }
        let action = if version.is_some() {
            "package.tag.set"
        } else {
            "package.tag.delete"
        };
        identity::audit(
            &mut tx,
            action,
            Some(actor),
            Some(feed.id),
            Some(key),
            "success",
            Some(serde_json::json!({"tag":tag,"version":version}).to_string()),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}
