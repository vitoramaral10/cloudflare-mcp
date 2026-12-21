//! The search index, the vector cache and the ranking behind `find`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::catalog::Op;
use crate::intents::{expand_query, match_guides};

/// Finds operations by meaning (embeddings) and, without the embedding service, by keyword.
/// Vectors are computed once, in the background, at startup.
pub struct Index {
    pub ops: Vec<Op>,
    by_name: HashMap<String, usize>,
    /// Name tokens and description tokens of each operation, for the keyword search.
    words: Vec<(Vec<String>, Vec<String>)>,
    /// Texts with a vector: each operation's `doc_text` and each request generated for it.
    /// An operation's semantic score is that of its text closest to the query.
    texts: Vec<String>,
    /// `owner[j]` is the operation that owns `texts[j]`.
    owner: Vec<usize>,
    /// Empty until the semantic index is ready; aligned with `texts`.
    vectors: OnceLock<Vectors>,
    embedder: Option<Embedder>,
    /// Where to store the vectors; `None` = recompute on every start.
    cache_dir: Option<PathBuf>,
}

/// Vectors as int8 with one scale per vector: a quarter of the f32 memory
/// (bge-m3 × ~22k texts: ~93 MB → ~23 MB). Vector j is `values[j*dim..(j+1)*dim]` × `scale[j]`.
#[derive(Debug, Default, PartialEq)]
struct Vectors {
    dim: usize,
    values: Vec<i8>,
    scale: Vec<f32>,
}

impl Vectors {
    fn with_capacity(n: usize, dim: usize) -> Self {
        Self { dim, values: Vec::with_capacity(n * dim), scale: Vec::with_capacity(n) }
    }

    /// Quantizes one vector symmetrically: the largest |x| maps to 127.
    #[allow(clippy::cast_possible_truncation)] // |x / scale| ≤ 127 by construction
    fn push(&mut self, vector: &[f32]) {
        let scale = vector.iter().fold(0f32, |m, x| m.max(x.abs())) / 127.0;
        self.values.extend(vector.iter().map(|x| if scale > 0.0 { (x / scale).round() as i8 } else { 0 }));
        self.scale.push(scale);
    }

    /// The product of a query with each stored vector.
    fn scores<'a>(&'a self, query: &'a [f32]) -> impl Iterator<Item = f32> + 'a {
        let rows = self.values.chunks_exact(self.dim.max(1));
        rows.zip(&self.scale)
            .map(|(row, scale)| query.iter().zip(row).map(|(q, x)| q * f32::from(*x)).sum::<f32>() * scale)
    }
}

/// Client of an OpenAI-compatible embedding server.
struct Embedder {
    url: String,
    model: String,
    http: reqwest::Client,
    /// Pause before the first retry of a batch; it doubles up to 30 times that.
    retry: Duration,
}

/// How many times one batch is sent before the whole build gives up.
const BATCH_TRIES: u32 = 8;
const BATCH: usize = 32;

impl Embedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        #[derive(Deserialize)]
        struct Reply {
            data: Vec<Item>,
        }
        #[derive(Deserialize)]
        struct Item {
            #[serde(default)]
            index: usize,
            embedding: Vec<f32>,
        }
        let body = serde_json::to_vec(&json!({"model": self.model, "input": texts}))?;
        let resp = self.http.post(&self.url).header("Content-Type", "application/json").body(body).send().await?;
        let reply: Reply = serde_json::from_slice(&resp.error_for_status()?.bytes().await?)?;
        ensure!(
            reply.data.len() == texts.len(),
            "embed returned {} vectors for {} texts",
            reply.data.len(),
            texts.len()
        );
        let mut out = vec![Vec::new(); texts.len()];
        for item in reply.data {
            *out.get_mut(item.index).context("embed: index outside the batch")? = normalize(item.embedding);
        }
        let dim = out.first().map_or(0, Vec::len);
        ensure!(dim > 0 && out.iter().all(|v| v.len() == dim), "embed: vectors with different dimensions");
        Ok(out)
    }

    /// Retries a batch the server turned away for now (rate limit, server error): failing it would
    /// throw away the thousands of vectors already computed in this build.
    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut attempt = 1;
        loop {
            match self.embed(texts).await {
                Err(e) if attempt < BATCH_TRIES && transient(&e) => {
                    tokio::time::sleep(self.retry * (1 << (attempt - 1)).min(30)).await;
                    attempt += 1;
                }
                done => return done,
            }
        }
    }

    async fn embed_all(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH) {
            let vectors = self.embed_batch(batch).await?;
            ensure!(
                out.first().is_none_or(|v| v.len() == vectors[0].len()),
                "embed: vectors with different dimensions"
            );
            out.extend(vectors);
        }
        Ok(out)
    }
}

