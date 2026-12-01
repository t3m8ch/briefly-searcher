//! HTTP-сводка Laravel над PostgreSQL.

use briefly_searcher::laravel_admin::AdminWeb;
use briefly_searcher_storage::{RawMessage, Storage};
use chrono::Utc;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use sqlx::{ConnectOptions, PgPool};

fn app(pool: &PgPool) -> laravel::Application {
    laravel::Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env(
            "DATABASE_URL",
            pool.connect_options().to_url_lossy().to_string(),
        )
        .with_env("REQUEST_DELAY_SECS", "240")
        .with_env("POLL_INTERVAL_SECS", "600")
        .with_providers(|providers| {
            providers.add(AdminWeb);
        })
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .create()
}

async fn migrate(app: &laravel::Application) {
    app.command("migrate --force").await.assert_successful();
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn page_polls_the_html_summary_using_local_htmx(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    app.get("/")
        .await
        .assert_ok()
        .assert_see_html(r#"<script src="/htmx.min.js"></script>"#)
        .assert_see_html(r#"hx-get="/status""#)
        .assert_see_html(r#"hx-swap="innerHTML settle:0ms""#)
        .assert_see("загрузка ещё не начиналась");
    app.get("/htmx.min.js")
        .await
        .assert_ok()
        .assert_header_contains("content-type", "javascript")
        .assert_see("2.0.11");
    app.get("/status")
        .header("HX-Request", "true")
        .await
        .assert_ok()
        .assert_header_contains("content-type", "text/html")
        .assert_see("загрузка ещё не начиналась")
        .assert_dont_see_html("<html")
        .assert_dont_see_html("<script");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn only_loopback_clients_with_loopback_hosts_can_read_admin(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    for host in ["localhost:3000", "127.0.0.1:3000", "[::1]:3000"] {
        app.get("/status").header("Host", host).await.assert_ok();
    }
    for url in ["/", "/status", "/htmx.min.js"] {
        app.get(url)
            .header("Host", "external.example")
            .header("X-Forwarded-Host", "localhost")
            .await
            .assert_forbidden();
    }
    app.get("/status")
        .header("Host", "localhost")
        .with_ip([192, 0, 2, 10])
        .header("X-Forwarded-For", "127.0.0.1")
        .await
        .assert_forbidden();
    use laravel::http::Method;
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        for path in ["/", "/status"] {
            app.request(method.clone(), path).await.assert_status(405);
        }
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn failed_refresh_returns_5xx_instead_of_replacing_the_previous_summary(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    app.get("/")
        .await
        .assert_ok()
        .assert_see_html(r#"hx-get="/status""#);
    sqlx::query("ALTER TABLE worker_state RENAME TO unavailable_worker_state")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .header("HX-Request", "true")
        .await
        .assert_server_error()
        .assert_dont_see("загрузка ещё не начиналась")
        .assert_dont_see("worker_state");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn an_old_request_is_not_a_stall_during_a_normal_pause_or_flood_wait(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    sqlx::query("INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES (20, '{}', 'test'), (42, '{}', 'test')")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE worker_state SET last_heartbeat_at = now() - interval '3 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE ingestion_state SET newest_fetched_id = 20,
        last_successful_request_at = now() - interval '3 minutes',
        last_request_at = now() - interval '3 minutes'",
    )
    .execute(&pool)
    .await
    .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("проход за новыми дошёл до ID 42")
        .assert_see("пауза между запросами")
        .assert_dont_see("не отвечает");
    sqlx::query("UPDATE ingestion_state SET flood_wait_until = now() + interval '10 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("пауза Telegram")
        .assert_see("Закончится пауза Telegram (FLOOD_WAIT)")
        .assert_dont_see("не отвечает");
    sqlx::query("UPDATE ingestion_state SET newest_fetched_id = 42, flood_wait_until = NULL")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("пауза между проходами")
        .assert_dont_see("не отвечает");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn queue_and_normalizer_errors_are_escaped_and_stop_looking_current_after_success(
    pool: PgPool,
) {
    let app = app(&pool);
    migrate(&app).await;
    sqlx::query(
        r#"INSERT INTO failed_jobs (job_id, connection, queue, payload, error, failed_at)
           VALUES ('feed', 'database', 'default', '{"job":"FetchFeedChunk"}', '<feed-error>', now() - interval '90 seconds'),
                  ('other', 'database', 'default', '{"job":"OtherJob"}', 'unrelated error', now())"#,
    )
    .execute(&pool).await.unwrap();
    sqlx::query("UPDATE normalizer_state SET last_error = '<normalize-error>', last_error_at = now() - interval '90 seconds'")
        .execute(&pool).await.unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("ошибка загрузки")
        .assert_see_html("&lt;feed-error&gt;")
        .assert_see_html("&lt;normalize-error&gt;")
        .assert_dont_see_html("<feed-error>")
        .assert_dont_see_html("<normalize-error>")
        .assert_dont_see("unrelated error");
    sqlx::query("UPDATE ingestion_state SET last_successful_request_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE normalizer_state SET normalized_up_to = 42, last_recalculation_started_at = now(), last_recalculation_duration_ms = 8")
        .execute(&pool).await.unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("после неё были успешные запросы")
        .assert_dont_see("ошибка загрузки")
        .assert_dont_see("normalize-error");
}

#[sqlx::test(migrations = false)]
async fn normalization_worker_timeout_is_visible_until_successful_publication(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    let storage = Storage::from_pool(pool.clone());
    let result = briefly_searcher_normalizer::Normalized {
        posts: vec![],
        articles: vec![],
    };
    let started = Utc::now() - chrono::TimeDelta::minutes(2);
    storage
        .replace_versioned_normalized(&result, 42, started, 1, 1)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO failed_jobs (job_id, connection, queue, payload, error, failed_at)
           VALUES ('normalizer', 'database', 'default', '{"job":"NormalizeArticles"}',
                   'the job ran longer than its timeout of 75s <worker>', clock_timestamp() AT TIME ZONE 'UTC')"#,
    ).execute(&pool).await.unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("Последняя ошибка нормализатора")
        .assert_see_html("timeout of 75s &lt;worker&gt;");

    // Пересчёт, начатый ещё до отказа другой задачи, может его разрешить публикацией.
    storage
        .replace_versioned_normalized(&result, 42, started, 1, 1)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_dont_see("timeout of 75s");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn a_publication_is_fresh_only_when_its_boundary_and_rules_are_current(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    sqlx::query("UPDATE ingestion_state SET newest_fetched_id = 42")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("Результата ещё нет")
        .assert_dont_see("Опубликован свежий результат");
    sqlx::query("UPDATE normalizer_state SET normalized_up_to = 42, last_recalculation_started_at = now(), last_recalculation_duration_ms = 8")
        .execute(&pool).await.unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("Опубликованный результат требует пересчёта");
    sqlx::query("UPDATE normalizer_state SET rules_version = $1")
        .bind(briefly_searcher::normalizer::RULES_VERSION)
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see_html(r#"<span class="t-label">normalized_up_to:</span><span>42</span>"#)
        .assert_see("Опубликован свежий результат");
    sqlx::query("UPDATE ingestion_state SET newest_fetched_id = 50")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("Опубликованный результат требует пересчёта")
        .assert_dont_see("Опубликован свежий результат");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn queued_work_is_distinct_from_a_worker_processing_a_chunk(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    sqlx::query(
        r#"INSERT INTO jobs (queue, payload, available_at, created_at)
           VALUES ('default', '{"job":"FetchFeedChunk"}', now(), now())"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("задача в очереди");
    sqlx::query("UPDATE jobs SET reserved_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("задача выполняется");
    sqlx::query("UPDATE jobs SET reserved_at = now() - interval '5 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    app.get("/status")
        .await
        .assert_ok()
        .assert_see("задача в очереди")
        .assert_dont_see("задача выполняется");
}

#[sqlx::test(migrations = false)]
async fn summary_limits_incomplete_articles_and_orders_their_parts(pool: PgPool) {
    migrate(&app(&pool)).await;
    sqlx::query("INSERT INTO raw_posts (message_id, payload, payload_schema) SELECT id, '{}', 'test' FROM generate_series(1, 100) id").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO articles (id, title, search_text, status, published_at) SELECT id, 'Материал', 'Текст', 'incomplete', '2026-11-14T00:00:00Z'::timestamptz FROM generate_series(1, 21) id").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO posts (message_id, article_id, part_no, text, published_at) VALUES (21, 21, 3, 'Третья', now()), (22, 21, 1, 'Первая', now())").execute(&pool).await.unwrap();
    let summary = Storage::from_pool(pool)
        .laravel_admin_summary()
        .await
        .unwrap()
        .common;
    assert_eq!(summary.incomplete_articles_count, 21);
    assert_eq!(summary.incomplete_articles.0.len(), 20);
    assert_eq!(summary.incomplete_articles.0[0].id, 21);
    assert_eq!(summary.incomplete_articles.0[19].id, 2);
    assert_eq!(summary.incomplete_articles.0[0].part_ids, [22, 21]);
    assert_eq!(summary.posts_count, 2);
}

#[sqlx::test(migrations = false)]
async fn summary_counts_only_blocks_in_published_normalization(pool: PgPool) {
    migrate(&app(&pool)).await;
    let storage = Storage::from_pool(pool);
    let payload = serde_json::json!({});
    let messages: Vec<_> = (1..=5)
        .map(|message_id| RawMessage {
            message_id,
            payload: &payload,
            payload_schema: "test",
        })
        .collect();
    storage
        .finish_pass(&messages[..4], Utc::now())
        .await
        .unwrap();
    storage.save_page(&messages[4..], Utc::now()).await.unwrap();
    let at = "2026-11-14T01:00:00Z".parse().unwrap();
    let result = briefly_searcher_normalizer::Normalized {
        posts: vec![],
        articles: vec![],
    };
    storage
        .replace_versioned_normalized(&result, 3, at, 42, 1)
        .await
        .unwrap();
    let summary = storage.laravel_admin_summary().await.unwrap().common;
    assert_eq!(summary.normalized_up_to, Some(3));
    assert_eq!(summary.posts_count, 0);
    assert_eq!(summary.excluded_blocks_count, 3);
    assert_eq!(summary.single_articles_count, 0);
    assert_eq!(summary.complete_articles_count, 0);
    assert_eq!(summary.incomplete_articles_count, 0);
    assert_eq!(summary.normalizer_recalculation_started_at, Some(at));
    assert!(summary.normalizer_recalculation_duration_ms.unwrap() >= 42);
    assert!(summary.incomplete_articles.0.is_empty());
}

#[sqlx::test(migrations = false)]
async fn admin_links_all_saved_parts_without_exposing_the_telegram_session(pool: PgPool) {
    let app = app(&pool);
    migrate(&app).await;
    sqlx::query("INSERT INTO telegram_session (session) VALUES ('SECRET-SESSION-7f3a')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES (101, '{}', 'test'), (103, '{}', 'test')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO articles (id, title, search_text, status, published_at) VALUES (101, '<b>Материал</b>', 'Текст', 'incomplete', now())")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO posts (message_id, article_id, part_no, text, published_at) VALUES (101, 101, 1, 'Первая', now()), (103, 101, 3, 'Третья', now())")
        .execute(&pool).await.unwrap();
    for path in ["/", "/status"] {
        app.get(path)
            .await
            .assert_ok()
            .assert_see_html("&lt;b&gt;Материал&lt;/b&gt;")
            .assert_see_html(r#"href="https://t.me/brieflyru/101""#)
            .assert_see_html(r#"href="https://t.me/brieflyru/103""#)
            .assert_dont_see("SECRET-SESSION-7f3a")
            .assert_dont_see("telegram_session");
    }
}
