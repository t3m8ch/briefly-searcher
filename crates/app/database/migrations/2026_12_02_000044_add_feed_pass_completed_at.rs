use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    if !tx.schema().has_column("ingestion_state", "last_pass_completed_at").await? {
        tx.query(include_str!("../../../storage/migrations/20261202004400_feed_pass_completed_at.sql"))
            .unprepared()
            .await?;
    }
    Ok(())
}