/// Whether the same request may succeed later.
fn transient(e: &anyhow::Error) -> bool {
    let status = e.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status);
    status.is_some_and(|s| s.as_u16() == 429 || s.is_server_error())
}

#[allow(clippy::cast_possible_truncation)] // back to the f32 the vectors use
fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| f64::from(*x) * f64::from(*x)).sum::<f64>().sqrt() as f32;
    if norm != 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

type Hit = (usize, f64);

impl Index {
    pub fn new(ops: Vec<Op>, embed_url: &str, model: &str, cache_dir: Option<PathBuf>) -> Result<Self> {
        let embedder = if embed_url.is_empty() {
            None
        } else {
            Some(Embedder {
                url: format!("{}/v1/embeddings", embed_url.trim_end_matches('/')),
                model: model.to_owned(),
                http: reqwest::Client::builder().timeout(Duration::from_secs(60)).build().context("HTTP client")?,
                retry: Duration::from_secs(2),
            })
        };
        let mut index = Self {
            by_name: ops.iter().enumerate().map(|(i, op)| (op.name.clone(), i)).collect(),
            words: Vec::with_capacity(ops.len()),
            texts: Vec::new(),
            owner: Vec::new(),
            vectors: OnceLock::new(),
            embedder,
            cache_dir,
            ops,
        };
        for (i, op) in index.ops.iter().enumerate() {
            let doc = doc_text(op);
            index.words.push((tokens(&op.name.replace('_', " ")), tokens(&format!("{doc} {}", op.queries.join(" ")))));
            index.owner.extend(std::iter::repeat_n(i, 1 + op.queries.len()));
            index.texts.push(doc);
            index.texts.extend(op.queries.iter().cloned());
        }
        Ok(index)
    }

    pub fn op(&self, name: &str) -> Option<&Op> {
        self.by_name.get(name).map(|&i| &self.ops[i])
    }

    /// Computes the vectors of all operations. It retries until it succeeds.
    pub async fn build(self: Arc<Self>) {
        let Some(embedder) = &self.embedder else {
            tracing::info!("search: EMBED_URL empty, keyword only");
            return;
        };
        if let Some(path) = self.cache_path() {
            let this = Arc::clone(&self);
            let loaded = tokio::task::spawn_blocking(move || this.load_cache(&path)).await;
            match loaded.map_err(anyhow::Error::from).flatten() {
                Ok(vectors) => {
                    tracing::info!("search: semantic index loaded from cache ({} vectors)", vectors.scale.len());
                    _ = self.vectors.set(vectors);
                    return;
                }
                Err(e) => tracing::info!("search: no vector cache: {e:#}"),
            }
        }
        tracing::info!(
            "search: computing embeddings for {} texts of {} operations (may take many minutes)",
            self.texts.len(),
            self.ops.len()
        );
        for attempt in 1u32.. {
            let start = Instant::now();
            match embedder.embed_all(&self.texts).await {
                Ok(vectors) => {
                    let this = Arc::clone(&self);
                    let stored = tokio::task::spawn_blocking(move || this.store(&vectors)).await;
                    if let Err(e) = stored.map_err(anyhow::Error::from).flatten() {
                        tracing::warn!("search: cache not saved: {e:#}");
                    }
                    tracing::info!(
                        "search: semantic index ready ({} vectors, {:.0?})",
                        self.texts.len(),
                        start.elapsed()
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!("search: embedding failed (attempt {attempt}), falling back to keyword: {e:#}");
                }
            }
            tokio::time::sleep(Duration::from_secs(60) * attempt.min(10)).await;
        }
    }

    fn store(&self, vectors: &[Vec<f32>]) -> Result<()> {
        let mut quantized = Vectors::with_capacity(vectors.len(), vectors.first().map_or(0, Vec::len));
        vectors.iter().for_each(|v| quantized.push(v));
        _ = self.vectors.set(quantized);
        self.cache_path().map_or(Ok(()), |path| save_cache(&path, vectors))
    }

    /// Changes when the catalog or the model changes: stale vectors are never reused.
    pub fn cache_path(&self) -> Option<PathBuf> {
        let (dir, embedder) = (self.cache_dir.as_ref()?, self.embedder.as_ref()?);
        let mut hash = Sha256::new();
        hash.update(&embedder.model);
        for t in &self.texts {
            hash.update([0]);
            hash.update(t);
        }
        let mut name = "index-".to_owned();
        for b in &hash.finalize()[..8] {
            _ = write!(name, "{b:02x}");
        }
        Some(dir.join(name + ".bin"))
    }

    /// Reads one vector at a time and quantizes it on the way, so the f32 copy never sits whole in memory.
    fn load_cache(&self, path: &PathBuf) -> Result<Vectors> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let mut r = BufReader::with_capacity(1 << 16, file);
        let mut word = [0; 4];
        r.read_exact(&mut word).context("cache too short")?;
        let n = u32::from_le_bytes(word) as usize;
        r.read_exact(&mut word).context("cache too short")?;
        let dim = u32::from_le_bytes(word) as usize;
        if n != self.texts.len() || size != 8 + n as u64 * dim as u64 * 4 {
            bail!("cache does not match the catalog");
        }
        let mut out = Vectors::with_capacity(n, dim);
        let mut raw = vec![0; dim * 4];
        let mut vector = vec![0f32; dim];
        for _ in 0..n {
            r.read_exact(&mut raw)?;
            for (x, b) in vector.iter_mut().zip(raw.as_chunks().0) {
                *x = f32::from_le_bytes(*b);
            }
            out.push(&vector);
        }
        Ok(out)
    }

