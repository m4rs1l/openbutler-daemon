//! The origin registry: one live slot per origin, bound to its claimer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use openbutler_protocol::job::{HostedServerInfo, JobOutput, JobResult};
use tokio::sync::{mpsc, oneshot};

/// What a subscribed origin's connection carries: the outbound lane the
/// daemon writes commands on, the waiter maps the pump completes (job
/// results, streamed output chunks), and the origin's declared facts
/// the daemon generates commands against — its shell dialect and
/// platform string from hello/subscribe.
#[derive(Debug, Clone)]
pub struct OriginHandle {
    /// Daemon → origin frames (`job.offer`, `job.cancel`, …). Frames
    /// are newline-terminated JSON, the door's own framing.
    pub to_origin: mpsc::UnboundedSender<Vec<u8>>,
    /// In-flight jobs; the pump completes each on its `job.result`.
    pub pending: Arc<Mutex<HashMap<String, oneshot::Sender<JobResult>>>>,
    /// In-flight output lanes; the pump feeds each `job.output` chunk
    /// until the job's result ends the set.
    pub outputs: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<JobOutput>>>>,
    /// The shell dialect the origin declared at hello (`powershell`,
    /// `cmd`, `posix`); empty from an executor that declared none.
    pub shell: String,
    /// The origin platform string from subscribe (`linux-x86_64`,
    /// `windows-x86_64`, …); empty when undeclared.
    pub platform: String,
    /// The sandbox boundary the origin's runs execute under, as
    /// declared at hello (`mxc` / `bwrap` / `seatbelt` / `none`);
    /// empty from an executor that declared none.
    pub sandbox: String,
    /// The origin's locally defined hosted servers reported at
    /// subscribe (origin-scope MCP; empty from executors without
    /// hosted definitions).
    pub hosted_servers: Vec<HostedServerInfo>,
}

/// Who claimed an origin: the account whose authenticated connection
/// subscribed it, and that connection's device session. A machine-local
/// (pipe) subscription without sign-in carries the empty account — the
/// pipe's OS-level trust is its identity, and it binds like any other
/// account so a remote claim cannot displace it (or vice versa).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginBinding {
    pub account_id: String,
    pub session_id: String,
}

/// The verdict of one subscribe attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeOutcome {
    /// No slot existed for this origin.
    Fresh,
    /// A live slot from the same account was displaced (reconnect).
    Replaced,
    /// Another account holds this origin: the claim is refused and the
    /// existing slot and binding are untouched.
    Refused,
}

#[derive(Debug, Default)]
struct RegistryInner {
    slots: HashMap<String, OriginHandle>,
    bindings: HashMap<String, OriginBinding>,
}

/// One slot per origin id, each bound to the account that claimed it.
#[derive(Debug, Default)]
pub struct OriginRegistry {
    inner: Mutex<RegistryInner>,
}

impl OriginRegistry {
    /// Registers `handle` for `origin` under `binding`, displacing any
    /// older slot **from the same account**: the displaced handle drops
    /// here, its channel closes, and the old pump ends — never two live
    /// executors for one origin. A claim from a different account is
    /// [`SubscribeOutcome::Refused`] and leaves the slot untouched.
    pub fn subscribe(
        &self,
        origin: &str,
        handle: OriginHandle,
        binding: OriginBinding,
    ) -> SubscribeOutcome {
        let displaced = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = inner.bindings.get(origin)
                && existing.account_id != binding.account_id
            {
                return SubscribeOutcome::Refused;
            }
            let displaced = inner.slots.insert(origin.to_owned(), handle);
            inner.bindings.insert(origin.to_owned(), binding);
            displaced
        };
        // Dropping outside the lock: the channel closes as soon as the
        // displaced pump observes it, with no lock held across that.
        match displaced {
            Some(old) => {
                drop(old);
                SubscribeOutcome::Replaced
            }
            None => SubscribeOutcome::Fresh,
        }
    }

    /// The live handle for `origin`, if an executor is subscribed.
    pub fn get(&self, origin: &str) -> Option<OriginHandle> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.slots.get(origin).cloned()
    }

    /// Replaces the hosted-server list a live subscription reported
    /// (the origin's definition file changed mid-subscription).
    /// Unknown origins are a no-op: the next subscribe carries the
    /// fresh list anyway. Handles already cloned out keep their
    /// snapshot; the next `get` reads the new list.
    pub fn update_hosted(&self, origin: &str, servers: Vec<HostedServerInfo>) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match inner.slots.get_mut(origin) {
            Some(handle) => {
                handle.hosted_servers = servers;
                true
            }
            None => false,
        }
    }

    /// The account bound to `origin`, if claimed.
    pub fn binding(&self, origin: &str) -> Option<OriginBinding> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.bindings.get(origin).cloned()
    }

    /// Removes the slot (and its binding) when the origin's connection ends.
    pub fn drop_origin(&self, origin: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.slots.remove(origin);
        inner.bindings.remove(origin);
    }

    /// Removes the slot only while it is still `sender`'s — the pump's
    /// exit path. A newer subscribe must never lose its slot to an
    /// older connection's teardown (re-subscribe during disconnect).
    pub fn drop_origin_if_current(&self, origin: &str, sender: &mpsc::UnboundedSender<Vec<u8>>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner
            .slots
            .get(origin)
            .is_some_and(|handle| handle.to_origin.same_channel(sender))
        {
            inner.slots.remove(origin);
            inner.bindings.remove(origin);
        }
    }
}

/// Closes every waiter a dead pump owed: the maps drain, each sender
/// drops, and every awaiting call fails immediately instead of waiting
/// out its timeout (spec: a disconnect fails with the pinned sentence).
pub fn drain_waiters(handle: &OriginHandle) {
    handle
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
    handle
        .outputs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn handle(servers: Vec<HostedServerInfo>) -> OriginHandle {
        let (tx, _rx) = mpsc::unbounded_channel();
        OriginHandle {
            to_origin: tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
            outputs: Arc::new(Mutex::new(HashMap::new())),
            shell: String::new(),
            platform: String::new(),
            sandbox: String::new(),
            hosted_servers: servers,
        }
    }

    fn info(id: &str) -> HostedServerInfo {
        HostedServerInfo {
            id: id.to_owned(),
            transport: "stdio".to_owned(),
            config_hash: "hash".to_owned(),
            url: None,
        }
    }

    /// A mid-subscription definition change replaces the reported
    /// list in place: the next `get` reads the new set, unknown
    /// origins stay a no-op (their next subscribe carries it).
    #[test]
    fn hosted_update_replaces_the_reported_list_in_place() {
        let registry = OriginRegistry::default();
        let binding = OriginBinding {
            account_id: "acct".to_owned(),
            session_id: "ses".to_owned(),
        };
        assert_eq!(
            registry.subscribe("org-1", handle(vec![info("echo")]), binding),
            SubscribeOutcome::Fresh
        );
        assert!(registry.update_hosted("org-1", vec![info("echo2")]));
        let slot = registry
            .get("org-1")
            .unwrap_or_else(|| panic!("the slot is present"));
        assert_eq!(slot.hosted_servers, vec![info("echo2")]);
        assert!(!registry.update_hosted("org-unknown", vec![info("echo")]));
    }
}
