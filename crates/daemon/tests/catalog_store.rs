//! The catalog store at its disk surface: the NDJSON snapshot contract,
//! the index validation, the byte-range reads, and the fetch flow with an
//! injected transport (no test reaches the network — `catalog.ts`'s own
//! rule: a test that reaches the internet fails on someone else's box).
//!
//! Sources ported: `provider/catalog.ts` (read 2026-11-24) and the owner's
//! agreed design (full download with a generous runaway guard, the big
//! payload never parsed whole).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::temp_data_dir;
use openbutler_daemon::catalog::{
    CATALOG_URL, CatalogStore, DEFAULT_CATALOG_TTL_MS, FetchFuture, IndexOptions,
    MAX_CATALOG_BYTES, Transport, model_id_candidates, write_catalog_snapshot,
};
use serde_json::{Value, json};

/// A canned transport: counts calls, answers with the scripted result.
struct FakeTransport {
    calls: Arc<AtomicUsize>,
    response: Arc<Mutex<Result<Vec<u8>, String>>>,
}

impl Transport for FakeTransport {
    fn fetch(&self, _url: &'static str) -> FetchFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let response = self.response.lock().unwrap().clone();
        Box::pin(std::future::ready(response))
    }
}

fn fake(response: Result<Vec<u8>, String>) -> (Arc<dyn Transport>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = FakeTransport {
        calls: calls.clone(),
        response: Arc::new(Mutex::new(response)),
    };
    (Arc::new(transport), calls)
}

fn failing() -> (Arc<dyn Transport>, Arc<AtomicUsize>) {
    fake(Err("connection refused".to_owned()))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// One provider line with every shipped field plus an unknown key (the
/// source's "nothing is thrown away" contract).
fn payload() -> Value {
    json!({
        "providers": {
            "mock": {
                "name": "Mock Provider",
                "npm": "@ai-sdk/mock",
                "api": "https://api.mock.dev/v1",
                "doc": "https://mock.dev/docs",
                "env": ["MOCK_API_KEY", "MOCK_TOKEN"],
                "models": {
                    "mock-large": {
                        "name": "Mock Large",
                        "reasoning": true,
                        "reasoning_options": [{ "type": "effort", "values": ["low", "high"] }],
                        "tool_call": true,
                        "structured_output": true,
                        "attachment": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "limit": { "context": 200000, "output": 64000 },
                        "cost": { "input": 2.5, "output": 10.0, "cache_read": 0.25 },
                        "release_date": "2026-01-15",
                        "last_updated": "2026-11-01",
                        "vendor_specific": { "tier": 1 }
                    },
                    "mock-small": { "tool_call": false }
                }
            }
        }
    })
}

fn payload_bytes() -> Vec<u8> {
    serde_json::to_vec(&payload()).unwrap()
}

/// The catalog-named files in a directory, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("catalog"))
        .collect();
    names.sort();
    names
}

#[test]
fn snapshot_round_trip_keeps_every_shipped_field() {
    let dir = temp_data_dir("catalog-roundtrip");
    let index = write_catalog_snapshot(&dir, &payload(), 1_700_000_000_000)
        .expect("the writer accepts a providers map");
    let entry = &index.entries["mock"];
    assert_eq!(entry.model_count, 2);
    assert_eq!(entry.tool_capable_count, 1);
    assert_eq!(
        index.body_start, 0,
        "the store has no byte interior to address"
    );
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).expect("store open");
    let stamp: String = connection
        .query_row(
            "SELECT value FROM openbutler_state WHERE key = 'catalog.fetched_at'",
            [],
            |row| row.get(0),
        )
        .expect("freshness stamp");
    assert_eq!(
        stamp, index.fetched_at,
        "the index carries the store's stamp"
    );
    assert!(names(&dir).is_empty(), "no catalog file at all");

    let (transport, calls) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    assert!(store.is_loaded(), "the freshly published rows are in hand");

    let provider = store.get_provider("mock").expect("stored line read");
    assert_eq!(provider.name.as_deref(), Some("Mock Provider"));
    assert_eq!(provider.npm.as_deref(), Some("@ai-sdk/mock"));
    assert_eq!(provider.api.as_deref(), Some("https://api.mock.dev/v1"));
    assert_eq!(
        provider.env.as_deref(),
        Some(&["MOCK_API_KEY".to_owned(), "MOCK_TOKEN".to_owned()][..])
    );

    let model = &provider.models["mock-large"];
    assert_eq!(
        model.id, "mock-large",
        "the model id is injected from its key"
    );
    assert_eq!(model.name.as_deref(), Some("Mock Large"));
    assert_eq!(model.reasoning, Some(true));
    assert_eq!(model.tool_call, Some(true));
    assert_eq!(model.structured_output, Some(true));
    assert_eq!(model.attachment, Some(true));
    let modalities = model.modalities.as_ref().unwrap();
    assert_eq!(
        modalities.input.as_deref(),
        Some(&["text".to_owned(), "image".to_owned()][..])
    );
    let limit = model.limit.as_ref().unwrap();
    assert_eq!(limit.context, Some(200_000));
    assert_eq!(limit.output, Some(64_000));
    let cost = model.cost.as_ref().unwrap();
    assert_eq!(cost.input, Some(2.5));
    assert_eq!(cost.output, Some(10.0));
    assert_eq!(cost.cache_read, Some(0.25));
    assert_eq!(model.release_date.as_deref(), Some("2026-01-15"));
    assert_eq!(model.last_updated.as_deref(), Some("2026-11-01"));
    assert!(
        model.rest.get("vendor_specific").is_some(),
        "unknown fields survive a read (a field that gains a reader later is already there)"
    );
    assert_eq!(
        model
            .rest
            .get("reasoning_options")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1),
        "reasoning_options stays raw until its reader lands"
    );

    let summaries = store.list_provider_summaries();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, "mock");
    assert_eq!(summaries[0].entry.model_count, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "reads never fetch");
}

