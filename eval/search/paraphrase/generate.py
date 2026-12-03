"""Generate exactly one ruT5 rewrite per full dev query, on CUDA only."""
import argparse
import json
from pathlib import Path
from time import perf_counter

import torch
import transformers
from transformers import T5ForConditionalGeneration, T5Tokenizer

MODEL = 'cointegrated/rut5-base-paraphraser'
REVISION = '9577830daa0775b14330b110a30376f5988ecd4f'
DECODE = dict(encoder_no_repeat_ngram_size=4, num_beams=5, do_sample=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    if not torch.cuda.is_available():
        raise RuntimeError('CUDA required; refusing to run on CPU')
    device = torch.device('cuda:0')
    print(f'{torch.cuda.get_device_name(device)}; PyTorch {torch.__version__}; CUDA {torch.version.cuda}', flush=True)
    tokenizer = T5Tokenizer.from_pretrained(MODEL, revision=REVISION)
    model = T5ForConditionalGeneration.from_pretrained(
        MODEL, revision=REVISION, use_safetensors=True,
    ).to(device).eval()
    if any(t.device != device for t in (*model.parameters(), *model.buffers())):
        raise RuntimeError('model is not fully on CUDA')
    queries = Path(__file__).resolve().parents[1] / 'dev' / 'queries.jsonl'
    rows = []
    with torch.inference_mode():
        for line in queries.read_text().splitlines():
            q = json.loads(line)
            text = q['query']
            batch = tokenizer(text, return_tensors='pt').to(device)
            if any(t.device != device for t in batch.values()):
                raise RuntimeError('input batch is not on CUDA')
            max_length = int(batch.input_ids.shape[1] * 1.5 + 10)
            torch.cuda.synchronize(device)
            start = perf_counter()
            out = model.generate(**batch, **DECODE, max_length=max_length)
            torch.cuda.synchronize(device)
            ms = round((perf_counter() - start) * 1000, 1)
            if out.device != device:
                raise RuntimeError('generated token IDs are not on CUDA')
            paraphrase = tokenizer.decode(out[0].tolist(), skip_special_tokens=True)
            rows.append(dict(query_id=q['query_id'], query=text, paraphrase=paraphrase,
                             max_length=max_length, generation_ms=ms))
            print(f'{q["query_id"]}: {paraphrase} ({ms} ms)', flush=True)
    data = dict(model=MODEL, revision=REVISION, decoding=DECODE, torch=torch.__version__,
                transformers=transformers.__version__, cuda=torch.version.cuda,
                gpu=torch.cuda.get_device_name(device), tensors_device=str(device),
                peak_allocated_mib=round(torch.cuda.max_memory_allocated(device) / 2**20, 1), queries=rows)
    with args.output.open('x') as f:
        print(json.dumps(data, ensure_ascii=False, indent=2), file=f)


if __name__ == '__main__':
    main()
