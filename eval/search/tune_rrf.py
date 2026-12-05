"""Tune weighted RRF over saved top-50s; leave out whole events as a sanity check."""
import argparse
from collections import defaultdict
from itertools import product
import json
from pathlib import Path
from statistics import mean

from compare_vector import FORMS, LABELS, ROOT, jsonl, score, write_report

METRICS = [(label, metric) for label in LABELS
           for metric in ('ndcg@10_lower', 'pool_recall@20')]


def fuse(rows, params, protect=0, *, limit=20):
    k, weight, depth, minimum = params
    dense = rows['vector']['top50']
    lexical = rows['ruwordnet']['top50']
    if len(lexical) < minimum:
        return dense[:limit]
    points = {article: 1 / (k + pos) for pos, article in enumerate(dense, 1)}
    for pos, article in enumerate(lexical[:depth], 1):
        points[article] = points.get(article, 0) + weight / (k + pos)
    ranked = sorted(points, key=lambda article: (-points[article], article))
    prefix = dense[:protect]
    pinned = set(prefix)
    return prefix + [article for article in ranked if article not in pinned][:limit - len(prefix)]


def aggregate(rows):
    return [mean(v for row in rows if (v := row[i]) is not None)
            for i in range(len(METRICS))]


def subtract(a, b):
    return [x - y if x is not None and y is not None else None for x, y in zip(a, b, strict=True)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('input', type=Path)
    parser.add_argument('output', type=Path)
    parser.add_argument('--protect-top10', action='store_true',
                        help='keep E5 positions 1–10 and fill the rest via RRF')
    args = parser.parse_args()
    dev = ROOT / 'dev'
    labels = defaultdict(dict)
    for path in (dev / 'judgments.jsonl', dev / 'vector-e5/judgments.jsonl'):
        for row in jsonl(path):
            labels[row['query_id']][row['article_id']] = row
    data = json.loads(args.input.read_text())['per_event']
    grid = list(product((1, 5, 10, 20, 40, 60), (.15, .25, .4, .5, .7, 1, 1.25),
                        (10, 20, 50), (0, 5, 15, 25)))
    protect = 10 if args.protect_top10 else 0
    result = []
    for form in FORMS:
        def measure(topic, ids):
            scores = {label: score(ids, {a: r[label] for a, r in labels[topic].items()})
                      for label in LABELS}
            return [scores[label].get(metric) for label, metric in METRICS]

        def evaluate(params):
            evaluated = {}
            for topic, runs in data.items():
                ids = fuse(runs[form], params, protect)
                if ids[:protect] != runs[form]['vector']['top50'][:protect]:
                    raise ValueError(f'E5 prefix changed: {topic}/{form}')
                if any(a not in labels[topic] for a in ids):
                    return None
                evaluated[topic] = measure(topic, ids)
            return evaluated

        baseline = {t: measure(t, r[form]['vector']['top50'][:20]) for t, r in data.items()}
        original = {t: measure(t, r[form]['rrf']['top50'][:20]) for t, r in data.items()}
        candidates = [(p, v) for p in grid if (v := evaluate(p)) is not None]

        def pick(topics):
            control = aggregate([baseline[t] for t in topics])

            def key(candidate):
                params, values = candidate
                delta = subtract(aggregate([values[t] for t in topics]), control)
                # Prefer the largest worst-metric gain, then overall gain, then
                # the smaller gate when scores are tied.
                return min(delta), mean(delta), -params[3]

            return max(candidates, key=key)

        params, tuned = pick(list(data))
        held_out, folds = {}, {}
        for topic in data:
            fold_params, fold_values = pick([t for t in data if t != topic])
            held_out[topic] = fold_values[topic]
            folds[topic] = dict(params=fold_params, delta=subtract(fold_values[topic], baseline[topic]))
        result.append(dict(form=form, params=params, eligible=len(candidates),
                           vector=aggregate(list(baseline.values())), original_rrf=aggregate(list(original.values())),
                           tuned=aggregate(list(tuned.values())), held_out=aggregate(list(held_out.values())),
                           tuned_by_event={t: subtract(v, baseline[t]) for t, v in tuned.items()}, folds=folds))
        if protect:
            fixed = {}
            for name, profile in [('equal', (60, 1, 50, 0)), ('light', (10, .5, 20, 0))]:
                values = evaluate(profile)
                if values is None:
                    raise ValueError(f'unjudged top-20 hits for {name}/{form}')
                fixed[name] = dict(params=profile, overall=aggregate(list(values.values())),
                                   by_event={t: subtract(v, baseline[t]) for t, v in values.items()})
            result[-1]['fixed'] = fixed
    report = dict(metrics=[f'{label}/{m}' for label, m in METRICS], grid_size=len(grid), rows=result)
    if protect:
        report['protected_prefix'] = protect
        report['pool_pairs'] = sum(map(len, labels.values()))
        report['judged_pairs'] = sum(all(row[label] is not None for label in LABELS)
                                     for topic in labels.values() for row in topic.values())
    write_report(args.output, report)


if __name__ == '__main__':
    main()
