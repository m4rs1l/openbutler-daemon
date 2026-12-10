//! The host-wide connection roster: who a host notification reaches.
//!
//! Source: legacy `sockets` set + the `stop` action's notification loop
//! (daemon-host.ts L3200-3210, read 2026-11-24). The roster is the set of
//! admitted connections; a broadcast skips the requester, and a sink that
//! refuses its frame is dropped the way a fan-out subscriber is.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use openbutler_daemon::dispatch::clients::{Clients, Door};
use openbutler_daemon::dispatch::fanout::EventSink;
use openbutler_protocol::envelope::DaemonEvent;
use serde_json::Value;

#[derive(Default)]
struct RecordingSink {
    frames: Mutex<Vec<Vec<u8>>>,
    refuse: bool,
}

impl EventSink for RecordingSink {
    fn try_send(&self, frame: Vec<u8>) -> bool {
        if self.refuse {
            return false;
        }
        self.frames.lock().unwrap().push(frame);
        true
    }
}

fn sink() -> Arc<RecordingSink> {
    Arc::new(RecordingSink::default())
}

fn notification(frame: &[u8]) -> Value {
    let text = std::str::from_utf8(frame).unwrap();
    serde_json::from_str(text.trim_end()).expect("a broadcast frame must be JSON")
}

#[test]
fn a_broadcast_reaches_every_connection_except_the_requester() {
    let roster = Clients::new();
    let first = sink();
    let second = sink();
    let requester = sink();
    roster.register(first.clone(), Door::Tcp);
    roster.register(second.clone(), Door::Tcp);
    roster.register(requester.clone(), Door::Tcp);

    let delivered = roster.broadcast_notification(
        "OpenButler host restarting",
        "Sessions will be saved. Reconnecting after the host restarts.",
        Some(&(requester.clone() as Arc<dyn EventSink>)),
        None,
    );

    assert_eq!(
        delivered, 2,
        "both other connections must receive the frame"
    );
    assert_eq!(first.frames.lock().unwrap().len(), 1);
    assert_eq!(second.frames.lock().unwrap().len(), 1);
    assert!(
        requester.frames.lock().unwrap().is_empty(),
        "the requester hears its own stop through the response, not a notification"
    );

    let event: DaemonEvent = serde_json::from_value(notification(&first.frames.lock().unwrap()[0]))
        .expect("the frame must be a DaemonEvent");
    let DaemonEvent::Notification { title, message, .. } = event else {
        panic!("the broadcast must be a notification event");
    };
    assert_eq!(title, "OpenButler host restarting");
    assert_eq!(
        message,
        "Sessions will be saved. Reconnecting after the host restarts."
    );
}

#[test]
fn an_unregistered_connection_is_not_reached() {
    let roster = Clients::new();
    let gone = sink();
    let id = roster.register(gone.clone(), Door::Tcp);
    roster.unregister(id);

    let delivered = roster.broadcast_notification(
        "OpenButler host stopping",
        "The owner requested a shutdown.",
        None,
        None,
    );

    assert_eq!(delivered, 0);
    assert!(gone.frames.lock().unwrap().is_empty());
}

#[test]
fn a_refusing_sink_is_dropped_from_the_roster() {
    let roster = Clients::new();
    let refusing = Arc::new(RecordingSink {
        frames: Mutex::new(Vec::new()),
        refuse: true,
    });
    let alive = sink();
    roster.register(refusing.clone(), Door::Tcp);
    roster.register(alive.clone(), Door::Tcp);

    let first = roster.broadcast_notification("t", "m", None, None);
    assert_eq!(first, 1, "only the healthy sink takes the frame");
    // The refusing sink left the roster: the second broadcast has nothing
    // to ask it again.
    let second = roster.broadcast_notification("t", "m", None, None);
    assert_eq!(second, 1);
    assert_eq!(alive.frames.lock().unwrap().len(), 2);
}

/// A room-scoped push reaches only the named account's
/// connections: the other account hears nothing.
#[test]
fn a_scoped_broadcast_reaches_only_that_account() {
    let roster = Clients::new();
    let a_sink = sink();
    let b_sink = sink();
    let a_id = roster.register(a_sink.clone(), Door::Tcp);
    let b_id = roster.register(b_sink.clone(), Door::Tcp);
    roster.identify_account(a_id, "usr-A");
    roster.identify_account(b_id, "usr-B");

    let delivered = roster.broadcast_notification("t", "m", None, Some("usr-A"));
    assert_eq!(delivered, 1);
    assert_eq!(a_sink.frames.lock().unwrap().len(), 1);
    assert!(b_sink.frames.lock().unwrap().is_empty());
}

/// Identify fills the stated identity; a `None` field leaves the
/// previous value standing.
#[test]
fn identify_fills_stated_fields_and_none_leaves_them() {
    let roster = Clients::new();
    let id = roster.register(sink(), Door::Tcp);
    roster.identify(
        id,
        Some("user-1"),
        Some("device-a"),
        Some(("client-1", "1.0.0")),
    );
    let first = roster.attachment(id).expect("the entry exists");
    assert_eq!(first.user, "user-1");
    assert_eq!(first.device, "device-a");
    assert_eq!(first.client, "client-1");
    assert_eq!(first.version, "1.0.0");
    assert_eq!(first.door, Door::Tcp);

    // A later restatement that only carries the client pair keeps the
    // admission facts, and a None field never clears a stated one.
    roster.identify(id, None, None, Some(("client-2", "2.0.0")));
    let second = roster.attachment(id).expect("the entry exists");
    assert_eq!(second.user, "user-1");
    assert_eq!(second.device, "device-a");
    assert_eq!(second.client, "client-2");
    assert_eq!(second.version, "2.0.0");

    roster.identify(id, None, Some("device-b"), None);
    let third = roster.attachment(id).expect("the entry exists");
    assert_eq!(third.user, "user-1");
    assert_eq!(third.device, "device-b");
    assert_eq!(third.client, "client-2");
}

/// The snapshot is sorted by connection id, so rows appear in
/// registration order regardless of map iteration order.
#[test]
fn attached_is_sorted_by_registration_order() {
    let roster = Clients::new();
    let first = roster.register(sink(), Door::Tcp);
    let second = roster.register(sink(), Door::Pipe);
    let third = roster.register(sink(), Door::Tcp);
    roster.identify(first, Some("a"), None, None);
    roster.identify(second, Some("b"), None, None);
    roster.identify(third, Some("c"), None, None);

    let snapshot = roster.attached();
    let users: Vec<&str> = snapshot.iter().map(|entry| entry.user.as_str()).collect();
    assert_eq!(users, ["a", "b", "c"]);
    let ids: Vec<u64> = snapshot.iter().map(|entry| entry.id).collect();
    assert_eq!(ids, [first, second, third]);
}
