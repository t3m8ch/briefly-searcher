//! Периодический пересчёт и публикация результата отдельным воркером Laravel.

use std::{
    process::{Output, Stdio},
    time::Duration,
};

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
            Command::new(env!("CARGO_BIN_EXE_briefly-searcher-laravel"))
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
        // Ленту в этих тестах наполняет старый загрузчик, а не FetchFeedChunk.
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
    assert!(storage.article_for_reading(1).await.unwrap().is_none());

    laravel.work().await;
    assert_eq!(
        storage.normalizer_state().await.unwrap().normalized_up_to,
        Some(1)
    );
    assert!(storage.article_for_reading(1).await.unwrap().is_some());
    assert!(storage.article_for_reading(2).await.unwrap().is_none());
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
    assert!(storage.article_for_reading(1).await.unwrap().is_some());
    assert!(storage.article_for_reading(2).await.unwrap().is_none());
    let links = storage.article_part_links(&[1, 2]).await.unwrap();
    assert_eq!(
        links.iter().map(|link| link.message_id).collect::<Vec<_>>(),
        [1]
    );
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
async fn queue_worker_respects_lock_of_legacy_normalizer(pool: PgPool) {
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

    // Старый нормализатор может работать на БД после Laravel-миграции, не
    // зная о новых колонках. Тот же результат получает новый ID публикации.
    let before = storage
        .normalizer_state()
        .await
        .unwrap()
        .last_recalculation_started_at;
    let mut worker = Command::new(env!("CARGO_BIN_EXE_briefly-searcher"))
        .arg("normalizer")
        .current_dir("/")
        .env_clear()
        .env("DATABASE_URL", &laravel.0)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while storage
            .normalizer_state()
            .await
            .unwrap()
            .last_recalculation_started_at
            == before
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let legacy = storage.normalization_publication().await.unwrap().unwrap();
    assert_eq!(legacy.normalized_up_to, 2);
    assert_eq!(legacy.rules_version, None);
    assert_ne!(legacy.id, first.id);
    worker.kill().await.unwrap();
}
