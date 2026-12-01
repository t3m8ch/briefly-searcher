//! Запуск основного бинарника на отдельной базе `#[sqlx::test]` без локальной .env.

use std::process::{Output, Stdio};
use std::time::Duration;

use sqlx::{ConnectOptions, PgPool};
use tokio::process::Command;

pub fn database_url(pool: &PgPool) -> String {
    pool.connect_options().to_url_lossy().to_string()
}

pub fn command(pool: &PgPool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_briefly-searcher"));
    command
        .current_dir("/")
        .env_clear()
        .env(
            "APP_KEY",
            "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        )
        .env("DATABASE_URL", database_url(pool))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

pub async fn output(mut command: Command, args: &[&str]) -> Output {
    tokio::time::timeout(Duration::from_secs(15), command.args(args).output())
        .await
        .unwrap_or_else(|_| panic!("Laravel {args:?} не завершился вовремя"))
        .unwrap()
}

pub async fn run(command: Command, args: &[&str]) {
    let output = output(command, args).await;
    assert!(
        output.status.success(),
        "Laravel {args:?} завершился с {}:\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

pub async fn install(pool: &PgPool) {
    run(command(pool), &["migrate", "--force"]).await;
}
