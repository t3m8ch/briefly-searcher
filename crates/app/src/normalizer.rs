//! Полный пересчёт до завершённой границы с публикацией версии правил.

use std::time::Instant;

use briefly_searcher_normalizer::normalize;
use briefly_searcher_storage::Storage;
use briefly_searcher_telegram::parse_message;
use chrono::{DateTime, Utc};

/// Увеличивать при изменении разбора блоков или правил построения постов и статей.
pub const RULES_VERSION: i32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Storage(#[from] briefly_searcher_storage::Error),
    #[error(transparent)]
    Parse(#[from] briefly_searcher_telegram::ParseError),
}

/// Один запуск воркера. Блокировка не даёт воркерам публиковать одновременно.
pub async fn run_queued(storage: &Storage) -> Result<(), Error> {
    let Some(lock) = storage.try_lock_normalizer().await? else {
        return Ok(());
    };
    let result: Result<(), Error> = async {
        if let Some(boundary) = storage
            .pending_normalization_boundary(RULES_VERSION)
            .await?
        {
            recalculate(storage, boundary, Utc::now()).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = &result {
        record_error(storage, error, Utc::now()).await;
    }
    let release = lock.release().await;
    result?;
    release?;
    Ok(())
}

async fn record_error(storage: &Storage, error: &Error, at: DateTime<Utc>) {
    // Подробности ошибок БД могут содержать значения строк.
    let text = match error {
        Error::Storage(_) => "ошибка хранилища при пересчёте".to_owned(),
        _ => error.to_string(),
    };
    if let Err(error) = storage.record_normalizer_error(&text, at).await {
        tracing::error!(%error, "не удалось записать ошибку нормализатора");
    }
}

async fn recalculate(
    storage: &Storage,
    boundary: i64,
    started_at: DateTime<Utc>,
) -> Result<(), Error> {
    let started = Instant::now();
    let input = storage.normalization_input(Some(boundary)).await?;
    let messages = input
        .iter()
        .map(parse_message)
        .collect::<Result<Vec<_>, _>>()?;
    let normalized = normalize(&messages);
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    storage
        .replace_versioned_normalized(
            &normalized,
            boundary,
            started_at,
            duration_ms,
            RULES_VERSION,
        )
        .await?;
    tracing::info!(
        ?boundary,
        posts = normalized.posts.len(),
        articles = normalized.articles.len(),
        "пересчёт завершён"
    );
    Ok(())
}
