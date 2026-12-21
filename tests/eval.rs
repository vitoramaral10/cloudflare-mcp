//! Measures how often the right operation is among the top results of `find`.
//!
//! `eval_tuning.json` was used to tune the glossary and guides, so its numbers are optimistic. The
//! holdout sets were never used for tuning and measure whether the gains generalize; the `_rewritten`
//! ones are the same requests rewritten in English by an LLM, as the model calling `find` is asked to do.
//!
//! Hybrid search needs an embedding server and a directory with (or for) the vectors:
//!
//! ```sh
//! EVAL_EMBED_URL=http://127.0.0.1:8081 EVAL_CACHE_DIR=$PWD/cache cargo test --release --test eval -- --nocapture
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use cloudflare_mcp::catalog;
use cloudflare_mcp::find::Index;
use serde::Deserialize;

/// Request sets, with the hits in the top 5 that keyword search alone must keep.
const SETS: [(&str, usize); 8] = [
    ("eval_tuning", 46),
    ("eval_holdout_en", 25),
    ("eval_holdout_pt1", 15),
    ("eval_holdout_pt2", 22),
    ("eval_holdout_pt3", 18),
    ("eval_holdout_pt1_rewritten", 24),
    ("eval_holdout_pt2_rewritten", 26),
    ("eval_holdout_pt3_rewritten", 27),
];

#[derive(Deserialize)]
struct Case {
    q: String,
    ok: Vec<String>,
}

fn load(set: &str) -> Vec<Case> {
    let raw = std::fs::read(format!("{}/tests/data/{set}.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

/// Prints the misses and the score; returns the hits in the top 5.
async fn score(label: &str, set: &str, index: &Arc<Index>) -> usize {
    let cases = load(set);
    let (mut top5, mut top10) = (0, 0);
    for case in &cases {
        // The guides take fixed places, so the top 5 is a search of its own and not a cut of the top 10.
        let mut hit = [false; 2];
        for (hit, limit) in hit.iter_mut().zip([5, 10]) {
            let got = index.search(&case.q, limit).await.unwrap().ops;
            *hit = got.iter().any(|&i| case.ok.contains(&index.ops[i].name));
        }
        top5 += usize::from(hit[0]);
        top10 += usize::from(hit[1]);
        if !hit[0] {
            println!("[{label} {set}] miss: {:?}", case.q);
        }
    }
    let percent = |n: usize| 100 * n / cases.len();
    println!("[{label} {set}] top 5: {top5}/{} ({}%), top 10: {}%", cases.len(), percent(top5), percent(top10));
    top5
}

#[tokio::test]
async fn find_keeps_its_hit_rate() {
    let keyword = Arc::new(Index::new(catalog::load().unwrap(), "", "", None).unwrap());
    for (set, floor) in SETS {
        // The answer key only counts if it points at operations that exist.
        for name in load(set).iter().flat_map(|c| &c.ok) {
            assert!(name.starts_with("tunnel_route_") || keyword.op(name).is_some(), "{set}: no operation {name}");
        }
        let hits = score("keyword", set, &keyword).await;
        assert!(hits >= floor, "{set}: {hits} hits in the top 5, it was {floor}");
    }

    let (Ok(url), Ok(dir)) = (std::env::var("EVAL_EMBED_URL"), std::env::var("EVAL_CACHE_DIR")) else {
        println!("hybrid skipped: set EVAL_EMBED_URL and EVAL_CACHE_DIR");
        return;
    };
    let hybrid = Index::new(catalog::load().unwrap(), &url, "bge-m3", Some(PathBuf::from(dir))).unwrap();
    let hybrid = Arc::new(hybrid);
    hybrid.clone().build().await;
    for (set, _) in SETS {
        score("hybrid", set, &hybrid).await;
    }
}
