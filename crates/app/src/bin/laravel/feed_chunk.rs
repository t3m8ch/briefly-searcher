use std::time::Duration;

use briefly_searcher_storage::{RawMessage, Storage};
use briefly_searcher_telegram::{HistorySource, MAX_PAGE_SIZE, WebFeed, WebFeedSettings};
use chrono::Utc;
use laravel::config::Section;
use laravel::queue::{Queueable, job};

/// Пробный срез: каждый запуск читает не больше двух страниц от вершины ленты.
/// Продолжение прохода по сохранённому курсору и публикация границы — #35.
const PAGES_PER_JOB: usize = 2;

#[derive(Clone, Section)]
struct FeedConfig {
    #[env("DATABASE_URL", required)]
    database_url: String,
    #[env("TELEGRAM_CHANNEL", default = "brieflyru")]
    channel: String,
    #[env("TELEGRAM_FEED_BASE_URL", default = "https://t.me")]
    base_url: String,
    #[env("REQUEST_DELAY_SECS", default = 2)]
    request_delay_secs: u64,
    #[env("FLOOD_WAIT_SECS", default = 60)]
    flood_wait_secs: u32,
}

#[derive(Queueable)]
pub struct FetchFeedChunk;

#[job(name = "FetchFeedChunk", timeout = 75.seconds())]
impl FetchFeedChunk {
    async fn handle(self, config: Section<FeedConfig>) -> laravel::Result<()> {
        let storage = Storage::connect(&config.database_url).await?;
        let Some(lock) = storage.try_lock_loader().await? else {
            return Ok(());
        };
        let result = fetch_chunk(&storage, &config).await;
        let release = lock.release().await;
        result?;
        release?;
        Ok(())
    }
}

async fn fetch_chunk(storage: &Storage, config: &FeedConfig) -> laravel::Result<()> {
    if storage
        .flood_wait_until()
        .await?
        .is_some_and(|until| until > Utc::now())
    {
        return Ok(());
    }

    let source = WebFeed::new(WebFeedSettings {
        base_url: config.base_url.clone(),
        channel: config.channel.clone(),
        flood_wait_secs: config.flood_wait_secs,
    })
    .map_err(anyhow::Error::from_boxed)?;
    let mut before = None;

    for index in 0..PAGES_PER_JOB {
        if index > 0 {
            tokio::time::sleep(Duration::from_secs(config.request_delay_secs)).await;
        }
        let page = source.fetch_page(before, MAX_PAGE_SIZE).await?;
        let Some(oldest) = page.iter().map(|block| block.id).min() else {
            break;
        };
        let blocks: Vec<_> = page
            .iter()
            .map(|block| RawMessage {
                message_id: block.id,
                payload: &block.payload,
                payload_schema: &block.payload_schema,
            })
            .collect();
        storage.save_page(&blocks, Utc::now()).await?;
        before = Some(oldest);
    }
    Ok(())
}
