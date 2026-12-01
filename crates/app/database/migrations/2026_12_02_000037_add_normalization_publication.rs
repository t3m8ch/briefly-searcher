use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE normalizer_state
         ADD COLUMN publication_id bigint NOT NULL DEFAULT 0,
         ADD COLUMN rules_version integer",
    )
    .statement()
    .await?;

    // Старый нормализатор тоже заменяет статьи через TRUNCATE. Его публикация
    // меняет ID, но не может унаследовать версию правил Laravel-воркера.
    tx.query(
        "CREATE FUNCTION advance_normalization_publication() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE normalizer_state
             SET publication_id = publication_id + 1, rules_version = NULL;
             RETURN NULL;
         END;
         $$",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TRIGGER normalization_publication_after_truncate
         AFTER TRUNCATE ON articles
         FOR EACH STATEMENT EXECUTE FUNCTION advance_normalization_publication()",
    )
    .statement()
    .await?;
    Ok(())
}
