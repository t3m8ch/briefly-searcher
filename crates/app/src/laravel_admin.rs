//! Страница администратора и фрагмент HTMX в Laravel.

mod view;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use briefly_searcher_storage::Storage;
use laravel::axum::extract::ConnectInfo;
use laravel::config::{Config, Env, Section};
use laravel::container::Registrar;
use laravel::db::{default_connection_for, sqlx::Postgres};
use laravel::foundation::ServiceProvider;
use laravel::http::{IntoResponse, Next, Request, Response, StatusCode, header, layer, middleware};
use laravel::view::{View, data, view};
use tower_http::timeout::TimeoutLayer;

use self::view::StatusView;
use crate::feed_timing::FeedTiming;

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
        crate::register_views(app);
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
    summary_response(&config, &timing, false).await
}

async fn status(config: Section<AdminConfig>, timing: Section<FeedTiming>) -> Response {
    summary_response(&config, &timing, true).await
}

async fn summary_response(config: &AdminConfig, timing: &FeedTiming, fragment: bool) -> Response {
    match summary_view(config, timing).await {
        Ok(s) => render(view("briefly::admin", data! { s }).fragment_if(fragment, "status")),
        Err(error) => {
            tracing::error!(%error, "не удалось прочитать сводку для админки");
            unavailable()
        }
    }
}

async fn summary_view(config: &AdminConfig, timing: &FeedTiming) -> laravel::Result<StatusView> {
    let pool = default_connection_for::<Postgres>()?.native_pool().await?;
    let summary = Storage::from_pool(pool).laravel_admin_summary().await?;
    Ok(StatusView::for_queue(summary, timing, &config.channel))
}

async fn htmx() -> Response {
    const HTMX: &str = include_str!("../assets/htmx.min.js");
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX,
    )
        .into_response()
}

/// `localhost` или loopback-адрес, с портом или без: `127.0.0.1:3000`, `[::1]:3000`.
fn is_loopback_host(host: &str) -> bool {
    let (name, port) = match host.strip_prefix('[') {
        // IPv6 в квадратных скобках.
        Some(rest) => match rest.split_once(']') {
            Some((address, "")) => (address, None),
            Some((address, port)) => match port.strip_prefix(':') {
                Some(port) => (address, Some(port)),
                None => return false,
            },
            None => return false,
        },
        None => match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        },
    };
    port.is_none_or(|port| port.parse::<u16>().is_ok())
        && (name.eq_ignore_ascii_case("localhost")
            || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

fn render(page: View) -> Response {
    match page.render() {
        Ok(html) => html.into_response(),
        Err(error) => {
            tracing::error!(%error, "не удалось отрендерить сводку");
            unavailable()
        }
    }
}

/// HTMX не вставляет ответ 5xx: на экране остаётся последняя сводка.
fn unavailable() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "сводка недоступна").into_response()
}
