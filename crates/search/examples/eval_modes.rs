//! Compare application search modes on one frozen article snapshot.
use anyhow::{Context, Result};
use briefly_searcher_search::{Article, ArticleIndex, SearchMode, Synonyms};
use chrono::{DateTime, Utc};
use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
    time::Instant,
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next().context("missing snapshot path")?;
    let tuned = first == "--bm25";
    let snapshot = if tuned {
        args.next().context("missing snapshot path")?
    } else {
        first
    };
    let dictionary = args.next().context("missing RuWordNet path")?;
    let queries: Vec<_> = args.collect();
    let docs = BufReader::new(File::open(snapshot)?)
        .lines()
        .map(|line| -> Result<_> {
            let (id, date, text): (i64, String, String) = serde_json::from_str(&line?)?;
            Ok((id, date.parse::<DateTime<Utc>>()?, text))
        })
        .collect::<Result<Vec<_>>>()?;
    let start = Instant::now();
    let synonyms = Arc::new(Synonyms::load_sqlite(Path::new(&dictionary))?);
    let dictionary_ms = start.elapsed().as_millis();
    let mut runs = serde_json::Map::new();
    let mut modes = vec![("ruwordnet", SearchMode::RuWordNet(synonyms.clone()))];
    if tuned {
        modes.push(("ruwordnet-tuned", SearchMode::RuWordNetTuned(synonyms)));
    } else {
        modes.insert(0, ("legacy", SearchMode::Legacy));
    }
    for (name, mode) in modes {
        let start = Instant::now();
        let index = ArticleIndex::build_with_mode(
            docs.iter().map(|(id, date, text)| Article {
                id: *id,
                title: None,
                search_text: text,
                published_at: *date,
            }),
            mode,
        )?;
        let build_ms = start.elapsed().as_millis();
        let mut rows = Vec::new();
        for query in &queries {
            let start = Instant::now();
            let ids: Vec<_> = index.find(query)?.into_iter().map(|hit| hit.id).collect();
            let query_us = start.elapsed().as_micros();
            let diagnostic: Vec<_> = index
                .find_with_limit(query, 50)?
                .into_iter()
                .map(|hit| hit.id)
                .collect();
            anyhow::ensure!(
                ids == diagnostic[..diagnostic.len().min(20)],
                "top-20 differs from top-50 prefix"
            );
            rows.push(serde_json::json!({"top20": ids, "top50": diagnostic, "query_us": query_us}));
        }
        runs.insert(
            name.to_owned(),
            serde_json::json!({"build_ms":build_ms,"queries":rows}),
        );
    }
    println!(
        "{}",
        serde_json::json!({"dictionary_ms":dictionary_ms,"runs":runs})
    );
    Ok(())
}
