#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The origin router: a workspace origin decides the backend — local,
//! a subscribed origin's pump, or offline (spec: remote client
//! executor, faz8a task 4).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use openbutler_daemon::executor::{
    OriginBinding, OriginHandle, OriginRegistry, RouteDecision, route_origin,
};
use openbutler_daemon::settings::PolicyTriple;
use openbutler_daemon::tool_runtime::pipeline::ToolCallContext;
use openbutler_protocol::session::ExecutionHost;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

/// A registry holding one subscribed origin, plus its receive lane for
/// identity probes.
fn subscribed(origin: &str) -> (OriginRegistry, mpsc::UnboundedReceiver<Vec<u8>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let registry = OriginRegistry::default();
    registry.subscribe(
        origin,
        OriginHandle {
            to_origin: tx,
            pending: Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<_>>::new())),
            outputs: Arc::new(Mutex::new(
                HashMap::<String, mpsc::UnboundedSender<_>>::new(),
            )),
            shell: "posix".to_owned(),
            platform: "linux-x86_64".to_owned(),
            sandbox: "bwrap".to_owned(),
            hosted_servers: Vec::new(),
        },
        OriginBinding {
            account_id: "routing-test".to_owned(),
            session_id: "ses-routing-test".to_owned(),
        },
    );
    (registry, rx)
}

#[tokio::test]
async fn local_eq_origin_routes_local_even_when_subscribed() {
    // The daemon's own machine never routes to an executor: a same-machine
    // workspace stays on the local backend (Review Focus 1).
    let (registry, _rx) = subscribed("machine-a");
    assert!(matches!(
        route_origin("machine-a", "machine-a", &registry),
        RouteDecision::Local
    ));
}

#[tokio::test]
async fn a_subscribed_remote_origin_routes_to_its_live_handle() {
    let (registry, mut rx) = subscribed("machine-b");
    match route_origin("machine-b", "machine-a", &registry) {
        RouteDecision::Remote(handle) => {
            // Same identity, not a divergent copy: the probe arrives on
            // the subscribed channel (Review Focus 2).
            handle
                .to_origin
                .send(vec![9])
                .expect("the live handle carries commands");
        }
        other => panic!("expected Remote, got {other:?}"),
    }
    assert_eq!(rx.recv().await, Some(vec![9]), "the pump's lane answers");
}

#[test]
fn a_missing_remote_origin_routes_offline() {
    let registry = OriginRegistry::default();
    assert!(matches!(
        route_origin("machine-b", "machine-a", &registry),
        RouteDecision::Offline
    ));
}

#[test]
fn an_empty_origin_routes_local() {
    // Legacy records (pre-origin) are machine-local after migration
    // (Review Focus 4).
    let registry = OriginRegistry::default();
    assert!(matches!(
        route_origin("", "machine-a", &registry),
        RouteDecision::Local
    ));
}

#[test]
fn the_context_defaults_to_no_origin_and_the_builder_sets_it() {
    let context = ToolCallContext::new(
        json!({ "command": "pwd" }),
        PolicyTriple::AUTO_REVIEW,
        PathBuf::from("/home/u/project"),
        ExecutionHost::Client,
        PathBuf::from("/tmp/opb"),
        PathBuf::from("/tmp/data"),
        "ses-000000001".to_owned(),
        None,
    )
    .expect("context");
    assert_eq!(
        context.origin, "",
        "a context with no record carries no origin"
    );

    let context = context.with_origin("/home/u/other");
    assert_eq!(
        context.origin, "/home/u/other",
        "the builder carries the record's origin"
    );
}
