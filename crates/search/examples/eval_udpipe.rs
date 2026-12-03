use std::{
    env,
    ffi::{CString, c_char, c_void},
    fs::File,
    io::{BufRead, BufReader},
    slice, str,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use briefly_searcher_search::{Article, ArticleIndex};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde_json::{Value, json};
use tantivy::tokenizer::{PreTokenizedString, SimpleTokenizer, Token, TokenStream, Tokenizer};

type Model = *mut c_void;
type Add = extern "C" fn(*mut c_void, *const u8, usize);
type Split = extern "C" fn(*mut c_void, *const u8, usize, Add);
type Emit = extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize, bool);
type Tag = unsafe extern "C" fn(Model, *const u8, usize, *mut c_void, Emit, Option<Split>) -> bool;

struct Udpipe {
    _lib: libloading::Library,
    model: Model,
    tag: Tag,
    free: unsafe extern "C" fn(Model),
}

// UDPipe's const model::tag uses synchronized per-call caches. Each call creates its own tokenizer and sentences.
unsafe impl Sync for Udpipe {}

impl Udpipe {
    fn load(library: &str, model: &str) -> Result<Self> {
        let path = CString::new(model)?;
        // SAFETY: the caller supplies the locally built tag.cpp library with these ABI signatures.
        unsafe {
            let lib = libloading::Library::new(library)?;
            let tag = *lib.get(b"briefly_tag")?;
            let free = *lib.get(b"briefly_free")?;
            let load = lib.get::<unsafe extern "C" fn(*const c_char) -> Model>(b"briefly_load")?;
            let model = load(path.as_ptr());
            ensure!(!model.is_null(), "UDPipe could not load {path:?}");
            Ok(Self {
                _lib: lib,
                model,
                tag,
                free,
            })
        }
    }

    fn terms(&self, input: &str, tantivy_split: bool) -> Result<Vec<String>> {
        let mut terms = Vec::<String>::new();
        // SAFETY: callbacks are synchronous; target and input remain alive for this call.
        let ok = unsafe {
            (self.tag)(
                self.model,
                input.as_ptr(),
                input.len(),
                (&mut terms as *mut Vec<String>).cast(),
                emit,
                tantivy_split.then_some(split),
            )
        };
        ensure!(ok, "UDPipe could not tag input");
        Ok(terms)
    }
}

impl Drop for Udpipe {
    fn drop(&mut self) {
        // SAFETY: model was allocated by this library and is no longer in use.
        unsafe { (self.free)(self.model) };
    }
}

extern "C" fn split(target: *mut c_void, data: *const u8, len: usize, add: Add) {
    // SAFETY: this range is within the synchronous input and follows UTF-8 code point boundaries.
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    let Ok(text) = str::from_utf8(bytes) else {
        return;
    };
    let mut tokenizer = SimpleTokenizer::default();
    let mut tokens = tokenizer.token_stream(text);
    while let Some(token) = tokens.next() {
        add(target, token.text.as_ptr(), token.text.len());
    }
}

extern "C" fn emit(
    target: *mut c_void,
    form: *const u8,
    form_len: usize,
    lemma: *const u8,
    lemma_len: usize,
    punctuation: bool,
) {
    if punctuation {
        return;
    }
    // SAFETY: buffers are readable during the callback and target is its caller's Vec<String>.
    let (form, lemma, target) = unsafe {
        (
            slice::from_raw_parts(form, form_len),
            slice::from_raw_parts(lemma, lemma_len),
            &mut *target.cast::<Vec<String>>(),
        )
    };
    let Ok(form) = str::from_utf8(form) else {
        return;
    };
    if !form.chars().any(char::is_alphanumeric) {
        return;
    }
    let lemma = str::from_utf8(lemma)
        .ok()
        .filter(|s| !s.is_empty() && *s != "_")
        .unwrap_or(form);
    target.push(lemma.to_lowercase());
}

fn preanalyzed(terms: Vec<String>) -> PreTokenizedString {
    let mut text = String::new();
    let tokens = terms
        .into_iter()
        .enumerate()
        .map(|(position, term)| {
            let offset_from = text.len();
            text.push_str(&term);
            let offset_to = text.len();
            text.push(' ');
            Token {
                text: term,
                offset_from,
                offset_to,
                position,
                position_length: 1,
            }
        })
        .collect();
    PreTokenizedString { text, tokens }
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let library = args.next().context("missing shared library")?;
    let model = args.next().context("missing model file")?;
    let mode = args.next().context("missing mode (tantivy or native)")?;
    let tantivy_split = match mode.as_str() {
        "tantivy" => true,
        "native" => false,
        _ => anyhow::bail!("unknown mode {mode}"),
    };
    let model = Udpipe::load(&library, &model)?;
    let path = args.next().context("missing snapshot path or --terms")?;
    if path == "--terms" {
        for query in args {
            println!(
                "{}",
                serde_json::to_string(&model.terms(&query, tantivy_split)?)?
            );
        }
        return Ok(());
    }
    let docs: Vec<(i64, DateTime<Utc>, String)> = BufReader::new(File::open(path)?)
        .lines()
        .map(|line| {
            let (id, date, text): (i64, String, String) = serde_json::from_str(&line?)?;
            Ok((id, date.parse()?, text))
        })
        .collect::<Result<_>>()?;
    let start = Instant::now();
    let articles = docs
        .par_iter()
        .map(|(id, date, text)| {
            let article = Article {
                id: *id,
                title: None,
                search_text: text,
                published_at: *date,
            };
            Ok((
                article,
                preanalyzed(
                    model
                        .terms(text, tantivy_split)
                        .with_context(|| format!("article {id}"))?,
                ),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let tag_seconds = start.elapsed().as_secs_f64();
    let start = Instant::now();
    let index = ArticleIndex::build_preanalyzed(articles)?;
    let build_seconds = start.elapsed().as_secs_f64();
    let rows = args
        .map(|query| -> Result<Value> {
            let mut elapsed = Vec::with_capacity(21);
            let mut hits = Vec::new();
            for _ in 0..21 {
                let start = Instant::now();
                let terms = model.terms(&query, tantivy_split)?;
                hits = index
                    .find_terms(terms.iter().map(String::as_str))?
                    .into_iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>();
                elapsed.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            elapsed.sort_by(f64::total_cmp);
            Ok(json!({"hits":hits,"median_ms":elapsed[10]}))
        })
        .collect::<Result<Vec<_>>>()?;
    println!(
        "{}",
        json!({"tag_seconds":tag_seconds,"build_seconds":build_seconds,"queries":rows})
    );
    Ok(())
}
