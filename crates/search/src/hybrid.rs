//! Retrieval and inference for one published article snapshot.

mod cache;
mod models;

pub use models::ModelPaths;

use crate::{Article, ArticleIndex, Hit, SearchMode, Synonyms, preview};
use anyhow::{Context, ensure};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::spawn_blocking, time::timeout};

const DIM: usize = 384;
const RETRIEVE: usize = 50;
const LEXICAL_DEPTH: usize = 20;
const RERANK: usize = 30;
const RESULTS: usize = 20;
const WAIT: Duration = Duration::from_millis(100);
const EMBED_TIMEOUT: Duration = Duration::from_millis(400);
const RERANK_TIMEOUT: Duration = Duration::from_millis(1200);

/// Accepts E5 inputs including their query/passage prefixes; outputs unit vectors.
pub trait Embedder: Send {
    /// Includes every model and preprocessing version affecting passage vectors.
    fn revision(&self) -> &str;
    fn embed(&mut self, inputs: &[String]) -> anyhow::Result<Vec<Vec<f32>>>;
}

/// Produces raw logits in input order.
pub trait Reranker: Send {
    fn logits(&mut self, query: &str, texts: &[String]) -> anyhow::Result<Vec<f32>>;
}

pub struct Hybrid {
    cache_path: PathBuf,
    e5: Option<Mutex<Box<dyn Embedder>>>,
    bge: Option<Mutex<Box<dyn Reranker>>>,
    gpu: Arc<Semaphore>,
    waiters: Semaphore,
}

impl Hybrid {
    pub fn new(
        cache_path: PathBuf,
        e5: Option<Box<dyn Embedder>>,
        bge: Option<Box<dyn Reranker>>,
    ) -> Self {
        Self {
            cache_path,
            e5: e5.map(Mutex::new),
            bge: bge.map(Mutex::new),
            gpu: Arc::new(Semaphore::new(1)),
            waiters: Semaphore::new(4),
        }
    }

    pub fn load(cache_path: PathBuf, paths: ModelPaths) -> Self {
        let (e5, bge) = models::load(paths);
        Self::new(cache_path, e5, bge)
    }

    /// Updates cached vectors off the request path and pairs them with this lexical index.
    pub async fn snapshot(
        self: &Arc<Self>,
        synonyms: Arc<Synonyms>,
        articles: Vec<(Hit, String)>,
    ) -> anyhow::Result<HybridIndex> {
        let settings = Arc::clone(self);
        let (lexical, docs) = spawn_blocking(move || {
            let lexical = ArticleIndex::build_with_mode(
                articles.iter().map(|(hit, text)| Article {
                    id: hit.id,
                    title: None,
                    search_text: text,
                    published_at: hit.published_at,
                }),
                SearchMode::RuWordNet(synonyms),
            )?;
            Ok::<_, anyhow::Error>((lexical, articles))
        })
        .await??;
        let docs = Arc::new(docs);
        let dense = if settings.e5.is_some() {
            let input = Arc::clone(&docs);
            let model = Arc::clone(&settings);
            let executor = tokio::runtime::Handle::current();
            match spawn_blocking(move || cache::vectors(&model, &input, &executor)).await? {
                Ok(vectors) => Some(vectors),
                Err(error) => {
                    tracing::warn!(stage = "snapshot", fallback = "ruwordnet", %error, "гибридный поиск недоступен");
                    None
                }
            }
        } else {
            None
        };
        let by_id = docs
            .iter()
            .enumerate()
            .map(|(i, (hit, _))| (hit.id, i))
            .collect();
        Ok(HybridIndex {
            settings,
            data: Arc::new(Snapshot {
                lexical,
                docs,
                by_id,
                dense,
            }),
        })
    }
}

struct Snapshot {
    lexical: ArticleIndex,
    docs: Arc<Vec<(Hit, String)>>,
    by_id: HashMap<i64, usize>,
    dense: Option<Vec<Vec<f32>>>,
}

pub struct HybridIndex {
    settings: Arc<Hybrid>,
    data: Arc<Snapshot>,
}

impl HybridIndex {
    /// Retry a failed background build even if the publication has not changed.
    pub fn needs_vectors(&self) -> bool {
        self.settings.e5.is_some() && self.data.dense.is_none()
    }

