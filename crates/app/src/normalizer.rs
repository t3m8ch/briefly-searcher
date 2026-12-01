//! Полный пересчёт при старте и при росте границы завершённой загрузки.

use std::{future::Future, pin::pin, time::Instant};

use briefly_searcher_normalizer::normalize;
use briefly_searcher_storage::{NormalizerLock, Storage};
use briefly_searcher_telegram::parse_message;
use chrono::{DateTime, TimeDelta, Utc};

use crate::clock::Clock;

/// Увеличивать при изменении разбора блоков или правил построения постов и статей.
pub const RULES_VERSION: i32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("нормализатор уже запущен: advisory-блокировку держит другой экземпляр")]
    AlreadyRunning,
    #[error(transparent)]
    Storage(#[from] briefly_searcher_storage::Error),
    #[error(transparent)]
    Parse(#[from] briefly_searcher_telegram::ParseError),
}

pub async fn lock(storage: &Storage) -> Result<NormalizerLock, Error> {
    storage
        .try_lock_normalizer()
        .await?
        .ok_or(Error::AlreadyRunning)
}

pub struct Normalizer<C> {
    storage: Storage,
    clock: C,
    poll_interval: TimeDelta,
}

impl<C: Clock> Normalizer<C> {
    pub fn new(storage: Storage, clock: C, poll_interval: TimeDelta) -> Self {
        assert!(
            poll_interval > TimeDelta::zero(),
            "интервал опроса должен быть положительным"
        );
        Self {
            storage,
            clock,
            poll_interval,
        }
    }

    /// Держит блокировку весь срок работы. Сигнал прерывает ожидание или
    /// текущую асинхронную операцию; незавершённая транзакция откатывается.
    pub async fn run(
        &self,
        lock: NormalizerLock,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let mut shutdown = pin!(shutdown);
        let mut force = true;
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                result = self.poll(force) => match result {
                    Ok(_) => force = false,
                    Err(error) => tracing::error!(%error, "пересчёт прерван, повтор на следующем опросе"),
                }
            }
            let deadline = self.clock.now() + self.poll_interval;
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                () = self.wait_until(deadline) => {}
            }
        }
        lock.release().await?;
        Ok(())
    }

    /// Ждёт следующего опроса, обновляя heartbeat не реже чем раз в 15 секунд.
    /// Вызов отменяется веткой shutdown в run, включая запрос записи heartbeat.
    async fn wait_until(&self, deadline: DateTime<Utc>) {
        loop {
            let now = self.clock.now();
            if now >= deadline {
                return;
            }
            self.clock
                .sleep_until(deadline.min(now + TimeDelta::seconds(15)))
                .await;
            if let Err(error) = self
                .storage
                .record_normalizer_heartbeat(self.clock.now())
                .await
            {
                tracing::warn!(%error, "не удалось записать heartbeat нормализатора");
            }
        }
    }

    /// Один опрос; `force` применяет правила независимо от сохранённой границы.
    /// Ошибка записывается отдельно от транзакции публикации результата.
    async fn poll(&self, force: bool) -> Result<bool, Error> {
        let result = self.recalculate_if_needed(force).await;
        if let Err(error) = &result {
            record_error(&self.storage, error, self.clock.now()).await;
        }
        result
    }

    async fn recalculate_if_needed(&self, force: bool) -> Result<bool, Error> {
        self.storage
            .record_normalizer_heartbeat(self.clock.now())
            .await?;
        let boundary = self.storage.newest_fetched_id().await?;
        let state = self.storage.normalizer_state().await?;
        if !force && boundary <= state.normalized_up_to {
            return Ok(false);
        }
        recalculate(
            &self.storage,
            Recalculation::Legacy(boundary),
            self.clock.now(),
        )
        .await?;
        Ok(true)
    }
}

/// Один запуск воркера. Блокировка общая со старым нормализатором.
pub async fn run_queued(storage: &Storage) -> Result<(), Error> {
    let Some(lock) = storage.try_lock_normalizer().await? else {
        return Ok(());
    };
    let result: Result<(), Error> = async {
        if let Some(boundary) = storage
            .pending_normalization_boundary(RULES_VERSION)
            .await?
        {
            recalculate(storage, Recalculation::Versioned(boundary), Utc::now()).await?;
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

enum Recalculation {
    Legacy(Option<i64>),
    Versioned(i64),
}

async fn recalculate(
    storage: &Storage,
    recalculation: Recalculation,
    started_at: DateTime<Utc>,
) -> Result<(), Error> {
    let boundary = match recalculation {
        Recalculation::Legacy(boundary) => boundary,
        Recalculation::Versioned(boundary) => Some(boundary),
    };
    let started = Instant::now();
    let input = storage.normalization_input(boundary).await?;
    let messages = input
        .iter()
        .map(parse_message)
        .collect::<Result<Vec<_>, _>>()?;
    let normalized = normalize(&messages);
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    match recalculation {
        Recalculation::Versioned(boundary) => {
            storage
                .replace_versioned_normalized(
                    &normalized,
                    boundary,
                    started_at,
                    duration_ms,
                    RULES_VERSION,
                )
                .await?;
        }
        Recalculation::Legacy(boundary) => {
            storage
                .replace_normalized(&normalized, boundary, started_at, duration_ms)
                .await?
        }
    }
    tracing::info!(
        ?boundary,
        posts = normalized.posts.len(),
        articles = normalized.articles.len(),
        "пересчёт завершён"
    );
    Ok(())
}
