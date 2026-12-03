//! Run the production index against one frozen JSONL snapshot.
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader},
};

use anyhow::{Context, Result, bail};
use briefly_searcher_search::{Article, ArticleIndex, Normalization, TermMatch};
use chrono::{DateTime, Utc};

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let requested = args.next();
    let mode = match requested.as_deref() {
        Some("baseline") => Normalization::None,
        Some(
            "snowball"
            | "snowball-ab"
            | "snowball-idf-ab"
            | "snowball-content-ab"
            | "snowball-phrase-ab"
            | "snowball-anchor-ab"
            | "snowball-content50"
            | "snowball-ruwordnet50",
        ) => Normalization::Snowball,
        Some("rs-morphy4" | "rs-morphy4-ab") => Normalization::RussianLemma,
        _ => bail!(
            "usage: eval_search <baseline|snowball|snowball-ab|snowball-idf-ab|snowball-content-ab|snowball-content50|snowball-phrase-ab|snowball-anchor-ab|rs-morphy4|rs-morphy4-ab> <snapshot.jsonl> <query>..."
        ),
    };
    let path = args.next().context("missing corpus snapshot path")?;
    let docs: Vec<(i64, String, String)> = BufReader::new(File::open(path)?)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect::<Result<_>>()?;
    let timestamps = docs
        .iter()
        .map(|(_, published_at, _)| published_at.parse::<DateTime<Utc>>())
        .collect::<Result<Vec<_>, _>>()?;
    let articles = docs
        .iter()
        .zip(timestamps)
        .map(|((id, _, text), published_at)| Article {
            id: *id,
            title: None,
            search_text: text,
            published_at,
        });
    let index = if matches!(
        requested.as_deref(),
        Some("snowball-phrase-ab" | "snowball-anchor-ab" | "snowball-ruwordnet50")
    ) {
        ArticleIndex::build_with_positions(articles, mode)?
    } else {
        ArticleIndex::build_with_normalization(articles, mode)?
    };
    if requested.as_deref() == Some("snowball-ruwordnet50") {
        let rows = args
            .map(|arg| {
                let (query, variants): (String, Vec<Vec<Vec<Vec<String>>>>) =
                    serde_json::from_str(&arg)?;
                let mut hits = vec![
                    index
                        .find_with_match_limit(&query, TermMatch::AtLeast60PercentContent, 50)?
                        .into_iter()
                        .map(|hit| hit.id)
                        .collect::<Vec<_>>(),
                ];
                for groups in variants {
                    hits.push(index.find_with_synonym_groups(&query, &groups, 50)?);
                }
                Ok(hits)
            })
            .collect::<Result<Vec<_>>>()?;
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    if let Some((control, candidate, control_mode, mode)) = match requested.as_deref() {
        Some("snowball-idf-ab") => Some((
            "match60",
            "idf60",
            TermMatch::AtLeast60Percent,
            TermMatch::AtLeast60PercentIdf,
        )),
        Some("snowball-content-ab") => Some((
            "match60",
            "content60",
            TermMatch::AtLeast60Percent,
            TermMatch::AtLeast60PercentContent,
        )),
        Some("snowball-anchor-ab") => Some((
            "content60",
            "anchor60",
            TermMatch::AtLeast60PercentContent,
            TermMatch::AtLeast60PercentContentWithAnchors,
        )),
        Some("snowball-phrase-ab") => Some((
            "content60",
            "phrase60",
            TermMatch::AtLeast60PercentContent,
            TermMatch::AtLeast60PercentContentWithPhrases,
        )),
        _ => None,
    } {
        let mut counts = Vec::new();
        let mut weighted = Vec::new();
        for query in args {
            for (mode, rows) in [(control_mode, &mut counts), (mode, &mut weighted)] {
                rows.push(
                    index
                        .find_with_match(&query, mode)?
                        .into_iter()
                        .map(|hit| hit.id)
                        .collect::<Vec<_>>(),
                );
            }
        }
        println!(
            "{}",
            serde_json::json!({(control): counts, (candidate): weighted})
        );
        return Ok(());
    }
    if matches!(requested.as_deref(), Some("snowball-ab" | "rs-morphy4-ab")) {
        let mut strict = Vec::new();
        let mut relaxed = Vec::new();
        for query in args {
            strict.push(
                index
                    .find(&query)?
                    .into_iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>(),
            );
            relaxed.push(
                index
                    .find_with_match(&query, TermMatch::AtLeast60Percent)?
                    .into_iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>(),
            );
        }
        println!(
            "{}",
            serde_json::json!({"must": strict, "match60": relaxed})
        );
        return Ok(());
    }
    let rows = args
        .map(|query| {
            Ok(index
                .find_with_match_limit(
                    &query,
                    if requested.as_deref() == Some("snowball-content50") {
                        TermMatch::AtLeast60PercentContent
                    } else {
                        TermMatch::All
                    },
                    if requested.as_deref() == Some("snowball-content50") {
                        50
                    } else {
                        20
                    },
                )?
                .into_iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>())
        })
        .collect::<Result<Vec<_>>>()?;
    println!("{}", serde_json::to_string(&rows)?);
    Ok(())
}
