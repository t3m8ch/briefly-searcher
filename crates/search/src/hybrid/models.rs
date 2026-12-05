use super::{Embedder, Reranker};
use anyhow::{Context, Result, ensure};
use fastembed::{
    InitOptionsUserDefined, OutputKey, Pooling, RerankInitOptionsUserDefined, TextEmbedding,
    TextRerank, TokenizerFiles, UserDefinedEmbeddingModel, UserDefinedRerankingModel,
};
use ort::environment::Environment;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

pub struct ModelPaths {
    pub e5: Option<PathBuf>,
    pub bge: Option<PathBuf>,
    pub runtime: Option<PathBuf>,
}

const E5_REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
const E5_FILES: [(&str, &str); 5] = [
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

const BGE_FILES: [(&str, &str); 5] = [
    (
        "model_fp16.onnx",
        "9b26f9185d2d26051f724c9fc3565e5d9614a9dd459b784c806c246232a70fe3",
    ),
    (
        "tokenizer.json",
        "8bf8afbfd11306bd872018c53bfdf2e160a56f8edbcf49933324404791c148d3",
    ),
    (
        "config.json",
        "122e922dcfed6503c8721e6fe1daf090340c3d95ca7f3aa3a72730b321a51cfd",
    ),
    (
        "special_tokens_map.json",
        "8c785abebea9ae3257b61681b4e6fd8365ceafde980c21970d001e834cf10835",
    ),
    (
        "tokenizer_config.json",
        "b87c8703482b0300d3da30e201519aa641f6a450f5eb5bf1e624afbf70c74d80",
    ),
];
const BGE_REVISION: &str = "6f5ff65298512715a1e669753bc754d2bc8f367b";
const E5_TOKENS: usize = 256;
const BGE_TOKENS: usize = 512;

pub(super) type LoadedModels = (Option<Box<dyn Embedder>>, Option<Box<dyn Reranker>>);

pub(super) fn load(paths: ModelPaths) -> LoadedModels {
    let environment = paths
        .runtime
        .context("нет SEARCH_ORT_LIB")
        .and_then(|path| Ok(ort::init_from(path)?.build()?));
    let Some(environment) = available("ort", environment) else {
        return (None, None);
    };
    let e5 = available(
        "e5",
        paths
            .e5
            .context("нет SEARCH_E5_DIR")
            .and_then(|path| E5::load(&path, environment.clone())),
    );
    let bge = available(
        "bge",
        paths
            .bge
            .context("нет SEARCH_BGE_DIR")
            .and_then(|path| Bge::load(&path, environment)),
    );
    (
        e5.map(|model| Box::new(model) as Box<dyn Embedder>),
        bge.map(|model| Box::new(model) as Box<dyn Reranker>),
    )
}

fn available<T>(stage: &str, result: Result<T>) -> Option<T> {
    match result {
        Ok(model) => Some(model),
        Err(error) => {
            tracing::warn!(stage, error = %format!("{error:#}"), "модель поиска недоступна");
            None
        }
    }
}

fn checked_bytes(dir: &Path, (name, expected): (&str, &str)) -> Result<Vec<u8>> {
    let bytes = fs::read(dir.join(name)).with_context(|| format!("чтение {name}"))?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == expected,
        "неверный SHA-256: {name}"
    );
    Ok(bytes)
}

fn tokenizer(dir: &Path, files: &[(&str, &str); 5]) -> Result<TokenizerFiles> {
    Ok(TokenizerFiles {
        tokenizer_file: checked_bytes(dir, files[1])?,
        config_file: checked_bytes(dir, files[2])?,
        special_tokens_map_file: checked_bytes(dir, files[3])?,
        tokenizer_config_file: checked_bytes(dir, files[4])?,
    })
}

fn cuda() -> Vec<ort::ep::ExecutionProviderDispatch> {
    vec![ort::ep::CUDA::default().build().error_on_failure()]
}

struct E5 {
    model: TextEmbedding,
    revision: String,
}

impl E5 {
    fn load(dir: &Path, environment: Environment) -> Result<Self> {
        let mut model = UserDefinedEmbeddingModel::new(
            checked_bytes(dir, E5_FILES[0])?,
            tokenizer(dir, &E5_FILES)?,
        )
        .with_pooling(Pooling::Mean);
        model.output_key = Some(OutputKey::ByName("last_hidden_state"));
        let options = InitOptionsUserDefined::new()
            .with_environment(environment)
            .with_intra_threads(2)
            .with_execution_providers(cuda())
            .with_max_length(E5_TOKENS);
        let model = TextEmbedding::try_new_from_user_defined(model, options)?;
        let revision = format!(
            "e5-fp32-fastembed-7.8.0-mean-passage:{E5_REVISION}:{E5_TOKENS}:{}",
            super::DIM
        );
        tracing::info!(%revision, "E5 готова");
        Ok(Self { model, revision })
    }
}

impl Embedder for E5 {
    fn revision(&self) -> &str {
        &self.revision
    }

    fn embed(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(self.model.embed(inputs, Some(16))?)
    }
}

struct Bge(TextRerank);

impl Bge {
    fn load(dir: &Path, environment: Environment) -> Result<Self> {
        let (name, expected) = BGE_FILES[0];
        let path = dir.join(name);
        let mut hash = Sha256::new();
        io::copy(&mut BufReader::new(File::open(&path)?), &mut hash)?;
        ensure!(
            format!("{:x}", hash.finalize()) == expected,
            "неверный SHA-256: {name}"
        );
        let options = RerankInitOptionsUserDefined::new()
            .with_environment(environment)
            .with_intra_threads(2)
            .with_execution_providers(cuda())
            .with_max_length(BGE_TOKENS);
        let model = TextRerank::try_new_from_user_defined(
            UserDefinedRerankingModel::new(path, tokenizer(dir, &BGE_FILES)?),
            options,
        )?;
        tracing::info!(revision = BGE_REVISION, "BGE готова");
        Ok(Self(model))
    }
}

impl Reranker for Bge {
    fn logits(&mut self, query: &str, texts: &[String]) -> Result<Vec<f32>> {
        let mut logits = vec![f32::NAN; texts.len()];
        for result in self.0.rerank::<&str>(
            query,
            texts.iter().map(String::as_str).collect::<Vec<_>>(),
            false,
            Some(8),
        )? {
            logits[result.index] = result.score;
        }
        Ok(logits)
    }
}
