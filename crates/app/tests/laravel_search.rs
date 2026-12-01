//! Поиск на Laravel через HTTP над существующей схемой PostgreSQL.

use std::process::Stdio;
use std::time::Duration;

use briefly_searcher::laravel_search::SearchWeb;
use briefly_searcher_normalizer::{Article, ArticleStatus, Normalized};
use briefly_searcher_storage::Storage;
use chrono::Utc;
use laravel::testing::MakesHttpRequests;
use sqlx::{ConnectOptions, PgPool};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

#[sqlx::test(migrations = false)]
async fn running_server_finds_newly_published_article(pool: PgPool) {
    install(&pool).await;
    seed_raw_post(&pool, 301).await;
    publish(&pool, 301, 1, &[(301, "ferry")]).await;

    let mut server = laravel(&pool)
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
    let base_url = timeout(Duration::from_secs(15), async {
        while let Some(line) = output.next_line().await.unwrap() {
            if let Some((_, rest)) = line.split_once("Server running at `") {
                return rest.split_once('`').unwrap().0.to_owned();
            }
        }
        panic!("Laravel не запустил HTTP-сервер: {:?}", server.wait().await);
    })
    .await
    .expect("Laravel не запустил HTTP-сервер вовремя");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let search = async |query: &str| {
        client
            .get(format!("{base_url}/search?q={query}"))
            .header(reqwest::header::HOST, "localhost")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    assert!(search("ferry").await.contains(r#"href="/articles/301""#));
    assert!(search("icebreaker").await.contains("Ничего не найдено."));

    seed_raw_post(&pool, 302).await;
    publish(&pool, 302, 1, &[(301, "ferry"), (302, "icebreaker")]).await;
    timeout(Duration::from_secs(15), async {
        while !search("icebreaker")
            .await
            .contains(r#"href="/articles/302""#)
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("работающий сервер не нашёл опубликованную статью");
    assert!(search("ferry").await.contains(r#"href="/articles/301""#));
}

#[sqlx::test(migrations = false)]
async fn failed_rebuild_keeps_previous_search_results_and_retries_same_publication(pool: PgPool) {
    install(&pool).await;
    seed_raw_post(&pool, 401).await;
    publish(&pool, 401, 1, &[(401, "ferry")]).await;
    let app = app(&pool);
    app.get("/search?q=ferry")
        .await
        .assert_ok()
        .assert_see_html(r#"href="/articles/401""#);

    // Смена правил публикует другой результат на той же границе.
    publish(&pool, 401, 2, &[(401, "icebreaker")]).await;
    // Ломаем чтение входа для сборки, не затрагивая запросы за ссылками на посты.
    sqlx::query("ALTER TABLE articles RENAME COLUMN search_text TO unavailable_text")
        .execute(&pool)
        .await
        .unwrap();
    assert!(app.tick("search:refresh").await.is_err());
    app.get("/search?q=ferry")
        .await
        .assert_ok()
        .assert_see_html(r#"href="/articles/401""#);
    app.get("/search?q=icebreaker")
        .await
        .assert_ok()
        .assert_see("Ничего не найдено.");

    sqlx::query("ALTER TABLE articles RENAME COLUMN unavailable_text TO search_text")
        .execute(&pool)
        .await
        .unwrap();
    app.tick("search:refresh").await.unwrap();
    app.get("/search?q=icebreaker")
        .await
        .assert_ok()
        .assert_see_html(r#"href="/articles/401""#);
    app.get("/search?q=ferry")
        .await
        .assert_ok()
        .assert_see("Ничего не найдено.");
}

fn laravel(pool: &PgPool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_briefly-searcher"));
    command
        .current_dir("/")
        .env_clear()
        .env(
            "APP_KEY",
            "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        )
        .env(
            "DATABASE_URL",
            pool.connect_options().to_url_lossy().as_str(),
        )
        .kill_on_drop(true);
    command
}

async fn install(pool: &PgPool) {
    let output = timeout(
        Duration::from_secs(15),
        laravel(pool).args(["migrate", "--force"]).output(),
    )
    .await
    .expect("migrate не завершился вовремя")
    .unwrap();
    assert!(output.status.success(), "{output:?}");
}

async fn publish(pool: &PgPool, boundary: i64, version: i32, articles: &[(i64, &str)]) {
    let now = Utc::now();
    let result = Normalized {
        posts: Vec::new(),
        articles: articles
            .iter()
            .map(|&(id, text)| Article {
                id,
                title: None,
                search_text: text.into(),
                status: ArticleStatus::Single,
                declared_parts: None,
                published_at: now,
            })
            .collect(),
    };
    Storage::from_pool(pool.clone())
        .replace_versioned_normalized(&result, boundary, now, 0, version)
        .await
        .unwrap();
}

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

#[sqlx::test(migrations = false)]
async fn search_distinguishes_empty_query_and_no_matches(pool: PgPool) {
    install(&pool).await;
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

#[sqlx::test(migrations = false)]
async fn search_keeps_tantivy_rank_and_requires_all_words(pool: PgPool) {
    install(&pool).await;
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

#[sqlx::test(migrations = false)]
async fn search_finds_second_part_and_links_to_the_full_article(pool: PgPool) {
    install(&pool).await;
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
        .assert_see_html("Начало рейса\n\nВ порт вошёл ледокол &lt;примечание&gt;")
        .assert_dont_see_html("Через пролив\n\nНачало рейса");
    app.get("/articles/999").await.assert_not_found();
    app.get("/search?q=%22%3E%3Ctag%3E")
        .await
        .assert_ok()
        .assert_see_html(r#"value="&quot;&gt;&lt;tag&gt;""#)
        .assert_dont_see_html("<tag>");
}
