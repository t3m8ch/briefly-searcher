use briefly_searcher_search::{Article, ArticleIndex};
use chrono::DateTime;

fn index(articles: &[(i64, &str)]) -> anyhow::Result<ArticleIndex> {
    ArticleIndex::build(articles.iter().map(|&(id, search_text)| Article {
        id,
        title: None,
        search_text,
        published_at: DateTime::from_timestamp(0, 0).unwrap(),
    }))
}

fn ids(index: &ArticleIndex, query: &str) -> anyhow::Result<Vec<i64>> {
    Ok(index.find(query)?.into_iter().map(|hit| hit.id).collect())
}

#[test]
fn finds_article_after_adjacent_letters_are_swapped() -> anyhow::Result<()> {
    let index = index(&[
        (1, "Ремонт Крымского моста"),
        (2, "Ремонт другого моста"),
        (3, "Крымский полуостров"),
    ])?;
    assert_eq!(ids(&index, "КРЫМКСОГО моста")?, [1]);
    Ok(())
}

#[test]
fn keeps_exact_results_and_does_not_replace_known_terms() -> anyhow::Result<()> {
    let index = index(&[(1, "Сириус футбол"), (2, "Сирнус театр")])?;
    assert_eq!(ids(&index, "Сирнус")?, [2]);
    assert!(ids(&index, "Сирнус футбол")?.is_empty());
    Ok(())
}

#[test]
fn does_not_widen_short_words_numbers_or_words_with_two_errors() -> anyhow::Result<()> {
    let index = index(&[(1, "Мост 20250 Крымский")])?;
    for query in ["мотс", "20260", "крамскей", "?!"] {
        assert!(ids(&index, query)?.is_empty(), "{query}");
    }
    Ok(())
}

#[test]
fn handles_insertion_deletion_and_replacement() -> anyhow::Result<()> {
    let index = index(&[(1, "Крымский полуостров"), (2, "Ремонт другого моста")])?;
    for query in ["полууостров", "полуостов", "полуэстров"] {
        assert_eq!(ids(&index, query)?, [1], "{query}");
    }
    Ok(())
}

#[test]
fn uses_other_query_words_to_find_the_right_candidate() -> anyhow::Result<()> {
    let index = index(&[
        (1, "zaaaa football"),
        (2, "aaaaa baaaa caaaa daaaa eaaaa faaaa gaaaa haaaa theater"),
    ])?;
    assert_eq!(ids(&index, "xaaaa football")?, [1]);
    Ok(())
}

#[test]
fn can_remove_an_extra_letter_from_a_five_letter_query() -> anyhow::Result<()> {
    let index = index(&[(1, "Открыли новый порт")])?;
    assert_eq!(ids(&index, "порут")?, [1]);
    Ok(())
}

#[test]
fn ruwordnet_preserves_normal_hits_and_corrects_a_word_inside_a_phrase() -> anyhow::Result<()> {
    use briefly_searcher_search::{SearchMode, Synonyms};
    use std::sync::Arc;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("dictionary.db");
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TABLE sense(name TEXT, synset_id TEXT);
         CREATE TABLE pos_synonymy_relation(left_id TEXT, right_id TEXT);
         INSERT INTO sense VALUES ('apple juice', '1'), ('cider', '1'),
             ('orange juice', '2'), ('perry', '2');",
    )?;
    let index = ArticleIndex::build_with_mode(
        [
            (1, "apples juice"),
            (2, "perry"),
            (3, "oranges juice"),
            (4, "juice apples"),
        ]
        .map(|(id, search_text)| Article {
            id,
            title: None,
            search_text,
            published_at: DateTime::from_timestamp(0, 0).unwrap(),
        }),
        SearchMode::RuWordNet(Arc::new(Synonyms::load_sqlite(&path)?)),
    )?;
    assert_eq!(ids(&index, "apple juice")?, [1]);
    assert_eq!(ids(&index, "orange juice")?, [2]);
    Ok(())
}
