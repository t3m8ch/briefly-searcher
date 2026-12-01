//! Периодический пересчёт и публикация результата отдельным воркером Laravel.

use std::{process::Output, time::Duration};

use briefly_searcher_storage::{RawMessage, Storage};
use chrono::Utc;
use sqlx::{ConnectOptions, PgPool};
use tokio::process::Command;

struct Laravel(String);

impl Laravel {
    async fn new(pool: &PgPool) -> Self {
        let laravel = Self(pool.connect_options().to_url_lossy().to_string());
        laravel.run(&["migrate", "--force"]).await;
        laravel
    }

    async fn command(&self, args: &[&str]) -> Output {
        tokio::time::timeout(
            Duration::from_secs(15),
            Command::new(env!("CARGO_BIN_EXE_briefly-searcher"))
                .args(args)
                .current_dir("/")
                .env_clear()
                .env(
                    "APP_KEY",
                    "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                )
                .env("DATABASE_URL", &self.0)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap_or_else(|_| panic!("Laravel {args:?} не завершился вовремя"))
        .unwrap()
    }

    async fn run(&self, args: &[&str]) {
        let output = self.command(args).await;
        assert!(
            output.status.success(),
            "Laravel {args:?}: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    async fn tick(&self, pool: &PgPool) -> i64 {
        self.run(&["schedule:run"]).await;
        self.normalization_jobs(pool).await
    }

    async fn normalization_jobs(&self, pool: &PgPool) -> i64 {
        // В этих тестах блоки записывают фикстуры, а не FetchFeedChunk.
        sqlx::query("DELETE FROM jobs WHERE payload::jsonb->>'job' = 'FetchFeedChunk'")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE payload::jsonb->>'job' = 'NormalizeArticles'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn work(&self) {
        self.run(&["queue:work", "database", "--stop-when-empty"])
            .await;
    }
}

async fn save_block(storage: &Storage, id: i64, completed: bool) {
    let html = format!(
        r#"<div class="tgme_widget_message" data-post="brieflyru/{id}"><div class="tgme_widget_message_text">Текст {id}</div><a class="tgme_widget_message_date"><time datetime="2026-11-14T00:00:00Z"></time></a></div>"#
    );
    let block = RawMessage {
        message_id: id,
        payload: &serde_json::json!({"html": html}),
        payload_schema: "t.me/s html v1",
    };
    if completed {
        storage.finish_pass(&[block], Utc::now()).await.unwrap();
    } else {
        storage.save_page(&[block], Utc::now()).await.unwrap();
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn scheduler_queues_only_after_completed_pass_and_worker_publishes_its_boundary(
    pool: PgPool,
) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, false).await;
    assert_eq!(laravel.tick(&pool).await, 0);

    storage.finish_pass(&[], Utc::now()).await.unwrap();
    save_block(&storage, 2, false).await;
    assert_eq!(laravel.tick(&pool).await, 1);
    assert!(storage.load_articles_for_index().await.unwrap().is_empty());

    laravel.work().await;
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        Some(1)
    );
    let articles = storage.load_articles_for_index().await.unwrap();
    assert_eq!(
        articles
            .iter()
            .map(|article| article.id)
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(laravel.tick(&pool).await, 0);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn scheduler_republishes_a_completed_boundary_for_new_rules(pool: PgPool) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    let first = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(first.normalized_up_to, 1);
    assert_eq!(first.rules_version, Some(1));

    // Имитируем опубликованный результат предыдущей версии правил.
    sqlx::query("UPDATE normalizer_state SET rules_version = 0")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;

    let second = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(second.normalized_up_to, first.normalized_up_to);
    assert_eq!(second.rules_version, Some(1));
    assert_ne!(second.id, first.id);
    assert_eq!(laravel.tick(&pool).await, 0);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn scheduler_retries_when_queue_rejects_dispatch(pool: PgPool) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;

    sqlx::query(
        "ALTER TABLE jobs ADD CONSTRAINT reject_normalization
                 CHECK (payload::jsonb->>'job' <> 'NormalizeArticles')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let _ = laravel.command(&["schedule:run"]).await;
    assert_eq!(laravel.normalization_jobs(&pool).await, 0);
    assert!(storage.normalization_publication().await.unwrap().is_none());
    assert_eq!(
        storage
            .normalizer_state()
            .await
            .unwrap()
            .last_error
            .as_deref(),
        Some("не удалось поставить NormalizeArticles в очередь"),
    );

    sqlx::query("ALTER TABLE jobs DROP CONSTRAINT reject_normalization")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    assert_eq!(
        storage
            .normalization_publication()
            .await
            .unwrap()
            .unwrap()
            .normalized_up_to,
        1
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn publication_error_rolls_back_posts_articles_and_metadata(pool: PgPool) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    let first = storage.normalization_publication().await.unwrap().unwrap();

    save_block(&storage, 2, true).await;
    // Ошибка на записи границы, уже после попытки замены постов и статей.
    sqlx::query(
        "ALTER TABLE normalizer_state ADD CONSTRAINT reject_boundary
                 CHECK (normalized_up_to <> 2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel
        .run(&["queue:work", "database", "--max-jobs=1"])
        .await;

    assert_eq!(
        storage.normalization_publication().await.unwrap(),
        Some(first)
    );
    let articles = storage.load_articles_for_index().await.unwrap();
    assert_eq!(
        articles
            .iter()
            .map(|article| article.id)
            .collect::<Vec<_>>(),
        [1]
    );
    let posts: Vec<i64> = sqlx::query_scalar("SELECT message_id FROM posts ORDER BY message_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(posts, [1]);
    assert_eq!(
        storage
            .normalizer_state()
            .await
            .unwrap()
            .last_error
            .as_deref(),
        Some("ошибка хранилища при пересчёте"),
    );

    sqlx::query("ALTER TABLE normalizer_state DROP CONSTRAINT reject_boundary")
        .execute(&pool)
        .await
        .unwrap();
    assert!(laravel.tick(&pool).await >= 1);
    laravel.work().await;
    let second = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(second.normalized_up_to, 2);
    assert_ne!(second.id, first.id);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn competing_workers_publish_the_completed_boundary_only_once(pool: PgPool) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;
    assert_eq!(laravel.tick(&pool).await, 1);
    assert_eq!(laravel.tick(&pool).await, 2);

    tokio::join!(laravel.work(), laravel.work());

    let publication = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(publication.normalized_up_to, 1);
    assert_eq!(publication.id, 1);
    assert_eq!(laravel.tick(&pool).await, 0);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn queue_worker_leaves_previous_publication_until_the_lock_is_released(pool: PgPool) {
    let laravel = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    let first = storage.normalization_publication().await.unwrap().unwrap();
    save_block(&storage, 2, true).await;

    let lock = storage.try_lock_normalizer().await.unwrap().unwrap();
    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    assert_eq!(
        storage.normalization_publication().await.unwrap(),
        Some(first)
    );
    lock.release().await.unwrap();

    assert_eq!(laravel.tick(&pool).await, 1);
    laravel.work().await;
    let second = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(second.normalized_up_to, 2);
    assert_eq!(
        second.rules_version,
        Some(briefly_searcher::normalizer::RULES_VERSION)
    );
    assert_ne!(second.id, first.id);
}

#[sqlx::test(migrations = false)]
async fn replacement_and_boundary_roll_back_together(pool: PgPool) {
    use briefly_searcher_normalizer::{Article, ArticleStatus, Normalized, Post};
    let _laravel = Laravel::new(&pool).await;
    let at = chrono::Utc::now();
    sqlx::query("INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES (1, '{}', 'test'), (2, '{}', 'test')")
        .execute(&pool).await.unwrap();
    let storage = Storage::from_pool(pool.clone());
    let mut result = Normalized {
        articles: vec![Article {
            id: 1,
            title: None,
            search_text: "Первый".into(),
            status: ArticleStatus::Single,
            declared_parts: None,
            published_at: at,
        }],
        posts: vec![Post {
            message_id: 1,
            article_id: 1,
            part_no: None,
            text: "Первый".into(),
            published_at: at,
            forwarded_from: Some("Канал".into()),
        }],
    };
    storage
        .replace_versioned_normalized(&result, 1, at, 10, 1)
        .await
        .unwrap();
    result.articles[0].id = 2;
    result.posts[0].message_id = 2;
    result.posts[0].article_id = 999; // FK: вставка постов падает после вставки статей.
    assert!(
        storage
            .replace_versioned_normalized(&result, 2, at, 20, 1)
            .await
            .is_err()
    );
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM articles")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids, [1]);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT message_id FROM posts")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids, [1]);
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        Some(1)
    );
    result.posts[0].article_id = 2;
    result.posts[0].part_no = Some(1);
    result.articles[0].declared_parts = Some(2);
    storage
        .replace_versioned_normalized(&result, 2, at, 20, 1)
        .await
        .unwrap();
    let row: (i64, Option<i32>, Option<String>) =
        sqlx::query_as("SELECT message_id, part_no, forwarded_from FROM posts")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (2, Some(1), Some("Канал".into())));
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        Some(2)
    );
    storage
        .replace_versioned_normalized(
            &Normalized {
                articles: vec![],
                posts: vec![],
            },
            2,
            at,
            0,
            2,
        )
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM articles")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        Some(2)
    );
}

#[sqlx::test(migrations = false)]
async fn malformed_block_keeps_the_previous_publication_until_it_can_be_retried(pool: PgPool) {
    let app = Laravel::new(&pool).await;
    let storage = Storage::from_pool(pool.clone());
    save_block(&storage, 1, true).await;
    assert_eq!(app.tick(&pool).await, 1);
    app.work().await;
    let first = storage.normalization_publication().await.unwrap().unwrap();

    let payload = serde_json::json!({});
    storage
        .finish_pass(
            &[RawMessage {
                message_id: 2,
                payload: &payload,
                payload_schema: "t.me/s html v1",
            }],
            Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(app.tick(&pool).await, 1);
    app.work().await;
    assert_eq!(
        storage.normalization_publication().await.unwrap(),
        Some(first)
    );
    let state = storage.normalizer_state().await.unwrap();
    assert!(state.last_error.unwrap().contains("блок 2"));
    assert!(state.last_error_at.is_some());

    sqlx::query("DELETE FROM raw_posts WHERE message_id = 2")
        .execute(&pool)
        .await
        .unwrap();
    save_block(&storage, 2, true).await;
    assert_eq!(app.tick(&pool).await, 1);
    app.work().await;
    assert_eq!(
        storage
            .normalization_publication()
            .await
            .unwrap()
            .unwrap()
            .normalized_up_to,
        2
    );
}
