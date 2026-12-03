set dotenv-load

# Список команд
default:
    @just --list

# Собрать приложение
build:
    SQLX_OFFLINE=true heavy -- cargo build --workspace

# Проверить компиляцию всех targets
check:
    SQLX_OFFLINE=true heavy -- cargo check --workspace --all-targets

# Запустить тесты (DATABASE_URL должен указывать на тестовый PostgreSQL)
test *args:
    SQLX_OFFLINE=true heavy -- cargo test --workspace {{args}}

# Проверить код Clippy
clippy:
    SQLX_OFFLINE=true heavy -- cargo clippy --workspace --all-targets

# Проверить форматирование
fmt:
    cargo fmt --all -- --check

# Применить rustfmt
format:
    cargo fmt --all

# Обновить кэш SQL-запросов (нужны sqlx-cli и тестовая БД после migrate)
sqlx-prepare:
    heavy -- cargo sqlx prepare --workspace -- --all-targets

# Установить или обновить схему (сначала проверьте DATABASE_URL)
migrate:
    target/debug/briefly-searcher migrate --force

# Запустить локальный веб (после just build)
serve:
    APP_URL="${APP_URL:-http://127.0.0.1:3000}" target/debug/briefly-searcher serve --host 127.0.0.1 --port 3000

# Запустить планировщик (после just build)
scheduler:
    target/debug/briefly-searcher schedule:work

# Запустить воркер очереди PostgreSQL (после just build)
worker:
    target/debug/briefly-searcher queue:work database

# Скачать и проверить RuWordNet или установить локальную копию
prepare-ruwordnet source="":
    @bash eval/search/prepare-ruwordnet.sh {{quote(source)}}
