//! Поиск по снимку готовых статей, без доступа к PostgreSQL или Telegram.

mod morphology;

use std::collections::HashSet;

use anyhow::Context;
use chrono::{DateTime, Utc};
use tantivy::collector::TopDocs;
use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, Schema, TantivyDocument, TextFieldIndexing, TextOptions,
    Value,
};
use tantivy::tokenizer::{
    Language, LowerCaser, PreTokenizedString, SimpleTokenizer, Stemmer, TextAnalyzer, TokenStream,
    Tokenizer,
};
use tantivy::{
    DocAddress, DocId, DocSet, Index, ReloadPolicy, Score, Searcher, SegmentReader, TERMINATED,
    Term,
};

use morphology::RussianLemmatizer;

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

/// Нормализация термов для сравнительных прогонов поиска.
#[derive(Clone, Copy, Debug)]
pub enum Normalization {
    None,
    Snowball,
    RussianLemma,
}

/// Сколько уникальных термов должно совпасть для попадания в выдачу.
#[derive(Clone, Copy, Debug)]
pub enum TermMatch {
    All,
    /// Все термы для запросов из 1–2 термов, иначе не меньше 60%.
    AtLeast60Percent,
    /// Для 3+ термов сумма IDF совпадений должна покрывать 60% веса запроса.
    AtLeast60PercentIdf,
    /// 60% по содержательным термам; начальный вопросительный оборот влияет только на BM25.
    AtLeast60PercentContent,
    /// То же покрытие плюс бонус за точные соседние пары.
    AtLeast60PercentContentWithPhrases,
    /// То же покрытие плюс мягкий бонус за имена и даты.
    AtLeast60PercentContentWithAnchors,
}

