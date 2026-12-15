//! An ignored benchmark over a real session corpus, so the design's promise
//! is measured, not asserted. Point `OPENBUTLER_INDEX_BENCH` at a data
//! directory whose `sessions/` tree holds the records, then:
//!
//! `cargo test --release --test index_bench -- --ignored --nocapture`
//!
//! `OPENBUTLER_INDEX_BENCH_QUERIES` replaces the default list with a
//! comma-separated one, so a real query can be measured without editing this
//! file.
//!
//! Measured on 2026-11-28 over a 651 MB legacy corpus (197 sessions, 100 201
//! chunks): the first sync took 17-19 s, a warm sync 17 ms, and the tiers
//! answered in 27-45 ms with the right row first.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;

use openbutler_daemon::index::{self as indexing, SearchRequest};

#[test]
#[ignore = "needs OPENBUTLER_INDEX_BENCH pointing at a real data directory"]
fn measure_a_real_corpus() {
    let Ok(root) = std::env::var("OPENBUTLER_INDEX_BENCH") else {
        eprintln!("OPENBUTLER_INDEX_BENCH is not set; nothing to measure");
        return;
    };
    let root = std::path::PathBuf::from(root);

    let cold = Instant::now();
    let logger = openbutler_daemon::logging::Logger::discarded();
    let counts = indexing::ensure_indexed(&root, &logger).unwrap();
    let cold_ms = cold.elapsed().as_millis();

    let warm = Instant::now();
    let again = indexing::ensure_indexed(&root, &logger).unwrap();
    let warm_ms = warm.elapsed().as_millis();
    assert_eq!(counts.sessions, again.sessions);
    assert_eq!(counts.entries, again.entries);

    println!(
        "cold sync: {cold_ms} ms | warm sync: {warm_ms} ms | sessions: {} | chunks: {}",
        counts.sessions, counts.entries
    );

    let queries: Vec<String> = std::env::var("OPENBUTLER_INDEX_BENCH_QUERIES")
        .map(|raw| {
            raw.split(',')
                .map(|query| query.trim().to_owned())
                .filter(|query| !query.is_empty())
                .collect()
        })
        .unwrap_or_else(|_| {
            ["docker", "install", "ssh", "postgres", "error", "deploy"]
                .iter()
                .map(|query| (*query).to_owned())
                .collect()
        });
    for query in &queries {
        let request = SearchRequest {
            query: query.clone(),
            limit: 8,
            offset: 0,
            include_outputs: false,
        };
        let started = Instant::now();
        let result = indexing::search(&root, &request, &logger).unwrap();
        let elapsed = started.elapsed().as_millis();
        let first = result.matches.first();
        println!(
            "query {query:?}: {elapsed} ms | total {} | terms {:?} | dropped {:?} | first {} ({}) {}",
            result.total,
            result.terms,
            result.dropped,
            first
                .map(|hit| hit["sessionId"].to_string())
                .unwrap_or_else(|| "-".to_owned()),
            first
                .map(|hit| hit["tier"].to_string())
                .unwrap_or_else(|| "-".to_owned()),
            first
                .map(|hit| hit["entry"].to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
        if let Some(hit) = first {
            println!("    snippet: {}", hit["snippet"]);
        }
    }
}
