"""Compare pure BGE at multiple candidate depths on the same judgment pool."""
import argparse
from collections import Counter, defaultdict
from math import isfinite
from pathlib import Path
from statistics import median, quantiles

from compare_rerank import DEV, VECTOR, candidates, mean_metrics, metrics, read
from compare_vector import LABELS, jsonl, sha256, write_report


def score_runs(path, depth):
    raw = read(path)
    control = dict(candidates(depth))
    runs = {}
    for row in raw['runs']:
        case = row['topic'], row['form']
        ids = control[case][1]
        scores = dict(row['scores'])
        if case in runs or len(row['scores']) != depth or set(scores) != set(ids) or not all(
                isfinite(value) for value in scores.values()):
            raise ValueError(f'invalid scores for {case} at depth {depth}')
        # Stable sort uses the upstream order for ties.
        ranked = sorted(ids, key=lambda article: -scores[article])[:20]
        runs[case] = dict(top20=ranked, elapsed_ms=row['elapsed_ms'], scores=row['scores'])
    if runs.keys() != control.keys():
        raise ValueError(f'case set differs at depth {depth}')
    return {k: v for k, v in raw.items() if k != 'runs'}, runs


def compare(args):
    inputs = {20: args.scores20, 50: args.scores50}
    if args.scores30:
        inputs[30] = args.scores30
    models, runs = {}, {}
    control = dict(candidates())
    prefix = control
    config_keys = ('model_sha256', 'max_length', 'batch_size', 'provider')
    for depth, path in sorted(inputs.items()):
        mode = f'bge{depth}'
        models[mode], runs[mode] = score_runs(path, depth)
        if any(models[mode][k] != models['bge20'][k] for k in config_keys):
            raise ValueError('model configurations differ')
        expanded = dict(candidates(depth))
        if prefix.keys() != expanded.keys() or any(
                ids != expanded[case][1][:len(ids)] for case, (_, ids) in prefix.items()):
            raise ValueError('depths do not share the same candidate prefix')
        prefix = expanded
    labels = defaultdict(dict)
    paths = [DEV / 'judgments.jsonl', VECTOR / 'judgments.jsonl', *args.judgments]
    for path in paths:
        for row in jsonl(path):
            topic, article = row['query_id'], row['article_id']
            if article in labels[topic] or any(row[label] is not None and (
                    type(row[label]) is not int or not 0 <= row[label] <= 3) for label in LABELS):
                raise ValueError(f'duplicate or invalid judgment: {topic}/{article}')
            labels[topic][article] = row
    missing = set()
    unresolved = set()
    per_event = defaultdict(dict)
    aggregate = defaultdict(list)
    changes = []
    for (topic, form), (_, ids) in control.items():
        compared = dict(adaptive_rrf=dict(top20=ids),
                        **{mode: batch[topic, form] for mode, batch in runs.items()})
        per_event[topic][form] = compared
        changes.append(len(set(compared['bge50']['top20']) - set(ids)))
        for mode, run in compared.items():
            ranked = run['top20']
            missing.update((topic, a) for a in ranked if a not in labels[topic])
            unresolved.update((topic, a) for a in ranked if a in labels[topic] and any(
                labels[topic][a][label] is None for label in LABELS))
            for label in LABELS:
                grades = {a: r[label] for a, r in labels[topic].items()}
                # Unknown contributions count only towards the lower-bound diagnostic.
                grades.update({a: None for a in ranked if a not in grades})
                run[label] = metrics(ranked, grades)
                aggregate[form, mode, label].append(run[label])
    if args.missing:
        documents = {(row['topic'], doc['id']): doc for row in read(args.jobs50)
                     for doc in row['documents']}
        queries = {row['query_id']: row for row in jsonl(DEV / 'queries.jsonl')}
        write_report(args.missing, [dict(query_id=topic, article_id=article, query=queries[topic],
                                        published_at=documents[topic, article]['published_at'],
                                        text=documents[topic, article]['text'])
                                   for topic, article in sorted(missing)])
    if missing and not args.allow_missing:
        raise ValueError(f'{len(missing)} pairs require judgments; use --missing to export them')

    def latency(runs):
        times = [r['elapsed_ms'] for r in runs.values()]
        return dict(median=median(times), p90=quantiles(times, n=10, method='inclusive')[8])

    return dict(inference=models['bge50'], latency_ms={mode: latency(batch) for mode, batch in runs.items()},
                cases=len(control), pool_pairs=sum(map(len, labels.values())),
                pool_inputs={path.name: sha256(path) for path in paths},
                missing_pairs=len(missing), unresolved_top20_pairs=len(unresolved),
                replacements=dict(total=sum(changes), distribution=dict(sorted(Counter(changes).items()))),
                overall=[dict(form=form, mode=mode, label=label, **mean_metrics(rows))
                         for (form, mode, label), rows in aggregate.items()], per_event=per_event)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('scores20', 'scores50', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--scores30', type=Path)
    parser.add_argument('--missing', type=Path)
    parser.add_argument('--jobs50', type=Path, help='required with --missing')
    parser.add_argument('--judgments', type=Path, action='append', default=[])
    parser.add_argument('--allow-missing', action='store_true', help='allow a provisional report')
    args = parser.parse_args()
    if args.missing and not args.jobs50:
        parser.error('--missing requires --jobs50')
    write_report(args.output, compare(args))


if __name__ == '__main__':
    main()
