//! Поиск на Laravel через HTTP над существующей схемой PostgreSQL.

use briefly_searcher::laravel_search::SearchWeb;
use laravel::testing::MakesHttpRequests;
use sqlx::{ConnectOptions, PgPool};

fn app(pool: &PgPool) -> laravel::Application {
    laravel::Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env(
            "DATABASE_URL",
            pool.connect_options().to_url_lossy().to_string(),
        )
        .with_providers(|providers| {
            providers.add(SearchWeb::new(true));
        })
        .create()
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_distinguishes_empty_query_and_no_matches(pool: PgPool) {
    let app = app(&pool);
    for uri in ["/search", "/search?q=++"] {
        app.get(uri)
            .await
            .assert_ok()
            .assert_see_html(r#"<form action="/search" method="get">"#)
            .assert_dont_see("Ничего не найдено.");
    }
    app.get("/search?q=unknown")
        .await
        .assert_ok()
        .assert_see("Ничего не найдено.");
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_keeps_tantivy_rank_and_requires_all_words(pool: PgPool) {
    seed_articles(
        &pool,
        &[
            (
                201,
                "icebreaker made a routine voyage and met several vessels outside the port",
            ),
            (202, "port icebreaker"),
            (203, "icebreaker"),
        ],
    )
    .await;
    let app = app(&pool);
    // Прогрев до первого запроса: опубликованной после старта статьи в снимке нет.
    app.boot().await.unwrap();
    seed_articles(&pool, &[(204, "port icebreaker")]).await;

    let response = app.get("/search?q=icebreaker%3A+port").await;
    let body = response.assert_ok().text();
    let first = body.find(r#"href="/articles/202""#).expect(&body);
    let second = body.find(r#"href="/articles/201""#).expect(&body);
    assert!(first < second, "{body}");
    assert!(!body.contains("/articles/203"), "{body}");
    assert!(!body.contains("/articles/204"), "{body}");
}

async fn seed_articles(pool: &PgPool, articles: &[(i64, &str)]) {
    for &(id, text) in articles {
        seed_raw_post(pool, id).await;
        sqlx::query(
            "INSERT INTO articles (id, search_text, status, published_at)
             VALUES ($1, $2, 'single', '2026-11-01T00:00:00Z')",
        )
        .bind(id)
        .bind(text)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn seed_raw_post(pool: &PgPool, id: i64) {
    sqlx::query(
        "INSERT INTO raw_posts (message_id, payload, payload_schema) VALUES ($1, '{}', 'test')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "briefly_searcher_storage::MIGRATOR")]
async fn search_finds_second_part_and_links_to_the_full_article(pool: PgPool) {
    seed_articles(
        &pool,
        &[(
            101,
            "Через пролив\n\nНачало рейса\n\nВ порт вошёл ледокол <примечание>",
        )],
    )
    .await;
    sqlx::query("UPDATE articles SET title = 'Через пролив', status = 'incomplete', declared_parts = 3 WHERE id = 101")
        .execute(&pool).await.unwrap();
    seed_raw_post(&pool, 102).await;
    sqlx::query(
        "INSERT INTO posts (message_id, article_id, part_no, text, published_at)
         VALUES (102, 101, 2, 'В порт вошёл ледокол <примечание>', '2026-11-02T00:00:00Z'),
                (101, 101, 1, 'Начало рейса', '2026-11-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool);

    let response = app
        .get("/search?q=%D0%9B%D0%95%D0%94%D0%9E%D0%9A%D0%9E%D0%9B")
        .await;
    let results = response.assert_ok().text();
    let first = results
        .find(r#"href="https://t.me/brieflyru/101">Часть 1</a>"#)
        .expect(&results);
    let second = results
        .find(r#"href="https://t.me/brieflyru/102">Часть 2</a>"#)
        .expect(&results);
    assert!(first < second, "{results}");
    assert!(!results.contains("Часть 3"), "{results}");
    let article = results
        .split_once(r#"href="/articles/"#)
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    assert_eq!(article, "101");
    app.get(format!("/articles/{article}"))
        .await
        .assert_ok()
        .assert_header_contains("content-type", "text/html")
        .assert_see_html("<h1>Через пролив</h1>")
        .assert_see_html(r#"<time datetime="2026-11-01">2026-11-01</time>"#)
        .assert_see("В архиве есть не все части этой статьи.")
        .assert_see_html("Начало рейса\n\nВ порт вошёл ледокол &#60;примечание&#62;")
        .assert_dont_see_html("Через пролив\n\nНачало рейса");
    app.get("/articles/999").await.assert_not_found();
}
