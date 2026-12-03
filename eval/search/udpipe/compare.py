"""Compare both SynTagRus tokenizations with saved dev rankings."""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from compare import FORMS, read_jsonl, score


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'library', 'model', 'snapshot_root', 'output'):
        p.add_argument(name, type=Path)
    args = p.parse_args()
    root = Path(__file__).resolve().parents[1]
    dev = root / 'dev'
    queries = read_jsonl(dev / 'queries.jsonl')
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    labels = defaultdict(dict)
    for row in read_jsonl(dev / 'judgments.jsonl'):
        topic, aid = row['query_id'], row['article_id']
        if aid in labels[topic] or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in ('news', 'analysis')):
            raise ValueError(f'invalid judgment: {topic}/{aid}')
        labels[topic][aid] = row
    known = {(t, a) for t, docs in labels.items() for a in docs}
    pool = [(row['query_id'], row['article_id']) for row in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(known) or set(pool) != known:
        raise ValueError('judgments do not match pool')
    groups = defaultdict(list)
    for q in queries:
        groups[manifest[q['query_id']]['archive_member']].append(q)
    modes = ('tantivy', 'native')
    files = {name: dev / file for name, file in [('baseline', 'baseline.json'), ('snowball', 'snowball.json'), ('rs-morphy4', 'rs-morphy4/rs-morphy4.json')]}
    runs = {name: json.loads(path.read_text()) for name, path in files.items()}
    runs.update({f'udpipe-{mode}': {} for mode in modes})
    timings = {mode: {} for mode in modes}
    for member, group in groups.items():
        path = args.snapshot_root / member
        with path.open('rb') as f:
            digest = hashlib.file_digest(f, 'sha256').hexdigest()
        if any(digest != manifest[q['query_id']]['sha256'] for q in group):
            raise ValueError(f'invalid snapshot: {member}')
        for mode in modes:
            print(member, mode, flush=True)
            out = json.loads(subprocess.check_output([
                str(args.runner.resolve()), str(args.library.resolve()), str(args.model.resolve()),
                mode, str(path), *(q[form] for q in group for form in FORMS),
            ]))
            rows = out.pop('queries')
            if len(rows) != 2 * len(group):
                raise ValueError('invalid query count')
            timings[mode][member] = {**out, 'query_median_ms': [r['median_ms'] for r in rows]}
            for i, q in enumerate(group):
                hits = [r['hits'] for r in rows[2*i:2*i+2]]
                if any(len(h) > 20 or len(h) != len(set(h)) for h in hits):
                    raise ValueError('invalid ranking')
                runs[f'udpipe-{mode}'][q['query_id']] = dict(zip(FORMS, hits))
    unknown = defaultdict(dict)
    for mode, ranking in runs.items():
        for topic, forms in ranking.items():
            for form, hits in forms.items():
                for rank, aid in enumerate(hits, 1):
                    if (topic, aid) not in known:
                        unknown[topic, aid].setdefault(mode, {})[form] = rank
    queue = [{'query_id': t, 'article_id': a, 'ranks': ranks} for (t, a), ranks in sorted(unknown.items())]
    with args.model.open('rb') as f:
        model_hash = hashlib.file_digest(f, 'sha256').hexdigest()
    perf = {mode: {
        'tag_total_seconds': sum(s['tag_seconds'] for s in snapshots.values()),
        'index_total_seconds': sum(s['build_seconds'] for s in snapshots.values()),
        'median_of_query_medians_ms': statistics.median(ms for s in snapshots.values() for ms in s['query_median_ms']),
        'snapshots': snapshots,
    } for mode, snapshots in timings.items()}
    report = {'model': args.model.name, 'model_sha256': model_hash, 'rayon_threads': os.getenv('RAYON_NUM_THREADS'), 'judged_pairs': len(known), 'unjudged_pairs': len(queue), 'overall': {mode: score(ranking, labels) for mode, ranking in runs.items()}, 'performance': perf}
    args.output.mkdir()
    for mode in modes:
        (args.output / f'udpipe-{mode}.json').write_text(json.dumps(runs[f'udpipe-{mode}'], indent=2) + '\n')
    (args.output / 'unjudged.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in queue))
    (args.output / 'comparison.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
