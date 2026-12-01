//! Поиск и чтение статей в Laravel-вебе.

use std::collections::HashMap;
use std::time::Instant;

use askama::Template;
use axum::extract::{Path, Query};
use axum::response::Html;
use briefly_searcher_search::{Article as IndexArticle, ArticleIndex};
use chrono::{DateTime, Utc};
use laravel::config::{Config, Env, Section};
use laravel::container::{Container, Inject, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::model::model;
use laravel::time::Timestamp;
use serde::Deserialize;

/// Регистрирует маршруты и индекс; индекс прогревается только для веб-процесса.
pub struct SearchWeb {
    serving: bool,
}

impl SearchWeb {
    pub fn new(serving: bool) -> Self {
        Self { serving }
    }
}

#[derive(Section)]
struct SearchConfig {
    #[env("TELEGRAM_CHANNEL", default = "brieflyru")]
    channel: String,
}

impl ServiceProvider for SearchWeb {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(SearchConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(|_| build_index());
        app.routing().routes(|router| {
            router.get("/search", search);
            router.get("/articles/{id}", article);
        });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if self.serving {
            app.resolve::<ArticleIndex>().await?;
        }
        Ok(())
    }
}

#[model(table = "articles")]
struct Article {
    id: i64,
    title: Option<String>,
    search_text: String,
    status: String,
    published_at: Timestamp,
}

#[model(table = "posts")]
struct Post {
    #[key]
    message_id: i64,
    article_id: i64,
    part_no: Option<i32>,
}

async fn build_index() -> laravel::Result<ArticleIndex> {
    let started = Instant::now();
    let articles = Article::query().order_by(Article::id).get().await?;
    let count = articles.len();
    let index = tokio::task::spawn_blocking(move || {
        ArticleIndex::build(articles.iter().map(|article| IndexArticle {
            id: article.id,
            title: article.title.as_deref(),
            search_text: &article.search_text,
            published_at: as_utc(article.published_at),
        }))
    })
    .await??;
    tracing::info!(
        articles = count,
        elapsed_ms = started.elapsed().as_millis(),
        "поисковый индекс готов"
    );
    Ok(index)
}

fn as_utc(timestamp: Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(timestamp.as_microsecond())
        .expect("диапазон Timestamp входит в диапазон DateTime")
}

#[derive(Deserialize)]
struct SearchQuery {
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

async fn search(
    Query(params): Query<SearchQuery>,
    index: Inject<ArticleIndex>,
    config: Section<SearchConfig>,
) -> laravel::Result<Html<String>> {
    let query = params.q.as_deref().unwrap_or_default().trim();
    let hits = if query.is_empty() {
        Vec::new()
    } else {
        let owned_query = query.to_owned();
        tokio::task::spawn_blocking(move || index.find(&owned_query)).await??
    };
    let mut links = HashMap::<_, Vec<_>>::new();
    if !hits.is_empty() {
        let ids: Vec<_> = hits.iter().map(|hit| hit.id).collect();
        let posts = Post::query()
            .filter(Post::article_id.is_in(ids))
            .order_by(Post::part_no)
            .order_by(Post::message_id)
            .get()
            .await?;
        for post in posts {
            links.entry(post.article_id).or_default().push(PartLink {
                url: format!("https://t.me/{}/{}", config.channel, post.message_id),
                label: post.part_no.map_or_else(
                    || "Открыть в Telegram".into(),
                    |number| format!("Часть {number}"),
                ),
            });
        }
    }
    let results = hits
        .into_iter()
        .map(|hit| ResultRow {
            id: hit.id,
            parts: links.remove(&hit.id).unwrap_or_default(),
            label: hit.label,
            date: hit.published_at.format("%Y-%m-%d").to_string(),
        })
        .collect();
    Ok(Html(SearchPage { query, results }.render()?))
}

#[derive(Template)]
#[template(path = "article.html")]
struct ArticlePage<'a> {
    title: &'a str,
    text: &'a str,
    date: String,
    incomplete: bool,
}

async fn article(Path(id): Path<i64>) -> laravel::Result<Html<String>> {
    let article = Article::find(id)
        .await?
        .ok_or_else(|| laravel::abort_with(404, "статья не найдена"))?;
    let title = article.title.as_deref().filter(|title| !title.is_empty());
    // Нормализатор уже добавил заголовок в начало объединённого текста.
    let text = title
        .and_then(|title| article.search_text.strip_prefix(title))
        .and_then(|rest| {
            rest.strip_prefix("\n\n")
                .or_else(|| rest.is_empty().then_some(rest))
        })
        .unwrap_or(&article.search_text);
    Ok(Html(
        ArticlePage {
            title: title.unwrap_or("Статья"),
            text,
            date: as_utc(article.published_at).format("%Y-%m-%d").to_string(),
            incomplete: article.status == "incomplete",
        }
        .render()?,
    ))
}
