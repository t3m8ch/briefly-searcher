//! Поиск и чтение статей в Laravel-вебе.

use std::{collections::HashMap, path::PathBuf};

use anyhow::Context;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::TelegramChannel;

use briefly_searcher_normalizer::ArticleStatus;
use briefly_searcher_search::hybrid::{self, Embedder, Hybrid, HybridIndex, ModelPaths, Reranker};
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
    #[env("SEARCH_E5_DIR")]
    e5: Option<String>,
    #[env("SEARCH_BGE_DIR")]
    bge: Option<String>,
    #[env("SEARCH_ORT_LIB")]
    runtime: Option<String>,
    #[env("SEARCH_EMBEDDING_CACHE")]
    cache: Option<String>,
}

enum WebMode {
    Lexical(SearchMode),
    Hybrid(Arc<Synonyms>, Arc<Hybrid>),
}

#[derive(Clone, Default)]
struct InferenceOverride(Option<Arc<Mutex<Option<Models>>>>);

type Models = (Box<dyn Embedder>, Box<dyn Reranker>);

impl SearchSettings {
    async fn load(self, models: InferenceOverride) -> anyhow::Result<WebMode> {
        match self.mode.as_str() {
            "legacy" => Ok(WebMode::Lexical(SearchMode::Legacy)),
            "ruwordnet" | "hybrid" => {
                let path =
                    PathBuf::from(self.ruwordnet_db.filter(|p| !p.is_empty()).with_context(
                        || format!("SEARCH_MODE={} требует RUWORDNET_DB", self.mode),
                    )?);
                let started = Instant::now();
                let synonyms =
                    tokio::task::spawn_blocking(move || Synonyms::load_sqlite(&path)).await??;
                tracing::info!(
                    mode = "ruwordnet",
                    elapsed_ms = started.elapsed().as_millis(),
                    "словарь поиска готов"
                );
                let synonyms = Arc::new(synonyms);
                if self.mode == "ruwordnet" {
                    return Ok(WebMode::Lexical(SearchMode::RuWordNet(synonyms)));
                }
                let cache = PathBuf::from(
                    self.cache
                        .filter(|p| !p.is_empty())
                        .context("SEARCH_MODE=hybrid требует SEARCH_EMBEDDING_CACHE")?,
                );
                let hybrid = tokio::task::spawn_blocking(move || {
                    if let Some(models) = models.0 {
                        let (e5, bge) = models
                            .lock()
                            .unwrap()
                            .take()
                            .context("инференс уже инициализирован")?;
                        return Ok::<_, anyhow::Error>(Hybrid::new(cache, Some(e5), Some(bge)));
                    }
                    Ok(Hybrid::load(
                        cache,
                        ModelPaths {
                            e5: self.e5.map(Into::into),
                            bge: self.bge.map(Into::into),
                            runtime: self.runtime.map(Into::into),
                        },
                    ))
                })
                .await??;
                Ok(WebMode::Hybrid(synonyms, Arc::new(hybrid)))
            }
            other => anyhow::bail!("неизвестный SEARCH_MODE: {other}"),
        }
    }
}

/// Регистрирует маршруты и индекс; индекс прогревается только для веб-процесса.
pub struct SearchWeb {
    serving: bool,
    inference: InferenceOverride,
}

impl SearchWeb {
    pub fn new(serving: bool) -> Self {
        Self {
            serving,
            inference: InferenceOverride::default(),
        }
    }

    /// Supplies local inference adapters instead of loading ONNX models at boot.
    pub fn with_hybrid_models(
        mut self,
        e5: impl Embedder + 'static,
        bge: impl Reranker + 'static,
    ) -> Self {
        self.inference = InferenceOverride(Some(Arc::new(Mutex::new(Some((
            Box::new(e5),
            Box::new(bge),
        ))))));
        self
    }
}

