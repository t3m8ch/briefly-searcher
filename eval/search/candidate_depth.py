"""Measure known relevant content60 candidates at depths 20 and 50."""
import argparse
from collections import defaultdict
from datetime import datetime
from hashlib import file_digest
import json
from pathlib import Path
from statistics import mean
import subprocess

from compare import FORMS, MODES, read_jsonl


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'snapshots', 'output', 'annotation_pack'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    queries = {q['query_id']: q for q in read_jsonl(dev / 'queries.jsonl')}
    labels = {t: {} for t in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        docs = labels[row['query_id']]
        aid = row['article_id']
        if aid in docs or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid or duplicate judgment: {row["query_id"]}/{aid}')
        docs[aid] = row
    pool = [(r['query_id'], r['article_id']) for r in read_jsonl(dev / 'pools.jsonl')]
    keys = {(t, a) for t, docs in labels.items() for a in docs}
    if len(pool) != len(keys) or set(pool) != keys:
        raise ValueError('judgments do not match pool')
    control = json.loads((dev / 'content60/rankings.json').read_text())['content60']
    groups = defaultdict(list)
    for t in queries:
        groups[manifest[t]['archive_member']].append(t)
    rankings, details, queue, pack = {}, {}, [], []
    for member, topics in groups.items():
        path = args.snapshots / member
        with path.open('rb') as f:
            digest = file_digest(f, 'sha256').hexdigest()
        if any(digest != manifest[t]['sha256'] for t in topics):
            raise ValueError(f'invalid snapshot: {member}')
        results = json.loads(subprocess.check_output([
            str(args.runner.resolve()), 'snowball-content50', str(path),
            *(queries[t][form] for t in topics for form in FORMS),
        ]))
        if len(results) != len(topics) * len(FORMS):
            raise ValueError('invalid query count')
        missing = defaultdict(dict)
        for i, t in enumerate(topics):
            rankings[t] = dict(zip(FORMS, results[2*i:2*i+2], strict=True))
            details[t] = {}
            for form, hits in rankings[t].items():
                if hits[:20] != control[t][form] or len(hits) != len(set(hits)) or len(hits) > 50:
                    raise ValueError(f'control mismatch or invalid ranking: {t}/{form}')
                for rank, aid in enumerate(hits, 1):
                    if aid not in labels[t]:
                        missing[t, aid][form] = rank
                stats = details[t][form] = {'returned50': len(hits), 'unjudged50': sum(a not in labels[t] for a in hits)}
                for mode in MODES:
                    relevant = {a for a, row in labels[t].items() if row[mode] >= 2}
                    tail = [{'article_id': a, 'rank': rank} for rank, a in enumerate(hits[20:], 21) if a in relevant]
                    stats[mode] = {'known_relevant': len(relevant), 'found20': len(relevant.intersection(hits[:20])),
                                   'found50': len(relevant.intersection(hits)), 'useful_tail': tail}
        if missing:
            ids = {a for _, a in missing}
            with path.open() as f:
                docs = {r[0]: r[1:] for line in f if (r := json.loads(line))[0] in ids}
            for (t, aid), ranks in sorted(missing.items()):
                date, text = docs[aid]
                if not text.strip() or datetime.fromisoformat(date) >= datetime.fromisoformat(queries[t]['cutoff_at']):
                    raise ValueError(f'invalid article: {t}/{aid}')
                queue.append(dict(query_id=t, article_id=aid, ranks=ranks))
                pack.append(dict(queries[t], article_id=aid, published_at=date, search_text=text))
    overall = {}
    for form in FORMS:
        stats = [d[form] for d in details.values()]
        overall[form] = {'returned50': sum(r['returned50'] for r in stats), 'unjudged50': sum(r['unjudged50'] for r in stats)}
        for mode in MODES:
            eligible = [r[mode] for r in stats if r[mode]['known_relevant']]
            overall[form][mode] = {
                'recall20_known': mean(r['found20'] / r['known_relevant'] for r in eligible) if eligible else None,
                'recall50_known': mean(r['found50'] / r['known_relevant'] for r in eligible) if eligible else None,
                'topics_with_extra_known_useful': sum(bool(r['useful_tail']) for r in eligible),
                'topics_rescued_from_zero_known_useful': sum(not r['found20'] and bool(r['found50']) for r in eligible),
                'extra_known_useful': sum(len(r['useful_tail']) for r in eligible),
                'recall_n': len(eligible),
            }
    args.output.mkdir()
    report = {'judged_pairs': len(keys), 'unjudged_pairs_in_top50': len(queue), 'overall': overall, 'topics': details}
    for name, data in [('rankings.json', rankings), ('report.json', report)]:
        (args.output / name).write_text(json.dumps(data, indent=2) + '\n')
    for file, records in [(args.output / 'unjudged.jsonl', queue), (args.annotation_pack, pack)]:
        with file.open('x') as out:
            for row in records:
                print(json.dumps(row, ensure_ascii=False), file=out)
    print(json.dumps(overall, indent=2))


if __name__ == '__main__':
    main()
