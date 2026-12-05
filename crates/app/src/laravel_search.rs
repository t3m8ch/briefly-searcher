//! Поиск и чтение статей в Laravel-вебе.

use std::{collections::HashMap, path::PathBuf};

use anyhow::Context;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::TelegramChannel;

use briefly_searcher_normalizer::ArticleStatus;
use briefly_searcher_search::{Article as IndexArticle, ArticleIndex, SearchMode, Synonyms};
use briefly_searcher_storage::{Storage, decode_article_status};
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

#[derive(Clone, Section)]
struct SearchSettings {
    #[env("SEARCH_MODE", default = "legacy")]
    mode: String,
    #[env("RUWORDNET_DB")]
    ruwordnet_db: Option<String>,
}

impl SearchSettings {
    async fn load(self) -> anyhow::Result<SearchMode> {
        match self.mode.as_str() {
            "legacy" => Ok(SearchMode::Legacy),
            "ruwordnet" | "ruwordnet-tuned" => {
                let path =
                    PathBuf::from(self.ruwordnet_db.filter(|p| !p.is_empty()).with_context(
                        || format!("SEARCH_MODE={} требует RUWORDNET_DB", self.mode),
                    )?);
                let started = Instant::now();
                let synonyms = Arc::new(
                    tokio::task::spawn_blocking(move || Synonyms::load_sqlite(&path)).await??,
                );
                tracing::info!(
                    mode = %self.mode,
                    elapsed_ms = started.elapsed().as_millis(),
                    "словарь поиска готов"
                );
                Ok(if self.mode == "ruwordnet-tuned" {
                    SearchMode::RuWordNetTuned(synonyms)
                } else {
                    SearchMode::RuWordNet(synonyms)
                })
            }
            other => anyhow::bail!("неизвестный SEARCH_MODE: {other}"),
        }
    }
}

/// Регистрирует маршруты и индекс; индекс прогревается только для веб-процесса.
pub struct SearchWeb {
    serving: bool,
}

impl SearchWeb {
    pub fn new(serving: bool) -> Self {
        Self { serving }
    }
}