impl ServiceProvider for SearchWeb {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(TelegramChannel::from_env(env));
        config.set(SearchSettings::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        crate::register_views(app);
        let inference = self.inference.clone();
        app.singleton(move |app| {
            SearchIndex::warm(
                app.config().section::<SearchSettings>().clone(),
                inference.clone(),
            )
        });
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
    mode: WebMode,
    refresh: tokio::sync::Mutex<()>,
    current: RwLock<Arc<IndexSnapshot>>,
}

struct IndexSnapshot {
    publication_id: Option<i64>,
    index: PublishedIndex,
    articles: HashMap<i64, ReadableArticle>,
    parts: HashMap<i64, Vec<ArticlePart>>,
}

enum PublishedIndex {
    Lexical(ArticleIndex),
    Hybrid(HybridIndex),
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
    async fn warm(settings: SearchSettings, inference: InferenceOverride) -> laravel::Result<Self> {
        let mode = settings.load(inference).await?;
        let pool = default_connection_for::<Postgres>()?.native_pool().await?;
        let storage = Storage::from_pool(pool);
        loop {
            let id = publication_id(&storage).await?;
            if let Some(snapshot) = IndexSnapshot::build(&storage, id, &mode).await? {
                return Ok(Self {
                    storage,
                    mode,
                    refresh: tokio::sync::Mutex::new(()),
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
        mode: &WebMode,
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
        let snapshot = Self::from_publication(id, articles, parts, mode).await?;
        // Embedding a new publication can take several ticks. Never publish a superseded build.
        Ok((publication_id(storage).await? == id).then_some(snapshot))
    }

    async fn from_publication(
        publication_id: Option<i64>,
        articles: Vec<ReadableArticle>,
        parts: HashMap<i64, Vec<ArticlePart>>,
        mode: &WebMode,
    ) -> laravel::Result<Self> {
        let started = Instant::now();
        let (mode_name, index, articles) = match mode {
            WebMode::Lexical(mode) => {
                let mode = mode.clone();
                let mode_name = match mode {
                    SearchMode::Legacy => "legacy",
                    SearchMode::RuWordNet(_) => "ruwordnet",
                };
                let (index, articles) = tokio::task::spawn_blocking(move || {
                    Ok::<_, anyhow::Error>((
                        ArticleIndex::build_with_mode(
                            articles.iter().map(ReadableArticle::as_index_article),
                            mode,
                        )?,
                        articles,
                    ))
                })
                .await??;
                (mode_name, PublishedIndex::Lexical(index), articles)
            }
            WebMode::Hybrid(synonyms, hybrid) => {
                let docs = articles
                    .iter()
                    .map(|doc| hybrid::document(doc.as_index_article()))
                    .collect();
                let index = hybrid.snapshot(Arc::clone(synonyms), docs).await?;
                ("hybrid", PublishedIndex::Hybrid(index), articles)
            }
        };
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

impl ReadableArticle {
    fn as_index_article(&self) -> IndexArticle<'_> {
        IndexArticle {
            id: self.id,
            title: self.title.as_deref(),
            search_text: &self.search_text,
            published_at: self.published_at,
        }
    }
}

async fn publication_id(storage: &Storage) -> laravel::Result<Option<i64>> {
    Ok(storage.normalization_publication().await?.map(|p| p.id))
}

async fn refresh_index(search: Inject<SearchIndex>) -> laravel::Result<()> {
    let Ok(_refresh) = search.refresh.try_lock() else {
        return Ok(());
    };
    let id = publication_id(&search.storage).await?;
    let needs_refresh = {
        let current = search.current.read().unwrap();
        current.publication_id != id
            || matches!(&current.index, PublishedIndex::Hybrid(index) if index.needs_vectors())
    };
    if needs_refresh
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
        let hits = match &snapshot.index {
            PublishedIndex::Hybrid(index) => index.find(&query, true).await?,
            PublishedIndex::Lexical(index) => {
                let index = index.clone();
                tokio::task::spawn_blocking(move || index.find(&query)).await??
            }
        };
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
            .collect()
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
