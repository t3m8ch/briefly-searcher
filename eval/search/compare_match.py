"""Compare Snowball Must and 60% matches on the frozen dev corpus."""
import argparse
from collections import defaultdict
from datetime import datetime
from hashlib import file_digest
import json
from pathlib import Path
import subprocess

from compare import FORMS, MODES, read_jsonl, score


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'snapshots', 'output', 'annotation_pack'):
        parser.add_argument(name, type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument('--anchor', action='store_true', help='compare content coverage with and without anchor boosts')
    modes.add_argument('--phrase', action='store_true', help='compare content coverage with and without a phrase bonus')
    modes.add_argument('--content', action='store_true', help='exclude question prefixes from coverage')
    modes.add_argument('--idf', action='store_true', help='compare count and IDF coverage instead')
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    queries = read_jsonl(dev / 'queries.jsonl')
    labels = {q['query_id']: {} for q in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        topic, aid = row['query_id'], row['article_id']
        if aid in labels[topic] or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid judgment: {topic}/{aid}')
        labels[topic][aid] = row
    known = {(topic, aid) for topic, articles in labels.items() for aid in articles}
    pool = [(r['query_id'], r['article_id']) for r in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(known) or set(pool) != known:
        raise ValueError('judgments do not match pool')
    groups = defaultdict(list)
    for q in queries:
        groups[manifest[q['query_id']]['archive_member']].append(q)
    if args.anchor:
        control, candidate, runner_mode = 'content60', 'anchor60', 'snowball-anchor-ab'
    elif args.phrase:
        control, candidate, runner_mode = 'content60', 'phrase60', 'snowball-phrase-ab'
    elif args.content:
        control, candidate, runner_mode = 'match60', 'content60', 'snowball-content-ab'
    elif args.idf:
        control, candidate, runner_mode = 'match60', 'idf60', 'snowball-idf-ab'
    else:
        control, candidate, runner_mode = 'must', 'match60', 'snowball-ab'
    runs = {control: {}, candidate: {}}
    queue, pack = [], []
    for member, group in groups.items():
        snapshot = args.snapshots / member
        with snapshot.open('rb') as f:
            digest = file_digest(f, 'sha256').hexdigest()
        if any(digest != manifest[q['query_id']]['sha256'] for q in group):
            raise ValueError(f'invalid snapshot: {member}')
        data = json.loads(subprocess.check_output([
            str(args.runner.resolve()), runner_mode, str(snapshot),
            *(q[form] for q in group for form in FORMS),
        ]))
        if set(data) != set(runs):
            raise ValueError('unexpected run names')
        for name, rows in data.items():
            if len(rows) != len(group) * len(FORMS) or any(len(h) > 20 or len(h) != len(set(h)) for h in rows):
                raise ValueError(f'invalid ranking: {member}/{name}')
            for i, q in enumerate(group):
                runs[name][q['query_id']] = dict(zip(FORMS, rows[2*i:2*i+2]))
        new = {}
        for q in group:
            topic = q['query_id']
            for form, hits in runs[candidate][topic].items():
                for rank, aid in enumerate(hits, 1):
                    if (topic, aid) not in known:
                        new.setdefault((topic, aid), {})[form] = rank
        if new:
            ids = {aid for _, aid in new}
            with snapshot.open() as f:
                docs = {row[0]: row[1:] for line in f if (row := json.loads(line))[0] in ids}
            for q in group:
                topic = q['query_id']
                for (t, aid), ranks in new.items():
                    if t != topic:
                        continue
                    date, text = docs[aid]
                    if not text.strip() or datetime.fromisoformat(date) >= datetime.fromisoformat(q['cutoff_at']):
                        raise ValueError(f'invalid document: {topic}/{aid}')
                    queue.append(dict(query_id=topic, article_id=aid, ranks=ranks))
                    pack.append(dict(q, article_id=aid, published_at=date, search_text=text))
        print(f'Checked {member}: {len(new)} unjudged pairs', flush=True)
    if control == 'must':
        expected = json.loads((dev / 'snowball.json').read_text())
    else:
        expected = json.loads((dev / control / 'rankings.json').read_text())[control]
    if runs[control] != expected:
        raise ValueError(f'{control} ranking differs from saved run')
    if any((t, a) not in known for t, r in runs[control].items() for hits in r.values() for a in hits):
        raise ValueError('control ranking contains unjudged hits')
    report = {'judged_pairs': len(known), 'unjudged_pairs': len(queue), 'overall': {name: score(run, labels) for name, run in runs.items()}}
    args.output.mkdir()
    for name, value in [('rankings.json', runs), ('comparison.json', report)]:
        (args.output / name).write_text(json.dumps(value, indent=2) + '\n')
    with (args.output / 'unjudged.jsonl').open('x') as f:
        for row in sorted(queue, key=lambda r: (r['query_id'], r['article_id'])):
            print(json.dumps(row), file=f)
    with args.annotation_pack.open('x') as f:
        for row in sorted(pack, key=lambda r: (r['query_id'], r['article_id'])):
            print(json.dumps(row, ensure_ascii=False), file=f)
    print(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
