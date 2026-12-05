"""Adaptive lexical weight from query length and agreement of the two rankings."""
import argparse
from collections import defaultdict
from itertools import product
import json
from pathlib import Path
import re

from compare_vector import FORMS, ROOT, jsonl, score, write_report
from tune_rrf import METRICS, aggregate, fuse, mean, subtract


def features(query, rows):
    lexical = rows['ruwordnet']['top50']
    dense = rows['vector']['top50']
    return (len(re.findall(r'\w+', query)), len(lexical),
            len(set(lexical[:10]) & set(dense[:20])) / max(1, min(10, len(lexical))))


def weight(values, params):
    _, scale, alpha, beta, minimum, _ = params
    length, count, agreement = values
    if count < minimum or count == 0:
        return 0.0
    return min(2.0, scale * (3 / max(length, 1)) ** alpha * (.25 + .75 * agreement) ** beta)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('input', type=Path)
    parser.add_argument('output', type=Path)
    parser.add_argument('--no-gate', action='store_true', help='never disable nonempty lexical rankings')
    parser.add_argument('--best-control', action='store_true', help='optimize against the better of E5 and ordinary RRF per metric')
    args = parser.parse_args()
    dev = ROOT / 'dev'
    data = json.loads(args.input.read_text())['per_event']
    queries = {r['query_id']: r for r in jsonl(dev / 'queries.jsonl')}
    labels = defaultdict(dict)
    for path in (dev / 'judgments.jsonl', dev / 'vector-e5/judgments.jsonl'):
        for row in jsonl(path):
            topic, article = row['query_id'], row['article_id']
            if article in labels[topic]:
                raise ValueError(f'duplicate judgment: {topic}/{article}')
            labels[topic][article] = row
    cases = [(topic, form) for topic in data for form in FORMS]
    inputs = {c: features(queries[c[0]][c[1]], data[c[0]][c[1]]) for c in cases}

    def measure(case, ids):
        grades = labels[case[0]]
        if any(a not in grades for a in ids):
            raise ValueError(f'unjudged top-20: {case}')
        return [score(ids, {a: r[label] for a, r in grades.items()}).get(metric)
                for label, metric in METRICS]

    def evaluate(params):
        k, _, _, _, _, depth = params
        return {c: measure(c, fuse(data[c[0]][c[1]], (k, weight(inputs[c], params), depth, 0)))
                for c in cases}

    def control(mode):
        return {c: measure(c, data[c[0]][c[1]][mode]['top50'][:20]) for c in cases}

    def metrics(values, subset):
        return {form: aggregate([values[c] for c in subset if c[1] == form]) for form in FORMS}

    base = control('vector')
    grid = list(product((5, 10, 20, 60), (.5, 1, 1.5), (0, 1, 2), (0, 1, -1),
                        (0,) if args.no_gate else (0, 10), (20, 50)))
    ordinary = control('rrf')
    candidates = [(params, evaluate(params)) for params in grid]

    def pick(subset):
        baseline = metrics(base, subset)
        if args.best_control:
            other = metrics(ordinary, subset)
            baseline = {form: [max(a, b) for a, b in zip(baseline[form], other[form], strict=True)]
                        for form in FORMS}

        def objective(candidate):
            values = metrics(candidate[1], subset)
            delta = [d for form in FORMS for d in subtract(values[form], baseline[form])]
            return min(delta), mean(delta)

        return max(candidates, key=objective)

    params, selected = pick(cases)
    held, folds = {}, {}
    for topic in data:
        profile, values = pick([c for c in cases if c[0] != topic])
        held.update({c: values[c] for c in cases if c[0] == topic})
        folds[topic] = dict(params=profile, weights={f: weight(inputs[topic, f], profile) for f in FORMS})
    fixed = (10, 1, 1, 0, 0, 20)
    variants = dict(vector=base, rrf=ordinary, adaptive_length=evaluate(fixed),
                    adaptive_tuned=selected, adaptive_held_out=held)
    report = dict(
        grid_size=len(grid), metrics=[f'{l}/{m}' for l, m in METRICS],
        params=params, length_only_params=fixed, folds=folds,
        pool_pairs=sum(map(len, labels.values())),
        judged_pairs=sum(all(r[l] is not None for l in ('news', 'analysis')) for g in labels.values() for r in g.values()),
        overall={name: metrics(values, cases) for name, values in variants.items()},
        events={topic: {form: dict(features=inputs[topic, form], weight=weight(inputs[topic, form], params),
                                   deltas={name: subtract(values[topic, form], base[topic, form])
                                           for name, values in variants.items()}) for form in FORMS} for topic in data},
    )
    if args.no_gate or args.best_control:
        report['no_gate'] = args.no_gate
        report['best_control'] = args.best_control
        if args.no_gate:
            assert all(weight(inputs[c], params) > 0 for c in cases if inputs[c][1])
            assert all(w > 0 for t in data for f, w in folds[t]['weights'].items() if inputs[t, f][1])
    write_report(args.output, report)


if __name__ == '__main__':
    main()
