//! SoroBench-Tools shortlist with the in-process Rust MiniLM (feature `embed`).
//!   cargo run --release -p soro-route --features embed --example sorobench_embed -- bench/sorobench_tools
//! Prints R@1/5/16, index and per-query latency, and writes the first 3 query embeddings for parity.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::Value;
use soro_route::embed::{card_text, dot, locate_model, Embedder};

fn main() -> anyhow::Result<()> {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "bench/sorobench_tools".into());
    let cat: BTreeMap<String, Vec<Value>> = serde_json::from_str(&std::fs::read_to_string(format!("{dir}/catalog.json"))?)?;
    let mut names = Vec::new();
    let mut docs = Vec::new();
    for (s, ts) in &cat {
        for t in ts {
            let n = t["name"].as_str().unwrap();
            names.push(format!("{s}__{n}"));
            docs.push(card_text(s, n, t["description"].as_str().unwrap_or("")));
        }
    }
    let t = Instant::now();
    let emb = Embedder::load(&locate_model(None)?)?;
    let load_ms = t.elapsed().as_millis();
    let t = Instant::now();
    let e = emb.embed(&docs)?;
    let index_ms = t.elapsed().as_millis();
    let reqs: Vec<Value> = std::fs::read_to_string(format!("{dir}/requests.jsonl"))?
        .lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    let (mut n, mut hits, mut lat) = (0usize, [0usize; 3], Vec::new());
    let mut parity = Vec::new();
    for r in &reqs {
        let t = Instant::now();
        let q = emb.embed(&[r["request"].as_str().unwrap().to_string()])?.remove(0);
        lat.push(t.elapsed().as_secs_f64() * 1000.0);
        if parity.len() < 3 {
            parity.push(serde_json::json!({"id": r["id"], "emb": q}));
        }
        let gold: Vec<&str> = r["gold"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        if gold == ["__abstain__"] { continue; }
        let mut idx: Vec<usize> = (0..names.len()).collect();
        idx.sort_by(|a, b| dot(&q, &e[*b]).total_cmp(&dot(&q, &e[*a])));
        let rank = idx.iter().position(|&i| gold.contains(&names[i].as_str()));
        n += 1;
        for (j, k) in [1, 5, 16].iter().enumerate() {
            if rank.is_some_and(|p| p < *k) { hits[j] += 1; }
        }
    }
    lat.sort_by(f64::total_cmp);
    let p = |x: usize| 100.0 * x as f64 / n as f64;
    println!("rust MiniLM: R@1 {:.1}%  R@5 {:.1}%  R@16 {:.1}%  (n={n})", p(hits[0]), p(hits[1]), p(hits[2]));
    println!("load {load_ms} ms, index {} tools {index_ms} ms, query p50 {:.1} ms p95 {:.1} ms",
             names.len(), lat[lat.len() / 2], lat[lat.len() * 95 / 100]);
    std::fs::write(format!("{dir}/rust_embed_parity.json"), Value::Array(parity).to_string())?;
    Ok(())
}
