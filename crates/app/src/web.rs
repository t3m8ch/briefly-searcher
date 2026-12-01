//! Веб-админка только для чтения: `GET /` — страница, `GET /status` — фрагмент
//! сводки, который страница через HTMX запрашивает раз в секунду,
//! `GET /search` — поиск по статьям, `GET /articles/{id}` — чтение статьи.

mod search;
pub(crate) mod view;

use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::Context;

use askama::Template;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use briefly_searcher_search::{Article, ArticleIndex};
use briefly_searcher_storage::Storage;
use tokio::net::TcpListener;
use tower_http::timeout::TimeoutLayer;

use self::view::StatusView;

/// Сколько ждать запрос, прежде чем ответить 503. Заодно ограничивает, как
/// долго остановка сервера ждёт незавершённые запросы.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Обслуживает админку на `listener`, пока не завершится `shutdown`; затем
/// дорабатывает текущие запросы и возвращается.
pub async fn serve(
    listener: TcpListener,
    storage: Storage,
    channel: String,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let app = router(storage, channel)
        .await?
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            REQUEST_TIMEOUT,
        ));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

#[derive(Clone)]
struct WebState {
    storage: Storage,
    channel: String,
    search_index: ArticleIndex,
}

/// Роутер над хранилищем и поисковым снимком на момент запуска.
/// `channel` — имя Telegram-канала без @.
pub async fn router(storage: Storage, channel: String) -> anyhow::Result<Router> {
    let started = Instant::now();
    let articles = storage
        .load_articles_for_index()
        .await
        .context("чтение статей для поиска")?;
    let count = articles.len();
    let search_index = tokio::task::spawn_blocking(move || {
        ArticleIndex::build(articles.iter().map(|row| Article {
            id: row.id,
            title: row.title.as_deref(),
            search_text: &row.search_text,
            published_at: row.published_at,
        }))
    })
    .await
    .context("задача построения поискового индекса")?
    .context("построение поискового индекса")?;
    tracing::info!(
        articles = count,
        elapsed_ms = started.elapsed().as_millis(),
        "поисковый индекс готов"
    );
    Ok(Router::new()
        .route("/", get(page))
        .route("/status", get(status))
        .route("/search", get(search::page))
        .route("/articles/{id}", get(search::article))
        .route("/htmx.min.js", get(htmx))
        .layer(middleware::from_fn(require_loopback_host))
        .with_state(WebState {
            storage,
            channel,
            search_index,
        }))
}

/// htmx 2.0.11, вшитый в бинарник: релиз — это бинарник и окружение, без CDN.
const HTMX: &str = include_str!("../assets/htmx.min.js");

/// Страница целиком.
#[derive(Template)]
#[template(path = "admin.html")]
pub(crate) struct Page {
    pub(crate) s: StatusView,
}

/// Фрагмент сводки: блок `status` того же шаблона, что и страница.
#[derive(Template)]
#[template(path = "admin.html", block = "status")]
pub(crate) struct StatusFragment {
    pub(crate) s: StatusView,
}

async fn page(State(state): State<WebState>) -> Response {
    summary_view(&state).await.map_or_else(
        |response| response,
        |s| render(Page { s }, "сводка недоступна"),
    )
}

async fn status(State(state): State<WebState>) -> Response {
    summary_view(&state).await.map_or_else(
        |response| response,
        |s| render(StatusFragment { s }, "сводка недоступна"),
    )
}

/// Сводка для шаблона; при ошибке хранилища — готовый ответ 5xx.
async fn summary_view(state: &WebState) -> Result<StatusView, Response> {
    match state.storage.admin_summary().await {
        Ok(summary) => Ok(StatusView::new(&summary, &state.channel)),
        Err(error) => {
            tracing::error!(%error, "не удалось прочитать сводку для админки");
            Err(unavailable())
        }
    }
}

pub(crate) async fn htmx() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX,
    )
        .into_response()
}

/// Пропускает только запросы к `localhost` и loopback-адресам — защита от DNS
/// rebinding: чужой сайт, чьё имя указывает на 127.0.0.1, получит 403.
async fn require_loopback_host(request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    if host.is_some_and(is_loopback_host) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, "недопустимый Host").into_response()
    }
}

/// `localhost` или loopback-адрес, с портом или без: `127.0.0.1:3000`, `[::1]:3000`.
pub(crate) fn is_loopback_host(host: &str) -> bool {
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

fn telegram_message_url(channel: &str, id: i64) -> String {
    format!("https://t.me/{channel}/{id}")
}

pub(crate) fn render(template: impl Template, error_message: &'static str) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%error, "не удалось отрендерить HTML-шаблон");
            (StatusCode::INTERNAL_SERVER_ERROR, error_message).into_response()
        }
    }
}

/// Ответ 5xx: HTMX 2 его не вставляет, и на экране остаются последние данные.
pub(crate) fn unavailable() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "сводка недоступна").into_response()
}
