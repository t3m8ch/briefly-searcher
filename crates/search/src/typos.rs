use std::collections::{HashMap, HashSet};

use tantivy::tokenizer::{NgramTokenizer, SimpleTokenizer, TokenStream, Tokenizer};

#[derive(Default)]
pub(super) struct Vocabulary {
    words: Vec<String>,
    postings: HashMap<String, Vec<usize>>,
}

#[derive(Default)]
pub(super) struct Builder {
    vocabulary: Vocabulary,
    seen: HashSet<String>,
}

impl Builder {
    pub fn add(&mut self, text: &str) {
        let mut tokenizer = SimpleTokenizer::default();
        let mut stream = tokenizer.token_stream(text);
        while let Some(token) = stream.next() {
            if !eligible(&token.text) {
                continue;
            }
            let word = token.text.to_lowercase();
            if !self.seen.insert(word.clone()) {
                continue;
            }
            let id = self.vocabulary.words.len();
            for gram in bigrams(&word) {
                self.vocabulary.postings.entry(gram).or_default().push(id);
            }
            self.vocabulary.words.push(word);
        }
    }

    pub fn finish(self) -> Vocabulary {
        self.vocabulary
    }
}

impl Vocabulary {
    pub fn candidates(&self, word: &str) -> Vec<&str> {
        if !eligible(word) {
            return Vec::new();
        }
        let word = word.to_lowercase();
        let grams = bigrams(&word);
        // Перестановка соседних букв портит до трёх биграмм.
        let minimum = grams.len().saturating_sub(3).max(1);
        let mut overlaps = HashMap::<usize, usize>::new();
        for gram in grams {
            if let Some(ids) = self.postings.get(&gram) {
                for &id in ids {
                    *overlaps.entry(id).or_default() += 1;
                }
            }
        }
        let letters: Vec<_> = word.chars().collect();
        let mut candidates = overlaps
            .into_iter()
            .filter_map(|(id, overlap)| {
                let candidate = self.words[id].as_str();
                (overlap >= minimum && one_edit_away(&letters, candidate))
                    .then_some((std::cmp::Reverse(overlap), candidate))
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates
            .into_iter()
            .take(8)
            .map(|(_, word)| word)
            .collect()
    }
}

fn eligible(word: &str) -> bool {
    (5..=40).contains(&word.chars().count()) && word.chars().all(char::is_alphabetic)
}

fn bigrams(word: &str) -> HashSet<String> {
    // Маркеры сохраняют первую и последнюю буквы в отдельных биграммах.
    let marked = format!("^{word}$");
    let mut tokenizer = NgramTokenizer::all_ngrams(2, 2).expect("2 — допустимая длина биграммы");
    let mut stream = tokenizer.token_stream(&marked);
    let mut grams = HashSet::new();
    while let Some(token) = stream.next() {
        grams.insert(token.text.clone());
    }
    grams
}

fn one_edit_away(query: &[char], candidate: &str) -> bool {
    let candidate: Vec<_> = candidate.chars().collect();
    if query.len().abs_diff(candidate.len()) > 1 {
        return false;
    }
    let common = query
        .iter()
        .zip(&candidate)
        .take_while(|(a, b)| a == b)
        .count();
    let query = &query[common..];
    let candidate = &candidate[common..];
    match (query, candidate) {
        ([], [_]) | ([_], []) => true,
        ([a, b, rest_a @ ..], [c, d, rest_b @ ..]) if a == d && b == c && rest_a == rest_b => true,
        ([_a, rest_a @ ..], [_b, rest_b @ ..]) => {
            rest_a == rest_b || query == rest_b || rest_a == candidate
        }
        _ => false,
    }
}
