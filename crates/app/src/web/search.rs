use std::collections::HashMap;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::{WebState, render, telegram_message_url};

#[derive(Deserialize)]
pub(super) struct SearchQuery {
    q: Option<String>,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage<'a> {
    query: &'a str,
    results: Vec<ResultRow>,
}

struct ResultRow {
    id: i64,
    parts: Vec<PartLink>,
    label: String,
    date: String,
}

struct PartLink {
    url: String,
    label: String,
}

#[derive(Template)]
#[template(path = "article.html")]
struct ArticlePage<'a> {
    title: &'a str,
    text: &'a str,
    date: String,
    incomplete: bool,
}

pub(super) async fn article(State(state): State<WebState>, Path(id): Path<i64>) -> Response {
    match state.storage.article_for_reading(id).await {
        Ok(Some(article)) => {
            let title = article.title.as_deref().filter(|title| !title.is_empty());
            // Нормализатор уже добавил заголовок в начало объединённого текста.
            let text = title
                .and_then(|title| article.search_text.strip_prefix(title))
                .and_then(|rest| {
                    rest.strip_prefix("\n\n")
                        .or_else(|| rest.is_empty().then_some(rest))
                })
                .unwrap_or(&article.search_text);
            render(
                ArticlePage {
                    title: title.unwrap_or("Статья"),
                    text,
                    date: article.published_at.format("%Y-%m-%d").to_string(),
                    incomplete: article.status == "incomplete",
                },
                "статья недоступна",
            )
        }
        Ok(None) => (StatusCode::NOT_FOUND, "статья не найдена").into_response(),
        Err(error) => {
            tracing::error!(%error, id, "не удалось прочитать статью");
            (StatusCode::INTERNAL_SERVER_ERROR, "статья недоступна").into_response()
        }
    }
}

pub(super) async fn page(
    State(state): State<WebState>,
    Query(params): Query<SearchQuery>,
) -> Response {
    let query = params.q.as_deref().unwrap_or_default().trim();
    let index = state.search_index;
    let result = if query.is_empty() {
        Ok(Vec::new())
    } else {
        let q = query.to_owned();
        match tokio::task::spawn_blocking(move || index.find(&q)).await {
            Ok(result) => result,
            Err(error) => Err(error.into()),
        }
    };
    let hits = match result {
        Ok(hits) => hits,
        Err(error) => return search_unavailable(error),
    };
    let mut links = HashMap::<_, Vec<_>>::new();
    if !hits.is_empty() {
        let ids: Vec<_> = hits.iter().map(|hit| hit.id).collect();
        let parts = match state.storage.article_part_links(&ids).await {
            Ok(parts) => parts,
            Err(error) => return search_unavailable(error),
        };
        for part in parts {
            links.entry(part.article_id).or_default().push(PartLink {
                url: telegram_message_url(&state.channel, part.message_id),
                label: part
                    .part_no
                    .map_or_else(|| "Открыть в Telegram".into(), |no| format!("Часть {no}")),
            });
        }
    }
    render(
        SearchPage {
            query,
            results: hits
                .into_iter()
                .map(|hit| ResultRow {
                    id: hit.id,
                    parts: links.remove(&hit.id).unwrap_or_default(),
                    label: hit.label,
                    date: hit.published_at.format("%Y-%m-%d").to_string(),
                })
                .collect(),
        },
        "поиск недоступен",
    )
}

fn search_unavailable(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "не удалось выполнить поиск");
    (StatusCode::INTERNAL_SERVER_ERROR, "поиск недоступен").into_response()
}
