"""Score strict and 60% rankings with a shared labeled pool and export missing labels."""
import argparse
from collections import Counter, defaultdict
from datetime import datetime
from hashlib import file_digest
import json
from pathlib import Path

from compare import FORMS, MODES, read_jsonl, score


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ('morphy60', 'udpipe60', 'snapshots', 'output', 'annotation_pack'):
        parser.add_argument(arg, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    read = lambda path: json.loads(path.read_text())
    queries = {q['query_id']: q for q in read_jsonl(dev / 'queries.jsonl')}
    manifests = read(root / 'manifest.json')['snapshots']
    labels = {topic: {} for topic in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        topic, aid = row['query_id'], row['article_id']
        if aid in labels[topic] or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid or duplicate label: {topic}/{aid}')
        labels[topic][aid] = row
    known = {(topic, aid) for topic, docs in labels.items() for aid in docs}
    pool = [(r['query_id'], r['article_id']) for r in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(known) or set(pool) != known:
        raise ValueError('judgments do not match pool')
    snowball = read(dev / 'match60/rankings.json')
    if snowball['must'] != read(dev / 'snowball.json'):
        raise ValueError('strict Snowball ranking changed')
    runs = {
        'snowball-must': snowball['must'], 'snowball-match60': snowball['match60'],
        'rs-morphy4-must': read(dev / 'rs-morphy4/rs-morphy4.json'), 'rs-morphy4-match60': read(args.morphy60),
        'udpipe2-must': read(dev / 'udpipe2/rankings.json'), 'udpipe2-match60': read(args.udpipe60),
    }
    missing = defaultdict(dict)
    for mode, run in runs.items():
        if run.keys() != queries.keys():
            raise ValueError(f'wrong topics: {mode}')
        for topic, forms in run.items():
            if forms.keys() != set(FORMS):
                raise ValueError(f'wrong query forms: {mode}/{topic}')
            for form, hits in forms.items():
                if len(hits) > 20 or len(hits) != len(set(hits)):
                    raise ValueError(f'invalid ranking: {mode}/{topic}/{form}')
                for rank, aid in enumerate(hits, 1):
                    if (topic, aid) not in known:
                        missing[topic, aid].setdefault(mode, {})[form] = rank
    queue, pack = [], []
    by_member = defaultdict(list)
    for pair in sorted(missing):
        by_member[manifests[pair[0]]['archive_member']].append(pair)
    for member, pairs in by_member.items():
        path = args.snapshots / member
        with path.open('rb') as f:
            digest = file_digest(f, 'sha256').hexdigest()
        if any(manifests[t]['sha256'] != digest for t, _ in pairs):
            raise ValueError(f'invalid snapshot: {member}')
        ids = {aid for _, aid in pairs}
        with path.open() as f:
            docs = {r[0]: r[1:] for line in f if (r := json.loads(line))[0] in ids}
        for t, aid in pairs:
            date, text = docs[aid]
            if not text.strip() or datetime.fromisoformat(date) >= datetime.fromisoformat(queries[t]['cutoff_at']):
                raise ValueError(f'invalid article: {t}/{aid}')
            queue.append(dict(query_id=t, article_id=aid, ranks=missing[t, aid]))
            pack.append(dict(queries[t], article_id=aid, published_at=date, search_text=text))
    report = {
        'judged_pairs': len(known), 'unjudged_pairs': len(queue),
        'unjudged_by_run': dict(Counter(mode for ranks in missing.values() for mode in ranks)),
        'overall': {name: score(run, labels) for name, run in runs.items()},
    }
    args.output.mkdir()
    for name, obj in [('rankings.json', runs), ('comparison.json', report)]:
        (args.output / name).write_text(json.dumps(obj, indent=2) + '\n')
    for path, records in [(args.output / 'unjudged.jsonl', queue), (args.annotation_pack, pack)]:
        with path.open('x') as f:
            for row in records:
                print(json.dumps(row, ensure_ascii=False), file=f)


if __name__ == '__main__':
    main()
