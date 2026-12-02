use briefly_searcher::normalizer;
use briefly_searcher_storage::Storage;
use chrono::Utc;
use laravel::config::{Config, Section};
use laravel::queue::{Queueable, dispatch, job};
use laravel::schedule::Schedule;

#[derive(Clone, Section)]
struct NormalizationConfig {
    #[env("DATABASE_URL", required)]
    database_url: String,
}

pub fn schedule(schedule: &mut Schedule, _: &Config) {
    schedule.call(dispatch_if_stale).every_minute();
}

async fn dispatch_if_stale(config: Section<NormalizationConfig>) -> laravel::Result<()> {
    let storage = Storage::connect(&config.database_url).await?;
    // Heartbeat отмечает проверку, в том числе когда результат уже актуален.
    storage.record_normalizer_heartbeat(Utc::now()).await?;
    if storage
        .pending_normalization_boundary(normalizer::RULES_VERSION)
        .await?
        .is_some()
        && let Err(error) = dispatch(NormalizeArticles).on_connection("database").await
    {
        if let Err(record_error) = storage
            .record_normalizer_error(
                "не удалось поставить NormalizeArticles в очередь",
                Utc::now(),
            )
            .await
        {
            tracing::error!(%record_error, "не удалось записать ошибку нормализатора");
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Queueable)]
struct NormalizeArticles;

#[job(name = "NormalizeArticles", timeout = 75.seconds())]
impl NormalizeArticles {
    async fn handle(self, config: Section<NormalizationConfig>) -> laravel::Result<()> {
        let storage = Storage::connect(&config.database_url).await?;
        normalizer::run_queued(&storage).await?;
        Ok(())
    }
}
