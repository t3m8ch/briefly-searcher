use briefly_searcher_search::{Article, ArticleIndex, SearchMode, Synonyms};
use chrono::DateTime;
use std::sync::Arc;

#[test]
fn follows_one_link_and_requires_the_synonym_phrase() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("dictionary.db");
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TABLE sense(name TEXT, synset_id TEXT);
         CREATE TABLE pos_synonymy_relation(left_id TEXT, right_id TEXT);
         INSERT INTO sense VALUES ('ОТКЛЮЧИЛОСЬ ЭЛЕКТРИЧЕСТВО', '1-V'),
             ('ОТКЛЮЧЕНИЕ ЭЛЕКТРОЭНЕРГИИ', '1-N'), ('БЛЭКАУТ', '2-N');
         INSERT INTO pos_synonymy_relation VALUES ('1-N', '1-V'), ('1-N', '2-N');",
    )?;
    let mode = SearchMode::RuWordNet(Arc::new(Synonyms::load_sqlite(&path)?));
    let published_at = DateTime::from_timestamp(0, 0).unwrap();
    let index = ArticleIndex::build_with_mode(
        [
            (1, "Отключение электроэнергии в Испании"),
            (2, "В Испании ждут отключение поставок электроэнергии"),
            (3, "Блэкаут в Испании"),
            (4, "Отключение электроэнергии"),
        ]
        .map(|(id, search_text)| Article {
            id,
            title: None,
            search_text,
            published_at,
        }),
        mode,
    )?;
    let ids: Vec<_> = index
        .find("почему отключилось электричество в Испании")?
        .into_iter()
        .map(|h| h.id)
        .collect();
    // «В Испании» can pass the 2-of-3 coverage by itself; only the exact phrase adds rank.
    assert_eq!(ids.first(), Some(&1));
    assert!(!ids.contains(&4));
    let strict = index.find("отключилось электричество Испания")?;
    assert_eq!(strict.into_iter().map(|h| h.id).collect::<Vec<_>>(), [1]);
    Ok(())
}

#[test]
fn tuned_bm25_changes_question_order_but_leaves_bare_terms_alone() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("dictionary.db");
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TABLE sense(name TEXT, synset_id TEXT);
         CREATE TABLE pos_synonymy_relation(left_id TEXT, right_id TEXT);
         INSERT INTO sense VALUES ('ПОРТ', '1-N');",
    )?;
    let dictionary = Arc::new(Synonyms::load_sqlite(&path)?);
    let published_at = DateTime::from_timestamp(0, 0).unwrap();
    let build = |mode| {
        ArticleIndex::build_with_mode(
            [
                (1, "порт принял суда ранним утром"),
                (2, "порт принял суда ранним утром затем порт снова открыли для грузовых кораблей после проверки причалов"),
            ]
            .map(|(id, search_text)| Article { id, title: None, search_text, published_at }),
            mode,
        )
    };
    let ids = |index: &ArticleIndex, query| -> anyhow::Result<Vec<_>> {
        Ok(index.find(query)?.into_iter().map(|hit| hit.id).collect())
    };
    let baseline = build(SearchMode::RuWordNet(dictionary.clone()))?;
    let tuned = build(SearchMode::RuWordNetTuned(dictionary))?;
    assert_eq!(ids(&baseline, "почему порт")?, [1, 2]);
    assert_eq!(ids(&tuned, "почему порт")?, [2, 1]);
    assert_eq!(ids(&tuned, "порт")?, ids(&baseline, "порт")?);
    Ok(())
}
