//! Веб-админка: HTTP-запросы к роутеру над тестовой БД с подготовленным состоянием.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use briefly_searcher::web;
use briefly_searcher_normalizer::{Article, ArticleStatus, Normalized, Post};
use briefly_searcher_storage::Storage;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use sqlx::PgPool;
use tower::ServiceExt;

/// Ответ роутера на `GET uri` с `Host` loopback-адреса по умолчанию.
async fn get(pool: &PgPool, uri: &str) -> (StatusCode, String) {
    request(
        pool,
        Request::get(uri).header(header::HOST, "127.0.0.1:3000"),
    )
    .await
}

async fn request(pool: &PgPool, request: axum::http::request::Builder) -> (StatusCode, String) {
    let response = send(pool, request).await;
    let status = response.status();
    (status, body_text(response).await)
}

async fn send(pool: &PgPool, request: axum::http::request::Builder) -> Response {
    let app = web::router(Storage::from_pool(pool.clone()), "brieflyru".into())
        .await
        .unwrap();
    send_to(app, request).await
}

async fn send_to(app: axum::Router, request: axum::http::request::Builder) -> Response {
    app.oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn body_text(response: Response) -> String {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(body.to_vec()).unwrap()
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_telegram_pause_deadline(pool: PgPool) {
    sqlx::query!("UPDATE worker_state SET last_heartbeat_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query!("UPDATE ingestion_state SET flood_wait_until = '2099-01-02 03:04:05Z'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = get(&pool, "/status").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("пауза Telegram"), "{body}");
    assert!(
        body.contains(r#"<time datetime="2099-01-02T03:04:05Z">2099-01-02 03:04:05 UTC</time>"#),
        "{body}"
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_error_text_time_and_next_attempt(pool: PgPool) {
    sqlx::query!(
        "UPDATE worker_state SET last_heartbeat_at = now(),
             last_error = 'Telegram: <b>timeout</b>',
             last_error_at = '2026-09-27 03:00:00Z',
             next_attempt_at = '2099-01-02 03:04:05Z'"
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!("UPDATE ingestion_state SET last_successful_request_at = '2026-09-27 02:59:00Z'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = get(&pool, "/status").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("ошибка, ждёт повтора"), "{body}");
    // Текст ошибки экранирован: HTML из него не исполняется.
    assert!(
        body.contains("Telegram: &#60;b&#62;timeout&#60;/b&#62;"),
        "{body}"
    );
    assert!(!body.contains("<b>timeout"), "{body}");
    assert!(
        body.contains(r#"<time datetime="2026-09-27T03:00:00Z">"#),
        "{body}"
    );
    assert!(body.contains("Следующая попытка запроса"), "{body}");
    assert!(
        body.contains(r#"<time datetime="2099-01-02T03:04:05Z">"#),
        "{body}"
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_past_error_as_resolved(pool: PgPool) {
    sqlx::query!(
        "UPDATE worker_state SET last_heartbeat_at = now(),
             last_error = 'connection reset by peer',
             last_error_at = now() - interval '7 hours',
             next_attempt_at = now() - interval '7 hours' + interval '1 minute'"
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query!("UPDATE ingestion_state SET last_successful_request_at = now()")
        .execute(&pool)
        .await
        .unwrap();

    let (_, body) = get(&pool, "/status").await;

    assert!(body.contains("работает"), "{body}");
    assert!(body.contains("после неё были успешные запросы"), "{body}");
    assert!(body.contains("connection reset by peer"), "{body}");
    assert!(!body.contains("Следующая попытка"), "{body}");
}

/// Сохраняет сообщения с данными ID, как это сделал бы загрузчик.
async fn insert_messages(pool: &PgPool, ids: &[i64]) {
    for &id in ids {
        sqlx::query!(
            "INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES ($1, '{}', 'test')",
            id
        )
        .execute(pool)
        .await
        .unwrap();
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_how_far_first_pass_reached(pool: PgPool) {
    insert_messages(&pool, &[43_870, 43_869, 21_384]).await;

    let (_, body) = get(&pool, "/status").await;

    assert!(body.contains("Первый проход:"), "{body}");
    assert!(body.contains("дошёл до ID 21\u{a0}384"), "{body}");
    assert!(body.contains("3 сообщения"), "{body}");
    assert!(
        body.contains("newest_fetched_id:</span><span class=\"t-dim\">NULL"),
        "{body}"
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_loaded_history_and_newest_fetched_id(pool: PgPool) {
    insert_messages(&pool, &[1, 2, 43_870]).await;
    sqlx::query!("UPDATE ingestion_state SET newest_fetched_id = 43870")
        .execute(&pool)
        .await
        .unwrap();

    let (_, body) = get(&pool, "/status").await;

    assert!(body.contains("загружена до ID 43\u{a0}870"), "{body}");
    assert!(body.contains("незавершённого прохода нет"), "{body}");
    assert!(
        body.contains("newest_fetched_id:</span><span>43\u{a0}870"),
        "{body}"
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_how_far_pass_for_new_messages_reached(pool: PgPool) {
    insert_messages(&pool, &[1, 2, 43_870, 43_905, 43_990]).await;
    sqlx::query!("UPDATE ingestion_state SET newest_fetched_id = 43870")
        .execute(&pool)
        .await
        .unwrap();

    let (_, body) = get(&pool, "/status").await;

    assert!(body.contains("загружена до ID 43\u{a0}870"), "{body}");
    // min(message_id) среди строк новее newest_fetched_id, а не среди всех.
    assert!(
        body.contains("проход за новыми дошёл до ID 43\u{a0}905"),
        "{body}"
    );
    assert!(body.contains("5 сообщений"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_heartbeat_and_last_successful_request(pool: PgPool) {
    sqlx::query!("UPDATE worker_state SET last_heartbeat_at = now() - interval '4 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query!("UPDATE ingestion_state SET last_successful_request_at = '2026-09-27 03:00:00Z'")
        .execute(&pool)
        .await
        .unwrap();

    let (_, body) = get(&pool, "/status").await;

    assert!(body.contains("работает"), "{body}");
    assert!(body.contains("Heartbeat загрузчика"), "{body}");
    assert!(body.contains("4 с назад"), "{body}");
    assert!(body.contains("Успешный запрос к Telegram"), "{body}");
    assert!(
        body.contains(r#"<time datetime="2026-09-27T03:00:00Z">"#),
        "{body}"
    );
    // Полный объём истории неизвестен, «43 000+» знаменателем не служит.
    assert!(!body.contains("43 000"), "{body}");
    assert!(!body.contains('%'), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_shows_silent_loader_even_during_pause(pool: PgPool) {
    sqlx::query!("UPDATE worker_state SET last_heartbeat_at = now() - interval '6 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query!("UPDATE ingestion_state SET flood_wait_until = now() + interval '38 minutes'")
        .execute(&pool)
        .await
        .unwrap();

    let (_, body) = get(&pool, "/status").await;

    assert!(
        body.contains("loader — <span class=\"t-bad\">не отвечает"),
        "{body}"
    );
    assert!(body.contains("с тех пор загрузчик молчит"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_on_fresh_database_says_loader_never_ran(pool: PgPool) {
    let (status, body) = get(&pool, "/status").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("ещё не запускался"), "{body}");
    assert!(body.contains("не начата"), "{body}");
    assert!(body.contains("0 сообщений"), "{body}");
    assert!(body.contains("событий ещё не было"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn page_contains_summary_and_polls_status(pool: PgPool) {
    sqlx::query!("UPDATE ingestion_state SET flood_wait_until = '2099-01-02 03:04:05Z'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = get(&pool, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("<!doctype html>"), "{body}");
    // Сводка уже на странице — тот же блок, что отдаёт /status.
    assert!(
        body.contains(r#"<time datetime="2099-01-02T03:04:05Z">"#),
        "{body}"
    );
    assert!(body.contains(r#"hx-get="/status""#), "{body}");
    // Пока на странице выделен текст, опрос пропускается, чтобы не сбросить выделение.
    assert!(
        body.contains(r#"hx-trigger="every 1s [nothingSelected()]""#),
        "{body}"
    );
    assert!(body.contains("function nothingSelected()"), "{body}");
    // Settle без задержки: время переводится в пояс браузера до отрисовки кадра.
    assert!(body.contains(r#"hx-swap="innerHTML settle:0ms""#), "{body}");
    assert!(
        body.contains(r#"<script src="/htmx.min.js"></script>"#),
        "{body}"
    );
    // Никаких сторонних скриптов и стилей (CDN).
    assert!(
        !body.contains("http://") && !body.contains("https://"),
        "{body}"
    );
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn server_serves_its_own_htmx(pool: PgPool) {
    let response = send(
        &pool,
        Request::get("/htmx.min.js").header(header::HOST, "localhost:3000"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert!(body_text(response).await.contains(r#"version:"2.0.11""#));
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn requests_to_loopback_hosts_are_served(pool: PgPool) {
    for host in [
        "localhost",
        "localhost:3000",
        "127.0.0.1:3000",
        "127.0.0.2",
        "[::1]:3000",
    ] {
        let (status, _) = request(&pool, Request::get("/status").header(header::HOST, host)).await;
        assert_eq!(status, StatusCode::OK, "Host: {host}");
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn requests_to_foreign_hosts_are_rejected(pool: PgPool) {
    // Защита от DNS rebinding: чужое имя, указывающее на 127.0.0.1, не проходит.
    for host in [
        "evil.example",
        "evil.example:3000",
        "localhost.evil.example",
        "10.0.0.1:3000",
    ] {
        for uri in ["/", "/status", "/htmx.min.js"] {
            let (status, body) = request(&pool, Request::get(uri).header(header::HOST, host)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "Host: {host}, {uri}");
            assert!(!body.contains("briefly-searcher loader"), "{body}");
        }
    }

    let (status, _) = request(&pool, Request::get("/status")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "без Host");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn telegram_session_never_appears_on_page(pool: PgPool) {
    sqlx::query!("INSERT INTO telegram_session (session) VALUES ('SECRET-SESSION-7f3a')")
        .execute(&pool)
        .await
        .unwrap();

    for uri in ["/", "/status"] {
        let (status, body) = get(&pool, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("SECRET-SESSION-7f3a"), "{uri}: {body}");
        assert!(!body.contains("telegram_session"), "{uri}: {body}");
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn admin_has_no_mutating_routes(pool: PgPool) {
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        for uri in ["/", "/status"] {
            let (status, _) = request(
                &pool,
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:3000"),
            )
            .await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
        }
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn normalizer_before_first_recalculation_has_no_result(pool: PgPool) {
    for uri in ["/", "/status"] {
        let (status, body) = get(&pool, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Нормализатор"), "{body}");
        assert!(body.contains("Результата ещё нет"), "{body}");
        assert!(body.contains("Heartbeat нормализатора"), "{body}");
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn first_normalization_error_keeps_boundary_diagnostics_visible(pool: PgPool) {
    sqlx::query("UPDATE ingestion_state SET newest_fetched_id = 100")
        .execute(&pool)
        .await
        .unwrap();
    Storage::from_pool(pool.clone())
        .record_normalizer_error("неизвестная схема", "2026-11-14T01:00:00Z".parse().unwrap())
        .await
        .unwrap();
    let (_, body) = get(&pool, "/status").await;
    assert!(body.contains("Результата ещё нет"), "{body}");
    assert!(
        body.contains("normalized_up_to:</span><span class=\"t-dim\">NULL"),
        "{body}"
    );
    assert!(body.contains("Отставание по ID:</span><span>100"), "{body}");
    assert!(body.contains("неизвестная схема"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn normalizer_shows_published_counts_and_recalculation(pool: PgPool) {
    insert_messages(&pool, &[1, 2, 3, 4, 5, 8, 10]).await;
    sqlx::query("UPDATE ingestion_state SET newest_fetched_id = 8")
        .execute(&pool)
        .await
        .unwrap();
    use briefly_searcher_telegram::{MessageKind, ParsedMessage};
    let at = "2026-11-14T01:00:00Z".parse().unwrap();
    let input: Vec<_> = [
        (1, "Отдельная публикация"),
        (2, "Полная статья. Часть 1/2.\nПервый текст"),
        (3, "Полная статья. Часть 2/2.\nВторой текст"),
        (4, "Неполная статья. Часть 1/3.\nПервый текст"),
        (5, ""),
    ]
    .into_iter()
    .map(|(id, text)| ParsedMessage {
        id,
        published_at: at,
        kind: MessageKind::Text,
        album_ids: vec![],
        text: text.into(),
        reply_to: None,
        forwarded_from: None,
    })
    .collect();
    let result = briefly_searcher_normalizer::normalize(&input);
    let storage = Storage::from_pool(pool.clone());
    storage
        .replace_normalized(&result, Some(5), at, 2500)
        .await
        .unwrap();
    storage
        .record_normalizer_heartbeat("2026-11-14T01:02:03Z".parse().unwrap())
        .await
        .unwrap();
    for uri in ["/", "/status"] {
        let (status, body) = get(&pool, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Длительность:</span><span>"), "{body}");
        assert!(body.contains(" мс</span>"), "{body}");
        for text in [
            "normalized_up_to:</span><span>5",
            "Отставание по ID:</span><span>3",
            "Посты:</span><span>4",
            "single: 1",
            "complete: 1",
            "incomplete: 1",
            "Не стали постами:</span><span>1",
        ] {
            assert!(body.contains(text), "missing {text}: {body}");
        }
        assert!(!body.contains("Результата ещё нет"), "{body}");
        assert!(body.contains("datetime=\"2026-11-14T01:00:00Z\""), "{body}");
        assert!(body.contains("datetime=\"2026-11-14T01:02:03Z\""), "{body}");
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn normalizer_error_is_escaped_and_keeps_previous_result(pool: PgPool) {
    sqlx::query("UPDATE normalizer_state SET last_recalculation_started_at = '2026-11-14 00:00:00Z', last_recalculation_duration_ms = 15").execute(&pool).await.unwrap();
    Storage::from_pool(pool.clone())
        .record_normalizer_error(
            "ошибка <script>bad()</script>",
            "2026-11-14T01:02:03Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let (_, body) = get(&pool, "/status").await;
    assert!(
        body.contains("ошибка &#60;script&#62;bad()&#60;/script&#62;"),
        "{body}"
    );
    assert!(!body.contains("<script>bad()"), "{body}");
    assert!(body.contains("datetime=\"2026-11-14T01:02:03Z\""), "{body}");
    assert!(body.contains("15 мс"), "{body}");
    assert!(!body.contains("Результата ещё нет"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn normalizer_links_all_parts_of_incomplete_article(pool: PgPool) {
    insert_messages(&pool, &[101, 103]).await;
    sqlx::query("INSERT INTO articles (id, title, search_text, status, published_at) VALUES (101, '<b>Материал</b>', 'Текст', 'incomplete', now())").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO posts (message_id, article_id, part_no, text, published_at) VALUES (101, 101, 1, 'Первая', now()), (103, 101, 3, 'Третья', now())").execute(&pool).await.unwrap();
    for uri in ["/", "/status"] {
        let (_, body) = get(&pool, uri).await;
        assert!(body.contains("&#60;b&#62;Материал&#60;/b&#62;"), "{body}");
        assert!(
            body.contains("href=\"https://t.me/brieflyru/101\""),
            "{body}"
        );
        assert!(
            body.contains("href=\"https://t.me/brieflyru/103\""),
            "{body}"
        );
    }
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn status_answers_5xx_when_storage_fails(pool: PgPool) {
    let app = web::router(Storage::from_pool(pool.clone()), "brieflyru".into())
        .await
        .unwrap();
    // Имитируем отказ БД после запуска. HTMX оставит на экране последние данные.
    pool.close().await;

    let response = send_to(
        app,
        Request::get("/status").header(header::HOST, "localhost"),
    )
    .await;
    let status = response.status();
    let body = body_text(response).await;

    assert!(status.is_server_error(), "{status}");
    assert!(!body.contains("briefly-searcher loader"), "{body}");
}

fn search_article(id: i64, text: &str) -> Article {
    Article {
        id,
        title: None,
        search_text: text.into(),
        status: ArticleStatus::Single,
        declared_parts: None,
        published_at: "2026-11-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
    }
}

async fn publish_search_fixture(pool: &PgPool, articles: Vec<Article>, posts: Vec<Post>) {
    Storage::from_pool(pool.clone())
        .replace_normalized(&Normalized { articles, posts }, None, Utc::now(), 0)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_finds_an_article_by_its_second_part_regardless_of_case(pool: PgPool) {
    insert_messages(&pool, &[101, 102]).await;
    let mut article = search_article(
        101,
        "Через пролив\n\nНачало рейса\n\nИз порта вышел ледокол <примечание>",
    );
    article.title = Some("Через пролив".into());
    article.status = ArticleStatus::Complete;
    article.declared_parts = Some(2);
    let posts = [
        (101, 1, "Начало рейса"),
        (102, 2, "Из порта вышел ледокол <примечание>"),
    ]
    .map(|(message_id, part_no, text)| Post {
        message_id,
        article_id: 101,
        part_no: Some(part_no),
        text: text.into(),
        published_at: article.published_at,
        forwarded_from: None,
    });
    publish_search_fixture(&pool, vec![article], Vec::from(posts)).await;

    let (status, body) = get(
        &pool,
        "/search?q=%D0%9B%D0%95%D0%94%D0%9E%D0%9A%D0%9E%D0%9B",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<a href="/articles/101">Через пролив</a>"#),
        "{body}"
    );
    let first = body
        .find(r#"href="https://t.me/brieflyru/101">Часть 1</a>"#)
        .expect(&body);
    let second = body
        .find(r#"href="https://t.me/brieflyru/102">Часть 2</a>"#)
        .expect(&body);
    assert!(first < second, "{body}");
    assert!(body.contains("2026-11-01"), "{body}");

    let (status, body) = get(&pool, "/articles/101").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"<h1>Через пролив</h1>"#), "{body}");
    assert!(
        body.contains("Начало рейса\n\nИз порта вышел ледокол &#60;примечание&#62;"),
        "{body}"
    );
    assert!(!body.contains("Через пролив\n\nНачало рейса"), "{body}");
    assert_eq!(get(&pool, "/articles/999").await.0, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_requires_all_words_and_ranks_matches_instead_of_sorting_by_id(pool: PgPool) {
    insert_messages(&pool, &[201, 202, 203]).await;
    publish_search_fixture(
        &pool,
        vec![
            search_article(
                201,
                "icebreaker made a routine voyage and met several vessels outside the port",
            ),
            search_article(202, "port icebreaker"),
            search_article(203, "icebreaker"),
        ],
        vec![],
    )
    .await;
    let (status, body) = get(&pool, "/search?q=icebreaker%3A+port").await;
    assert_eq!(status, StatusCode::OK);
    let first = body.find("/articles/202").expect(&body);
    let second = body.find("/articles/201").expect(&body);
    assert!(first < second, "{body}");
    assert!(body.contains(">port icebreaker</a>"), "{body}");
    assert!(!body.contains("/articles/203"), "{body}");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_distinguishes_no_matches_from_an_empty_query(pool: PgPool) {
    insert_messages(&pool, &[301]).await;
    publish_search_fixture(&pool, vec![search_article(301, "icebreaker")], vec![]).await;
    let app = web::router(Storage::from_pool(pool), "brieflyru".into())
        .await
        .unwrap();
    for (uri, no_matches) in [("/search?q=unknown", true), ("/search?q=+", false)] {
        let response = send_to(
            app.clone(),
            Request::get(uri).header(header::HOST, "localhost"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_text(response).await;
        assert!(body.contains("<form"), "{body}");
        assert!(!body.contains("/articles/301"), "{body}");
        assert_eq!(body.contains("Ничего не найдено."), no_matches, "{body}");
    }
}
