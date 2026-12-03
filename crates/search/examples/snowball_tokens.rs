//! Dump Tantivy Snowball tokens and byte offsets for each stdin line.
use std::io::{self, BufRead, BufWriter, Write};
use tantivy::tokenizer::{Language, LowerCaser, SimpleTokenizer, Stemmer, TextAnalyzer};

fn main() -> anyhow::Result<()> {
    let mut analyzer = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .filter(Stemmer::new(Language::Russian))
        .build();
    let mut out = BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut stream = analyzer.token_stream(&line);
        let mut tokens = Vec::new();
        while let Some(t) = stream.next() {
            tokens.push((t.offset_from, t.offset_to, t.text.clone()));
        }
        serde_json::to_writer(&mut out, &tokens)?;
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}
