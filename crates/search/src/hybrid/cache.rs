use super::{DIM, HybridArticle, valid};
use anyhow::{Context, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Mutex, time::Duration};

pub(super) struct Cache {
    path: Option<PathBuf>,
    connection: Mutex<Option<Connection>>,
}

impl Cache {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            connection: Mutex::new(None),
        }
    }

    pub(super) fn vectors(
        &self,
        revision: &str,
        docs: &[HybridArticle],
        mut embed: impl FnMut(&[String]) -> anyhow::Result<Vec<Vec<f32>>>,
    ) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut cached = self.connection.lock().unwrap();
        if cached.is_none() {
            *cached = Some(
                match &self.path {
                    Some(path) => Connection::open(path),
                    None => Connection::open_in_memory(),
                }
                .context("открытие кэша E5")?,
            );
        }
        vectors(cached.as_mut().unwrap(), revision, docs, &mut embed)
    }
}

fn vectors(
    connection: &mut Connection,
    revision: &str,
    docs: &[HybridArticle],
    embed: &mut impl FnMut(&[String]) -> anyhow::Result<Vec<Vec<f32>>>,
) -> anyhow::Result<Vec<Vec<f32>>> {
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
        for (index, doc) in docs.iter().enumerate() {
            let digest: [u8; 32] = Sha256::digest(doc.text.as_bytes()).into();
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
    missing.sort_unstable_by_key(|(index, _)| docs[*index].text.len());
    for batch in missing.chunks(16) {
        let input: Vec<_> = batch
            .iter()
            .map(|(index, _)| format!("passage: {}", docs[*index].text))
            .collect();
        let output = embed(&input)?;
        ensure!(
            output.len() == input.len() && output.iter().all(|v| valid(v)),
            "некорректные векторы статей"
        );
        let tx = connection.transaction()?;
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
