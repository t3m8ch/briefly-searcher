# Локальный эксперимент UDPipe 2 / CUDA

Окружение: `uv sync --project eval/search/udpipe2 --locked`. Upstream UDPipe 2: ветка `udpipe-2`, ревизия `2e6c9d9383ce22167a4d8097a5a2a16dc96ba735`, с подмодулем `wembedding_service`. Код и модели хранятся вне репозитория. Модель: `russian-syntagrus-ud-2.17-251125` из [LINDAT](https://hdl.handle.net/11234/1-6046), каталог `ru_all-ud-2.17-251125.model`, лицензия CC BY-NC-SA 4.0. Используйте аргументы из `MODELS.txt`.

В папке с upstream примените `cuda.patch`, в папке его подмодуля `wembedding_service` — `embeddings-cuda.patch` (абсолютные пути к патчам). Они ограничивают HTTP-привязку loopback, включают постепенное выделение VRAM и запрещают продолжать без наблюдаемого GPU-вычисления в первом реальном запросе. Токенизация, HTTP и индекс Tantivy выполняются на CPU; CUDA нужна для нейросетевого инференса.

```sh
CUDA_VISIBLE_DEVICES=0 uv run --project eval/search/udpipe2 --locked \
  python "$UDPIPE2_CHECKOUT/udpipe2_server.py" --batch_size 16 --threads 4 \
  --preload_models all -- 8001 russian-syntagrus-ud-2.17-251125 \
  russian-syntagrus-ud-2.17-251125 "$MODEL_DIR" ru_syntagrus \
  'https://ufal.mff.cuni.cz/udpipe/2/models#universal_dependencies_217_models'
```

```sh
heavy -- cargo build --release -p briefly-searcher-search --example eval_terms
uv run --project eval/search/udpipe2 --locked python -B eval/search/udpipe2/evaluate.py \
  "$MODEL_DIR" "$EXTRACTED_ARCHIVE" target/release/examples/eval_terms \
  "$NEW_OUTPUT_DIR" "$LOCAL_CACHE_DB" --topic titan
```

Без `--topic` прогоняются все dev-запросы. Скрипт отправляет в локальный `/weblicht/tag` готовые предложения CoNLL-U с родной токенизацией модели, кеширует леммы вне Git и использует тот же Tantivy: `Must`, BM25 и топ-20. Сравнение сделано с сохранёнными выдачами на той же разметке; новые пары не получают баллов до доразметки. Файлы весов и SQLite-кеш не включать в Git.
