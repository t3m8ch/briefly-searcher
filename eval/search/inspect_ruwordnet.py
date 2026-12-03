"""List RuWordNet same-synset alternatives for dev queries using Tantivy Snowball."""
import argparse
from collections import defaultdict
from hashlib import file_digest
import json
from pathlib import Path
import sqlite3
import subprocess

PROBES = ('блэкаут', 'отключение электричества', 'отключилось электричество',
          'отключение электроэнергии', 'электричество', 'электроэнергия')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('tokenizer', 'database', 'output'):
        parser.add_argument(field, type=Path)
    args = parser.parse_args()
    db_path = args.database.resolve(strict=True)
    with db_path.open('rb') as f:
        digest = file_digest(f, 'sha256').hexdigest()
    with sqlite3.connect(db_path.as_uri() + '?mode=ro&immutable=1', uri=True) as db:
        db.execute('PRAGMA trusted_schema=OFF')
        senses = db.execute('SELECT name, synset_id FROM sense ORDER BY synset_id, name').fetchall()
        titles = dict(db.execute('SELECT id, title FROM synset'))
    queries_path = Path(__file__).resolve().parent / 'dev/queries.jsonl'
    queries = [json.loads(line) for line in queries_path.read_text().splitlines()]
    texts = sorted({name for name, _ in senses} | {q['query'] for q in queries} | set(PROBES))
    if any('\n' in text or '\r' in text for text in texts):
        raise ValueError('tokenizer protocol requires one input per line')
    output = subprocess.check_output([str(args.tokenizer.resolve())],
                                     input=('\n'.join(texts) + '\n').encode())
    tokens = dict(zip(texts, map(json.loads, output.splitlines()), strict=True))

    def key(text):
        return tuple(t[2] for t in tokens[text])

    groups, by_key = defaultdict(set), defaultdict(set)
    for name, sid in senses:
        if k := key(name):
            groups[sid].add(name)
            by_key[k].add(sid)
    max_len = max(map(len, by_key))

    def describe(text, k, start, end):
        ids = by_key.get(k, set())
        synsets = [dict(id=sid, title=titles[sid],
                        matches=sorted(n for n in groups[sid] if key(n) == k),
                        alternatives=sorted(n for n in groups[sid] if key(n) != k))
                   for sid in sorted(ids)]
        status = ('missing' if not ids else 'ambiguous' if len(ids) > 1
                  else 'expand' if synsets[0]['alternatives'] else 'no_new_terms')
        return dict(text=text, stems=k, start_token=start, end_token_exclusive=end,
                    status=status, synsets=synsets)

    def inspect(text):
        raw, spans, hits = text.encode(), tokens[text], []
        k = key(text)
        for i in range(len(k)):
            for end in range(i + 1, min(len(k), i + max_len) + 1):
                if end == i + 1 or k[i:end] in by_key:
                    surface = raw[spans[i][0]:spans[end - 1][1]].decode()
                    hits.append(describe(surface, k[i:end], i, end))
        return hits

    rows = [dict(query_id=q['query_id'], query=q['query'], spans=inspect(q['query'])) for q in queries]
    report = dict(database_sha256=digest, senses=len(senses), synsets=len(titles),
                  unique_normalized_keys=len(by_key), queries=rows,
                  blackout_probes=[describe(p, key(p), 0, len(key(p))) for p in PROBES])
    with args.output.open('x') as f:
        print(json.dumps(report, ensure_ascii=False, indent=2), file=f)


if __name__ == '__main__':
    main()
