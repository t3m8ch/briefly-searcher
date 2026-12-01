//! Страница администратора и фрагмент HTMX в Laravel.

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::http::{StatusCode, header};
use axum::response::Response;
use briefly_searcher_storage::{LaravelAdminSummary, Storage};
use laravel::config::{Config, Env, Section};
use laravel::container::Registrar;
use laravel::db::{default_connection_for, sqlx::Postgres};
use laravel::foundation::ServiceProvider;
use laravel::http::{Next, Request, layer, middleware};
use tower_http::timeout::TimeoutLayer;

use crate::feed_timing::FeedTiming;
use crate::web::{
    Page, StatusFragment, htmx, is_loopback_host, render, unavailable, view::StatusView,
};

pub struct AdminWeb;

#[derive(Section)]
struct AdminConfig {
    #[env("TELEGRAM_CHANNEL", default = "brieflyru")]
    channel: String,
}

impl ServiceProvider for AdminWeb {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(AdminConfig::from_env(env));
        config.set(FeedTiming::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        app.middleware()
            .prepend(loopback_only)
            .append(layer(TimeoutLayer::with_status_code(
                StatusCode::SERVICE_UNAVAILABLE,
                Duration::from_secs(10),
            )));
        app.routing().routes(|router| {
            router.get("/", page);
            router.get("/status", status);
            router.get("/htmx.min.js", htmx);
        });
    }
}

#[middleware]
async fn loopback_only(request: Request, next: Next) -> laravel::Result<laravel::http::Response> {
    let from_loopback = request
        .extension::<ConnectInfo<SocketAddr>>()
        .is_some_and(|peer| peer.0.ip().to_canonical().is_loopback());
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let local_host = hosts
        .next()
        .and_then(|host| host.to_str().ok())
        .is_some_and(is_loopback_host)
        && hosts.next().is_none();
    laravel::abort_if(!from_loopback || !local_host, 403)?;
    Ok(next.run(request).await)
}

async fn page(config: Section<AdminConfig>, timing: Section<FeedTiming>) -> Response {
    match summary_view(&config, &timing).await {
        Ok(s) => render(Page { s }, "сводка недоступна"),
        Err(response) => response,
    }
}

async fn status(config: Section<AdminConfig>, timing: Section<FeedTiming>) -> Response {
    match summary_view(&config, &timing).await {
        Ok(s) => render(StatusFragment { s }, "сводка недоступна"),
        Err(response) => response,
    }
}

async fn summary_view(config: &AdminConfig, timing: &FeedTiming) -> Result<StatusView, Response> {
    async fn read() -> laravel::Result<LaravelAdminSummary> {
        let pool = default_connection_for::<Postgres>()?.native_pool().await?;
        Ok(Storage::from_pool(pool).laravel_admin_summary().await?)
    }
    match read().await {
        Ok(summary) => Ok(StatusView::for_queue(summary, timing, &config.channel)),
        Err(error) => {
            tracing::error!(%error, "не удалось прочитать сводку для админки");
            Err(unavailable())
        }
    }
}
