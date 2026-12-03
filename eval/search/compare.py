"""Compare search normalization on the frozen dev snapshots (Python 3)."""

import argparse
from hashlib import sha256
from itertools import groupby
import json
import math
from pathlib import Path
from statistics import mean
import subprocess

FORMS = ('query', 'short_query')
MODES = ('news', 'analysis')


def read_jsonl(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def dcg(grades):
    return sum(grade / math.log2(rank + 1) for rank, grade in enumerate(grades[:10], 1))


def score(run, judgments):
    overall = {}
    for form in FORMS:
        hits = [len(result[form]) for result in run.values()]
        summary = {'empty': hits.count(0), 'returned': sum(hits)}
        for mode in MODES:
            ndcgs, recalls = [], []
            for topic, result in run.items():
                labels = judgments[topic]
                ideal = sorted((row[mode] for row in labels.values()), reverse=True)
                # Unknown IDs contribute no gain provisionally but keep their original rank.
                grades = [labels.get(aid, {}).get(mode, 0) for aid in result[form]]
                if denominator := dcg(ideal):
                    ndcgs.append(dcg(grades) / denominator)
                if relevant := sum(grade >= 2 for grade in ideal):
                    recalls.append(sum(grade >= 2 for grade in grades) / relevant)
            summary[mode] = {
                'ndcg@10': mean(ndcgs) if ndcgs else None,
                'recall@20': mean(recalls) if recalls else None,
                'ndcg_n': len(ndcgs), 'recall_n': len(recalls),
            }
        overall[form] = summary
    return overall


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('snapshot_root', type=Path, help='verified archive extraction root')
    parser.add_argument('output', type=Path, help='new directory for run and report files')
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    queries = read_jsonl(dev / 'queries.jsonl')
    judgments = {query['query_id']: {} for query in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        topic, aid = row['query_id'], row['article_id']
        if aid in judgments[topic] or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid or duplicate judgment: {topic}/{aid}')
        judgments[topic][aid] = row
    known = {(topic, aid) for topic, docs in judgments.items() for aid in docs}
    pool = [(row['query_id'], row['article_id']) for row in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(known) or set(pool) != known:
        raise ValueError('judgments do not match pool')
    runs = {mode: {} for mode in ('baseline', 'snowball', 'rs-morphy4')}
    member_for = lambda row: manifest[row['query_id']]['archive_member']
    for member, group in groupby(sorted(queries, key=member_for), key=member_for):
        group = list(group)
        path = args.snapshot_root / member
        with path.open('rb') as f:
            digest = sha256()
            count = 0
            for line in f:
                digest.update(line)
                count += 1
        if any((digest.hexdigest(), count) != (m['sha256'], m['count']) for row in group if (m := manifest[row['query_id']])):
            raise ValueError(f'verification failed: {path}')
        for mode, run in runs.items():
            rows = json.loads(subprocess.check_output([
                str(args.runner.resolve()), mode, str(path),
                *(row[form] for row in group for form in FORMS),
            ]))
            if len(rows) != len(group) * len(FORMS) or any(len(hits) > 20 or len(set(hits)) != len(hits) for hits in rows):
                raise ValueError(f'invalid rankings: {member}, {mode}')
            for i, row in enumerate(group):
                run[row['query_id']] = dict(zip(FORMS, rows[i * len(FORMS): (i + 1) * len(FORMS)]))
        print(f'Checked {member}', flush=True)
    for mode in ('baseline', 'snowball'):
        if runs[mode] != json.loads((dev / f'{mode}.json').read_text()):
            raise ValueError(f'{mode} differs from the saved ranking')
    run = runs['rs-morphy4']
    unknown = {}
    for topic, result in run.items():
        for form, hits in result.items():
            for rank, aid in enumerate(hits, 1):
                if (topic, aid) not in known:
                    unknown.setdefault((topic, aid), {})[form] = rank
    queue = [dict(query_id=q, article_id=a, ranks=ranks) for (q, a), ranks in sorted(unknown.items())]
    report = {
        'judged_pairs': len(known), 'unjudged_pairs': len(queue),
        'overall': {mode: score(ranking, judgments) for mode, ranking in runs.items()},
    }
    args.output.mkdir()
    (args.output / 'rs-morphy4.json').write_text(json.dumps(run, indent=2) + '\n')
    (args.output / 'rs-morphy4-unjudged.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in queue))
    (args.output / 'rs-morphy4-comparison.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
