//! Поиск по снимку готовых статей, без доступа к PostgreSQL или Telegram.

pub mod hybrid;
mod synonyms;
mod typos;
pub use synonyms::Synonyms;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::Context;
use chrono::{DateTime, Utc};
use tantivy::collector::TopDocs;
use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, RegexPhraseQuery,
    TermQuery, wildcard_query_to_regex_str,
};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, Schema, TantivyDocument, TextFieldIndexing, TextOptions,
    Value,
};
use tantivy::tokenizer::{
    Language, LowerCaser, SimpleTokenizer, Stemmer, TextAnalyzer, TokenStream, Tokenizer,
};
use tantivy::{Index, ReloadPolicy, Searcher, Term};

/// Статья на входе индексатора. Заголовок уже входит в `search_text`.
pub struct Article<'a> {
    pub id: i64,
    pub title: Option<&'a str>,
    pub search_text: &'a str,
    pub published_at: DateTime<Utc>,
}

impl Article<'_> {
    fn label(&self) -> String {
        self.title
            .filter(|title| !title.trim().is_empty())
            .map_or_else(|| preview(self.search_text), str::to_owned)
    }
}

#[derive(Clone)]
pub struct Hit {
    pub id: i64,
    pub label: String,
    pub published_at: DateTime<Utc>,
}

#[derive(Clone)]
pub enum SearchMode {
    Legacy,
    RuWordNet(Arc<Synonyms>),
}

enum SearchPass {
    Standard,
    WithTypoCorrections,
}

#[derive(Clone)]
pub struct ArticleIndex {
    searcher: Searcher,
    vocabulary: Arc<typos::Vocabulary>,
    mode: SearchMode,
    text: Field,
    id: Field,
    label: Field,
    published_at: Field,
}

