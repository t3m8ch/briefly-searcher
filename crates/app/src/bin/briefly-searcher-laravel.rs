//! Экспериментальная Laravel-точка входа. Старые команды живут в `briefly-searcher`.

use std::process::ExitCode;

#[path = "laravel/feed_chunk.rs"]
mod feed_chunk;

fn main() -> ExitCode {
    laravel::Application::configure()
        .with_config(|config, env| {
            config.discover(env!("CARGO_CRATE_NAME"), env);
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_schedule(|schedule, _| feed_chunk::schedule(schedule))
        .run()
}
