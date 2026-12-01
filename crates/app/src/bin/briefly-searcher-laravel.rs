//! Экспериментальная Laravel-точка входа. Старые команды живут в `briefly-searcher`.

use std::process::ExitCode;

#[path = "laravel/feed_chunk.rs"]
mod feed_chunk;
#[path = "laravel/normalize_articles.rs"]
mod normalize_articles;

fn main() -> ExitCode {
    laravel::Application::configure()
        .with_config(|config, env| {
            config.discover(env!("CARGO_CRATE_NAME"), env);
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_schedule(|schedule, _| {
            schedule
                .job(feed_chunk::FetchFeedChunk)
                .on_connection("database")
                .every_minute();
        })
        .with_schedule(normalize_articles::schedule)
        .run()
}
