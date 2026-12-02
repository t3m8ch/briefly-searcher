//! Установка через публичную команду Laravel, только на изолированных БД SQLx.

mod cli;

use cli::install;
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn migrate_installs_application_and_queue_on_empty_postgres(pool: PgPool) {
    install(&pool).await;

    let storage = briefly_searcher_storage::Storage::from_pool(pool.clone());
    assert_eq!(storage.pass_state().await.unwrap().newest_fetched_id, None);
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        None
    );
    assert!(storage.load_articles_for_index().await.unwrap().is_empty());
    for table in ["jobs", "job_batches", "job_batch_jobs", "failed_jobs"] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(exists, "нет таблицы {table}");
    }
    let no_sqlx_history: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(no_sqlx_history);
}

#[sqlx::test(migrations = false)]
async fn migrate_adopts_legacy_database_without_changing_history_or_boundaries(pool: PgPool) {
    // Воспроизводим БД прежнего релиза, без более поздних миграций.
    let legacy = sqlx::migrate::Migrator {
        migrations: briefly_searcher_storage::MIGRATOR
            .iter()
            .filter(|m| m.version <= 20261114000000)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    legacy.run(&pool).await.unwrap();
    sqlx::raw_sql(
        r#"
        INSERT INTO raw_posts (message_id, payload, payload_schema, fetched_at) VALUES
            (42, '{"html":"<b>Статья</b>"}', 't.me/s html v1', '2026-11-14 00:00:00Z'),
            (51, '{"html":"<i>Новый блок</i>"}', 't.me/s html v1', '2026-11-15 00:00:00Z');
        INSERT INTO articles (id, title, search_text, status, published_at)
            VALUES (42, 'Статья', 'Сохранённый текст', 'single', '2026-11-14 00:00:00Z');
        INSERT INTO posts (message_id, article_id, text, published_at)
            VALUES (42, 42, 'Сохранённый текст', '2026-11-14 00:00:00Z');
        UPDATE ingestion_state SET newest_fetched_id = 48;
        UPDATE normalizer_state SET normalized_up_to = 45;
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let storage = briefly_searcher_storage::Storage::from_pool(pool.clone());
    let blocks = storage.normalization_input(Some(i64::MAX)).await.unwrap();
    let pass = storage.pass_state().await.unwrap();
    let boundary = storage.normalizer_state().await.unwrap().normalized_up_to;
    assert_eq!(pass.newest_fetched_id, Some(48));
    assert_eq!(pass.resume_before, Some(51));
    assert_eq!(boundary, Some(45));
    assert_eq!(blocks.len(), 2);

    let sqlx_history_before: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    install(&pool).await;
    let laravel_history = migration_history(&pool).await;
    assert!(!laravel_history.is_empty());
    install(&pool).await;
    assert_eq!(migration_history(&pool).await, laravel_history);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap(),
        sqlx_history_before,
    );
    assert_eq!(
        storage.normalization_input(Some(i64::MAX)).await.unwrap(),
        blocks
    );
    assert_eq!(storage.pass_state().await.unwrap(), pass);
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        boundary
    );
    let articles = storage.load_articles_for_index().await.unwrap();
    assert_eq!(articles.len(), 1);
    assert_eq!(articles[0].id, 42);
    assert_eq!(articles[0].search_text, "Сохранённый текст");
    let parts: Vec<i64> = sqlx::query_scalar("SELECT message_id FROM posts WHERE article_id = 42")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(parts, [42]);
}

async fn migration_history(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT migration FROM migrations ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}