    /// Returns the best operations, with the ones from intent guides first (up to 3).
    ///
    /// Hybrid = RRF fusion of the semantic and keyword rankings: the embedding finds by meaning
    /// (including Portuguese) and the keyword holds on to the exact name (cache_purge).
    pub async fn search(self: &Arc<Self>, query: &str, limit: usize) -> Result<Ranked> {
        let vector = match (&self.embedder, self.vectors.get()) {
            // The embedding gets the original query, without the glossary.
            (Some(embedder), Some(_)) => match embedder.embed(&[query.to_owned()]).await {
                Ok(mut vectors) => vectors.pop(),
                Err(e) => {
                    tracing::warn!("search: query not embedded, using keyword: {e:#}");
                    None
                }
            },
            _ => None,
        };
        let (this, query) = (Arc::clone(self), query.to_owned());
        // Ranking goes over every vector: tens of milliseconds of CPU.
        Ok(tokio::task::spawn_blocking(move || this.rank(&query, vector.as_deref(), limit)).await?)
    }

    fn rank(&self, query: &str, vector: Option<&[f32]>, limit: usize) -> Ranked {
        // The glossary is Portuguese→English: on English queries it only hurts ("login" → access).
        let query = if looks_portuguese(query) { expand_query(query) } else { query.to_owned() };
        let mut hits = self.keyword(&query);
        sort_hits(&mut hits);
        let semantic = vector.zip(self.vectors.get());
        if let Some((vector, stored)) = semantic {
            let mut sem: Vec<Hit> = (0..self.ops.len()).map(|i| (i, f64::NEG_INFINITY)).collect();
            for (score, &i) in stored.scores(vector).zip(&self.owner) {
                sem[i].1 = sem[i].1.max(f64::from(score));
            }
            sort_hits(&mut sem);
            hits = fuse(&sem, &hits);
        }

        let guides = match_guides(&query);
        let mut out: Vec<usize> = Vec::new();
        // One operation per guide per round, so one guide does not take every slot.
        let rounds = guides.iter().map(|g| g.ops.len()).max().unwrap_or(0);
        for name in (0..rounds).flat_map(|r| guides.iter().filter_map(move |g| g.ops.get(r))) {
            if out.len() >= limit.min(3) {
                break;
            }
            if let Some(&i) = self.by_name.get(*name).filter(|i| !out.contains(i)) {
                out.push(i);
            }
        }
        for (i, score) in hits {
            if out.len() >= limit {
                break;
            }
            if score > 0.0 && !out.contains(&i) {
                out.push(i);
            }
        }
        Ranked {
            ops: out,
            mode: if semantic.is_some() { "hybrid" } else { "keyword" },
            tips: guides.iter().map(|g| g.tip).filter(|t| !t.is_empty()).collect(),
        }
    }

