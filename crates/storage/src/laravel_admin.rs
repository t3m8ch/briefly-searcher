use chrono::{DateTime, Utc};

use crate::{AdminSummary, Error, Storage};

/// Снимок для Laravel-веба. Таблицы очереди появляются только после Laravel-миграций.
pub struct LaravelAdminSummary {
    pub common: AdminSummary,
    pub last_request_at: Option<DateTime<Utc>>,
    pub feed_queued: bool,
    pub feed_reserved_at: Option<DateTime<Utc>>,
    pub feed_failure: Option<QueueFailure>,
    pub normalization_rules_version: Option<i32>,
}

#[derive(sqlx::FromRow)]
pub struct QueueFailure {
    pub error: String,
    pub failed_at: DateTime<Utc>,
}

impl Storage {
    pub async fn laravel_admin_summary(&self) -> Result<LaravelAdminSummary, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let common = Self::read_admin_summary(&mut *tx).await?;
        let last_request_at = sqlx::query_scalar(
            "SELECT GREATEST(last_request_at, last_successful_request_at) FROM ingestion_state",
        )
        .fetch_one(&mut *tx)
        .await?;
        // Laravel хранит даты очереди в TIMESTAMP без зоны (UTC).
        let (feed_queued, feed_reserved_at) = sqlx::query_as(
            "SELECT count(*) > 0, max(reserved_at) AT TIME ZONE 'UTC' FROM jobs
             WHERE payload::jsonb->>'job' = 'FetchFeedChunk'",
        )
        .fetch_one(&mut *tx)
        .await?;
        let feed_failure = sqlx::query_as(
            "SELECT error, failed_at AT TIME ZONE 'UTC' AS failed_at FROM failed_jobs
             WHERE connection = 'database' AND payload::jsonb->>'job' = 'FetchFeedChunk'
             ORDER BY failed_at DESC, id DESC LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let normalization_rules_version =
            sqlx::query_scalar("SELECT rules_version FROM normalizer_state")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(LaravelAdminSummary {
            common,
            last_request_at,
            feed_queued,
            feed_reserved_at,
            feed_failure,
            normalization_rules_version,
        })
    }
}
