//! Адаптеры Briefly Searcher для Laravel.

pub mod feed_timing;
pub mod laravel_admin;
pub mod laravel_search;
pub mod normalizer;

/// Имя канала для запросов к веб-ленте и ссылок на сообщения.
#[derive(laravel::config::Section)]
pub struct TelegramChannel {
    #[env("TELEGRAM_CHANNEL", default = "brieflyru")]
    pub name: String,
}

fn register_views(app: &mut laravel::container::Registrar) {
    app.views()
        .namespace("briefly", laravel::embed!("resources/views"));
}
