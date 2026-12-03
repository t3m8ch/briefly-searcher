"""Evaluate native UDPipe 2 tokenization and tagging on frozen Briefly snapshots."""
import argparse
from collections import defaultdict
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
from unicodedata import normalize
from urllib.request import Request, urlopen

import ufal.udpipe as ud

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from compare import FORMS, read_jsonl, score


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('model_dir', 'snapshot_root', 'runner', 'output', 'cache'):
        p.add_argument(name, type=Path)
    p.add_argument('--port', type=int, default=8001)
    p.add_argument('--topic', action='append')
    p.add_argument('--match60', action='store_true', help='also save relaxed rankings using the same index')
    p.add_argument('--require-cached-docs', action='store_true', help='fail rather than re-tag uncached articles')
    args = p.parse_args()
    dev = Path(__file__).resolve().parents[1] / 'dev'
    manifest = json.loads((dev.parent / 'manifest.json').read_text())['snapshots']
    queries = [q for q in read_jsonl(dev / 'queries.jsonl') if not args.topic or q['query_id'] in args.topic]
    if not queries:
        raise ValueError('no matching topics')
    model_id = 'russian-syntagrus-ud-2.17-251125'
    tok = ud.Model.load(str(args.model_dir / 'ru_syntagrus.tokenizer'))
    if tok is None:
        raise ValueError('cannot load tokenizer')
    cache = sqlite3.connect(args.cache)
    cache.execute('create table if not exists terms (key text primary key, terms text not null)')
    with (args.model_dir / 'weights.data-00000-of-00001').open('rb') as f:
        model_sha = hashlib.file_digest(f, 'sha256').hexdigest()
    namespace = model_sha + hashlib.sha256((args.model_dir / 'ru_syntagrus.tokenizer').read_bytes()).hexdigest()
    writer = ud.OutputFormat.newConlluOutputFormat()
    endpoint = f'http://127.0.0.1:{args.port}/weblicht/tag?model={model_id}'

    def encode(text):
        tokenizer = tok.newTokenizer(tok.DEFAULT)
        tokenizer.setText(text)
        sentence, error = ud.Sentence(), ud.ProcessingError()
        result = []
        while tokenizer.nextSentence(sentence, error):
            if len(sentence.words) > 1001:
                raise ValueError('sentence exceeds server token limit')
            result.append(writer.writeSentence(sentence))
        if error.occurred():
            raise ValueError(error.message)
        return result

    def analyze(texts, use_cache=True, require_cached=False):
        queued, result = [], {}
        for i, text in enumerate(texts):
            key = hashlib.sha256((namespace + text).encode()).hexdigest()
            entry = cache.execute('select terms from terms where key=?', (key,)).fetchone() if use_cache else None
            if entry:
                result[i] = json.loads(entry[0])
            elif require_cached:
                raise ValueError(f'missing cached article terms: {key}')
            else:
                queued.append((i, key, encode(text)))
        sentences = [(i, s) for i, _, ss in queued for s in ss]
        result.update((i, []) for i, _, _ in queued)
        for start in range(0, len(sentences), 64):
            batch = sentences[start:start + 64]
            body = ''.join(s for _, s in batch).encode()
            with urlopen(Request(endpoint, data=body), timeout=180) as response:
                tagged = response.read().decode().strip().split('\n\n')
            if len(tagged) != len(batch):
                raise ValueError(f'expected {len(batch)} tagged sentences, received {len(tagged)}')
            for (i, original), output in zip(batch, tagged):
                words = lambda block: [line.split('\t') for line in block.splitlines() if line.partition('\t')[0].isdigit()]
                before, after = words(original), words(output)
                def identities(words):
                    return [(w[0], normalize('NFC', w[1])) for w in words]
                if identities(before) != identities(after) or not after:
                    raise ValueError('tagger changed token IDs or token forms beyond NFC')
                for w in after:
                    if w[3] == '_':
                        raise ValueError('tagger returned an untagged word')
                    if w[3] != 'PUNCT' and any(c.isalnum() for c in w[1]):
                        result[i].append((w[2] if w[2] != '_' else w[1]).lower())
        if use_cache:
            cache.executemany('insert or ignore into terms values (?,?)', [(key, json.dumps(result[i], ensure_ascii=False)) for i, key, _ in queued])
            cache.commit()
        return [result[i] for i in range(len(texts))]

    probe = analyze(['Они стали ждать.', 'Деталь из стали.'], use_cache=False)
    print('Control:', probe, flush=True)
    groups = defaultdict(list)
    for q in queries:
        groups[manifest[q['query_id']]['archive_member']].append(q)
    runs, relaxed, timings = {}, {}, {}
    for member, group in groups.items():
        snapshot = args.snapshot_root / member
        with snapshot.open('rb') as f:
            if hashlib.file_digest(f, 'sha256').hexdigest() != manifest[group[0]['query_id']]['sha256']:
                raise ValueError(f'wrong snapshot {snapshot}')
        docs = read_jsonl(snapshot)
        start = time.monotonic()
        with subprocess.Popen([str(args.runner.resolve())], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as proc:
            query_terms = [analyze([q[f]], use_cache=False)[0] for q in group for f in FORMS]
            proc.stdin.write(json.dumps(query_terms) + '\n')
            for i in range(0, len(docs), 64):
                batch = docs[i:i + 64]
                for (aid, date, _), terms in zip(batch, analyze([row[2] for row in batch], require_cached=args.require_cached_docs)):
                    proc.stdin.write(json.dumps([aid, date, terms], ensure_ascii=False) + '\n')
                if i % 1024 == 0:
                    print(f'{member}: {i + len(batch)}/{len(docs)}', flush=True)
            proc.stdin.close()
            output = json.load(proc.stdout)
            if proc.wait() != 0:
                raise RuntimeError('Rust runner failed')
        timings[member] = {'wall_seconds': time.monotonic() - start, 'index_seconds': output['build_seconds']}
        for i, q in enumerate(group):
            runs[q['query_id']] = dict(zip(FORMS, output['hits'][2*i:2*i+2], strict=True))
            if args.match60:
                relaxed[q['query_id']] = dict(zip(FORMS, output['match60'][2*i:2*i+2], strict=True))
    labels = defaultdict(dict)
    for row in read_jsonl(dev / 'judgments.jsonl'):
        labels[row['query_id']][row['article_id']] = row
    comparisons = {'udpipe2-native': runs}
    if args.match60:
        comparisons['udpipe2-match60'] = relaxed
    for name in ('baseline', 'snowball', 'rs-morphy4'):
        path = dev / (f'{name}.json' if name != 'rs-morphy4' else f'{name}/{name}.json')
        comparisons[name] = {t: rr for t, rr in json.loads(path.read_text()).items() if t in runs}
    unknown = defaultdict(dict)
    for name, run in comparisons.items():
        for topic, forms in run.items():
            for form, hits in forms.items():
                for rank, aid in enumerate(hits, 1):
                    if aid not in labels[topic]:
                        unknown[topic, aid].setdefault(name, {})[form] = rank
    if args.match60:
        saved = json.loads((dev / 'udpipe2/rankings.json').read_text())
        if runs != {topic: saved[topic] for topic in runs}:
            raise ValueError('strict UDPipe 2 rankings differ from the saved run')
    args.output.mkdir()
    if args.match60:
        (args.output / 'match60-rankings.json').write_text(json.dumps(relaxed, indent=2) + '\n')
    for name, out in [('rankings.json', runs), ('comparison.json', {'model': model_id, 'model_sha256': model_sha, 'timings': timings, 'unjudged_pairs': len(unknown), 'overall': {name: score(run, labels) for name, run in comparisons.items()}})]:
        (args.output / name).write_text(json.dumps(out, indent=2) + '\n')
    (args.output / 'unjudged.jsonl').write_text(''.join(json.dumps(dict(query_id=t, article_id=a, ranks=r)) + '\n' for (t, a), r in sorted(unknown.items())))


if __name__ == '__main__':
    main()
