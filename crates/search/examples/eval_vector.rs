//! Offline E5 inference and exact cosine search over frozen snapshots.
use anyhow::{Context, Result, ensure};
use fastembed::{
    InitOptionsUserDefined, OutputKey, Pooling, TextEmbedding, TokenizerFiles,
    UserDefinedEmbeddingModel,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::Instant,
};

const DIM: usize = 384;
const MAX_TOKENS: usize = 256;
const MODEL_REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
const FILES: [(&str, &str); 5] = [
    (
        "model.onnx",
        "ca456c06b3a9505ddfd9131408916dd79290368331e7d76bb621f1cba6bc8665",
    ),
    (
        "tokenizer.json",
        "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
    ),
    (
        "config.json",
        "bbb7c1333fc4b3e27fbc9cd5d2070aabcc1d4dfb99917c3633e772f97545a6b6",
    ),
    (
        "special_tokens_map.json",
        "d05497f1da52c5e09554c0cd874037a083e1dc1b9cfd48034d1c717f1afc07a7",
    ),
    (
        "tokenizer_config.json",
        "a1d6bc8734a6f635dc158508bef000f8e2e5a759c7d92f984b2c86e5ff53425b",
    ),
];

fn load_model(dir: &Path, runtime: &Path) -> Result<TextEmbedding> {
    let environment = ort::init_from(runtime)?.build()?;
    let mut files = HashMap::new();
    for (name, digest) in FILES {
        let bytes = fs::read(dir.join(name)).with_context(|| format!("reading {name}"))?;
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == digest,
            "unexpected SHA-256: {name}"
        );
        files.insert(name, bytes);
    }
    let mut read = |name: &str| files.remove(name).unwrap();
    let mut model = UserDefinedEmbeddingModel::new(
        read("model.onnx"),
        TokenizerFiles {
            tokenizer_file: read("tokenizer.json"),
            config_file: read("config.json"),
            special_tokens_map_file: read("special_tokens_map.json"),
            tokenizer_config_file: read("tokenizer_config.json"),
        },
    )
    .with_pooling(Pooling::Mean);
    model.output_key = Some(OutputKey::ByName("last_hidden_state"));
    let options = InitOptionsUserDefined::new()
        .with_environment(environment)
        .with_intra_threads(2)
        .with_execution_providers(vec![ort::ep::CUDA::default().build().error_on_failure()])
        .with_max_length(MAX_TOKENS);
    Ok(TextEmbedding::try_new_from_user_defined(model, options)?)
}

fn embed(model: &mut TextEmbedding, inputs: &[String], batch: usize) -> Result<Vec<Vec<f32>>> {
    let vectors = model.embed(inputs, Some(batch))?;
    ensure!(inputs.len() == vectors.len(), "output count differs");
    for vector in &vectors {
        validate_vector(vector)?;
    }
    Ok(vectors)
}

