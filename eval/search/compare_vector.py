"""Prepare frozen E5 jobs, then compare dense, lexical and RRF rankings."""
import argparse
from collections import defaultdict
from hashlib import file_digest
import json
from math import log2
from pathlib import Path
from statistics import mean
import subprocess

ROOT = Path(__file__).resolve().parent
FORMS = ('query', 'short_query')
LABELS = ('news', 'analysis')
DEPTH = 50


def jsonl(path):
    with path.open() as stream:
        for line in stream:
            yield json.loads(line)


def sha256(path):
    with path.open('rb') as stream:
        return file_digest(stream, 'sha256').hexdigest()


def jobs(archive):
    manifest = json.loads((ROOT / 'manifest.json').read_text())['snapshots']
    grouped = {}
    for q in jsonl(ROOT / 'dev/queries.jsonl'):
        topic = q['query_id']
        entry = manifest[topic]
        path = (archive / entry['archive_member']).resolve()
        if path not in grouped:
            grouped[path] = dict(path=str(path), sha256=sha256(path), cases=[], queries=[])
        job = grouped[path]
        if job['sha256'] != entry['sha256']:
            raise ValueError(f'snapshot differs: {path.name}')
        for form in FORMS:
            job['cases'].append([topic, form])
            job['queries'].append(q[form])
    return list(grouped.values())


def rrf(*rankings, k=60):
    scores = defaultdict(float)
    for ranking in rankings:
        for pos, article in enumerate(ranking, 1):
            scores[article] += 1 / (k + pos)
    return sorted(scores, key=lambda article: (-scores[article], article))[:DEPTH]


def score(ranking, grades):
    """Score the fixed pool without treating unknown grades as judgments."""
    ideal = sorted((g for g in grades.values() if g is not None), reverse=True)

    def dcg(values):
        return sum(g / log2(i + 2) for i, g in enumerate(values[:10]))

    ideal_dcg = dcg(ideal)
    judged = [grades.get(a) for a in ranking]
    results = {}
    if ideal_dcg:
        results['ndcg@10_lower'] = dcg([g or 0 for g in judged]) / ideal_dcg
        # Fully judged top-10 still has an exact metric on the current pool.
        if None not in judged[:10]:
            results['ndcg@10'] = results['ndcg@10_lower']
    if relevant := sum(g >= 2 for g in ideal):
        for k in (20, DEPTH):
            results[f'pool_recall@{k}'] = sum(g is not None and g >= 2 for g in judged[:k]) / relevant
    return results


def check_ranking(ids):
    if len(ids) != len(set(ids)) or len(ids) > DEPTH:
        raise ValueError('invalid top-50')
    return ids