impl ArticleIndex {
    pub fn build<'a>(articles: impl IntoIterator<Item = Article<'a>>) -> anyhow::Result<Self> {
        Self::build_with_normalization(articles, Normalization::Snowball)
    }

    pub fn build_with_normalization<'a>(
        articles: impl IntoIterator<Item = Article<'a>>,
        normalization: Normalization,
    ) -> anyhow::Result<Self> {
        Self::build_index(
            articles.into_iter().map(|article| (article, None)),
            normalization,
            IndexRecordOption::WithFreqs,
        )
    }

    /// Builds a positional index for the phrase experiment.
    pub fn build_with_positions<'a>(
        articles: impl IntoIterator<Item = Article<'a>>,
        normalization: Normalization,
    ) -> anyhow::Result<Self> {
        Self::build_index(
            articles.into_iter().map(|article| (article, None)),
            normalization,
            IndexRecordOption::WithFreqsAndPositions,
        )
    }

    /// Builds an index from already analyzed terms. Query with `find_terms`.
    pub fn build_preanalyzed<'a>(
        articles: impl IntoIterator<Item = (Article<'a>, PreTokenizedString)>,
    ) -> anyhow::Result<Self> {
        Self::build_index(
            articles
                .into_iter()
                .map(|(article, terms)| (article, Some(terms))),
            Normalization::None,
            IndexRecordOption::WithFreqs,
        )
    }

    fn build_index<'a>(
        articles: impl IntoIterator<Item = (Article<'a>, Option<PreTokenizedString>)>,
        normalization: Normalization,
        record_option: IndexRecordOption,
    ) -> anyhow::Result<Self> {
        let mut schema = Schema::builder();
        let text_options = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("article_words")
                .set_index_option(record_option),
        );
        let text = schema.add_text_field("search_text", text_options);
        let id = schema.add_i64_field("id", STORED);
        let label = schema.add_text_field("label", STORED);
        let published_at = schema.add_i64_field("published_at_us", STORED);
        let index = Index::create_in_ram(schema.build());
        // Стандартный tokenizer Tantivy отбрасывает слова длиннее 40 байт,
        // а для кириллицы этот предел легко достигнуть обычным словом.
        let analyzer = TextAnalyzer::builder(SimpleTokenizer::default()).filter(LowerCaser);
        let analyzer = match normalization {
            Normalization::None => analyzer.build(),
            Normalization::Snowball => analyzer.filter(Stemmer::new(Language::Russian)).build(),
            Normalization::RussianLemma => analyzer.filter(RussianLemmatizer::default()).build(),
        };
        index.tokenizers().register("article_words", analyzer);
        let mut writer = index.writer_with_num_threads(1, 32_000_000)?;
        for (article, terms) in articles {
            let label_text = article
                .title
                .filter(|title| !title.trim().is_empty())
                .map_or_else(|| preview(article.search_text), str::to_owned);
            let mut doc = TantivyDocument::new();
            if let Some(terms) = terms {
                doc.add_pre_tokenized_text(text, terms);
            } else {
                doc.add_text(text, article.search_text);
            }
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
        self.find_with_match(query, TermMatch::All)
    }

    pub fn find_with_match(&self, query: &str, term_match: TermMatch) -> anyhow::Result<Vec<Hit>> {
        self.find_with_match_limit(query, term_match, 20)
    }

    /// Same retrieval and ranking rules, with an explicit result limit.
    pub fn find_with_match_limit(
        &self,
        query: &str,
        term_match: TermMatch,
        limit: usize,
    ) -> anyhow::Result<Vec<Hit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut analyzer = self.searcher.index().tokenizer_for_field(self.text)?;
        let phrase_bonus = matches!(term_match, TermMatch::AtLeast60PercentContentWithPhrases);
        let (prefix, content, coverage) = match term_match {
            TermMatch::AtLeast60PercentContent
            | TermMatch::AtLeast60PercentContentWithPhrases
            | TermMatch::AtLeast60PercentContentWithAnchors => {
                let (prefix, content) = split_question_prefix(query).unwrap_or(("", query));
                (prefix, content, TermMatch::AtLeast60Percent)
            }
            _ => ("", query, term_match),
        };
        let mut tokenize = |text: &str| {
            let mut stream = analyzer.token_stream(text);
            let mut words = Vec::new();
            while stream.advance() {
                words.push(stream.token().text.clone());
            }
            words
        };
        let words = tokenize(content);
        let optional = tokenize(prefix);
        let mut pairs = HashSet::new();
        let mut phrases: Vec<Box<dyn Query>> = if phrase_bonus {
            words
                .windows(2)
                .filter(|pair| pairs.insert((&pair[0], &pair[1])))
                .map(|pair| {
                    let phrase = PhraseQuery::new(
                        pair.iter()
                            .map(|word| Term::from_field_text(self.text, word))
                            .collect(),
                    );
                    Box::new(BoostQuery::new(Box::new(phrase), 0.25)) as Box<dyn Query>
                })
                .collect()
        } else {
            Vec::new()
        };
        if matches!(term_match, TermMatch::AtLeast60PercentContentWithAnchors) {
            let mut seen = HashSet::new();
            for anchor in query_anchors(content) {
                let tokens = tokenize(anchor);
                if tokens.is_empty() || !seen.insert(tokens.clone()) {
                    continue;
                }
                let mut terms = tokens
                    .iter()
                    .map(|word| Term::from_field_text(self.text, word));
                let first = terms.next().expect("nonempty anchor");
                let query: Box<dyn Query> = if tokens.len() == 1 {
                    Box::new(TermQuery::new(first, IndexRecordOption::WithFreqs))
                } else {
                    Box::new(PhraseQuery::new(
                        std::iter::once(first).chain(terms).collect(),
                    ))
                };
                phrases.push(Box::new(BoostQuery::new(query, 0.5)));
            }
        }
        self.find_terms_with_optional(
            words.iter().map(String::as_str),
            coverage,
            optional.iter().map(String::as_str),
            phrases,
            limit,
        )
    }

    /// Evaluates grouped Snowball alternatives on a positional index.
    /// Each group starts with the original analyzed term or phrase.
    pub fn find_with_synonym_groups(
        &self,
        raw_query: &str,
        groups: &[Vec<Vec<String>>],
        limit: usize,
    ) -> anyhow::Result<Vec<i64>> {
        if limit == 0 || groups.is_empty() {
            return Ok(Vec::new());
        }
        let mut clauses = Vec::new();
        let mut originals = HashSet::new();
        let term = |word: &str| Term::from_field_text(self.text, word);
        let term_query = |word: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(term(word), IndexRecordOption::WithFreqs))
        };
        for group in groups {
            let original = group.first().context("missing original alternative")?;
            if !originals.insert(original) {
                continue;
            }
            let mut seen = HashSet::new();
            let mut alternatives = Vec::new();
            for (i, tokens) in group.iter().enumerate() {
                anyhow::ensure!(!tokens.is_empty(), "empty synonym alternative");
                if !seen.insert(tokens) {
                    continue;
                }
                let q = if tokens.len() == 1 {
                    term_query(&tokens[0])
                } else {
                    Box::new(PhraseQuery::new(
                        tokens.iter().map(|word| term(word)).collect(),
                    ))
                };
                alternatives.push(if i == 0 {
                    q
                } else {
                    Box::new(BoostQuery::new(q, 0.5))
                });
            }
            let q: Box<dyn Query> = if alternatives.len() == 1 {
                alternatives.pop().expect("one alternative")
            } else {
                Box::new(DisjunctionMaxQuery::new(alternatives))
            };
            clauses.push((Occur::Must, q));
        }
        let covered = if clauses.len() > 2 {
            let minimum = (clauses.len() * 3).div_ceil(5);
            for (occur, _) in &mut clauses {
                *occur = Occur::Should;
            }
            BooleanQuery::with_minimum_required_clauses(clauses, minimum)
        } else {
            BooleanQuery::new(clauses)
        };
        let mut clauses = vec![(Occur::Must, Box::new(covered) as Box<dyn Query>)];
        if let Some((prefix, _)) = split_question_prefix(raw_query) {
            let mut analyzer = self.searcher.index().tokenizer_for_field(self.text)?;
            let mut stream = analyzer.token_stream(prefix);
            let mut seen = HashSet::new();
            while let Some(t) = stream.next() {
                if seen.insert(t.text.clone())
                    && !originals.iter().any(|v| v.as_slice() == [t.text.as_str()])
                {
                    clauses.push((Occur::Should, term_query(&t.text)));
                }
            }
        }
        self.searcher
            .search(
                &BooleanQuery::new(clauses),
                &TopDocs::with_limit(limit).order_by_score(),
            )?
            .into_iter()
            .map(|(_, address)| {
                let doc: TantivyDocument = self.searcher.doc(address)?;
                doc.get_first(self.id)
                    .and_then(|v| v.as_i64())
                    .context("нет ID статьи в индексе")
            })
            .collect()
    }

    /// Searches for all unique preanalyzed terms without retokenizing them.
    pub fn find_terms<'a>(
        &self,
        words: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Result<Vec<Hit>> {
        self.find_terms_with_match(words, TermMatch::All)
    }

    /// Searches already analyzed terms using the specified coverage rule.
    pub fn find_terms_with_match<'a>(
        &self,
        words: impl IntoIterator<Item = &'a str>,
        term_match: TermMatch,
    ) -> anyhow::Result<Vec<Hit>> {
        anyhow::ensure!(
            !matches!(
                term_match,
                TermMatch::AtLeast60PercentContentWithPhrases
                    | TermMatch::AtLeast60PercentContentWithAnchors
            ),
            "phrase or anchor matching requires a raw query and positional index"
        );
        self.find_terms_with_optional(words, term_match, std::iter::empty(), Vec::new(), 20)
    }

    fn find_terms_with_optional<'a>(
        &self,
        words: impl IntoIterator<Item = &'a str>,
        term_match: TermMatch,
        optional: impl IntoIterator<Item = &'a str>,
        phrases: Vec<Box<dyn Query>>,
        limit: usize,
    ) -> anyhow::Result<Vec<Hit>> {
        let mut seen = HashSet::new();
        let mut clauses = Vec::new();
        let mut terms = Vec::new();
        for word in words {
            if seen.insert(word) {
                let term = Term::from_field_text(self.text, word);
                let query: Box<dyn Query> =
                    Box::new(TermQuery::new(term.clone(), IndexRecordOption::WithFreqs));
                terms.push(term);
                clauses.push((Occur::Must, query));
            }
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let top = match term_match {
            TermMatch::AtLeast60PercentIdf if terms.len() > 2 => {
                self.search_weighted(terms, clauses, limit)?
            }
            _ => {
                let query = match term_match {
                    TermMatch::AtLeast60Percent | TermMatch::AtLeast60PercentContent
                        if clauses.len() > 2 =>
                    {
                        let minimum = (clauses.len() * 3).div_ceil(5);
                        for (occur, _) in &mut clauses {
                            *occur = Occur::Should;
                        }
                        BooleanQuery::with_minimum_required_clauses(clauses, minimum)
                    }
                    _ => BooleanQuery::new(clauses),
                };
                let optional: Vec<(Occur, Box<dyn Query>)> = optional
                    .into_iter()
                    .filter(|word| seen.insert(*word))
                    .map(|word| {
                        (
                            Occur::Should,
                            Box::new(TermQuery::new(
                                Term::from_field_text(self.text, word),
                                IndexRecordOption::WithFreqs,
                            )) as Box<dyn Query>,
                        )
                    })
                    .chain(phrases.into_iter().map(|q| (Occur::Should, q)))
                    .collect();
                let query = if optional.is_empty() {
                    query
                } else {
                    BooleanQuery::new(
                        std::iter::once((Occur::Must, Box::new(query) as Box<dyn Query>))
                            .chain(optional)
                            .collect(),
                    )
                };
                self.searcher
                    .search(&query, &TopDocs::with_limit(limit).order_by_score())?
            }
        };
        top.into_iter()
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

    fn search_weighted(
        &self,
        terms: Vec<Term>,
        mut clauses: Vec<(Occur, Box<dyn Query>)>,
        limit: usize,
    ) -> anyhow::Result<Vec<(Score, DocAddress)>> {
        let count = self.searcher.num_docs() as f64;
        let weights = terms
            .iter()
            .map(|term| {
                let freq = self.searcher.doc_freq(term)? as f64;
                // BM25 IDF, с ограничением вклада опечаток и других редких термов.
                Ok(((count - freq + 0.5) / (freq + 0.5)).ln_1p().min(4.0))
            })
            .collect::<tantivy::Result<Vec<_>>>()?;
        let threshold = weights.iter().sum::<f64>() * 0.6;
        let mut coverage = std::collections::HashMap::new();
        for segment in self.searcher.segment_readers() {
            let inverted = segment.inverted_index(self.text)?;
            let mut sums = vec![0.0; segment.max_doc() as usize];
            for (term, weight) in terms.iter().zip(&weights) {
                if let Some(mut postings) =
                    inverted.read_postings(term, IndexRecordOption::Basic)?
                {
                    while postings.doc() != TERMINATED {
                        sums[postings.doc() as usize] += weight;
                        postings.advance();
                    }
                }
            }
            coverage.insert(segment.segment_id(), sums);
        }
        for (occur, _) in &mut clauses {
            *occur = Occur::Should;
        }
        // В пределах прошедших порог используем исходный BM25. Вытесненные
        // вниз документы с -∞ отбрасываем, если прошедших меньше двадцати.
        let collector = TopDocs::with_limit(limit).tweak_score(move |segment: &SegmentReader| {
            let sums = coverage
                .get(&segment.segment_id())
                .expect("coverage for this snapshot")
                .clone();
            move |doc: DocId, bm25: Score| {
                if sums[doc as usize] >= threshold {
                    bm25
                } else {
                    Score::NEG_INFINITY
                }
            }
        });
        let mut top = self
            .searcher
            .search(&BooleanQuery::new(clauses), &collector)?;
        top.retain(|(score, _)| *score != Score::NEG_INFINITY);
        Ok(top)
    }
}

// Match complete words before stemming, and only at the start of the query.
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

// Deliberately lexical: no query IDs, hand-picked entities or publication dates.
fn query_anchors(text: &str) -> Vec<&str> {
    const MONTHS: &[&str] = &[
        "январь",
        "января",
        "январе",
        "февраль",
        "февраля",
        "феврале",
        "март",
        "марта",
        "марте",
        "апрель",
        "апреля",
        "апреле",
        "май",
        "мая",
        "мае",
        "июнь",
        "июня",
        "июне",
        "июль",
        "июля",
        "июле",
        "август",
        "августа",
        "августе",
        "сентябрь",
        "сентября",
        "сентябре",
        "октябрь",
        "октября",
        "октябре",
        "ноябрь",
        "ноября",
        "ноябре",
        "декабрь",
        "декабря",
        "декабре",
    ];
    let mut tokenizer = SimpleTokenizer::default();
    let mut stream = tokenizer.token_stream(text);
    let mut tokens = Vec::new();
    while let Some(token) = stream.next() {
        tokens.push((token.offset_from, token.offset_to));
    }
    let surface = |i: usize| &text[tokens[i].0..tokens[i].1];
    let year = |s: &str| s.len() == 4 && s.parse::<u16>().is_ok_and(|y| (1900..=2099).contains(&y));
    let day = |s: &str| s.len() <= 2 && s.parse::<u8>().is_ok_and(|d| (1..=31).contains(&d));
    let month = |s: &str| MONTHS.contains(&s.to_lowercase().as_str());
    let mut anchors = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let term = surface(i);
        let mut end = i;
        if day(term) && i + 1 < tokens.len() && month(surface(i + 1)) {
            end += 1;
        }
        if month(surface(end)) && end + 1 < tokens.len() && year(surface(end + 1)) {
            end += 1;
        }
        if end > i || year(term) || term.chars().any(char::is_uppercase) {
            anchors.push(&text[tokens[i].0..tokens[end].1]);
        }
        i = end + 1;
    }
    anchors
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

    #[test]
    fn partial_match_counts_unique_normalized_terms_and_keeps_short_queries_strict()
    -> anyhow::Result<()> {
        let index = ArticleIndex::build(
            ["Крымского моста", "Крымский мост закрыли", "другой мост"]
                .into_iter()
                .enumerate()
                .map(|(i, search_text)| Article {
                    id: i as i64 + 1,
                    title: None,
                    search_text,
                    published_at: DateTime::UNIX_EPOCH,
                }),
        )?;
        let hits = |query| -> anyhow::Result<Vec<_>> {
            let mut ids: Vec<_> = index
                .find_with_match(query, TermMatch::AtLeast60Percent)?
                .into_iter()
                .map(|hit| hit.id)
                .collect();
            ids.sort_unstable();
            Ok(ids)
        };
        assert!(index.find("Крымский мост закрыли почему")?.is_empty());
        assert_eq!(hits("Крымский мост закрыли почему")?, [2]);
        assert_eq!(hits("Крымский мост моста закрыли")?, [1, 2]);
        assert_eq!(hits("Крымский мост")?, [1, 2]);
        assert_eq!(hits("мост")?, [1, 2, 3]);
        assert!(hits("?!")?.is_empty());
        Ok(())
    }

    #[test]
    fn weighted_coverage_prefers_rare_terms_and_keeps_short_queries_strict() -> anyhow::Result<()> {
        let texts = std::iter::once("саркофаг").chain(std::iter::repeat_n("почему известно", 40));
        let index = ArticleIndex::build(texts.enumerate().map(|(id, search_text)| Article {
            id: id as i64,
            title: None,
            search_text,
            published_at: DateTime::UNIX_EPOCH,
        }))?;
        let weighted = TermMatch::AtLeast60PercentIdf;
        let counted = TermMatch::AtLeast60Percent;
        let query = "почему известно саркофаг";
        assert_eq!(index.find_with_match(query, counted)?.len(), 20);
        let hits = index.find_with_match(query, weighted)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 0);
        assert!(
            index
                .find_with_match("почему саркофаг", weighted)?
                .is_empty()
        );
        assert!(
            index
                .find_with_match("почему известно опечатказзз", weighted)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn question_prefix_cannot_satisfy_coverage_but_can_increase_bm25() -> anyhow::Result<()> {
        let index = ArticleIndex::build(
            [
                "почему известно",
                "мост ремонт",
                "почему мост ремонт",
                "мост",
            ]
            .into_iter()
            .enumerate()
            .map(|(i, search_text)| Article {
                id: i as i64,
                title: None,
                search_text,
                published_at: DateTime::UNIX_EPOCH,
            }),
        )?;
        let mode = TermMatch::AtLeast60PercentContent;
        let ids = |query| -> anyhow::Result<Vec<_>> {
            Ok(index
                .find_with_match(query, mode)?
                .into_iter()
                .map(|h| h.id)
                .collect())
        };
        assert_eq!(ids("ПОЧЕМУ мост ремонт")?, [2, 1]);
        assert!(ids("что известно о")?.is_empty());
        assert!(split_question_prefix("мост почему ремонт").is_none());
        Ok(())
    }

    #[test]
    fn phrase_bonus_reorders_but_does_not_replace_coverage() -> anyhow::Result<()> {
        let index = ArticleIndex::build_with_positions(
            [
                "мост открыли крымский",
                "крымский мост открыли",
                "крымский мост",
            ]
            .into_iter()
            .enumerate()
            .map(|(i, search_text)| Article {
                id: i as i64,
                title: None,
                search_text,
                published_at: DateTime::UNIX_EPOCH,
            }),
            Normalization::Snowball,
        )?;
        let mode = TermMatch::AtLeast60PercentContentWithPhrases;
        let hits = index.find_with_match("что известно о Крымском мосту", mode)?;
        assert_eq!(hits.len(), 3);
        let ids: Vec<_> = hits.iter().map(|hit| hit.id).collect();
        assert!(ids.iter().position(|&id| id == 1) < ids.iter().position(|&id| id == 0));
        assert!(
            index
                .find_with_match("Крымский мост саркофаг реактор", mode)?
                .is_empty()
        );
        Ok(())
    }
    #[test]
    fn anchors_group_dates_and_keep_coverage_optional() -> anyhow::Result<()> {
        assert_eq!(
            query_anchors("DeepSeek и АЭС в июле 2023, 11 сентября 2001"),
            ["DeepSeek", "АЭС", "июле 2023", "11 сентября 2001"]
        );
        assert_eq!(query_anchors("блэкаут Испания"), ["Испания"]);
        let index = ArticleIndex::build_with_positions(
            ["ремонт мост", "ремонт мост Испания", "Испания"]
                .into_iter()
                .enumerate()
                .map(|(i, search_text)| Article {
                    id: i as i64,
                    title: None,
                    search_text,
                    published_at: DateTime::UNIX_EPOCH,
                }),
            Normalization::Snowball,
        )?;
        let query = "почему ремонт мост Испания";
        let ids = |mode| -> anyhow::Result<Vec<_>> {
            Ok(index
                .find_with_match(query, mode)?
                .into_iter()
                .map(|hit| hit.id)
                .collect())
        };
        assert_eq!(ids(TermMatch::AtLeast60PercentContentWithAnchors)?, [1, 0]);
        Ok(())
    }
}