impl ServiceProvider for SearchWeb {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(TelegramChannel::from_env(env));
        config.set(SearchSettings::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        crate::register_views(app);
        app.singleton(|app| SearchIndex::warm(app.config().section::<SearchSettings>().clone()));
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
    mode: SearchMode,
    current: RwLock<Arc<IndexSnapshot>>,
}

struct IndexSnapshot {
    publication_id: Option<i64>,
    index: ArticleIndex,
    articles: HashMap<i64, ReadableArticle>,
    parts: HashMap<i64, Vec<ArticlePart>>,
}

struct ReadableArticle {
    id: i64,
    title: Option<String>,
    search_text: String,
    status: ArticleStatus,
    published_at: DateTime<Utc>,
}

struct ArticlePart {
    message_id: i64,
    part_no: Option<i32>,
}

impl SearchIndex {
    async fn warm(settings: SearchSettings) -> laravel::Result<Self> {
        let mode = settings.load().await?;
        let pool = default_connection_for::<Postgres>()?.native_pool().await?;
        let storage = Storage::from_pool(pool);
        loop {
            let id = publication_id(&storage).await?;
            if let Some(snapshot) = IndexSnapshot::build(&storage, id, &mode).await? {
                return Ok(Self {
                    storage,
                    mode,
                    current: RwLock::new(Arc::new(snapshot)),
                });
            }
        }
    }
}

impl IndexSnapshot {
    async fn build(
        storage: &Storage,
        id: Option<i64>,
        mode: &SearchMode,
    ) -> laravel::Result<Option<Self>> {
        let articles = Article::all().await?;
        let posts = Post::query()
            .order_by(Post::part_no)
            .order_by(Post::message_id)
            .get()
            .await?;
        // Публикация монотонна и коммитится вместе с обеими таблицами.
        // Если между чтениями был пересчёт, весь кандидат нужно отбросить.
        if publication_id(storage).await? != id {
            return Ok(None);
        }
        let articles = articles
            .into_iter()
            .map(|row| {
                Ok::<_, briefly_searcher_storage::Error>(ReadableArticle {
                    id: row.id,
                    title: row.title,
                    search_text: row.search_text,
                    status: decode_article_status(&row.status)?,
                    published_at: as_utc(row.published_at),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut parts = HashMap::<_, Vec<_>>::new();
        for post in posts {
            parts.entry(post.article_id).or_default().push(ArticlePart {
                message_id: post.message_id,
                part_no: post.part_no,
            });
        }
        let mode = mode.clone();
        Ok(Some(
            tokio::task::spawn_blocking(move || Self::from_publication(id, articles, parts, mode))
                .await??,
        ))
    }

    fn from_publication(
        publication_id: Option<i64>,
        articles: Vec<ReadableArticle>,
        parts: HashMap<i64, Vec<ArticlePart>>,
        mode: SearchMode,
    ) -> laravel::Result<Self> {
        let started = Instant::now();
        let mode_name = match &mode {
            SearchMode::Legacy => "legacy",
            SearchMode::RuWordNet(_) => "ruwordnet",
            SearchMode::RuWordNetTuned(_) => "ruwordnet-tuned",
        };
        let index = ArticleIndex::build_with_mode(
            articles.iter().map(|article| IndexArticle {
                id: article.id,
                title: article.title.as_deref(),
                search_text: &article.search_text,
                published_at: article.published_at,
            }),
            mode,
        )?;
        tracing::info!(
            mode = mode_name,
            articles = articles.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "поисковый индекс готов"
        );
        Ok(Self {
            publication_id,
            index,
            articles: articles
                .into_iter()
                .map(|article| (article.id, article))
                .collect(),
            parts,
        })
    }
}

async fn publication_id(storage: &Storage) -> laravel::Result<Option<i64>> {
    Ok(storage.normalization_publication().await?.map(|p| p.id))
}

async fn refresh_index(search: Inject<SearchIndex>) -> laravel::Result<()> {
    let id = publication_id(&search.storage).await?;
    if search.current.read().unwrap().publication_id != id
        && let Some(snapshot) = IndexSnapshot::build(&search.storage, id, &search.mode).await?
    {
        // Запросы держат собственные Arc. Старый индекс освобождается вне замка.
        let old = std::mem::replace(&mut *search.current.write().unwrap(), Arc::new(snapshot));
        drop(old);
    }
    Ok(())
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
    config: Section<TelegramChannel>,
) -> laravel::Result<View> {
    let query = params.q.as_deref().unwrap_or_default().trim();
    let results = if query.is_empty() {
        Vec::new()
    } else {
        let query = query.to_owned();
        let snapshot = Arc::clone(&search.current.read().unwrap());
        tokio::task::spawn_blocking(move || {
            let hits = snapshot.index.find(&query)?;
            Ok::<_, laravel::Error>(
                hits.into_iter()
                    .map(|hit| ResultRow {
                        id: hit.id,
                        parts: snapshot
                            .parts
                            .get(&hit.id)
                            .into_iter()
                            .flatten()
                            .map(|part| PartLink {
                                url: format!("https://t.me/{}/{}", config.name, part.message_id),
                                label: part.part_no.map_or_else(
                                    || "Открыть в Telegram".into(),
                                    |number| format!("Часть {number}"),
                                ),
                            })
                            .collect(),
                        label: hit.label,
                        date: hit.published_at.format("%Y-%m-%d").to_string(),
                    })
                    .collect(),
            )
        })
        .await??
    };
    Ok(view("briefly::search", SearchPage { query, results }))
}

#[derive(Serialize)]
struct ArticlePage<'a> {
    title: &'a str,
    text: &'a str,
    date: String,
    incomplete: bool,
}

async fn article(Path(id): Path<i64>, search: Inject<SearchIndex>) -> laravel::Result<View> {
    let snapshot = Arc::clone(&search.current.read().unwrap());
    let article = snapshot
        .articles
        .get(&id)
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
            date: article.published_at.format("%Y-%m-%d").to_string(),
            incomplete: article.status == ArticleStatus::Incomplete,
        },
    ))
}
