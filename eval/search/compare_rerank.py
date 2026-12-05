"""Prepare frozen adaptive-RRF top-20s and evaluate BGE permutations."""
import argparse
from collections import defaultdict
import json
from math import isfinite, log2
from pathlib import Path
from statistics import mean, median, quantiles

from compare_vector import FORMS, LABELS, ROOT, jobs, jsonl, score, sha256, write_report
from tune_adaptive_rrf import features, weight
from tune_rrf import fuse

DEV = ROOT / 'dev'
VECTOR = DEV / 'vector-e5'
K = (5, 10, 20)


def read(path):
    return json.loads(path.read_text())


def candidates(depth=20):
    ranked = read(VECTOR / 'report.json')['per_event']
    adaptive = read(VECTOR / 'rrf-adaptive-no-gate.json')
    if not adaptive['no_gate'] or adaptive['best_control']:
        raise ValueError('expected adaptive no-gate control')
    for q in jsonl(DEV / 'queries.jsonl'):
        topic = q['query_id']
        params = adaptive['folds'][topic]['params']
        for form in FORMS:
            rows = ranked[topic][form]
            lexical_weight = weight(features(q[form], rows), params)
            ids = fuse(rows, (params[0], lexical_weight, params[-1], 0), limit=depth)
            if len(ids) != depth or len(set(ids)) != depth:
                raise ValueError(f'invalid top-{depth}: {topic}/{form}')
            yield (topic, form), (q[form], ids)


def prepare(archive, depth=20):
    control = dict(candidates(depth))
    for job in jobs(archive):
        keys = [tuple(case) for case in job['cases']]
        wanted = {a for key in keys for a in control[key][1]}
        texts = {}
        for article, published_at, text in jsonl(Path(job['path'])):
            if article in wanted:
                if article in texts:
                    raise ValueError(f'duplicate article in snapshot: {article}')
                texts[article] = (published_at, text)
        for (topic, form), snapshot_query in zip(keys, job['queries'], strict=True):
            query, ids = control[topic, form]
            if query != snapshot_query:
                raise ValueError(f'query mismatch: {topic}/{form}')
            yield dict(topic=topic, form=form, query=query, documents=[
                dict(id=article, published_at=published_at, text=text)
                for article in ids for published_at, text in [texts[article]]])


def metrics(ids, grades):
    ideal = sorted((g for g in grades.values() if g is not None), reverse=True)
    actual = [grades[a] for a in ids]

    def dcg(values, k):
        return sum((g or 0) / log2(i + 2) for i, g in enumerate(values[:k]))

    result = {f'ndcg@{k}_lower': dcg(actual, k) / best
              for k in K if (best := dcg(ideal, k))}
    result['pool_recall@20'] = score(ids, grades).get('pool_recall@20')
    return result


def variants(ids, scores):
    if len(scores) != len(ids) or {a for a, _ in scores} != set(ids) or not all(
            isfinite(s) for _, s in scores):
        raise ValueError('scores do not cover the exact candidate set')
    points = dict(scores)
    original = {a: rank for rank, a in enumerate(ids, 1)}
    bge = sorted(ids, key=lambda a: (-points[a], original[a]))
    reranked = {a: rank for rank, a in enumerate(bge, 1)}
    # Equal weights on reciprocal ranks, k=10 fixed before measuring.
    blend = sorted(ids, key=lambda a: (
        -(1 / (10 + original[a]) + 1 / (10 + reranked[a])), original[a]))
    return dict(adaptive_rrf=ids, bge=bge, blend=blend)


def mean_metrics(rows):
    names = [*(f'ndcg@{k}_lower' for k in K), 'pool_recall@20']
    return {name: mean(values) if (values := [r[name] for r in rows
                                               if r.get(name) is not None]) else None
            for name in names}


def compare(raw_path):
    raw = read(raw_path)
    runs = {(r['topic'], r['form']): r for r in raw['runs']}
    control = dict(candidates())
    if runs.keys() != control.keys() or len(runs) != len(raw['runs']):
        raise ValueError('missing, extra or duplicate inference runs')
    labels = defaultdict(dict)
    for path in (DEV / 'judgments.jsonl', VECTOR / 'judgments.jsonl'):
        for row in jsonl(path):
            topic, article = row['query_id'], row['article_id']
            if article in labels[topic] or any(row[label] is not None and (
                    type(row[label]) is not int or not 0 <= row[label] <= 3) for label in LABELS):
                raise ValueError(f'duplicate or invalid judgment: {topic}/{article}')
            labels[topic][article] = row
    unresolved = set()
    per_event = defaultdict(dict)
    all_metrics = defaultdict(list)
    for (topic, form), (_, ids) in control.items():
        run = runs[topic, form]
        row = per_event[topic][form] = dict(elapsed_ms=run['elapsed_ms'], scores=run['scores'])
        for label in LABELS:
            grades = {a: entry[label] for a, entry in labels[topic].items()}
            if set(ids) - grades.keys():
                raise ValueError(f'unjudged candidates: {topic}/{form}')
            unresolved.update((topic, a) for a in ids if grades[a] is None)
        row['modes'] = {}
        for mode, ranked in variants(ids, run['scores']).items():
            if len(ranked) != len(ids) or set(ranked) != set(ids):
                raise ValueError(f'candidate set changed: {topic}/{form}/{mode}')
            result = row['modes'][mode] = dict(top20=ranked)
            for label in LABELS:
                grades = {a: entry[label] for a, entry in labels[topic].items()}
                result[label] = metrics(ranked, grades)
                if result[label]['pool_recall@20'] != row['modes']['adaptive_rrf'][label]['pool_recall@20']:
                    raise ValueError(f'Recall@20 changed: {topic}/{form}/{mode}/{label}')
                all_metrics[form, mode, label].append(result[label])
    times = [r['elapsed_ms'] for r in runs.values()]
    return dict(
        inference={k: v for k, v in raw.items() if k != 'runs'},
        latency_ms=dict(median=median(times), p90=quantiles(times, n=10, method='inclusive')[8],
                        min=min(times), max=max(times)),
        events=len(per_event), cases=len(runs), model_pairs=sum(len(r['scores']) for r in runs.values()),
        pool_pairs=sum(map(len, labels.values())), unresolved_top20_pairs=len(unresolved),
        inputs={p.name: sha256(p) for p in (VECTOR / 'report.json', VECTOR / 'rrf-adaptive-no-gate.json')},
        overall=[dict(form=form, mode=mode, label=label, **mean_metrics(rows))
                 for (form, mode, label), rows in all_metrics.items()],
        per_event=per_event,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('stage', choices=('prepare', 'compare'))
    parser.add_argument('input', type=Path, help='extracted archive for prepare, score JSON for compare')
    parser.add_argument('output', type=Path)
    parser.add_argument('--depth', type=int, choices=(20, 30, 50), default=20)
    args = parser.parse_args()
    if args.stage == 'compare' and args.depth != 20:
        parser.error('use compare_rerank_depth.py to compare depths')
    value = list(prepare(args.input, args.depth)) if args.stage == 'prepare' else compare(args.input)
    write_report(args.output, value)


if __name__ == '__main__':
    main()
