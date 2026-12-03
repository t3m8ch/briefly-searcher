use rs_morphy4::MorphAnalyzer;
use tantivy::tokenizer::{Token, TokenFilter, TokenStream, Tokenizer};

#[derive(Default)]
pub(super) struct RussianLemmatizer(MorphAnalyzer);

impl TokenFilter for RussianLemmatizer {
    type Tokenizer<T: Tokenizer> = LemmaTokenizer<T>;

    fn transform<T: Tokenizer>(self, inner: T) -> Self::Tokenizer<T> {
        LemmaTokenizer {
            inner,
            morph: self.0,
        }
    }
}

#[derive(Clone)]
pub(super) struct LemmaTokenizer<T> {
    inner: T,
    morph: MorphAnalyzer,
}

impl<T: Tokenizer> Tokenizer for LemmaTokenizer<T> {
    type TokenStream<'a> = LemmaStream<'a, T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        LemmaStream {
            inner: self.inner.token_stream(text),
            morph: &self.morph,
        }
    }
}

pub(super) struct LemmaStream<'a, T> {
    inner: T,
    morph: &'a MorphAnalyzer,
}

impl<T: TokenStream> TokenStream for LemmaStream<'_, T> {
    fn advance(&mut self) -> bool {
        if !self.inner.advance() {
            return false;
        }
        let token = self.inner.token_mut();
        // Не используем суффиксные догадки для слов, которых нет в словаре.
        if token.text.chars().any(|c| matches!(c, 'а'..='я' | 'ё'))
            && self.morph.word_is_known(&token.text).unwrap_or(false)
            && let Ok(parses) = self.morph.parse(&token.text)
            && let Some(best) = parses.into_iter().next()
        {
            token.text = best.normal_form;
        }
        true
    }

    fn token(&self) -> &Token {
        self.inner.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.inner.token_mut()
    }
}

#[cfg(test)]
mod tests {
    use crate::{Article, ArticleIndex, Normalization};
    use chrono::DateTime;

    #[test]
    fn matches_dictionary_lemmas_on_both_sides_and_retains_unknown_tokens() -> anyhow::Result<()> {
        let index = ArticleIndex::build_with_normalization(
            ["Кошки DeepSeek зззмоста", "Кошка DeepSeek зззмостом"]
                .into_iter()
                .enumerate()
                .map(|(i, search_text)| Article {
                    id: i as i64 + 1,
                    title: None,
                    search_text,
                    published_at: DateTime::UNIX_EPOCH,
                }),
            Normalization::RussianLemma,
        )?;
        let ids: Vec<_> = index
            .find("КОШКОЙ deepseek зззмоста")?
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, [1]);
        Ok(())
    }
}
