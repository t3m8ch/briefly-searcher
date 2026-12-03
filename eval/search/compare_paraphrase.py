"""Compare content60 with and without a generated rewrite at depth 50."""
import argparse
from collections import defaultdict
from datetime import datetime
from hashlib import file_digest
import json
from pathlib import Path
from statistics import mean
import subprocess
import sys

# Allow the sibling helper when running with -I; never import from the snapshot directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from compare import MODES, dcg, read_jsonl

LIMIT = 50
RRF_K = 60


def positions(hits):
    return {aid: rank for rank, aid in enumerate(hits, 1)}


def fuse(original, rewrite):
    first, second = positions(original), positions(rewrite)

    def key(aid):
        score = sum(1 / (RRF_K + ranks[aid]) for ranks in (first, second) if aid in ranks)
        return -score, first.get(aid, LIMIT + 1), second.get(aid, LIMIT + 1), aid

    return sorted(first.keys() | second.keys(), key=key)[:LIMIT]


def metrics(hits, labels, mode):
    grades = [labels.get(aid, {}).get(mode, 0) for aid in hits]
    ideal = sorted((row[mode] for row in labels.values()), reverse=True)
    ideal_dcg = dcg(ideal)
    relevant = sum(grade >= 2 for grade in ideal)
    found = sum(grade >= 2 for grade in grades)
    return {'ndcg@10': dcg(grades) / ideal_dcg if ideal_dcg else None,
            'recall@50': found / relevant if relevant else None,
            'known_relevant_found': found, 'known_relevant_total': relevant}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('runner', 'extracted_archive', 'paraphrases', 'output', 'annotation_pack'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    dev = root / 'dev'
    manifest = json.loads((root / 'manifest.json').read_text())['snapshots']
    queries = {q['query_id']: q for q in read_jsonl(dev / 'queries.jsonl')}
    control = json.loads((dev / 'content50/rankings.json').read_text())
    rewrites = json.loads(args.paraphrases.read_text())['queries']
    if (len(rewrites) != len(queries) or {q['query_id'] for q in rewrites} != queries.keys()
            or any(q['query'] != queries[q['query_id']]['query'] for q in rewrites)):
        raise ValueError('paraphrases do not match dev queries')
    rewrites = {q['query_id']: q['paraphrase'] for q in rewrites}

    labels = {t: {} for t in queries}
    for row in read_jsonl(dev / 'judgments.jsonl'):
        docs = labels[row['query_id']]
        aid = row['article_id']
        if aid in docs or any(type(row[m]) is not int or not 0 <= row[m] <= 3 for m in MODES):
            raise ValueError(f'invalid or duplicate judgment: {row["query_id"]}/{aid}')
        docs[aid] = row
    known = {(t, a) for t, docs in labels.items() for a in docs}
    pool = [(r['query_id'], r['article_id']) for r in read_jsonl(dev / 'pools.jsonl')]
    if len(pool) != len(known) or set(pool) != known:
        raise ValueError('judgments do not match pool')

    groups = defaultdict(list)
    for t in queries:
        groups[manifest[t]['archive_member']].append(t)
    variants = ('original', 'rewrite', 'combined')
    rankings, topics, queue, pack = {}, {}, [], []
    for member, group in groups.items():
        path = args.extracted_archive / member
        with path.open('rb') as f:
            digest = file_digest(f, 'sha256').hexdigest()
        if any(digest != manifest[t]['sha256'] for t in group):
            raise ValueError(f'invalid snapshot: {member}')
        rows = json.loads(subprocess.check_output([
            str(args.runner.resolve()), 'snowball-content50', str(path),
            *(text for t in group for text in (queries[t]['query'], rewrites[t])),
        ]))
        if len(rows) != 2 * len(group):
            raise ValueError(f'invalid query count: {member}')
        pending = []
        for i, t in enumerate(group):
            original, rewrite = rows[2*i:2*i+2]
            if original != control[t]['query'] or any(
                len(hits) != len(set(hits)) or len(hits) > LIMIT for hits in (original, rewrite)
            ):
                raise ValueError(f'control mismatch or invalid ranking: {t}')
            runs = rankings[t] = dict(zip(variants, (original, rewrite, fuse(original, rewrite)), strict=True))
            topics[t] = {
                v: dict(returned=len(hits), unjudged=sum(a not in labels[t] for a in hits),
                        **{m: metrics(hits, labels[t], m) for m in MODES})
                for v, hits in runs.items()
            }
            ranks = {v: positions(hits) for v, hits in runs.items()}
            for a in sorted((ranks['original'].keys() | ranks['combined'].keys()) - labels[t].keys()):
                pending.append(dict(query_id=t, article_id=a,
                                    ranks={v: r[a] for v, r in ranks.items() if a in r}))
        ids = {r['article_id'] for r in pending}
        if ids:
            with path.open() as f:
                docs = {row[0]: row[1:] for line in f if (row := json.loads(line))[0] in ids}
            for row in pending:
                t, a = row['query_id'], row['article_id']
                date, text = docs[a]
                if not text.strip() or datetime.fromisoformat(date) >= datetime.fromisoformat(queries[t]['cutoff_at']):
                    raise ValueError(f'invalid article: {t}/{a}')
                pack.append(dict(queries[t], **{k: row[k] for k in ('article_id', 'ranks')},
                                 published_at=date, search_text=text))
            queue.extend(pending)
        print(f'Checked {member}', flush=True)

    overall = {}
    for v in variants:
        details = [topic[v] for topic in topics.values()]
        stats = overall[v] = dict(returned=sum(d['returned'] for d in details),
                                  empty=sum(not d['returned'] for d in details),
                                  unjudged=sum(d['unjudged'] for d in details))
        for m in MODES:
            stats[m] = {}
            for field in ('ndcg@10', 'recall@50'):
                values = [d[m][field] for d in details if d[m][field] is not None]
                stats[m][field] = mean(values) if values else None
                stats[m][field + '_n'] = len(values)
    report = dict(judged_pairs=len(known), unjudged_pairs=len(queue),
                  unjudged_added_by_fusion=sum('original' not in r['ranks'] for r in queue),
                  limit=LIMIT, rrf_k=RRF_K, overall=overall, topics=topics)
    args.output.mkdir(exist_ok=True)
    for name, data in [('rankings.json', rankings), ('report.json', report)]:
        with (args.output / name).open('x') as f:
            print(json.dumps(data, indent=2), file=f)
    for path, rows in [(args.output / 'unjudged.jsonl', queue), (args.annotation_pack, pack)]:
        with path.open('x') as f:
            for row in rows:
                print(json.dumps(row, ensure_ascii=False), file=f)
    print(json.dumps(overall, indent=2))


if __name__ == '__main__':
    main()