#[test]
fn a_truncated_catalog_answers_unknown_not_absent() {
    let dir = temp_data_dir("catalog-truncated");
    // A legacy header whose ranges point past the end of a missing body:
    // the import validates the document exactly as the file store did
    // and refuses it instead of trusting a catalog it cannot read.
    let header = json!({
        "version": 1,
        "fetchedAt": "2026-11-24T00:00:00.000Z",
        "providers": {
            "mock": { "offset": 0, "length": 4096, "modelCount": 2, "toolCapableCount": 1 }
        },
    });
    std::fs::write(dir.join("catalog.ndjson"), format!("{header}\n")).unwrap();

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    assert!(
        !store.is_loaded(),
        "a header whose ranges overrun the file is not a catalog"
    );
    assert!(store.get_provider("mock").is_none());
    assert!(
        dir.join("catalog.corrupt").exists(),
        "the unusable document quarantines instead of retrying forever"
    );
}

#[test]
fn an_id_that_does_not_match_its_slot_is_unknown() {
    let dir = temp_data_dir("catalog-mismatch");
    let body = "{\"id\":\"other\",\"models\":{}}";
    let header = json!({
        "version": 1,
        "fetchedAt": "2026-11-24T00:00:00.000Z",
        "providers": { "ghost": { "offset": 0, "length": body.len(), "modelCount": 0, "toolCapableCount": 0 } },
    });
    std::fs::write(dir.join("catalog.ndjson"), format!("{header}\n{body}")).unwrap();

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    assert!(store.is_loaded(), "the header itself is well formed");
    assert!(
        store.get_provider("ghost").is_none(),
        "an id that does not match its slot is unknown, never a guess"
    );
}

#[test]
fn a_damaged_body_line_answers_unknown_but_the_listing_stands() {
    let dir = temp_data_dir("catalog-damaged-line");
    write_catalog_snapshot(&dir, &payload(), 1_700_000_000_000).unwrap();
    // Keep the row and its counts; make the line unparseable.
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    connection
        .execute(
            "UPDATE openbutler_catalog SET line = ?1 WHERE provider_id = 'mock'",
            ["x".repeat(4096).as_str()],
        )
        .unwrap();
    drop(connection);

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    assert!(
        store.get_provider("mock").is_none(),
        "an unparseable line is unknown, not a crash"
    );
    assert!(
        store.is_loaded(),
        "the row's counts still describe a catalog"
    );
    assert_eq!(
        store.list_provider_summaries().len(),
        1,
        "the listing reads the count columns"
    );
}

#[tokio::test]
async fn an_oversize_payload_is_rejected_and_arms_the_backoff() {
    assert_eq!(
        MAX_CATALOG_BYTES,
        64 * 1024 * 1024,
        "the guard sits above the real payload (6.6 MB measured 2026-11-24)"
    );
    let dir = temp_data_dir("catalog-oversize");
    let (transport, calls) = fake(Ok(vec![b' '; (MAX_CATALOG_BYTES as usize) + 1]));
    let store = CatalogStore::with_transport(&dir, transport);

    let error = store
        .get_index(&IndexOptions::at(1_700_000_000_000))
        .await
        .unwrap_err();
    assert!(
        error.contains("the provider catalog exceeded the 64 MiB limit"),
        "the limit sentence names the ceiling, got: {error}"
    );
    assert!(
        error.contains(CATALOG_URL),
        "the wrapped failure names the URL, got: {error}"
    );
    assert!(!store.is_loaded());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A failed attempt backs the next one off: no spin inside the window.
    let _ = store
        .get_index(&IndexOptions::at(1_700_000_000_000))
        .await
        .unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the retry window holds");
}

