//! Laravel scheduler и отдельный queue:work на PostgreSQL с записанной веб-лентой.

#[path = "../../telegram/tests/support/mod.rs"]
mod support;

use std::process::Stdio;
use std::time::Duration;

use axum::{Router, routing::get};
use briefly_searcher_storage::Storage;
use chrono::{TimeDelta, Utc};
use sqlx::{ConnectOptions, PgPool};
use support::{FeedServer, Reply, fixtures};
use tokio::{net::TcpListener, process::Command, sync::oneshot};

const TICK: &[&str] = &["schedule:run"];

struct Laravel {
    database_url: String,
    base_url: String,
}

impl Laravel {
    fn new(pool: &PgPool, base_url: String) -> Self {
        // Используем отдельную БД, созданную #[sqlx::test], и передаём её URL детям.
        Self {
            database_url: pool.connect_options().to_url_lossy().to_string(),
            base_url,
        }
    }

    async fn migrate(&self) {
        self.run(&["migrate", "--force"]).await;
    }

    async fn run(&self, args: &[&str]) {
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            Command::new(env!("CARGO_BIN_EXE_briefly-searcher-laravel"))
                .args(args)
                // Не читать .env разработчика.
                .current_dir("/")
                .env_clear()
                .env(
                    "APP_KEY",
                    "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                )
                .env("DATABASE_URL", &self.database_url)
                .env("TELEGRAM_CHANNEL", support::CHANNEL)
                .env("TELEGRAM_FEED_BASE_URL", &self.base_url)
                .env("REQUEST_DELAY_SECS", "0")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap_or_else(|_| panic!("Laravel {args:?} не завершился вовремя"))
        .unwrap();
        assert!(
            output.status.success(),
            "Laravel {args:?} завершился с {}:\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    async fn work(&self) {
        self.run(&["queue:work", "database", "--stop-when-empty"])
            .await;
    }

    async fn assert_queue_drained(&self, pool: &PgPool) {
        assert_eq!(count(pool, "SELECT count(*) FROM jobs").await, 0);
        let failures: Vec<String> = sqlx::query_scalar("SELECT error FROM failed_jobs")
            .fetch_all(pool)
            .await
            .unwrap();
        assert!(failures.is_empty(), "ошибки задач: {failures:?}");
    }
}

async fn count(pool: &PgPool, query: &'static str) -> i64 {
    sqlx::query_scalar(query).fetch_one(pool).await.unwrap()
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn scheduler_queues_a_job_that_a_separate_worker_uses_to_save_a_bounded_chunk(pool: PgPool) {
    let server = FeedServer::start([
        (None, Reply::page(fixtures::BEFORE_30)),
        (Some(10), Reply::page(fixtures::BEFORE_10)),
        (Some(1), Reply::page(fixtures::BEFORE_1)),
    ])
    .await;
    let laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    laravel.run(TICK).await;

    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM raw_posts").await, 0);
    assert!(server.queries().is_empty());

    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert_eq!(server.queries(), [None, Some("before=10".to_owned())]);
    let ids = sqlx::query_scalar::<_, i64>("SELECT message_id FROM raw_posts ORDER BY message_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        ids,
        [1, 8, 9].into_iter().chain(10..=29).collect::<Vec<_>>()
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn repeated_job_keeps_the_first_saved_payload(pool: PgPool) {
    let first = FeedServer::start([
        (None, Reply::page(fixtures::BEFORE_5)),
        (Some(1), Reply::page(fixtures::BEFORE_1)),
    ])
    .await;
    let laravel = Laravel::new(&pool, first.base_url());
    laravel.migrate().await;
    laravel.run(TICK).await;
    laravel.work().await;
    laravel.assert_queue_drained(&pool).await;

    let payload = async || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT payload->>'html', payload_schema FROM raw_posts WHERE message_id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let original = payload().await;
    assert!(original.0.contains("Channel created"));
    assert_eq!(original.1, "t.me/s html v1");

    let edited_page = fixtures::BEFORE_5.replace("Channel created", "Edited since first fetch");
    let edited = FeedServer::start([
        (None, Reply::page(&edited_page)),
        (Some(1), Reply::page(fixtures::BEFORE_1)),
    ])
    .await;
    let laravel = Laravel::new(&pool, edited.base_url());
    laravel.run(TICK).await;
    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert_eq!(edited.queries(), [None, Some("before=1".to_owned())]);
    assert_eq!(payload().await, original);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn second_worker_does_not_fetch_while_first_job_holds_loader_lock(pool: PgPool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first = Laravel::new(&pool, format!("http://{}", listener.local_addr().unwrap()));
    let (requested, request_seen) = oneshot::channel();
    let (respond, can_respond) = oneshot::channel();
    // Держим ответ первой задаче, пока другая задача не отработает в другом процессе.
    let reported = std::sync::Arc::new(std::sync::Mutex::new(Some((requested, can_respond))));
    let app = Router::new().route(
        "/s/brieflyru",
        get(move || async move {
            if let Some((requested, can_respond)) = { reported.lock().unwrap().take() } {
                requested.send(()).unwrap();
                can_respond.await.unwrap();
                Reply::page(fixtures::BEFORE_5)
            } else {
                Reply::page(fixtures::BEFORE_1)
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    first.migrate().await;
    first.run(TICK).await;
    let worker = tokio::spawn(async move {
        first.run(&["queue:work", "database", "--max-jobs=1"]).await;
    });
    tokio::time::timeout(Duration::from_secs(10), request_seen)
        .await
        .expect("первая задача не обратилась к ленте")
        .unwrap();

    let second_feed = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let second = Laravel::new(&pool, second_feed.base_url());
    second.run(TICK).await;
    second.work().await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    assert!(second_feed.queries().is_empty());

    respond.send(()).unwrap();
    worker.await.unwrap();
    server.abort();
    second.assert_queue_drained(&pool).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM raw_posts").await, 1);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn worker_does_not_fetch_before_saved_flood_wait_deadline(pool: PgPool) {
    let server = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    laravel.run(TICK).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    Storage::from_pool(pool.clone())
        .set_flood_wait_until(Utc::now() + TimeDelta::hours(1))
        .await
        .unwrap();

    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert!(server.queries().is_empty());
}
