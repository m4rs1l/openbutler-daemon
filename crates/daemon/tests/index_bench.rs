//! An ignored benchmark over a real session corpus, so the design's promise
//! is measured, not asserted. Point `OPENBUTLER_INDEX_BENCH` at a data
//! directory whose `sessions/` tree holds the records, then:
//!
//! `cargo test --release --test index_bench -- --ignored --nocapture`
//!
//! Measured on 2026-11-28 over a 651 MB legacy corpus (197 sessions, 100 201
//! chunks): the first sync took 17.2 s, a warm sync 17 ms, and every query
//! came back in 22-34 ms.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;

use openbutler_daemon::indexing::{self, Scope, SearchRequest};

#[test]
#[ignore = "needs OPENBUTLER_INDEX_BENCH pointing at a real data directory"]
fn measure_a_real_corpus() {
    let Ok(root) = std::env::var("OPENBUTLER_INDEX_BENCH") else {
        eprintln!("OPENBUTLER_INDEX_BENCH is not set; nothing to measure");
        return;
    };
    let root = std::path::PathBuf::from(root);

    let cold = Instant::now();
    let counts = indexing::ensure_indexed(&root).unwrap();
    let cold_ms = cold.elapsed().as_millis();

    let warm = Instant::now();
    let again = indexing::ensure_indexed(&root).unwrap();
    let warm_ms = warm.elapsed().as_millis();
    assert_eq!(counts.sessions, again.sessions);
    assert_eq!(counts.entries, again.entries);

    println!(
        "cold sync: {cold_ms} ms | warm sync: {warm_ms} ms | sessions: {} | chunks: {}",
        counts.sessions, counts.entries
    );

    for query in ["docker", "install", "ssh", "postgres", "error", "deploy"] {
        let request = SearchRequest {
            query: query.to_owned(),
            scope: Scope::All,
            limit: 8,
            offset: 0,
            include_outputs: false,
        };
        let started = Instant::now();
        let result = indexing::search(&root, &request).unwrap();
        println!(
            "query {query:?}: {} ms | total {} | first entry {}",
            started.elapsed().as_millis(),
            result.total,
            result
                .matches
                .first()
                .map(|hit| hit["entry"].to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
    }
}