    /// Scores each query term: 3 if it is in the name, 1 if only in the description (a prefix of 4+
    /// letters counts half). Ties favor the shorter name, usually the base operation.
    #[allow(clippy::cast_precision_loss)] // a name has a handful of tokens
    fn keyword(&self, query: &str) -> Vec<Hit> {
        let mut terms = tokens(query);
        terms.retain(|t| !STOPWORDS.contains(&t.as_str()));
        let score = |(name, words): &(Vec<String>, Vec<String>)| {
            let sum: f64 = terms.iter().map(|t| (3.0 * matches(name, t)).max(matches(words, t))).sum();
            sum - name.len() as f64 * 0.01
        };
        self.words.iter().map(score).enumerate().collect()
    }
}

/// The outcome of a search; `ops` are positions in `Index::ops`.
pub struct Ranked {
    pub ops: Vec<usize>,
    /// "hybrid" or "keyword".
    pub mode: &'static str,
    pub tips: Vec<&'static str>,
}

/// Format: n and dim (u32 LE), then n*dim f32 LE.
fn save_cache(path: &PathBuf, vectors: &[Vec<f32>]) -> Result<()> {
    let tmp = path.with_extension("bin.tmp");
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut w = BufWriter::new(options.open(&tmp)?);
    for n in [vectors.len(), vectors.first().map_or(0, Vec::len)] {
        w.write_all(&u32::try_from(n)?.to_le_bytes())?;
    }
    for x in vectors.iter().flatten() {
        w.write_all(&x.to_le_bytes())?;
    }
    w.into_inner()?.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|a, b| b.1.total_cmp(&a.1));
}

