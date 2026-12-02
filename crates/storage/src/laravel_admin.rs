use chrono::{DateTime, Utc};

use crate::{AdminSummary, Error, FeedScheduleState, Storage};

/// Снимок для Laravel-веба. Таблицы очереди появляются только после Laravel-миграций.
pub struct LaravelAdminSummary {
    pub common: AdminSummary,
    pub feed_schedule: FeedScheduleState,
    pub feed_queued: bool,
    pub feed_reserved_at: Option<DateTime<Utc>>,
    pub feed_failure: Option<QueueFailure>,
    pub normalization_rules_version: Option<i32>,
    pub normalization_failure: Option<QueueFailure>,
    pub normalization_published_at: Option<DateTime<Utc>>,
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
        let feed_schedule = Self::read_feed_schedule_state(&mut *tx).await?;
        // Laravel хранит даты очереди в TIMESTAMP без зоны (UTC).
        let (feed_queued, feed_reserved_at) = sqlx::query_as(
            "SELECT count(*) > 0, max(reserved_at) AT TIME ZONE 'UTC' FROM jobs
             WHERE payload::jsonb->>'job' = 'FetchFeedChunk'",
        )
        .fetch_one(&mut *tx)
        .await?;
        let feed_failure = latest_failure(&mut *tx, "FetchFeedChunk").await?;
        let normalization_failure = latest_failure(&mut *tx, "NormalizeArticles").await?;
        let (normalization_rules_version, normalization_published_at) =
            sqlx::query_as("SELECT rules_version, last_published_at FROM normalizer_state")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(LaravelAdminSummary {
            common,
            feed_schedule,
            feed_queued,
            feed_reserved_at,
            feed_failure,
            normalization_rules_version,
            normalization_failure,
            normalization_published_at,
        })
    }
}

async fn latest_failure(
    executor: impl sqlx::PgExecutor<'_>,
    job: &str,
) -> Result<Option<QueueFailure>, Error> {
    Ok(sqlx::query_as(
        "SELECT error, failed_at AT TIME ZONE 'UTC' AS failed_at FROM failed_jobs
         WHERE connection = 'database' AND payload::jsonb->>'job' = $1
         ORDER BY failed_at DESC, id DESC LIMIT 1",
    )
    .bind(job)
    .fetch_optional(executor)
    .await?)
}