#[tokio::test]
async fn a_fresh_cache_serves_without_calling_the_transport() {
    let dir = temp_data_dir("catalog-fresh");
    let at = 1_700_000_000_000;
    write_catalog_snapshot(&dir, &payload(), at).unwrap();

    let (transport, calls) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    let mut options = IndexOptions::at(at + 3_600_000);
    options.ttl_ms = DEFAULT_CATALOG_TTL_MS;
    let index = store.get_index(&options).await.expect("fresh cache serves");
    assert_eq!(index.entries["mock"].model_count, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "fresh means offline");
}

#[tokio::test]
async fn stale_cache_beats_a_failed_fetch() {
    let dir = temp_data_dir("catalog-stale");
    let at = 1_700_000_000_000;
    write_catalog_snapshot(&dir, &payload(), at - 13 * 3_600_000).unwrap();

    let (transport, calls) = fake(Err("connection refused".to_owned()));
    let store = CatalogStore::with_transport(&dir, transport);
    let index = store
        .get_index(&IndexOptions::at(at))
        .await
        .expect("a stale cache beats no catalog");
    assert_eq!(index.entries["mock"].model_count, 2);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "stale triggers one attempt"
    );
    assert!(store.is_loaded());
}

#[tokio::test]
async fn nothing_cached_names_the_url_and_the_backoff_holds() {
    let dir = temp_data_dir("catalog-empty");
    let at = 1_700_000_000_000;
    let (transport, calls) = fake(Err("connection refused".to_owned()));
    let store = CatalogStore::with_transport(&dir, transport);

    let error = store.get_index(&IndexOptions::at(at)).await.unwrap_err();
    assert_eq!(
        error,
        format!(
            "the provider catalog is unavailable and nothing is cached yet ({CATALOG_URL}: connection refused)"
        ),
        "the wrapped error names the URL and the reason"
    );
    let _ = store.get_index(&IndexOptions::at(at)).await.unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the 60 s backoff holds");

    let _ = store
        .get_index(&IndexOptions::at(at + 61_000))
        .await
        .unwrap_err();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "past the window it retries"
    );
}

#[tokio::test]
async fn a_fetch_overwrites_the_single_file_and_sweeps_the_old_layout() {
    let dir = temp_data_dir("catalog-publish");
    // Leftovers from the layout this replaced.
    std::fs::write(dir.join("catalog-index.json"), b"{}").unwrap();
    std::fs::write(
        dir.join("catalog.aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.ndjson"),
        b"{}\n",
    )
    .unwrap();

    let (transport, calls) = fake(Ok(payload_bytes()));
    let store = CatalogStore::with_transport(&dir, transport);
    let index = store
        .get_index(&IndexOptions::at(now_ms()))
        .await
        .expect("fetch");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(store.is_loaded());
    assert_eq!(index.entries.len(), 1);
    assert!(
        names(&dir).is_empty(),
        "no catalog file at all; layout swept"
    );
    assert!(store.get_provider("mock").is_some());

    // The next fetch replaces the rows wholesale.
    let (transport, _) = fake(Ok(payload_bytes()));
    let again = CatalogStore::with_transport(&dir, transport);
    again
        .get_index(&IndexOptions::at(now_ms() + 13 * 3_600_000))
        .await
        .expect("second fetch");
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1, "one row per provider, never a mixture");
    assert!(names(&dir).is_empty(), "still no catalog file");
}

/// A legacy `catalog.ndjson` imports once on read: the header validates,
/// the lines land as rows, the file retires with its bytes, and the next
/// store reads from the rows without touching a file.
#[test]
fn a_legacy_document_imports_once_and_retires() {
    let dir = temp_data_dir("catalog-legacy");
    let body = "{\"id\":\"ghost\",\"name\":\"Ghost\",\"models\":{}}";
    let header = json!({
        "version": 1,
        "fetchedAt": "2026-11-24T00:00:00.000Z",
        "providers": {
            "ghost": { "offset": 0, "length": body.len(), "modelCount": 0, "toolCapableCount": 0 }
        },
    });
    std::fs::write(dir.join("catalog.ndjson"), format!("{header}\n{body}")).unwrap();

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    assert!(store.is_loaded(), "the legacy document imports on read");
    let provider = store.get_provider("ghost").expect("imported line");
    assert_eq!(provider.name.as_deref(), Some("Ghost"));
    assert!(
        !dir.join("catalog.ndjson").exists(),
        "the document is retired after import"
    );
    assert!(
        dir.join("catalog.ndjson.migrated").exists(),
        "the original bytes are preserved beside the store"
    );
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1, "the provider lives in the store now");
    drop(connection);

    let (transport, _) = failing();
    let fresh = CatalogStore::with_transport(&dir, transport);
    assert!(
        fresh.get_provider("ghost").is_some(),
        "the next reader answers from the rows alone"
    );
}

