//! Laravel scheduler и отдельный queue:work на PostgreSQL с записанной веб-лентой.

#[path = "../../telegram/tests/support/mod.rs"]
mod support;

mod cli;

use std::process::Output;
use std::time::Duration;

use axum::{Router, http::StatusCode, routing::get};
use briefly_searcher::laravel_admin::AdminWeb;
use briefly_searcher_storage::{RawMessage, Storage};
use chrono::{TimeDelta, Utc};
use laravel::testing::MakesHttpRequests;
use sqlx::PgPool;
use support::{FeedServer, Reply, fixtures};
use tokio::{net::TcpListener, process::Command, sync::oneshot};

const TICK: &[&str] = &["schedule:run"];

struct Laravel {
    pool: PgPool,
    base_url: String,
    poll_interval_secs: u32,
    request_delay_secs: u32,
}

impl Laravel {
    fn new(pool: &PgPool, base_url: String) -> Self {
        // Используем отдельную БД, созданную #[sqlx::test], и передаём её URL детям.
        Self {
            pool: pool.clone(),
            base_url,
            poll_interval_secs: 0,
            request_delay_secs: 0,
        }
    }

    async fn migrate(&self) {
        cli::install(&self.pool).await;
    }

    fn configured_command(&self) -> Command {
        let mut command = cli::command(&self.pool);
        command
            .env("TELEGRAM_CHANNEL", support::CHANNEL)
            .env("TELEGRAM_FEED_BASE_URL", &self.base_url)
            .env("POLL_INTERVAL_SECS", self.poll_interval_secs.to_string())
            .env("REQUEST_DELAY_SECS", self.request_delay_secs.to_string());
        command
    }

    async fn command(&self, args: &[&str]) -> Output {
        cli::output(self.configured_command(), args).await
    }

    async fn run(&self, args: &[&str]) {
        cli::run(self.configured_command(), args).await;
    }

