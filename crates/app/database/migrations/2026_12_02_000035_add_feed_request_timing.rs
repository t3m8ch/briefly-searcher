use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    if !tx.schema().has_column("ingestion_state", "last_request_at").await? {
        tx.query(include_str!("../../../storage/migrations/20261202003500_feed_request_timing.sql"))
            .unprepared()
            .await?;
    }
    Ok(())
}
