//! Поиск и чтение статей в Laravel-вебе.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use briefly_searcher_search::{Article as IndexArticle, ArticleIndex};
use briefly_searcher_storage::{SearchArticle, Storage};
use chrono::{DateTime, Utc};
use laravel::axum::extract::{Path, Query};
use laravel::config::{Config, Env, Section};
use laravel::container::{Container, Inject, Registrar};
use laravel::db::{default_connection_for, sqlx::Postgres};
use laravel::foundation::{Host, ServiceProvider};
use laravel::model::model;
use laravel::time::{Timestamp, ToSpan};
use laravel::view::{View, view};
use serde::{Deserialize, Serialize};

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
        crate::register_views(app);
        app.singleton(|_| SearchIndex::warm());
        if self.serving {
            app.ticks()
                .every(5.seconds(), refresh_index)
                .name("search:refresh")
                .when(Host::is_server);
        }
        app.routing().routes(|router| {
            router.get("/search", search);
            router.get("/articles/{id}", article);
        });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if self.serving {
            app.resolve::<SearchIndex>().await?;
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

struct SearchIndex {
    storage: Storage,
    current: RwLock<IndexSnapshot>,
}

struct IndexSnapshot {
    publication_id: Option<i64>,
    index: Arc<ArticleIndex>,
}

impl SearchIndex {
    async fn warm() -> laravel::Result<Self> {
        let pool = default_connection_for::<Postgres>()?.native_pool().await?;
        let storage = Storage::from_pool(pool);
        loop {
            let id = publication_id(&storage).await?;
            if let Some(snapshot) = IndexSnapshot::build(&storage, id).await? {
                return Ok(Self {
                    storage,
                    current: RwLock::new(snapshot),
                });
            }
        }
    }
}

impl IndexSnapshot {
    async fn build(storage: &Storage, id: Option<i64>) -> laravel::Result<Option<Self>> {
        let articles = storage.load_articles_for_index().await?;
        // TRUNCATE и новая публикация коммитятся вместе. Если SELECT увидел
        // другой пересчёт, не помечаем его строки ID предыдущей публикации.
        if publication_id(storage).await? != id {
            return Ok(None);
        }
        Ok(Some(Self {
            publication_id: id,
            index: Arc::new(build_index(articles).await?),
        }))
    }
}

async fn publication_id(storage: &Storage) -> laravel::Result<Option<i64>> {
    Ok(storage.normalization_publication().await?.map(|p| p.id))
}

async fn refresh_index(search: Inject<SearchIndex>) -> laravel::Result<()> {
    let id = publication_id(&search.storage).await?;
    if search.current.read().unwrap().publication_id != id
        && let Some(snapshot) = IndexSnapshot::build(&search.storage, id).await?
    {
        // Запросы держат собственные Arc. Старый индекс освобождается вне замка.
        let old = std::mem::replace(&mut *search.current.write().unwrap(), snapshot);
        drop(old);
    }
    Ok(())
}

async fn build_index(articles: Vec<SearchArticle>) -> laravel::Result<ArticleIndex> {
    let started = Instant::now();
    let count = articles.len();
    let index = tokio::task::spawn_blocking(move || {
        ArticleIndex::build(articles.iter().map(|article| IndexArticle {
            id: article.id,
            title: article.title.as_deref(),
            search_text: &article.search_text,
            published_at: article.published_at,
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

#[derive(Serialize)]
struct SearchPage<'a> {
    query: &'a str,
    results: Vec<ResultRow>,
}

#[derive(Serialize)]
struct ResultRow {
    id: i64,
    parts: Vec<PartLink>,
    label: String,
    date: String,
}

#[derive(Serialize)]
struct PartLink {
    url: String,
    label: String,
}

async fn search(
    Query(params): Query<SearchQuery>,
    search: Inject<SearchIndex>,
    config: Section<SearchConfig>,
) -> laravel::Result<View> {
    let query = params.q.as_deref().unwrap_or_default().trim();
    let hits = if query.is_empty() {
        Vec::new()
    } else {
        let owned_query = query.to_owned();
        let index = Arc::clone(&search.current.read().unwrap().index);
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
    Ok(view("briefly::search", SearchPage { query, results }))
}

#[derive(Serialize)]
struct ArticlePage<'a> {
    title: &'a str,
    text: &'a str,
    date: String,
    incomplete: bool,
}

async fn article(Path(id): Path<i64>) -> laravel::Result<View> {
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
    Ok(view(
        "briefly::article",
        ArticlePage {
            title: title.unwrap_or("Статья"),
            text,
            date: as_utc(article.published_at).format("%Y-%m-%d").to_string(),
            incomplete: article.status == "incomplete",
        },
    ))
}
