//! Поиск по снимку готовых статей, без доступа к PostgreSQL или Telegram.

use std::collections::HashSet;

use anyhow::Context;
use chrono::{DateTime, Utc};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, Schema, TantivyDocument, TextFieldIndexing, TextOptions,
    Value,
};
use tantivy::tokenizer::{Language, LowerCaser, SimpleTokenizer, Stemmer, TextAnalyzer};
use tantivy::{Index, ReloadPolicy, Searcher, Term};

/// Статья на входе индексатора. Заголовок уже входит в `search_text`.
pub struct Article<'a> {
    pub id: i64,
    pub title: Option<&'a str>,
    pub search_text: &'a str,
    pub published_at: DateTime<Utc>,
}

pub struct Hit {
    pub id: i64,
    pub label: String,
    pub published_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct ArticleIndex {
    searcher: Searcher,
    text: Field,
    id: Field,
    label: Field,
    published_at: Field,
}

impl ArticleIndex {
    pub fn build<'a>(articles: impl IntoIterator<Item = Article<'a>>) -> anyhow::Result<Self> {
        let mut schema = Schema::builder();
        let text_options = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("article_words")
                .set_index_option(IndexRecordOption::WithFreqs),
        );
        let text = schema.add_text_field("search_text", text_options);
        let id = schema.add_i64_field("id", STORED);
        let label = schema.add_text_field("label", STORED);
        let published_at = schema.add_i64_field("published_at_us", STORED);
        let index = Index::create_in_ram(schema.build());
        // Стандартный tokenizer Tantivy отбрасывает слова длиннее 40 байт,
        // а для кириллицы этот предел легко достигнуть обычным словом.
        index.tokenizers().register(
            "article_words",
            TextAnalyzer::builder(SimpleTokenizer::default())
                .filter(LowerCaser)
                .filter(Stemmer::new(Language::Russian))
                .build(),
        );
        let mut writer = index.writer_with_num_threads(1, 32_000_000)?;
        for article in articles {
            let label_text = article
                .title
                .filter(|title| !title.trim().is_empty())
                .map_or_else(|| preview(article.search_text), str::to_owned);
            let mut doc = TantivyDocument::new();
            doc.add_text(text, article.search_text);
            doc.add_i64(id, article.id);
            doc.add_text(label, label_text);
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
            text,
            id,
            label,
            published_at,
        })
    }

    /// Уникальные токены запроса обязательны; синтаксис QueryParser не используется.
    pub fn find(&self, query: &str) -> anyhow::Result<Vec<Hit>> {
        let mut analyzer = self.searcher.index().tokenizer_for_field(self.text)?;
        let mut stream = analyzer.token_stream(query);
        let mut seen = HashSet::new();
        let mut clauses = Vec::new();
        while stream.advance() {
            let word = &stream.token().text;
            if seen.insert(word.clone()) {
                let term = Term::from_field_text(self.text, word);
                let query: Box<dyn Query> =
                    Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs));
                clauses.push((Occur::Must, query));
            }
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let query = BooleanQuery::new(clauses);
        self.searcher
            .search(&query, &TopDocs::with_limit(20).order_by_score())?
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
