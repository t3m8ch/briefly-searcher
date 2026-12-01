use std::time::Duration;

use briefly_searcher::{TelegramChannel, feed_timing::FeedTiming};
use briefly_searcher_storage::{FeedScheduleState, RawMessage, Storage};
use briefly_searcher_telegram::{
    HistoryError, HistorySource, MAX_PAGE_SIZE, WebFeed, WebFeedSettings,
};
use chrono::{TimeDelta, Utc};
use laravel::config::Section;
use laravel::queue::{Queueable, job};
use laravel::schedule::Schedule;

/// Каждый запуск читает не больше двух страниц текущего прохода.
const PAGES_PER_JOB: usize = 2;
/// Два запроса могут занять до 60 с при таймауте задачи 75 с.
/// Более длинную паузу ждёт scheduler, а не воркер.
const MAX_IN_JOB_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Section)]
struct FeedConfig {
    #[env("DATABASE_URL", required)]
    database_url: String,
    #[env("TELEGRAM_FEED_BASE_URL", default = "https://t.me")]
    base_url: String,
    #[env("FLOOD_WAIT_SECS", default = 60)]
    flood_wait_secs: u32,
}

pub fn schedule(schedule: &mut Schedule) {
    schedule
        .job(FetchFeedChunk)
        .on_connection("database")
        .every_minute()
        .when(feed_is_due);
}

async fn feed_is_due(
    config: Section<FeedConfig>,
    timing: Section<FeedTiming>,
) -> laravel::Result<bool> {
    let storage = Storage::connect(&config.database_url).await?;
    Ok(due_pass(&storage, &timing).await?.is_some())
}

async fn due_pass(
    storage: &Storage,
    timing: &FeedTiming,
) -> laravel::Result<Option<FeedScheduleState>> {
    let state = storage.feed_schedule_state().await?;
    let now = Utc::now();
    let due = timing.deadlines(state).due_at();
    Ok(due.is_none_or(|until| until <= now).then_some(state))
}

#[derive(Queueable)]
pub struct FetchFeedChunk;

#[job(name = "FetchFeedChunk", timeout = 75.seconds())]
impl FetchFeedChunk {
    async fn handle(
        self,
        config: Section<FeedConfig>,
        timing: Section<FeedTiming>,
        channel: Section<TelegramChannel>,
    ) -> laravel::Result<()> {
        let storage = Storage::connect(&config.database_url).await?;
        let Some(lock) = storage.try_lock_loader().await? else {
            return Ok(());
        };
        let result = fetch_chunk(&storage, &config, &timing, &channel).await;
        let release = lock.release().await;
        result?;
        release?;
        Ok(())
    }
}

async fn fetch_chunk(
    storage: &Storage,
    config: &FeedConfig,
    timing: &FeedTiming,
    channel: &TelegramChannel,
) -> laravel::Result<()> {
    let Some(state) = due_pass(storage, timing).await? else {
        return Ok(());
    };

    let source = WebFeed::new(WebFeedSettings {
        base_url: config.base_url.clone(),
        channel: channel.name.clone(),
        flood_wait_secs: config.flood_wait_secs,
    })
    .map_err(anyhow::Error::from_boxed)?;
    let mut before = state.resume_before;

    let delay = Duration::from_secs(timing.request_delay_secs.into());
    for index in 0..PAGES_PER_JOB {
        if index > 0 {
            if delay > MAX_IN_JOB_DELAY {
                break;
            }
            tokio::time::sleep(delay).await;
        }
        // До запроса — чтобы после аварийного завершения осталась отметка,
        // после ответа — чтобы отсчитывать паузу от конца запроса.
        storage.record_feed_request(Utc::now()).await?;
        let result = source.fetch_page(before, MAX_PAGE_SIZE).await;
        let fetched_at = Utc::now();
        if let Err(HistoryError::FloodWait(seconds)) = result {
            let until = fetched_at + TimeDelta::seconds(seconds.into());
            storage.set_flood_wait_until(until).await?;
            storage.record_feed_request(fetched_at).await?;
            return Ok(());
        }
        storage.record_feed_request(fetched_at).await?;
        let page = result?;
        let blocks: Vec<_> = page
            .iter()
            .map(|block| RawMessage {
                message_id: block.id,
                payload: &block.payload,
                payload_schema: &block.payload_schema,
            })
            .collect();
        match page.iter().map(|block| block.id).min() {
            Some(oldest) if state.newest_fetched_id.is_none_or(|newest| oldest > newest) => {
                storage.save_page(&blocks, fetched_at).await?;
                before = Some(oldest);
            }
            _ => {
                storage.finish_pass(&blocks, fetched_at).await?;
                break;
            }
        }
    }
    Ok(())
}
