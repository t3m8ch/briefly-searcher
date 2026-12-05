use tantivy::query::Bm25StatisticsProvider;
use tantivy::schema::Field;
use tantivy::{Searcher, Term};

/// BM25 k1=0.75, b=0.60, с тем же IDF и с точностью до общего множителя.
/// У Tantivy 0.27 (k1=1.2, b=0.75) знаменатель — tf + 0.3 + 0.9 * dl/avgdl.
/// У нашего профиля — tf + 0.3 + 0.45 * dl/avgdl. Удваиваем avgdl через
/// провайдер статистики; множитель в числителе одинаков для всех термов и фраз,
/// поэтому их суммы, максимумы по синонимам и итоговый порядок не меняются.
pub(super) struct QuestionBm25<'a>(pub &'a Searcher);

impl Bm25StatisticsProvider for QuestionBm25<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        Ok(self.0.total_num_tokens(field)? * 2)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.0.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.0.doc_freq(term)
    }
}