def compare(args):
    specs = jobs(args.archive)
    dense = json.loads(args.dense.read_text())
    legacy_control = json.loads((ROOT / 'dev/snowball.json').read_text())
    control = json.loads((ROOT / 'dev/application-modes/report.json').read_text())
    if sha256(args.dictionary) != control['dictionary_sha256']:
        raise ValueError('dictionary differs from control')
    labels = defaultdict(dict)
    for path in [ROOT / 'dev/judgments.jsonl', *args.judgments]:
        for row in jsonl(path):
            topic, article = row['query_id'], row['article_id']
            if article in labels[topic] or any(row[key] is not None and (type(row[key]) is not int or not 0 <= row[key] <= 3) for key in LABELS):
                raise ValueError(f'duplicate or invalid judgment: {topic}/{article}')
            labels[topic][article] = row
    cases = []
    for job, dense_run in zip(specs, dense['runs'], strict=True):
        if any(job[key] != dense_run[key] for key in ('cases', 'sha256')):
            raise ValueError('dense runs are from a different query set or snapshot')
        vector_rows = dense_run['rankings']
        lexical = json.loads(subprocess.check_output([str(args.lexical.resolve()), job['path'], str(args.dictionary), *job['queries']]))['runs']
        for i, ((topic, form), row) in enumerate(zip(job['cases'], vector_rows, strict=True)):
            legacy = check_ranking(lexical['legacy']['queries'][i]['top50'])
            ruwordnet = check_ranking(lexical['ruwordnet']['queries'][i]['top50'])
            vector = check_ranking(row['top50'])
            if legacy[:20] != legacy_control[topic][form]:
                raise ValueError(f'legacy control differs: {topic}/{form}')
            if form == 'query' and ruwordnet != control['runs']['ruwordnet'][topic]['top50']:
                raise ValueError(f'RuWordNet control differs: {topic}/{form}')
            cases.append((topic, form, dict(legacy=legacy, ruwordnet=ruwordnet, vector=vector, rrf=rrf(ruwordnet, vector))))
    missing = {k: set() for k in (10, 20, DEPTH)}
    unresolved = {k: set() for k in missing}
    per_event, overall = {}, []
    for form in FORMS:
        by_mode = defaultdict(list)
        for topic, kind, runs in cases:
            if kind != form:
                continue
            per_event.setdefault(topic, {})[form] = {}
            for mode, ids in runs.items():
                for k in missing:
                    missing[k].update((topic, a) for a in ids[:k] if a not in labels[topic])
                    unresolved[k].update((topic, a) for a in ids[:k] if a in labels[topic]
                                         and any(labels[topic][a][label] is None for label in LABELS))
                row = dict(
                    top50=ids,
                    unjudged_top10=sum(a not in labels[topic] for a in ids[:10]),
                    unjudged_top20=sum(a not in labels[topic] for a in ids[:20]),
                    unjudged_top50=sum(a not in labels[topic] for a in ids),
                )
                for label in LABELS:
                    grades = {a: r[label] for a, r in labels[topic].items()}
                    row[label] = score(ids, grades)
                by_mode[mode].append(row)
                per_event[topic][form][mode] = row
        for mode, rows in by_mode.items():
            flat = dict(mode=mode, form=form, empty=sum(not r['top50'] for r in rows))
            for k in (10, 20, DEPTH):
                flat[f'unjudged_top{k}'] = sum(r[f'unjudged_top{k}'] for r in rows)
            for label in LABELS:
                values = defaultdict(list)
                for row in rows:
                    for metric, value in row[label].items():
                        values[metric].append(value)
                for metric, series in values.items():
                    if metric != 'ndcg@10' or len(series) == sum(metric + '_lower' in r[label] for r in rows):
                        flat[f'{label}_{metric}'] = mean(series)
            overall.append(flat)
    report = dict(
        pool_pairs=sum(map(len, labels.values())),
        judged_pairs=sum(all(r[label] is not None for label in LABELS)
                         for topic in labels.values() for r in topic.values()),
        unresolved={str(k): len(v) for k, v in unresolved.items()},
        unjudged={str(k): len(v) for k, v in missing.items()},
        overall=overall, per_event=per_event,
        dense={key: value for key, value in dense.items() if key != 'runs'},
        latency=[{key: row[key] for key in ('encode_us', 'scan_us')}
                 for run in dense['runs'] for row in run['rankings']],
    )
    if args.require_complete and missing[20]:
        raise ValueError(f'{len(missing[20])} unjudged pairs in the union of top-20s')
    if args.missing:
        queries = {q['query_id']: q for q in jsonl(ROOT / 'dev/queries.jsonl')}
        with args.missing.open('x') as out:
            for job in specs:
                topics = {topic for topic, _ in job['cases']}
                targets = defaultdict(list)
                for topic, article in sorted(missing[20]):
                    if topic in topics:
                        targets[article].append(topic)
                for article, date, text in jsonl(Path(job['path'])):
                    for topic in targets.get(article, []):
                        print(json.dumps(dict(**queries[topic], article_id=article, published_at=date, text=text), ensure_ascii=False), file=out)
    write_report(args.output, report)


def write_report(path, report):
    with path.open('x') as stream:
        print(json.dumps(report, indent=2, ensure_ascii=False), file=stream)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    prepare = commands.add_parser('prepare')
    prepare.add_argument('archive', type=Path)
    prepare.add_argument('output', type=Path)
    prepare.set_defaults(run=lambda a: write_report(a.output, jobs(a.archive)))
    compare_parser = commands.add_parser('compare')
    for name in ('archive', 'lexical', 'dictionary', 'dense', 'output'):
        compare_parser.add_argument(name, type=Path)
    compare_parser.add_argument('--judgments', type=Path, nargs='*', default=[])
    compare_parser.add_argument('--missing', type=Path)
    compare_parser.add_argument('--require-complete', action='store_true',
                                help='require a judgment record for every top-20 pair; report null grades separately')
    compare_parser.set_defaults(run=compare)
    args = parser.parse_args()
    args.run(args)


if __name__ == '__main__':
    main()
