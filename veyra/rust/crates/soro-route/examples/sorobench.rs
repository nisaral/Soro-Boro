//! SoroBench-Tools runner (shortlist stage).
//!
//!   cargo run --release -p soro-route --example sorobench -- bench/sorobench_tools
//!
//! Reports, for the BM25 shortlist alone: recall@1/5/16/32 of the gold tool (non-abstain rows),
//! per category, and the token cost of a 16-tool shortlist vs putting every tool in context.
//! Recall@16 is the ceiling for any reranker behind the shortlist, Soro-Kev included.

use std::collections::BTreeMap;

use serde_json::Value;
use soro_core::ToolCard;
use soro_route::Bm25;

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "bench/sorobench_tools".into());
    let cat: BTreeMap<String, Vec<Value>> =
        serde_json::from_str(&std::fs::read_to_string(format!("{dir}/catalog.json")).unwrap()).unwrap();
    let tools: Vec<ToolCard> =
        cat.iter().flat_map(|(s, ts)| ts.iter().filter_map(move |t| ToolCard::from_mcp(s, t))).collect();
    let names: Vec<String> = tools.iter().map(|t| format!("{}__{}", t.server, t.name)).collect();
    let bm = Bm25::new(&tools);

    let ks = [1usize, 5, 16, 32];
    // category -> (n, hits per k)
    let mut agg: BTreeMap<String, (usize, [usize; 4])> = BTreeMap::new();
    let mut misses16 = Vec::new();
    let mut dump = serde_json::Map::new();
    let text = std::fs::read_to_string(format!("{dir}/requests.jsonl")).unwrap();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let r: Value = serde_json::from_str(line).unwrap();
        let gold: Vec<&str> = r["gold"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        if gold == ["__abstain__"] {
            continue; // abstention is the reranker's job; the shortlist always returns k tools
        }
        let cat = r["cat"].as_str().unwrap().to_string();
        let order = bm.shortlist(r["request"].as_str().unwrap(), 32);
        let rank = order.iter().position(|&i| gold.contains(&names[i].as_str()));
        let full = bm.shortlist(r["request"].as_str().unwrap(), names.len());
        dump.insert(r["id"].as_str().unwrap().into(), full.iter().map(|&i| Value::from(names[i].clone())).collect());
        for tag in [cat.clone(), "ALL".into()] {
            let e = agg.entry(tag).or_default();
            e.0 += 1;
            for (j, k) in ks.iter().enumerate() {
                if rank.is_some_and(|p| p < *k) {
                    e.1[j] += 1;
                }
            }
        }
        if rank.map_or(true, |p| p >= 16) {
            misses16.push(format!("  {} {:?} -> top3 {:?}", r["id"].as_str().unwrap(), r["request"].as_str().unwrap(),
                order.iter().take(3).map(|&i| names[i].as_str()).collect::<Vec<_>>()));
        }
    }
    println!("catalog: {} tools from {} servers", tools.len(), cat.len());
    println!("{:<10} {:>4} {:>7} {:>7} {:>7} {:>7}", "category", "n", "R@1", "R@5", "R@16", "R@32");
    for (c, (n, h)) in &agg {
        let p = |x: usize| format!("{:.1}%", 100.0 * x as f64 / *n as f64);
        println!("{:<10} {:>4} {:>7} {:>7} {:>7} {:>7}", c, n, p(h[0]), p(h[1]), p(h[2]), p(h[3]));
    }
    println!("gold missing from BM25 top-16 ({}):", misses16.len());
    for m in &misses16 {
        println!("{m}");
    }
    if let Ok(p) = std::env::var("SOROBENCH_DUMP") {
        std::fs::write(&p, Value::Object(dump).to_string()).unwrap();
    }
    // Rough context cost (chars/4) of tool definitions as an MCP client would send them.
    let tok = |t: &ToolCard| (t.name.len() + t.description.len() + t.input_schema.to_string().len()) / 4;
    let all: usize = tools.iter().map(tok).sum();
    println!("context cost: all {} tools ~{} tokens; a 16-tool shortlist ~{} tokens (mean)", tools.len(), all, all * 16 / tools.len());
}
