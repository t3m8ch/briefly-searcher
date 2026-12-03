# SynTagRus: сравнение токенизации

Одна модель UDPipe 1 в обоих режимах. UDPipe выделяет предложения. `native` передаёт его токены с пунктуацией в теггер, `tantivy` заново разбивает исходные фрагменты предложений через `SimpleTokenizer`. Теггер получает целое предложение, синтаксический парсер не запускается. В индекс идут леммы в нижнем регистре; пунктуация и токены без букв и цифр исключаются, отсутствующая лемма заменяется исходной формой. Готовые термы не токенизируются заново. `Must`, BM25 и лимит 20 не меняются.

Используется нативный UDPipe из `udpipe-rs 0.2.0`: обвязка `tag.cpp` нужна, потому что публичный `Model::parse()` также запускает синтаксический парсер. Модель `russian-syntagrus-ud-2.5-191206.udpipe` берётся из [релиза UD 2.5](https://ufal.mff.cuni.cz/udpipe/1/models), лицензия модели CC BY-NC-SA 4.0. SHA-256: `16894d425ee328ace668a9d2f7ea5ff945468247d146333e8688f9200fa114e2`. Модель и собранная библиотека не хранятся в Git.

```sh
# VENDOR — каталог vendor/udpipe из исходников udpipe-rs 0.2.0.
# BUILD — новый пустой каталог для сборки, абсолютный путь.
cp -a "$VENDOR" "$BUILD/udpipe"
heavy -- make -C "$BUILD/udpipe/src_lib_only" udpipe.cpp
src="$BUILD/udpipe/src_lib_only"
heavy -- g++ -O3 -DNDEBUG -std=c++11 -fPIC -shared -pthread -I"$src" \
  "$src/udpipe.cpp" eval/search/udpipe/tag.cpp -o "$BUILD/libbriefly_udpipe.so"
heavy -- cargo build --release -p briefly-searcher-search --example eval_udpipe
RAYON_NUM_THREADS=6 heavy -- python3 -IB eval/search/udpipe/compare.py \
  target/release/examples/eval_udpipe "$BUILD/libbriefly_udpipe.so" "$MODEL" \
  "$EXTRACTED_ARCHIVE" "$NEW_OUTPUT_DIR"
```

Время теггинга и построения индекса измеряется отдельно, без чтения снимка и загрузки модели. Задержка запроса включает теггинг и поиск по уже построенному индексу: 21 повтор на каждую формулировку, затем медиана по формулировкам. Для сравнения качества старые выдачи пересчитываются на той же разметке; их производительность этот скрипт не измеряет. Очередь доразметки включает новые пары из обоих режимов и оставшиеся неоценённые пары `rs-morphy4`.
