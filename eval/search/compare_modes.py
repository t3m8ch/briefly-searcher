"""Compare application search modes on frozen, fully judged dev rankings."""
import argparse
from collections import defaultdict
from hashlib import file_digest
import json
from math import log2
from pathlib import Path
from statistics import mean, median
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'database', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--prototype-rankings', type=Path, help='saved top-50 from draft PR #45')
    parser.add_argument('--bm25', action='store_true', help='compare original and tuned RuWordNet, on both query forms')
    args = parser.parse_args()
    prototype = json.loads(args.prototype_rankings.read_text()) if args.prototype_rankings else None
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    read = lambda name: [json.loads(line) for line in (dev / name).read_text().splitlines()]
    queries = {q['query_id']: q for q in read('queries.jsonl')}
    forms = ('query', 'short_query') if args.bm25 else ('query',)
    labels = defaultdict(dict)
    for r in read('judgments.jsonl'):
        labels[r['query_id']][r['article_id']] = r
    control = json.loads((dev / 'snowball.json').read_text())
    application_control = json.loads((dev / 'application-modes/report.json').read_text()) if args.bm25 else None
    with args.database.open('rb') as stream:
        dictionary_sha256 = file_digest(stream, 'sha256').hexdigest()
    if application_control and dictionary_sha256 != application_control['dictionary_sha256']:
        raise ValueError('dictionary differs from the RuWordNet control')
    snapshots = defaultdict(list)
    for t in queries:
        snapshots[manifest[t]['archive_member']].append(t)
    runs, timing = {}, {}
    for member, topics in snapshots.items():
        path = args.archive / member
        with path.open('rb') as stream:
            checksum = file_digest(stream, 'sha256').hexdigest()
        if any(checksum != manifest[t]['sha256'] for t in topics):
            raise ValueError(f'snapshot differs: {member}')
        cases = [(t, form) for form in forms for t in topics]
        flags = ['--bm25'] if args.bm25 else []
        data = json.loads(subprocess.check_output([str(args.runner.resolve()), *flags, str(path),
                                                   str(args.database), *(queries[t][form] for t, form in cases)]))
        timing[member] = {'dictionary_ms': data['dictionary_ms'], 'build_ms': {k: v['build_ms'] for k,v in data['runs'].items()}}
        for mode, result in data['runs'].items():
            for (t, form), row in zip(cases, result['queries'], strict=True):
                if mode == 'legacy' and row['top20'] != control[t][form]:
                    raise ValueError(f'legacy differs: {t}/{form}')
                if mode == 'ruwordnet' and form == 'query':
                    if prototype is not None and row['top50'] != prototype[t]['one_pos_hop']:
                        raise ValueError(f'prototype differs: {t}')
                    if application_control and row['top50'] != application_control['runs'][mode][t]['top50']:
                        raise ValueError(f'RuWordNet control differs: {t}')
                key = f'{mode}/{form}' if args.bm25 else mode
                runs.setdefault(key, {})[t] = row
    depth = 'top20' if args.bm25 else 'top50'
    missing = {(t, a) for rows in runs.values() for t, row in rows.items()
               for a in row[depth] if a not in labels[t]}
    if missing:
        raise ValueError(f'unjudged pairs in {depth}: {sorted(missing)}')
    overall = {}
    for mode, rows in runs.items():
        unjudged_top50 = {(t, a) for t, r in rows.items() for a in r['top50'] if a not in labels[t]}
        totals = dict(empty=sum(not r['top20'] for r in rows.values()), median_query_us=median(r['query_us'] for r in rows.values()))
        if args.bm25:
            totals['unjudged_top50'] = len(unjudged_top50)
        for label in ('news', 'analysis'):
            ndcg, recall20, recall50 = [], [], []
            for t, row in rows.items():
                public_grades = [labels[t][a][label] for a in row['top20']]
                ideal = sorted((r[label] for r in labels[t].values()), reverse=True)
                def dcg(values):
                    return sum(g / log2(i + 2) for i,g in enumerate(values[:10]))
                if denominator := dcg(ideal): ndcg.append(dcg(public_grades) / denominator)
                if relevant := sum(g >= 2 for g in ideal):
                    recall20.append(sum(g >= 2 for g in public_grades) / relevant)
                    if not unjudged_top50:
                        recall50.append(sum(labels[t][a][label] >= 2 for a in row['top50']) / relevant)
            totals[label] = {'ndcg@10': mean(ndcg), 'recall@20': mean(recall20)}
            if not unjudged_top50:
                totals[label]['recall@50'] = mean(recall50)
        overall[mode] = totals
    report = dict(judged_pairs=sum(map(len, labels.values())), dictionary_sha256=dictionary_sha256,
                  unjudged=sorted(missing), overall=overall, timings=timing, runs=runs)
    with args.output.open('x') as out:
        print(json.dumps(report, indent=2), file=out)
    print(json.dumps(overall, indent=2))


if __name__ == '__main__':
    main()
