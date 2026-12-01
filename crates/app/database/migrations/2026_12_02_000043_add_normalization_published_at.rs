use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE normalizer_state ADD COLUMN last_published_at timestamptz")
        .statement()
        .await?;
    tx.query(
        "CREATE FUNCTION timestamp_normalization_publication() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
             NEW.last_published_at := clock_timestamp();
             RETURN NEW;
         END;
         $$",
    )
    .statement()
    .await?;
    // Совместимо и со старым нормализатором: он пишет границу в той же транзакции.
    tx.query(
        "CREATE TRIGGER timestamp_normalization_publication
         BEFORE UPDATE OF normalized_up_to ON normalizer_state
         FOR EACH ROW EXECUTE FUNCTION timestamp_normalization_publication()",
    )
    .statement()
    .await?;
    Ok(())
}
