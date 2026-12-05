use super::{DIM, Hybrid, valid};
use crate::Hit;
use anyhow::{Context, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::runtime::Handle;

pub(super) fn vectors(
    settings: &Hybrid,
    docs: &[(Hit, String)],
    executor: &Handle,
) -> anyhow::Result<Vec<Vec<f32>>> {
    let model = settings.e5.as_ref().unwrap();
    let revision = model.lock().unwrap().revision().to_owned();
    let connection = Connection::open(&settings.cache_path).context("открытие кэша E5")?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS vectors (
        revision TEXT NOT NULL, digest BLOB NOT NULL, vector BLOB NOT NULL,
        PRIMARY KEY (revision, digest)
    ) WITHOUT ROWID",
    )?;
    let mut result = vec![Vec::new(); docs.len()];
    let mut missing = Vec::new();
    {
        let mut select =
            connection.prepare("SELECT vector FROM vectors WHERE revision = ?1 AND digest = ?2")?;
        for (index, (_, text)) in docs.iter().enumerate() {
            let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            let stored = select
                .query_row(params![revision, digest], |row| row.get::<_, Vec<u8>>(0))
                .optional()?;
            if let Some(vector) = stored
                .filter(|bytes| bytes.len() == DIM * 4)
                .map(|bytes| {
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|chunk| f32::from_le_bytes(*chunk))
                        .collect::<Vec<_>>()
                })
                .filter(|vector| valid(vector))
            {
                result[index] = vector;
            } else {
                missing.push((index, digest));
            }
        }
    }
    // Sort by length to reduce padding. Persist completed batches so a restart resumes work.
    missing.sort_unstable_by_key(|(index, _)| docs[*index].1.len());
    for batch in missing.chunks(16) {
        let input: Vec<_> = batch
            .iter()
            .map(|(index, _)| format!("passage: {}", docs[*index].1))
            .collect();
        let output = {
            let _slot = executor
                .block_on(settings.gpu.acquire())
                .context("GPU slot closed")?;
            model.lock().unwrap().embed(&input)?
        };
        ensure!(
            output.len() == input.len() && output.iter().all(|v| valid(v)),
            "некорректные векторы статей"
        );
        let tx = connection.unchecked_transaction()?;
        {
            let mut insert = tx.prepare("INSERT OR REPLACE INTO vectors VALUES (?1, ?2, ?3)")?;
            for ((index, digest), vector) in batch.iter().zip(output) {
                let bytes: Vec<_> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
                insert.execute(params![revision, digest, bytes])?;
                result[*index] = vector;
            }
        }
        tx.commit()?;
    }
    Ok(result)
}