#[test]
fn a_cross_process_replacement_invalidates_the_memo() {
    let dir = temp_data_dir("catalog-watch");
    let at = 1_700_000_000_000;
    write_catalog_snapshot(&dir, &payload(), at).unwrap();

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    let first = store.get_provider("mock").expect("first read");
    assert!(first.models.contains_key("mock-large"));

    // Another process publishes a bigger pair: the index bytes change, so
    // the disk revision moves and the memo with it.
    let mut bigger = payload();
    bigger["providers"]["mock"]["models"]["mock-small"]["name"] = json!("Mock Small Renamed");
    bigger["providers"]["second"] = json!({ "name": "Second", "models": {} });
    write_catalog_snapshot(&dir, &bigger, at + 1_000).unwrap();

    let second = store
        .get_provider("mock")
        .expect("re-read after replacement");
    assert_eq!(
        second.models["mock-small"].name.as_deref(),
        Some("Mock Small Renamed"),
        "the memo follows the replacement"
    );
    assert!(store.get_provider("second").is_some());
    assert_eq!(store.list_provider_summaries().len(), 2);
}

#[test]
fn model_id_candidates_spellings_in_preference_order() {
    assert_eq!(
        model_id_candidates("demo-model@2024-11-20"),
        vec!["demo-model@2024-11-20".to_owned(), "demo-model".to_owned()],
        "literal first, then without the variant"
    );
    assert_eq!(
        model_id_candidates("vendor/model"),
        vec!["vendor/model".to_owned(), "model".to_owned()],
        "then without the vendor path"
    );
    assert_eq!(
        model_id_candidates("vendor/model@v2"),
        vec![
            "vendor/model@v2".to_owned(),
            "vendor/model".to_owned(),
            "model@v2".to_owned(),
            "model".to_owned(),
        ],
        "all four spellings, deduped, exact beats normalized"
    );
    assert_eq!(
        model_id_candidates("bare"),
        vec!["bare".to_owned()],
        "a bare id has one spelling"
    );
}

#[test]
fn get_model_and_price_follow_the_candidates() {
    let dir = temp_data_dir("catalog-model-lookup");
    write_catalog_snapshot(&dir, &payload(), 1_700_000_000_000).unwrap();

    let (transport, _) = failing();
    let store = CatalogStore::with_transport(&dir, transport);
    let model = store
        .get_model("mock", "mock-large@2026-01-15")
        .expect("the variant spelling resolves to the cataloged model");
    assert_eq!(model.id, "mock-large");

    let price = store
        .get_token_price("mock", "mock-large@2026-01-15")
        .expect("price rides the same lookup");
    assert_eq!(price.input, Some(2.5));

    assert!(store.get_model("mock", "missing-model").is_none());
    assert!(
        store
            .get_token_price("missing-provider", "mock-large")
            .is_none()
    );
}

/// The catalog lives in `openbutler.db`: a published snapshot lands as
/// rows in `openbutler_catalog` and leaves no document beside it.
#[test]
fn a_published_catalog_lands_as_rows_and_leaves_no_document() {
    let dir = temp_data_dir("catalog-rows");
    write_catalog_snapshot(&dir, &payload(), now_ms()).expect("publish");

    assert!(
        !dir.join("catalog.ndjson").exists(),
        "the ndjson document is gone"
    );
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).expect("store open");
    let (models, tools): (i64, i64) = connection
        .query_row(
            "SELECT model_count, tool_capable_count FROM openbutler_catalog WHERE provider_id = 'mock'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the provider is a row");
    assert!(models >= 1, "mock carries models: {models}");
    assert!(tools >= 1, "mock-large is tool capable: {tools}");

    let line: String = connection
        .query_row(
            "SELECT line FROM openbutler_catalog WHERE provider_id = 'mock'",
            [],
            |row| row.get(0),
        )
        .expect("line");
    let parsed: Value = serde_json::from_str(&line).expect("line parses");
    assert_eq!(parsed["id"], "mock", "the id rides inside the line");
}
