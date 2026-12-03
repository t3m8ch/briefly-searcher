//! Поиск на Laravel через HTTP над существующей схемой PostgreSQL.

mod cli;

use std::process::Stdio;
use std::time::Duration;

use briefly_searcher::laravel_search::SearchWeb;
use briefly_searcher_normalizer::{Article, ArticleStatus, Normalized, Post};
use briefly_searcher_storage::Storage;
use chrono::Utc;
use cli::install;
use laravel::testing::MakesHttpRequests;
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::{sleep, timeout};

#[sqlx::test(migrations = false)]
async fn application_logs_go_to_stdout_even_if_other_channels_are_requested(pool: PgPool) {
    install(&pool).await;
    for channel in [None, Some("stderr,daily")] {
        let directory = tempfile::tempdir().unwrap();
        let mut command = cli::command(&pool);
        command.current_dir(directory.path());
        if let Some(channel) = channel {
            command.env("LOG_CHANNEL", channel);
        }
        let (_server, _url, mut logs) = serve(command).await;
        timeout(Duration::from_secs(3), async {
            while let Some(line) = logs.next_line().await.unwrap() {
                if line.contains("поисковый индекс готов") {
                    return;
                }
            }
            panic!("веб-процесс завершился до записи лога");
        })
        .await
        .expect("лог поискового индекса должен быть в stdout");
        assert!(!directory.path().join("storage/logs").exists());
    }
}

#[sqlx::test(migrations = false)]
async fn running_server_finds_newly_published_article(pool: PgPool) {
    install(&pool).await;
    seed_raw_post(&pool, 301).await;
    publish(&pool, 301, 1, &[(301, "ferry")]).await;

    let (_server, base_url, _logs) = serve(cli::command(&pool)).await;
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
async fn removed_article_and_its_links_remain_readable_until_rebuild_succeeds(pool: PgPool) {
    install(&pool).await;
    for id in [501, 502] {
        seed_raw_post(&pool, id).await;
    }
    publish(&pool, 502, 1, &[(501, "ferry"), (502, "icebreaker")]).await;
    let mut command = cli::command(&pool);
    command.env("LOG_CHANNEL", "stdout");
    let (_server, base_url, mut logs) = serve(command).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = async |path: &str| {
        client
            .get(format!("{base_url}{path}"))
            .header(reqwest::header::HOST, "localhost")
            .send()
            .await
            .unwrap()
    };
    assert!(
        get("/search?q=icebreaker")
            .await
            .text()
            .await
            .unwrap()
            .contains(r#"href="https://t.me/brieflyru/502""#)
    );

    publish(&pool, 502, 2, &[(501, "ferry expedition")]).await;
    sqlx::query("ALTER TABLE articles RENAME TO unavailable_articles")
        .execute(&pool)
        .await
        .unwrap();
    timeout(Duration::from_secs(15), async {
        while let Some(line) = logs.next_line().await.unwrap() {
            if line.contains("articles") && line.contains("does not exist") {
                return;
            }
        }
        panic!("сервер завершился до ошибки обновления");
    })
    .await
    .expect("нет ошибки обновления индекса в логах");

    let results = get("/search?q=icebreaker")
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(results.contains(r#"href="/articles/502""#));
    assert!(results.contains(r#"href="https://t.me/brieflyru/502""#));
    let article = get("/articles/502")
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(article.contains("icebreaker"));

    sqlx::query("ALTER TABLE unavailable_articles RENAME TO articles")
        .execute(&pool)
        .await
        .unwrap();
    timeout(Duration::from_secs(15), async {
        while !get("/search?q=expedition")
            .await
            .text()
            .await
            .unwrap()
            .contains("/articles/501")
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("сервер не переключился на новую публикацию");
    assert_eq!(
        get("/articles/502").await.status(),
        reqwest::StatusCode::NOT_FOUND
    );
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

async fn serve(
    mut command: tokio::process::Command,
) -> (
    tokio::process::Child,
    String,
    tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    let mut server = command
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let logs = BufReader::new(server.stdout.take().unwrap()).lines();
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
    (server, base_url, logs)
}

async fn publish(pool: &PgPool, boundary: i64, version: i32, articles: &[(i64, &str)]) {
    let now = Utc::now();
    let result = Normalized {
        posts: articles
            .iter()
            .map(|&(id, text)| Post {
                message_id: id,
                article_id: id,
                part_no: None,
                text: text.into(),
                published_at: now,
                forwarded_from: None,
            })
            .collect(),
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
        .with_env("DATABASE_URL", cli::database_url(pool))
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

#[sqlx::test(migrations = false)]
async fn startup_mode_selects_legacy_or_ruwordnet_for_the_same_publication(pool: PgPool) {
    install(&pool).await;
    seed_raw_post(&pool, 301).await;
    publish(
        &pool,
        301,
        1,
        &[(301, "Отключение электроэнергии в Испании")],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ruwordnet.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE sense(name TEXT, synset_id TEXT);
         CREATE TABLE pos_synonymy_relation(left_id TEXT, right_id TEXT);
         INSERT INTO sense VALUES ('ОТКЛЮЧИЛОСЬ ЭЛЕКТРИЧЕСТВО', '1-V'),
             ('ОТКЛЮЧЕНИЕ ЭЛЕКТРОЭНЕРГИИ', '1-N');
         INSERT INTO pos_synonymy_relation VALUES ('1-V', '1-N');",
        )
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (mode, expected) in [("legacy", false), ("ruwordnet", true)] {
        let mut command = cli::command(&pool);
        command.env("SEARCH_MODE", mode).env("RUWORDNET_DB", &path);
        let (_server, base, _logs) = serve(command).await;
        let mut url = reqwest::Url::parse(&format!("{base}/search")).unwrap();
        url.query_pairs_mut()
            .append_pair("q", "отключилось электричество Испания");
        let html = client
            .get(url)
            .header(reqwest::header::HOST, "localhost")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(html.contains(r#"href="/articles/301""#), expected, "{mode}");
    }
}
