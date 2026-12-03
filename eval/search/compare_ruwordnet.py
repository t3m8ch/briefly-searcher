"""Compare grouped content60 with same-synset and one-hop RuWordNet expansions."""
import argparse
from collections import defaultdict
from datetime import datetime
from hashlib import file_digest
import json
from pathlib import Path
import sqlite3
from statistics import mean
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from compare import MODES, read_jsonl
from compare_paraphrase import metrics, positions

VARIANTS = ('content60', 'grouped', 'same_synset', 'one_pos_hop')
PREFIXES = ('что известно о', 'расскажи про', 'почему')


def digest(path):
    with path.open('rb') as f:
        return file_digest(f, 'sha256').hexdigest()


def plans(lookup, db, tokenizer):
    if digest(db) != lookup['database_sha256']:
        raise ValueError('database differs from lookup')
    with sqlite3.connect(db.resolve().as_uri() + '?mode=ro&immutable=1', uri=True) as conn:
        conn.execute('PRAGMA trusted_schema=OFF')
        edges = defaultdict(set)
        for left, right in conn.execute('SELECT left_id, right_id FROM pos_synonymy_relation'):
            edges[left].add(right)
            edges[right].add(left)
        names = defaultdict(set)
        for name, sid in conn.execute('SELECT name, synset_id FROM sense'):
            names[sid].add(name)

    rules_by_topic, strings = {}, set()
    for q in lookup['queries']:
        text = q['query']
        skip = next((len(p.split()) for p in PREFIXES if text.casefold().startswith(p + ' ')), 0)
        rules = defaultdict(list)
        for span in q['spans']:
            if span['start_token'] < skip:
                continue
            synsets = span['synsets']
            direct, linked = set(), set()
            if len(synsets) == 1:
                synset = synsets[0]
                direct.update(synset['alternatives'])
                for sid in edges[synset['id']]:
                    linked.update(names[sid])
            if len(span['stems']) == 1 or direct or linked:
                rules[span['start_token']].append((span, sorted(direct), sorted(linked)))
                strings.update(direct | linked)
        rules_by_topic[q['query_id']] = rules
    strings = sorted(strings)
    result = subprocess.check_output([str(tokenizer.resolve())], input=('\n'.join(strings) + '\n').encode())
    stems = {s: tuple(t[2] for t in json.loads(row)) for s, row in zip(strings, result.splitlines(), strict=True)}

    def unique_alternatives(names, seen):
        result = []
        for name in names:
            if (k := stems[name]) and k not in seen:
                seen.add(k)
                result.append(dict(text=name, stems=k))
        return result

    result = {}
    for t, rules in rules_by_topic.items():
        end = 0
        result[t] = []
        for start, choices in sorted(rules.items()):
            if start < end:
                continue
            span, direct, linked = max(choices, key=lambda r: len(r[0]['stems']))
            original = tuple(span['stems'])
            seen = {original}
            end = span['end_token_exclusive']
            result[t].append(dict(text=span['text'], stems=original,
                                  direct=unique_alternatives(direct, seen),
                                  linked=unique_alternatives(linked, seen)))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'tokenizer', 'database', 'lookup', 'archive', 'output', 'annotation_pack'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    lookup = json.loads(args.lookup.read_text())
    control = json.loads((dev / 'content50/rankings.json').read_text())
    queries = {q['query_id']: q for q in read_jsonl(dev / 'queries.jsonl')}
    if {q['query_id']: q['query'] for q in lookup['queries']} != {t: q['query'] for t, q in queries.items()}:
        raise ValueError('lookup differs from dev queries')
    groups = plans(lookup, args.database, args.tokenizer)
    labels = {t: {} for t in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        docs = labels[row['query_id']]
        aid = row['article_id']
        if aid in docs or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid judgment: {row}')
        docs[aid] = row
    keys = {(t, a) for t, docs in labels.items() for a in docs}
    pool = [(r['query_id'], r['article_id']) for r in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(keys) or set(pool) != keys:
        raise ValueError('pool does not match judgments')
    members = defaultdict(list)
    for t in queries:
        members[manifest[t]['archive_member']].append(t)
    rankings, topics, queue, pack = {}, {}, [], []
    for member, batch in members.items():
        path = args.archive / member
        checksum = digest(path)
        if any(checksum != manifest[t]['sha256'] for t in batch):
            raise ValueError(f'invalid snapshot: {member}')
        payloads = []
        for t in batch:
            variants = [[[g['stems'], *(a['stems'] for f in fields for a in g[f])] for g in groups[t]]
                        for fields in ((), ('direct',), ('direct', 'linked'))]
            payloads.append(json.dumps((queries[t]['query'], variants), ensure_ascii=False))
        rows = json.loads(subprocess.check_output([str(args.runner.resolve()), 'snowball-ruwordnet50',
                                                   str(path), *payloads]))
        pending = []
        for t, row in zip(batch, rows, strict=True):
            if row[0] != control[t]['query'] or any(len(h) > 50 or len(h) != len(set(h)) for h in row):
                raise ValueError(f'baseline differs or invalid ranks: {t}')
            rankings[t] = dict(zip(VARIANTS, row, strict=True))
            topics[t] = {v: dict(returned=len(h), unjudged=sum(a not in labels[t] for a in h),
                                 **{m: metrics(h, labels[t], m) for m in MODES}) for v, h in rankings[t].items()}
            ranks = {v: positions(h) for v, h in rankings[t].items()}
            for aid in sorted(set().union(*(r.keys() for r in ranks.values())) - labels[t].keys()):
                pending.append(dict(query_id=t, article_id=aid, ranks={v: r[aid] for v, r in ranks.items() if aid in r}))
        ids = {row['article_id'] for row in pending}
        if ids:
            with path.open() as f:
                docs = {doc[0]: doc[1:] for line in f if (doc := json.loads(line))[0] in ids}
            for row in pending:
                t = row['query_id']
                date, text = docs[row['article_id']]
                if not text.strip() or datetime.fromisoformat(date) >= datetime.fromisoformat(queries[t]['cutoff_at']):
                    raise ValueError(f'invalid article: {row}')
                pack.append(dict(queries[t], **{k: row[k] for k in ('article_id', 'ranks')},
                                 published_at=date, search_text=text))
            queue.extend(pending)
        print(f'Checked {member}', flush=True)
    overall = {}
    for v in VARIANTS:
        rows = [t[v] for t in topics.values()]
        stats = overall[v] = dict(returned=sum(x['returned'] for x in rows),
                                  unjudged=sum(x['unjudged'] for x in rows),
                                  empty=sum(not x['returned'] for x in rows))
        for m in MODES:
            stats[m] = {}
            for field in ('ndcg@10', 'recall@50'):
                values = [r[m][field] for r in rows if r[m][field] is not None]
                stats[m][field] = mean(values) if values else None
    args.output.mkdir()
    report = dict(judged_pairs=len(keys), unjudged_pairs=len(queue), overall=overall, topics=topics)
    for name, data in [('groups.json', groups), ('rankings.json', rankings), ('report.json', report)]:
        (args.output / name).write_text(json.dumps(data, ensure_ascii=False, indent=2) + '\n')
    for path, rows in [(args.output / 'unjudged.jsonl', queue), (args.annotation_pack, pack)]:
        with path.open('x') as f:
            for row in rows:
                print(json.dumps(row, ensure_ascii=False), file=f)
    print(json.dumps(overall, indent=2))


if __name__ == '__main__':
    main()
