//! Единая точка запуска Briefly Searcher через Laravel.

use std::process::ExitCode;

use laravel::config::logging::{LogChannel, Logging};

use briefly_searcher::laravel_admin::AdminWeb;
use briefly_searcher::laravel_search::SearchWeb;

mod jobs {
    pub(super) mod feed_chunk;
    pub(super) mod normalize_articles;
}

fn main() -> ExitCode {
    laravel::Application::configure()
        .with_config(|config, env| {
            config.discover(env!("CARGO_CRATE_NAME"), env);
            // ADR-0002: the command console is separate from application logs.
            let mut logging = config.get::<Logging>().unwrap().clone();
            logging.channels = vec![LogChannel {
                level: env.get("LOG_STDOUT_LEVEL"),
                ..LogChannel::stdout()
            }];
            config.set(logging);
        })
        .with_providers(|providers| {
            providers.add(AdminWeb);
            providers.add(SearchWeb::new(serving_http()));
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_schedule(|schedule, _| jobs::feed_chunk::schedule(schedule))
        .with_schedule(jobs::normalize_articles::schedule)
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