impl ArticleIndex {
    pub fn build<'a>(articles: impl IntoIterator<Item = Article<'a>>) -> anyhow::Result<Self> {
        Self::build_with_mode(articles, SearchMode::Legacy)
    }

    pub fn build_with_mode<'a>(
        articles: impl IntoIterator<Item = Article<'a>>,
        mode: SearchMode,
    ) -> anyhow::Result<Self> {
        let mut schema = Schema::builder();
        let text_options = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("article_words")
                .set_index_option(match &mode {
                    SearchMode::Legacy => IndexRecordOption::WithFreqs,
                    SearchMode::RuWordNet(_) => IndexRecordOption::WithFreqsAndPositions,
                }),
        );
        let text = schema.add_text_field("search_text", text_options);
        let id = schema.add_i64_field("id", STORED);
        let label = schema.add_text_field("label", STORED);
        let published_at = schema.add_i64_field("published_at_us", STORED);
        let index = Index::create_in_ram(schema.build());
        // Стандартный tokenizer Tantivy отбрасывает слова длиннее 40 байт,
        // а для кириллицы этот предел легко достигнуть обычным словом.
        index.tokenizers().register("article_words", snowball());
        let mut writer = index.writer_with_num_threads(1, 32_000_000)?;
        let mut vocabulary = typos::Builder::default();
        for article in articles {
            vocabulary.add(article.search_text);
            let mut doc = TantivyDocument::new();
            doc.add_text(text, article.search_text);
            doc.add_i64(id, article.id);
            doc.add_text(label, article.label());
            doc.add_i64(published_at, article.published_at.timestamp_micros());
            writer.add_document(doc)?;
        }
        writer.commit()?;
        // Снимок неизменяем: файловый watcher и повторные reload не нужны.
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let reader: tantivy::IndexReader = reader;
        Ok(Self {
            searcher: reader.searcher(),
            vocabulary: Arc::new(vocabulary.finish()),
            mode,
            text,
            id,
            label,
            published_at,
        })
    }

    pub fn find(&self, query: &str) -> anyhow::Result<Vec<Hit>> {
        self.find_with_limit(query, 20)
    }

    pub fn find_with_limit(&self, query: &str, limit: usize) -> anyhow::Result<Vec<Hit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let hits = self.search(query, limit, SearchPass::Standard)?;
        if hits.is_empty() {
            self.search(query, limit, SearchPass::WithTypoCorrections)
        } else {
            Ok(hits)
        }
    }

    fn search(&self, query: &str, limit: usize, pass: SearchPass) -> anyhow::Result<Vec<Hit>> {
        let mut analyzer = self.searcher.index().tokenizer_for_field(self.text)?;
        let synonyms = match &self.mode {
            SearchMode::Legacy => None,
            SearchMode::RuWordNet(synonyms) => Some(synonyms),
        };
        let (prefix, content) = synonyms
            .and_then(|_| split_question_prefix(query))
            .unwrap_or(("", query));
        let terms = analyze(&mut analyzer, content);
        let corrections = if matches!(pass, SearchPass::WithTypoCorrections) {
            let corrections = self.corrections(content, &mut analyzer)?;
            if corrections.is_empty() {
                return Ok(Vec::new());
            }
            corrections
        } else {
            HashMap::new()
        };
        let groups = match synonyms {
            None => terms
                .iter()
                .map(|term| QueryGroup {
                    original: std::slice::from_ref(term),
                    alternatives: &[],
                })
                .collect(),
            Some(synonyms) => synonyms.groups(&terms),
        };
        let mut originals = HashSet::new();
        let mut clauses = Vec::new();
        for QueryGroup {
            original,
            alternatives,
        } in groups
        {
            if !originals.insert(original) {
                continue;
            }
            let query = self.term_or_phrase_query(original);
            let corrected = self.corrected_queries(original, &corrections);
            let query: Box<dyn Query> = if alternatives.is_empty() && corrected.is_empty() {
                query
            } else {
                let variants = std::iter::once(query)
                    .chain(alternatives.iter().map(|words| {
                        Box::new(BoostQuery::new(self.term_or_phrase_query(words), 0.5))
                            as Box<dyn Query>
                    }))
                    .chain(corrected)
                    .collect();
                Box::new(DisjunctionMaxQuery::new(variants))
            };
            clauses.push((Occur::Must, query));
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let covered = if synonyms.is_some() && clauses.len() > 2 {
            let minimum = (clauses.len() * 3).div_ceil(5);
            for (occur, _) in &mut clauses {
                *occur = Occur::Should;
            }
            BooleanQuery::with_minimum_required_clauses(clauses, minimum)
        } else {
            BooleanQuery::new(clauses)
        };
        let mut optional = vec![(Occur::Must, Box::new(covered) as Box<dyn Query>)];
        let prefix = analyze(&mut analyzer, prefix);
        for word in &prefix {
            let tokens = std::slice::from_ref(word);
            if originals.insert(tokens) {
                optional.push((Occur::Should, self.term_or_phrase_query(tokens)));
            }
        }
        let query = BooleanQuery::new(optional);
        self.searcher
            .search(&query, &TopDocs::with_limit(limit).order_by_score())?
            .into_iter()
            .map(|(_, address)| {
                let doc: TantivyDocument = self.searcher.doc(address)?;
                Ok(Hit {
                    id: doc
                        .get_first(self.id)
                        .and_then(|v| v.as_i64())
                        .context("нет ID статьи в индексе")?,
                    label: doc
                        .get_first(self.label)
                        .and_then(|v| v.as_str())
                        .context("нет подписи статьи в индексе")?
                        .to_owned(),
                    published_at: doc
                        .get_first(self.published_at)
                        .and_then(|v| v.as_i64())
                        .and_then(DateTime::from_timestamp_micros)
                        .context("нет даты статьи в индексе")?,
                })
            })
            .collect()
    }

    fn corrected_queries(
        &self,
        original: &[String],
        corrections: &HashMap<String, Terms>,
    ) -> Vec<Box<dyn Query>> {
        if !original.iter().any(|term| corrections.contains_key(term)) {
            return Vec::new();
        }
        if let [word] = original {
            return corrections[word]
                .iter()
                .map(|term| self.term_or_phrase_query(std::slice::from_ref(term)))
                .collect();
        }
        // В многословной группе сохраняем позиции, не перебирая все сочетания форм.
        let positions = original
            .iter()
            .map(|term| match corrections.get(term) {
                Some(variants) => variants
                    .iter()
                    .map(|word| wildcard_query_to_regex_str(word))
                    .collect::<Vec<_>>()
                    .join("|"),
                None => wildcard_query_to_regex_str(term),
            })
            .collect();
        vec![Box::new(RegexPhraseQuery::new(self.text, positions))]
    }

    fn corrections(
        &self,
        content: &str,
        analyzer: &mut TextAnalyzer,
    ) -> anyhow::Result<HashMap<String, Terms>> {
        let mut corrections = HashMap::<String, Terms>::new();
        let mut checked = HashSet::new();
        let mut tokenizer = SimpleTokenizer::default();
        let mut stream = tokenizer.token_stream(content);
        while let Some(token) = stream.next() {
            if !checked.insert(token.text.to_lowercase()) {
                continue;
            }
            let terms = analyze(analyzer, &token.text);
            let [term] = terms.as_slice() else { continue };
            if self
                .searcher
                .doc_freq(&Term::from_field_text(self.text, term))?
                != 0
            {
                continue;
            }
            for candidate in self.vocabulary.candidates(&token.text) {
                for corrected in analyze(analyzer, candidate) {
                    let variants = corrections.entry(term.clone()).or_default();
                    if !variants.contains(&corrected) {
                        variants.push(corrected);
                    }
                }
            }
        }
        Ok(corrections)
    }

    fn term_or_phrase_query(&self, words: &[String]) -> Box<dyn Query> {
        let term = |word: &String| Term::from_field_text(self.text, word);
        if let [word] = words {
            Box::new(TermQuery::new(term(word), IndexRecordOption::WithFreqs))
        } else {
            Box::new(PhraseQuery::new(words.iter().map(term).collect()))
        }
    }
}

