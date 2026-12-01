//! Экспериментальная Laravel-точка входа. Старые команды живут в `briefly-searcher`.

use std::process::ExitCode;

use briefly_searcher::laravel_search::SearchWeb;

#[path = "laravel/feed_chunk.rs"]
mod feed_chunk;
#[path = "laravel/normalize_articles.rs"]
mod normalize_articles;

fn main() -> ExitCode {
    laravel::Application::configure()
        .with_config(|config, env| {
            config.discover(env!("CARGO_CRATE_NAME"), env);
        })
        .with_providers(|providers| {
            providers.add(SearchWeb::new(serving_http()));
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

// Laravel 0.1.3 вызывает boot и для консольных команд. Миграции, scheduler
// и queue worker не должны читать статьи и строить собственный веб-индекс.
fn serving_http() -> bool {
    let command = std::env::args_os().skip(1).find(|arg| {
        let arg = arg.to_string_lossy();
        !matches!(arg.as_ref(), "--no-interaction" | "--quiet" | "--verbose")
            && !arg.strip_prefix('-').is_some_and(|flags| {
                !flags.is_empty() && flags.chars().all(|flag| matches!(flag, 'n' | 'q' | 'v'))
            })
    });
    command.is_none_or(|arg| {
        let arg = arg.to_string_lossy();
        arg == "serve"
            || (arg.starts_with('-')
                && !matches!(arg.as_ref(), "-h" | "--help" | "-V" | "--version"))
    })
}
