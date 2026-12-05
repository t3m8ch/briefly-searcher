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