type Terms = Vec<String>;

struct QueryGroup<'a> {
    original: &'a [String],
    alternatives: &'a [Terms],
}

fn snowball() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .filter(Stemmer::new(Language::Russian))
        .build()
}

fn analyze(analyzer: &mut TextAnalyzer, text: &str) -> Terms {
    let mut stream = analyzer.token_stream(text);
    let mut terms = Vec::new();
    while let Some(token) = stream.next() {
        terms.push(token.text.clone());
    }
    terms
}

fn split_question_prefix(query: &str) -> Option<(&str, &str)> {
    const PREFIXES: &[&[&str]] = &[&["что", "известно", "о"], &["расскажи", "про"], &["почему"]];
    let mut tokenizer = SimpleTokenizer::default();
    let mut stream = tokenizer.token_stream(query);
    let mut tokens = Vec::new();
    for _ in 0..3 {
        if let Some(token) = stream.next() {
            tokens.push((token.text.to_lowercase(), token.offset_to));
        }
    }
    let prefix = PREFIXES.iter().find(|p| {
        p.len() <= tokens.len()
            && p.iter()
                .zip(&tokens)
                .all(|(word, (token, _))| *word == token)
    })?;
    Some(query.split_at(tokens[prefix.len() - 1].1))
}

fn preview(text: &str) -> String {
    let mut chars = text.trim().chars();
    let mut preview: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_russian_word_forms_and_requires_all_terms() -> anyhow::Result<()> {
        let published_at = DateTime::from_timestamp(0, 0).unwrap();
        let index = ArticleIndex::build(
            [(1, "Ремонт Крымского моста"), (2, "Ремонт другого моста")].map(
                |(id, search_text)| Article {
                    id,
                    title: None,
                    search_text,
                    published_at,
                },
            ),
        )?;

        let ids: Vec<_> = index
            .find("КРЫМСКИЙ мост")?
            .into_iter()
            .map(|hit| hit.id)
            .collect();
        assert_eq!(ids, [1]);
        let ids: Vec<_> = index
            .find("Крымским мостом")?
            .into_iter()
            .map(|hit| hit.id)
            .collect();
        assert_eq!(ids, [1]);
        Ok(())
    }
}