    async fn tick(&self, pool: &PgPool) {
        self.run(TICK).await;
        // Нормализация проверяется отдельно, здесь работаем только с загрузкой.
        sqlx::query("DELETE FROM jobs WHERE payload::jsonb->>'job' = 'NormalizeArticles'")
            .execute(pool)
            .await
            .unwrap();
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
async fn scheduler_resumes_a_bounded_chunk_after_a_lost_job_and_worker_restart(pool: PgPool) {
    let server = FeedServer::start([
        (None, Reply::page(fixtures::BEFORE_30)),
        (Some(10), Reply::page(fixtures::BEFORE_10)),
        (Some(1), Reply::page(fixtures::BEFORE_1)),
    ])
    .await;
    let laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    laravel.tick(&pool).await;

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
    let storage = Storage::from_pool(pool.clone());
    let state = storage.pass_state().await.unwrap();
    assert_eq!(state.resume_before, Some(1));
    assert_eq!(state.newest_fetched_id, None);

    laravel.tick(&pool).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    sqlx::query("DELETE FROM jobs")
        .execute(&pool)
        .await
        .unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert_eq!(
        server.queries(),
        [None, Some("before=10".into()), Some("before=1".into())]
    );
    let state = storage.pass_state().await.unwrap();
    assert_eq!(state.resume_before, None);
    assert_eq!(state.newest_fetched_id, Some(29));

    let rows: Vec<(i64, serde_json::Value, String)> = sqlx::query_as(
        "SELECT message_id, payload, payload_schema FROM raw_posts ORDER BY message_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for (id, payload, schema) in &rows {
        assert_eq!(schema, "t.me/s html v1");
        assert!(
            payload["html"]
                .as_str()
                .unwrap()
                .contains(&format!("data-post=\"brieflyru/{id}\""))
        );
    }
    assert!(
        rows[0].1["html"]
            .as_str()
            .unwrap()
            .contains("Channel created")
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
    laravel.tick(&pool).await;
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
    laravel.tick(&pool).await;
    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert_eq!(edited.queries(), [None]);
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
    first.tick(&pool).await;
    let worker = tokio::spawn(async move {
        first.run(&["queue:work", "database", "--max-jobs=1"]).await;
    });
    tokio::time::timeout(Duration::from_secs(10), request_seen)
        .await
        .expect("первая задача не обратилась к ленте")
        .unwrap();

    let second_feed = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let second = Laravel::new(&pool, second_feed.base_url());
    second.tick(&pool).await;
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
    laravel.tick(&pool).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 1);
    Storage::from_pool(pool.clone())
        .set_flood_wait_until(Utc::now() + TimeDelta::hours(1))
        .await
        .unwrap();

    laravel.work().await;

    laravel.assert_queue_drained(&pool).await;
    assert!(server.queries().is_empty());
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn rate_limit_exits_successfully_and_blocks_scheduler_and_already_queued_job(pool: PgPool) {
    let limited = FeedServer::start([
        (None, Reply::page(fixtures::BEFORE_5)),
        (Some(1), Reply::status(StatusCode::TOO_MANY_REQUESTS)),
    ])
    .await;
    let laravel = Laravel::new(&pool, limited.base_url());
    laravel.migrate().await;
    // Вторая задача уже в очереди на момент ответа 429.
    laravel.tick(&pool).await;
    laravel.tick(&pool).await;
    laravel
        .run(&["queue:work", "database", "--max-jobs=1"])
        .await;
    let storage = Storage::from_pool(pool.clone());
    let until = storage.flood_wait_until().await.unwrap().unwrap();
    assert!(until > Utc::now() + TimeDelta::seconds(30));
    assert_eq!(storage.pass_state().await.unwrap().resume_before, Some(1));

    let next = FeedServer::start([(Some(1), Reply::page(fixtures::BEFORE_1))]).await;
    let laravel = Laravel::new(&pool, next.base_url());
    laravel.work().await;
    laravel.tick(&pool).await;
    laravel.assert_queue_drained(&pool).await;
    assert!(next.queries().is_empty());

    storage
        .set_flood_wait_until(Utc::now() - TimeDelta::seconds(1))
        .await
        .unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;
    laravel.assert_queue_drained(&pool).await;
    assert_eq!(next.queries(), [Some("before=1".into())]);
    assert_eq!(
        storage.pass_state().await.unwrap().newest_fetched_id,
        Some(1)
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn completed_pass_blocks_scheduler_and_stale_job_until_next_poll(pool: PgPool) {
    let server = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let mut laravel = Laravel::new(&pool, server.base_url());
    laravel.poll_interval_secs = 600;
    laravel.migrate().await;
    laravel.tick(&pool).await;
    laravel.tick(&pool).await;
    laravel.work().await;
    laravel.tick(&pool).await;
    laravel.assert_queue_drained(&pool).await;
    assert_eq!(server.queries(), [None]);

    // Пустой проход тоже опрашивается снова, когда истёк интервал.
    sqlx::query(
        "UPDATE ingestion_state SET last_successful_request_at = now() - interval '11 minutes',
                 last_pass_completed_at = now() - interval '11 minutes'",
    )
    .execute(&pool)
    .await
    .unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;
    laravel.assert_queue_drained(&pool).await;
    assert_eq!(server.queries(), [None, None]);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn poll_interval_starts_after_slow_pass_publication(pool: PgPool) {
    let server = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let mut laravel = Laravel::new(&pool, server.base_url());
    laravel.poll_interval_secs = 2;
    laravel.migrate().await;
    laravel.tick(&pool).await;
    sqlx::raw_sql(
        "CREATE FUNCTION delay_feed_finish() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_sleep(3); RETURN NEW; END $$;
         CREATE TRIGGER delay_feed_finish BEFORE UPDATE OF newest_fetched_id ON ingestion_state
         FOR EACH ROW EXECUTE FUNCTION delay_feed_finish();",
    )
    .execute(&pool)
    .await
    .unwrap();
    laravel.work().await;
    laravel.tick(&pool).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 0);
    assert_eq!(server.queries(), [None]);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn restarted_worker_respects_request_delay_across_chunks(pool: PgPool) {
    let server = FeedServer::start([
        (None, Reply::page(fixtures::BEFORE_30)),
        (Some(10), Reply::page(fixtures::BEFORE_10)),
        (Some(1), Reply::page(fixtures::BEFORE_1)),
    ])
    .await;
    let mut laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    laravel.tick(&pool).await;
    laravel.tick(&pool).await;
    laravel
        .run(&["queue:work", "database", "--max-jobs=1"])
        .await;

    laravel.request_delay_secs = 600;
    laravel.work().await;
    laravel.tick(&pool).await;
    laravel.assert_queue_drained(&pool).await;
    assert_eq!(server.queries(), [None, Some("before=10".into())]);
    assert_eq!(
        Storage::from_pool(pool)
            .pass_state()
            .await
            .unwrap()
            .resume_before,
        Some(1)
    );
}

#[sqlx::test(migrations = false)]
async fn legacy_pass_resumes_and_retries_the_last_page_after_boundary_rollback(pool: PgPool) {
    let old_migrator = sqlx::migrate::Migrator {
        migrations: briefly_searcher_storage::MIGRATOR
            .iter()
            .filter(|m| m.version <= 20261114000000)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old_migrator.run(&pool).await.unwrap();
    let storage = Storage::from_pool(pool.clone());
    // Записываем состояние незавершённого прохода на схеме прошлого релиза.
    let payload = serde_json::json!({});
    let blocks = |ids: std::ops::RangeInclusive<i64>| {
        ids.map(|message_id| RawMessage {
            message_id,
            payload: &payload,
            payload_schema: "test",
        })
        .collect::<Vec<_>>()
    };
    storage
        .finish_pass(&blocks(1..=1), Utc::now())
        .await
        .unwrap();
    storage
        .save_page(&blocks(10..=29), Utc::now())
        .await
        .unwrap();
    let legacy_state = storage.pass_state().await.unwrap();
    assert_eq!(legacy_state.newest_fetched_id, Some(1));
    assert_eq!(legacy_state.resume_before, Some(10));

    let server = FeedServer::start([(Some(10), Reply::page(fixtures::BEFORE_10))]).await;
    let laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    let app = laravel::Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("DATABASE_URL", cli::database_url(&pool))
        .with_providers(|providers| {
            providers.add(AdminWeb);
        })
        .create();
    // Сбой на UPDATE границы, после INSERT блоков последней страницы.
    sqlx::query("ALTER TABLE ingestion_state ADD CONSTRAINT reject_boundary CHECK (newest_fetched_id <> 29)")
        .execute(&pool).await.unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;
    assert_eq!(count(&pool, "SELECT count(*) FROM failed_jobs").await, 1);
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("ошибка загрузки")
        .assert_see("reject_boundary");
    assert_eq!(storage.pass_state().await.unwrap(), legacy_state);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM raw_posts WHERE message_id IN (8, 9)"
        )
        .await,
        0
    );

    sqlx::query("ALTER TABLE ingestion_state DROP CONSTRAINT reject_boundary")
        .execute(&pool)
        .await
        .unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;
    assert_eq!(
        server.queries(),
        [Some("before=10".into()), Some("before=10".into())]
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM failed_jobs").await, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM raw_posts WHERE message_id IN (8, 9)"
        )
        .await,
        2
    );
    let state = storage.pass_state().await.unwrap();
    assert_eq!(state.newest_fetched_id, Some(29));
    assert_eq!(state.resume_before, None);
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("после неё были успешные запросы")
        .assert_dont_see("ошибка загрузки");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn next_scheduler_tick_recovers_from_dispatch_failure(pool: PgPool) {
    let server = FeedServer::start([(None, Reply::page(fixtures::BEFORE_1))]).await;
    let laravel = Laravel::new(&pool, server.base_url());
    laravel.migrate().await;
    sqlx::query("ALTER TABLE jobs ADD CONSTRAINT reject_feed_job CHECK (payload::jsonb->>'job' <> 'FetchFeedChunk')")
        .execute(&pool).await.unwrap();
    let _ = laravel.command(TICK).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM jobs").await, 0);
    assert!(server.queries().is_empty());

    sqlx::query("ALTER TABLE jobs DROP CONSTRAINT reject_feed_job")
        .execute(&pool)
        .await
        .unwrap();
    laravel.tick(&pool).await;
    laravel.work().await;
    laravel.assert_queue_drained(&pool).await;
    assert_eq!(server.queries(), [None]);
}
