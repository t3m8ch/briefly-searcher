//! Адаптеры Briefly Searcher для Laravel.

pub mod feed_timing;
pub mod laravel_admin;
pub mod laravel_search;
pub mod normalizer;

fn register_views(app: &mut laravel::container::Registrar) {
    app.views()
        .namespace("briefly", laravel::embed!("resources/views"));
}
