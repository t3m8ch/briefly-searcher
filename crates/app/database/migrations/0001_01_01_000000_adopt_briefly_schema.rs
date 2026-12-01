use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // SQLx применял каждый из этих файлов целиком. Переиспользуем тот же DDL
    // для новой БД; при принятии существующей не трогаем её таблицы и строки.
    install_if_missing(
        tx,
        &[
            "raw_posts",
            "ingestion_state",
            "telegram_session",
            "worker_state",
        ],
        include_str!("../../../storage/migrations/20260927000000_loader_schema.sql"),
    )
    .await?;
    install_if_missing(
        tx,
        &["articles", "posts", "normalizer_state"],
        include_str!("../../../storage/migrations/20261114000000_normalizer_schema.sql"),
    )
    .await
}

async fn install_if_missing(
    tx: &mut AnyTransaction<'_>,
    tables: &[&str],
    ddl: &'static str,
) -> laravel::Result<()> {
    let mut present = Vec::new();
    for &table in tables {
        if tx.schema().has_table(table).await? {
            present.push(table);
        }
    }
    if present.is_empty() {
        tx.query(ddl).unprepared().await?;
    } else if present.len() != tables.len() {
        return Err(anyhow::anyhow!(
            "неполная схема Briefly Searcher: найдены {}, ожидались все таблицы из списка: {}",
            present.join(", "),
            tables.join(", "),
        )
        .into());
    }
    Ok(())
}