fn validate_vector(vector: &[f32]) -> Result<()> {
    ensure!(
        vector.len() == DIM && (vector.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-4,
        "invalid embedding"
    );
    Ok(())
}

fn cache_key(passages: &[(String, [u8; 32])]) -> [u8; 32] {
    let mut key = Sha256::new();
    key.update(format!(
        "e5-fp32-fastembed-7.8.0-mean-passage:{MODEL_REVISION}:{MAX_TOKENS}:{DIM}"
    ));
    for (_, hash) in passages {
        key.update(hash);
    }
    key.finalize().into()
}

fn read_cache(path: &Path, key: [u8; 32], count: usize) -> Result<Vec<Vec<f32>>> {
    let mut file = BufReader::new(File::open(path)?);
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    ensure!(
        header == key,
        "cache belongs to another model, configuration or corpus"
    );
    let mut bytes = [0; DIM * 4];
    let mut vectors = Vec::with_capacity(count);
    for _ in 0..count {
        file.read_exact(&mut bytes)?;
        let vector: Vec<_> = bytes
            .chunks_exact(4)
            .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
            .collect();
        validate_vector(&vector)?;
        vectors.push(vector);
    }
    ensure!(
        file.fill_buf()?.is_empty(),
        "trailing bytes in vector cache"
    );
    Ok(vectors)
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut path = || {
        args.next()
            .map(PathBuf::from)
            .context("usage: eval_vector MODEL_DIR ORT_LIB JOBS_JSON BATCH_SIZE [CACHE]")
    };
    let dir = path()?;
    let runtime = path()?;
    let jobs: Value = serde_json::from_reader(File::open(path()?)?)?;
    let batch: usize = args
        .next()
        .context("missing batch size")?
        .to_str()
        .context("batch is not UTF-8")?
        .parse()?;
    let cache = args.next().map(PathBuf::from);
    ensure!(args.next().is_none() && batch > 0, "invalid arguments");
    let mut model = load_model(&dir, &runtime)?;
    let smoke = [
        "query: что случилось с Крымским мостом".to_owned(),
        "passage: Крымский мост повреждён".to_owned(),
    ];
    let check = embed(&mut model, &smoke, batch)?;
    eprintln!(
        "CUDA session probe: cosine {:.6}",
        dot(&check[0], &check[1])
    );

    let mut by_hash = HashMap::new();
    let mut passages = Vec::new();
    let mut snapshots = Vec::new();
    for job in jobs.as_array().context("jobs must be an array")? {
        let snapshot = job["path"].as_str().context("missing snapshot path")?;
        let mut rows = Vec::new();
        for line in BufReader::new(File::open(snapshot)?).lines() {
            let (id, _, text): (i64, String, String) = serde_json::from_str(&line?)?;
            let hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            let index = *by_hash.entry(hash).or_insert_with(|| {
                let index = passages.len();
                passages.push((format!("passage: {text}"), hash));
                index
            });
            rows.push((id, index));
        }
        snapshots.push((job, rows));
    }

    let start = Instant::now();
    let key = cache_key(&passages);
    let cache_hit = match cache.as_ref() {
        Some(path) => path.try_exists()?,
        None => false,
    };
    let vectors = if cache_hit {
        read_cache(cache.as_ref().unwrap(), key, passages.len())?
    } else {
        let mut vectors = vec![Vec::new(); passages.len()];
        let mut order: Vec<_> = (0..passages.len()).collect();
        order.sort_unstable_by_key(|&i| passages[i].0.len());
        for (n, block) in order.chunks(batch).enumerate() {
            let input: Vec<_> = block.iter().map(|&i| passages[i].0.clone()).collect();
            for (&i, vector) in block.iter().zip(embed(&mut model, &input, batch)?) {
                vectors[i] = vector;
            }
            if (n + 1) % 25 == 0 || (n + 1) * batch >= passages.len() {
                eprintln!(
                    "embedded {}/{} ({:.1}s)",
                    ((n + 1) * batch).min(passages.len()),
                    passages.len(),
                    start.elapsed().as_secs_f64()
                );
            }
        }
        if let Some(cache) = cache {
            let mut file = tempfile::NamedTempFile::new_in(
                cache
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
            {
                let mut out = BufWriter::new(file.as_file_mut());
                out.write_all(&key)?;
                for vector in &vectors {
                    for value in vector {
                        out.write_all(&value.to_le_bytes())?;
                    }
                }
                out.flush()?;
            }
            file.persist_noclobber(cache)?;
        }
        vectors
    };
    let embedding_ms = (!cache_hit).then(|| start.elapsed().as_millis());

    let mut output = Vec::new();
    for (job, rows) in snapshots {
        let mut rankings = Vec::new();
        for query in job["queries"].as_array().context("missing queries")? {
            let text = query.as_str().context("query must be a string")?;
            let encode = Instant::now();
            let vector = embed(&mut model, &[format!("query: {text}")], 1)?
                .pop()
                .unwrap();
            let encode_us = encode.elapsed().as_micros();
            let search = Instant::now();
            let mut ranked: Vec<_> = rows
                .iter()
                .map(|&(id, i)| (id, dot(&vector, &vectors[i])))
                .collect();
            let compare =
                |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
            if ranked.len() > 50 {
                ranked.select_nth_unstable_by(50, compare);
                ranked.truncate(50);
            }
            ranked.sort_unstable_by(compare);
            let scan_us = search.elapsed().as_micros();
            rankings.push(json!({"top50": ranked.iter().map(|r| r.0).collect::<Vec<_>>(), "encode_us": encode_us, "scan_us": scan_us}));
        }
        output.push(json!({"cases": job["cases"], "sha256": job["sha256"], "rankings": rankings}));
    }
    println!(
        "{}",
        json!({"runs": output, "unique_texts": vectors.len(), "embedding_ms": embedding_ms, "max_tokens": MAX_TOKENS, "model_revision": MODEL_REVISION, "batch_size": batch, "cache_hit": cache_hit, "smoke_cosine": dot(&check[0], &check[1])})
    );
    Ok(())
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}