    /// Returns results from one immutable snapshot. With `rerank=false`, returns RRF for evaluation.
    pub async fn find(&self, query: &str, rerank: bool) -> anyhow::Result<Vec<Hit>> {
        let started = Instant::now();
        let query = Arc::<str>::from(query);
        let lexical = {
            let data = Arc::clone(&self.data);
            let query = Arc::clone(&query);
            async move { spawn_blocking(move || data.lexical.find_with_limit(&query, RETRIEVE)).await? }
        };
        let dense = async {
            ensure!(self.data.dense.is_some(), "нет векторов снимка");
            let query = Arc::clone(&query);
            let vector = self
                .infer("e5", EMBED_TIMEOUT, move |settings| {
                    let mut vectors = settings
                        .e5
                        .as_ref()
                        .context("нет модели E5")?
                        .lock()
                        .unwrap()
                        .embed(&[format!("query: {query}")])?;
                    ensure!(
                        vectors.len() == 1 && valid(&vectors[0]),
                        "некорректный вектор запроса"
                    );
                    Ok(vectors.pop().unwrap())
                })
                .await?;
            let data = Arc::clone(&self.data);
            Ok::<_, anyhow::Error>(
                spawn_blocking(move || {
                    let mut ranked: Vec<_> = data
                        .docs
                        .iter()
                        .zip(data.dense.as_ref().unwrap())
                        .map(|((hit, _), v)| {
                            (
                                hit.id,
                                v.iter().zip(&vector).map(|(a, b)| a * b).sum::<f32>(),
                            )
                        })
                        .collect();
                    let compare =
                        |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
                    if ranked.len() > RETRIEVE {
                        ranked.select_nth_unstable_by(RETRIEVE, compare);
                        ranked.truncate(RETRIEVE);
                    }
                    ranked.sort_unstable_by(compare);
                    ranked.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
                })
                .await?,
            )
        };
        let (lexical, dense) = tokio::join!(lexical, dense);
        let lexical: Vec<_> = lexical?.into_iter().map(|hit| hit.id).collect();
        tracing::debug!(
            stage = "candidates",
            elapsed_ms = started.elapsed().as_millis(),
            "этап гибридного поиска"
        );
        let dense = match dense {
            Ok(dense) => dense,
            Err(error) => {
                tracing::warn!(stage = "e5", fallback = "ruwordnet", %error, "запасная выдача поиска");
                return Ok(self.hits(lexical));
            }
        };
        let mut ids = fuse(&query, &lexical, dense);
        if rerank && !ids.is_empty() {
            let result = if self.settings.bge.is_some() {
                let texts: Vec<_> = ids
                    .iter()
                    .map(|id| self.data.docs[self.data.by_id[id]].1.clone())
                    .collect();
                self.infer("bge", RERANK_TIMEOUT, move |settings| {
                    let scores = settings
                        .bge
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .logits(&query, &texts)?;
                    ensure!(
                        scores.len() == texts.len() && scores.iter().all(|s| s.is_finite()),
                        "некорректные логиты BGE"
                    );
                    Ok(scores)
                })
                .await
            } else {
                Err(anyhow::anyhow!("нет модели BGE"))
            };
            match result {
                Ok(scores) => {
                    let mut order: Vec<_> = (0..ids.len()).collect();
                    // Stable sort, including equality of -0.0 and 0.0.
                    order.sort_by(|&a, &b| scores[b].partial_cmp(&scores[a]).unwrap());
                    ids = order.into_iter().map(|i| ids[i]).collect();
                }
                Err(error) => {
                    tracing::warn!(stage = "bge", fallback = "rrf", %error, "запасная выдача поиска")
                }
            }
        }
        Ok(self.hits(ids))
    }

    fn hits(&self, ids: Vec<i64>) -> Vec<Hit> {
        ids.into_iter()
            .take(RESULTS)
            .map(|id| self.data.docs[self.data.by_id[&id]].0.clone())
            .collect()
    }

    async fn infer<T: Send + 'static>(
        &self,
        stage: &'static str,
        budget: Duration,
        run: impl FnOnce(&Hybrid) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let start = Instant::now();
        let waiter = self
            .settings
            .waiters
            .try_acquire()
            .context("очередь GPU заполнена")?;
        let permit = timeout(WAIT, self.settings.gpu.clone().acquire_owned()).await;
        drop(waiter);
        tracing::debug!(stage, wait_ms = start.elapsed().as_millis(), "ожидание GPU");
        let permit = permit.context("истекло ожидание GPU")??;
        let settings = Arc::clone(&self.settings);
        let task = spawn_blocking(move || {
            // Keep the slot until native inference actually finishes, even after HTTP timeout.
            let _permit = permit;
            let started = Instant::now();
            let result = run(&settings);
            tracing::debug!(
                stage,
                inference_ms = started.elapsed().as_millis(),
                "инференс завершился"
            );
            result
        });
        timeout(budget, task)
            .await
            .context("истекло время инференса")??
    }
}

pub fn document(article: Article<'_>) -> (Hit, String) {
    let label = article
        .title
        .filter(|title| !title.trim().is_empty())
        .map_or_else(|| preview(article.search_text), str::to_owned);
    (
        Hit {
            id: article.id,
            label,
            published_at: article.published_at,
        },
        article.search_text.to_owned(),
    )
}

fn valid(vector: &[f32]) -> bool {
    vector.len() == DIM && (vector.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-4
}

fn fuse(query: &str, lexical: &[i64], dense: Vec<i64>) -> Vec<i64> {
    if lexical.is_empty() {
        return dense.into_iter().take(RERANK).collect();
    }
    // Frozen dev profile: (k=5, scale=1, alpha=2, beta=-1, minimum=0, depth=20).
    let query_words = query
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .count()
        .max(1);
    let top: HashSet<_> = dense.iter().take(20).collect();
    let agreement = lexical
        .iter()
        .take(10)
        .filter(|id| top.contains(id))
        .count() as f64
        / lexical.len().min(10) as f64;
    let weight = ((3.0 / query_words as f64).powi(2) / (0.25 + 0.75 * agreement)).min(2.0);
    let mut points: HashMap<_, _> = dense
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, 1.0 / (6 + i) as f64))
        .collect();
    for (i, &id) in lexical.iter().take(LEXICAL_DEPTH).enumerate() {
        *points.entry(id).or_default() += weight / (6 + i) as f64;
    }
    let mut ranks: Vec<_> = points.into_iter().collect();
    ranks.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranks.into_iter().take(RERANK).map(|(id, _)| id).collect()
}
