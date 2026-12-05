//! Offline BGE scoring of fixed candidate lists; never retrieves new articles.
use anyhow::{Context, Result, ensure};
use fastembed::{
    RerankInitOptionsUserDefined, TextRerank, TokenizerFiles, UserDefinedRerankingModel,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter},
    path::PathBuf,
    time::Instant,
};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 4,
        "usage: eval_rerank MODEL_DIR ORT_LIB JOBS_JSON BATCH_SIZE"
    );
    let dir = PathBuf::from(&args[0]);
    let batch: usize = args[3].to_str().context("invalid batch size")?.parse()?;
    ensure!(batch > 0, "batch must be positive");
    let jobs: Value = serde_json::from_reader(File::open(&args[2])?)?;
    let jobs = jobs
        .as_array()
        .filter(|jobs| !jobs.is_empty())
        .context("no rerank jobs")?;
    let model_path = dir.join("model_fp16.onnx");
    let read = |name| fs::read(dir.join(name));
    let mut hash = Sha256::new();
    io::copy(&mut BufReader::new(File::open(&model_path)?), &mut hash)?;
    let model_sha256 = format!("{:x}", hash.finalize());
    let environment = ort::init_from(PathBuf::from(&args[1]))?.build()?;
    let max_length = 512;
    let options = RerankInitOptionsUserDefined::new()
        .with_environment(environment)
        .with_intra_threads(2)
        .with_execution_providers(vec![ort::ep::CUDA::default().build().error_on_failure()])
        .with_max_length(max_length);
    let start = Instant::now();
    let mut model = TextRerank::try_new_from_user_defined(
        UserDefinedRerankingModel::new(
            model_path,
            TokenizerFiles {
                tokenizer_file: read("tokenizer.json")?,
                config_file: read("config.json")?,
                special_tokens_map_file: read("special_tokens_map.json")?,
                tokenizer_config_file: read("tokenizer_config.json")?,
            },
        ),
        options,
    )?;
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    let texts = |job: &Value| -> Result<Vec<String>> {
        job["documents"]
            .as_array()
            .filter(|docs| matches!(docs.len(), 20 | 30 | 50))
            .context("expected 20, 30 or 50 documents")?
            .iter()
            .map(|doc| {
                Ok(doc["text"]
                    .as_str()
                    .context("missing article text")?
                    .to_owned())
            })
            .collect()
    };
    let query = |job: &Value| -> Result<String> {
        Ok(job["query"].as_str().context("missing query")?.to_owned())
    };
    model.rerank(query(&jobs[0])?, texts(&jobs[0])?, false, Some(batch))?;
    let mut runs = Vec::new();
    for job in jobs {
        let query = query(job)?;
        let texts = texts(job)?;
        let start = Instant::now();
        let scores = model.rerank(query, &texts, false, Some(batch))?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        ensure!(
            scores.len() == texts.len() && scores.iter().all(|r| r.score.is_finite()),
            "invalid scores"
        );
        let scores: Vec<_> = scores
            .into_iter()
            .map(|r| json!([job["documents"][r.index]["id"], r.score]))
            .collect();
        eprintln!("{} {}: {elapsed_ms:.1} ms", job["topic"], job["form"]);
        runs.push(json!({"topic": job["topic"], "form": job["form"], "elapsed_ms": elapsed_ms, "scores": scores}));
    }
    serde_json::to_writer(
        BufWriter::new(io::stdout().lock()),
        &json!({
            "model_sha256": model_sha256, "max_length": max_length,
            "batch_size": batch, "load_ms": load_ms, "provider": "CUDA", "runs": runs
        }),
    )?;
    Ok(())
}
