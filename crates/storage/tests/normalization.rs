use briefly_searcher_storage::Storage;
use sqlx::PgPool;

#[sqlx::test]
async fn reads_only_blocks_below_completed_boundary(pool: PgPool) {
    sqlx::query("INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES (1, '{}', 'test'), (2, '{}', 'test')")
        .execute(&pool).await.unwrap();
    let storage = Storage::from_pool(pool.clone());
    let input = storage.normalization_input(None).await.unwrap();
    assert!(input.is_empty());
    let input = storage.normalization_input(Some(1)).await.unwrap();
    assert_eq!(input.len(), 1);
    assert_eq!(input[0].id, 1);
}
