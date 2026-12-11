//! The host-wide connection roster: who a host notification reaches and
//! how the status screen names the attached clients.
//!
//! Source: the legacy `sockets` set and the `stop` action's notification
//! loop (daemon-host.ts L3200-3210, read 2026-11-24). The roster is the set
//! of admitted connections — a remote socket only enters it after the
//! admission plane (this build gates at accept time, so every connection
//! reaching dispatch is already admitted, exactly the authenticated set the
//! source iterates). A broadcast skips the requester: it hears the stop
//! through its own response. A sink that refuses its frame leaves the the
//! roster immediately, the fan-out contract.
//!
//! Each entry also carries the identity its connection stated: admission
//! fills the user and device, and every request that restates
//! `clientName`/`clientVersion` refreshes the client pair — the screen
//! shows facts only their owner knows.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use openbutler_protocol::{DAEMON_PROTOCOL_VERSION, envelope::DaemonEvent};

use crate::dispatch::fanout::SharedSink;

/// Which door a connection arrived through: the two the status screen
/// spells out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// The remote framed door (raw TCP or its WebSocket upgrade).
    Tcp,
    /// The local host pipe.
    Pipe,
}

impl Door {
    /// The screen's spelling of the door.
    pub fn as_str(self) -> &'static str {
        match self {
            Door::Tcp => "tcp",
            Door::Pipe => "pipe",
        }
    }
}

/// One live connection as the status screen states it: the identity its
/// owner knows (user, device, client) plus when it attached and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The host-minted connection id (the snapshot is sorted by it, so
    /// rows appear in registration order).
    pub id: u64,
    /// The account's display name; empty until admission states one.
    pub user: String,
    /// The account id admission resolved (`usr-…`); empty for the
    /// machine identity. The scope the roster filters and pushes by.
    pub account: String,
    /// The device label the connection stated; may be empty.
    pub device: String,
    /// The client program name the connection restates per request;
    /// empty until it states one.
    pub client: String,
    /// The client version; empty until a client name was stated with it.
    pub version: String,
    /// The door the connection arrived through.
    pub door: Door,
    /// When the connection attached (epoch milliseconds).
    pub since_ms: u64,
}

/// One roster entry: the sink plus the identity its connection stated.
struct Entry {
    sink: SharedSink,
    user: String,
    account: String,
    device: String,
    client: String,
    version: String,
    door: Door,
    since_ms: u64,
}

impl Entry {
    fn attachment(&self, id: u64) -> Attachment {
        Attachment {
            id,
            user: self.user.clone(),
            account: self.account.clone(),
            device: self.device.clone(),
            client: self.client.clone(),
            version: self.version.clone(),
            door: self.door,
            since_ms: self.since_ms,
        }
    }
}

/// The roster of live connections, keyed by a host-minted id the owning
/// connection drops with.
#[derive(Default)]
/// Live connections a host notification reaches and the status screen
/// names.
pub struct Clients {
    next_id: AtomicU64,
    entries: RwLock<HashMap<u64, Entry>>,
}

impl Clients {
    /// An empty roster.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one admitted connection with the door it arrived through and
    /// the attachment time; the id is the handle its guard unregisters
    /// with.
    pub fn register(&self, sink: SharedSink, door: Door) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                Entry {
                    sink,
                    user: String::new(),
                    account: String::new(),
                    device: String::new(),
                    client: String::new(),
                    version: String::new(),
                    door,
                    since_ms: crate::ledger::now_ms().max(0) as u64,
                },
            );
        id
    }

    /// Removes a connection (its guard runs on drop).
    pub fn unregister(&self, id: u64) {
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Fills the identity facts a connection states about itself: `None`
    /// leaves the previous value in place, so a later restatement wins
    /// field by field and admission's facts survive a request that only
    /// restates the client pair.
    pub fn identify(
        &self,
        id: u64,
        user: Option<&str>,
        device: Option<&str>,
        client: Option<(&str, &str)>,
    ) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.get_mut(&id) else {
            return;
        };
        if let Some(user) = user {
            entry.user = user.to_owned();
        }
        if let Some(device) = device {
            entry.device = device.to_owned();
        }
        if let Some((name, version)) = client {
            entry.client = name.to_owned();
            entry.version = version.to_owned();
        }
    }

    /// Records the account id admission resolved for this connection
    /// (empty stays the machine identity): the key roster filtering
    /// and notification pushes scope by.
    pub fn identify_account(&self, id: u64, account: &str) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(&id) {
            entry.account = account.to_owned();
        }
    }

    /// One connection's own entry — the identity the status screen's
    /// `session` row states for the asking connection.
    pub fn attachment(&self, id: u64) -> Option<Attachment> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .map(|entry| entry.attachment(id))
    }

    /// A snapshot of every live connection, sorted by connection id so
    /// the status screen lists them in registration order.
    pub fn attached(&self) -> Vec<Attachment> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut attached: Vec<Attachment> = entries
            .iter()
            .map(|(&id, entry)| entry.attachment(id))
            .collect();
        attached.sort_by_key(|attachment| attachment.id);
        attached
    }

    /// Queues one `notification` frame to every connection except the
    /// requester, answering how many sinks took it. `recipient`
    /// scopes the push to one account's connections (`Some("")` is
    /// the machine identity's); `None` reaches the whole roster —
    /// the host-stop broadcast. A refusing sink is dropped from the
    /// roster on the spot.
    pub fn broadcast_notification(
        &self,
        title: &str,
        message: &str,
        except: Option<&SharedSink>,
        recipient: Option<&str>,
    ) -> usize {
        let event = DaemonEvent::Notification {
            version: DAEMON_PROTOCOL_VERSION,
            title: title.to_owned(),
            message: message.to_owned(),
        };
        let Ok(mut frame) = serde_json::to_vec(&event) else {
            return 0;
        };
        frame.push(b'\n');

        let mut delivered = 0;
        let mut failed = Vec::new();
        {
            let entries = self
                .entries
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, entry) in entries.iter() {
                if let Some(skip) = except
                    && std::sync::Arc::ptr_eq(&entry.sink, skip)
                {
                    continue;
                }
                if let Some(account) = recipient
                    && entry.account != account
                {
                    continue;
                }
                if entry.sink.try_send(frame.clone()) {
                    delivered += 1;
                } else {
                    failed.push(*id);
                }
            }
        }
        if !failed.is_empty() {
            let mut entries = self
                .entries
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in failed {
                entries.remove(&id);
            }
        }
        delivered
    }
}