/// Fuses already-sorted rankings: it sums 1/(k+position). In the keyword list only items that
/// matched some term count, so the arbitrary order of zero scores is not a signal.
fn fuse(sem: &[Hit], keyword: &[Hit]) -> Vec<Hit> {
    const DEPTH: usize = 50;
    let mut score: HashMap<usize, f64> = HashMap::new();
    for list in [sem, keyword] {
        let list = list.iter().take(DEPTH).take_while(|(_, s)| std::ptr::eq(list, sem) || *s > 0.0);
        for (position, (i, _)) in (11u32..).zip(list) {
            *score.entry(*i).or_default() += 1.0 / f64::from(position);
        }
    }
    let mut out: Vec<Hit> = score.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

fn matches(words: &[String], term: &str) -> f64 {
    let mut best = 0.0;
    for w in words {
        if w == term || stem(w) == stem(term) {
            return 1.0;
        }
        if term.len() >= 4 && w.starts_with(term) {
            best = 0.5;
        }
    }
    best
}

/// What the search sees of each operation: name, tags, path words, enum values (e.g. the zone
/// setting names) and the description.
fn doc_text(op: &Op) -> String {
    let path: Vec<String> = op
        .path
        .split('/')
        .filter(|s| !s.is_empty() && !s.starts_with('{'))
        .map(|s| s.replace(['_', '-'], " "))
        .collect();
    let mut parts = vec![op.name.replace('_', " ")];
    if !op.pt.is_empty() {
        parts.push(op.pt.clone());
    }
    if !op.tags.is_empty() {
        parts.push(op.tags.join(", "));
    }
    parts.push(path.join(" "));
    if !op.keywords.is_empty() {
        parts.push(op.keywords.join(" ").replace('_', " "));
    }
    parts.push(op.desc.clone());
    parts.join(". ")
}

/// These do not score in keyword search: they would match almost every Portuguese description.
#[rustfmt::skip]
const STOPWORDS: &[&str] = &[
    "a", "o", "as", "os", "um", "uma", "uns", "umas", "de", "do", "da", "dos", "das", "em", "no", "na", "nos", "nas",
    "num", "numa", "por", "pelo", "pela", "para", "pra", "com", "sem", "que", "se", "e", "ou", "ao", "aos", "à", "às",
    "meu", "minha", "meus", "minhas", "seu", "sua", "seus", "suas", "eu", "me", "mim", "quero", "queria", "preciso",
    "como", "qual", "quais", "é", "está", "ser", "ter", "tem", "the", "of", "to", "for", "in", "on", "an", "and", "or", "is",
];

/// Words that do not exist in English.
#[rustfmt::skip]
const PORTUGUESE_ONLY: &[&str] = &[
    "o", "os", "um", "uma", "de", "do", "da", "dos", "das", "em", "no", "na", "nos", "nas", "para", "pra", "com", "sem",
    "que", "meu", "minha", "quero", "preciso", "como", "qual", "quais", "ver", "criar", "apagar", "listar", "mudar",
    "trocar", "tirar", "colocar", "deixar", "fazer", "pelo", "pela",
];

/// Detects a Portuguese query: an accent or a word that does not exist in English.
pub(crate) fn looks_portuguese(query: &str) -> bool {
    let accents: HashSet<char> = "ãõçáéíóúâêôà".chars().collect();
    query.to_lowercase().chars().any(|c| accents.contains(&c))
        || tokens(query).iter().any(|t| PORTUGUESE_ONLY.contains(&t.as_str()))
}

/// Strips a simple English/Portuguese plural ("redirects" → "redirect").
pub(crate) fn stem(w: &str) -> &str {
    if w.len() > 4 { w.strip_suffix('s').unwrap_or(w) } else { w }
}

pub(crate) fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::{Router, http::StatusCode, routing::post};

    use super::*;

    /// An embedding server that answers the first `fail` requests with `status`, then embeds batches of `n`.
    async fn embedder(fail: u32, status: u16, n: usize) -> (Embedder, Arc<AtomicU32>) {
        let calls = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/embeddings",
            post(move || async move {
                if seen.fetch_add(1, Ordering::SeqCst) < fail {
                    return (StatusCode::from_u16(status).unwrap(), String::new());
                }
                let data: Vec<_> = (0..n).map(|i| json!({"index": i, "embedding": [1, 0]})).collect();
                (StatusCode::OK, json!({ "data": data }).to_string())
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (Embedder { url, model: "m".into(), http: reqwest::Client::new(), retry: Duration::from_millis(1) }, calls)
    }

    #[tokio::test]
    async fn only_transient_failures_are_retried() {
        let texts = ["a", "b", "c"].map(str::to_owned);
        for (fail, status, ok, calls) in [(2, 429, true, 3), (1000, 503, false, BATCH_TRIES), (1000, 400, false, 1)] {
            let (sut, seen) = embedder(fail, status, 3).await;
            assert_eq!(sut.embed_all(&texts).await.is_ok(), ok, "HTTP {status}");
            assert_eq!(seen.load(Ordering::SeqCst), calls, "HTTP {status}");
        }
    }

    fn index(names: &[&str], dir: &std::path::Path) -> Index {
        let ops = names.iter().map(|n| Op { name: (*n).to_owned(), ..Op::default() }).collect();
        Index::new(ops, "http://unused", "m", Some(dir.to_owned())).unwrap()
    }

    #[test]
    fn the_cache_round_trips_and_is_tied_to_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let sut = index(&["a_list", "b_get"], dir.path());
        sut.store(&[vec![1.0, 0.0, -0.5], vec![0.25, 2.0, 3.0]]).unwrap();
        let loaded = sut.load_cache(&sut.cache_path().unwrap()).unwrap();
        assert_eq!(&loaded, sut.vectors.get().unwrap());
        assert_eq!((loaded.dim, loaded.scale.len()), (3, 2));

        let other = index(&["a_list", "b_get", "c"], dir.path());
        assert!(other.load_cache(&other.cache_path().unwrap()).is_err(), "reused the cache of another catalog");
        assert!(other.load_cache(&sut.cache_path().unwrap()).is_err(), "accepted a cache of another size");
    }

    #[test]
    fn quantized_scores_stay_close_to_the_exact_ones() {
        // A small deterministic generator is enough to fill the vectors.
        let mut seed = 1u32;
        let mut random = |dim: usize| {
            normalize(
                (0..dim)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        f32::from(u16::try_from(seed >> 16).unwrap()) / 32768.0 - 1.0
                    })
                    .collect(),
            )
        };
        let vectors: Vec<Vec<f32>> = (0..200).map(|_| random(1024)).collect();
        let mut sut = Vectors::with_capacity(200, 1024);
        vectors.iter().for_each(|v| sut.push(v));
        let query = random(1024);
        for (v, got) in vectors.iter().zip(sut.scores(&query)) {
            let exact: f32 = v.iter().zip(&query).map(|(a, b)| a * b).sum();
            assert!((exact - got).abs() < 0.01, "{got} for {exact}");
        }
    }

    #[test]
    fn portuguese_is_detected() {
        for (query, want) in [
            ("bloquear tráfego de um país", true),
            ("quero ver os buckets", true),
            ("cria um A apontando pro ip", true),
            ("listar workers", true),
            ("WAF custom rules block country", false),
            ("purge cache files", false),
        ] {
            assert_eq!(looks_portuguese(query), want, "{query}");
        }
    }
}
