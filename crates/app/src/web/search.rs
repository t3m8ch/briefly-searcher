use askama::Template;
use axum::extract::{Query, State};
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
    url: String,
    label: String,
    date: String,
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
    match result {
        Ok(hits) => render(
            SearchPage {
                query,
                results: hits
                    .into_iter()
                    .map(|hit| ResultRow {
                        url: telegram_message_url(&state.channel, hit.id),
                        label: hit.label,
                        date: hit.published_at.format("%Y-%m-%d").to_string(),
                    })
                    .collect(),
            },
            "поиск недоступен",
        ),
        Err(error) => {
            tracing::error!(%error, "не удалось выполнить поиск");
            (StatusCode::INTERNAL_SERVER_ERROR, "поиск недоступен").into_response()
        }
    }
}
