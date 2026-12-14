use super::*;

/// The test seam's shape: a replacement spawner takes the path of the
/// program to relaunch.
pub type RestartSpawn = fn(&std::path::Path) -> Result<(), String>;

/// The account scope this connection acts under: the single
/// ownership predicate every session surface reads. Resolved from
/// identity alone — the empty machine account and a `sessions.any`
/// holder are unrestricted; a named account, on any door, reaches
/// only the sessions stamped with its own id. The connection's door
/// (`remote`) never widens or narrows this: a member signed in on
/// the local pipe is still a member, not the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionScope {
    /// The machine identity (empty user) or a `sessions.any` holder.
    Unrestricted,
    /// A named account, scoped to its own stamped sessions.
    OwnedBy(String),
}

/// The chat this connection has opened. `session.load` records it; the
/// paging and attachment reads address it — the per-connection stand-in for
/// a host-wide current controller (there is no runtime in this build,
/// so the record on disk is the whole truth).
#[derive(Default)]
/// Per-connection dispatch state (current chat, sink, queue flags).
pub struct DispatchState {
    pub(crate) current_session: Option<String>,
    /// The client kind the connection attached with; until `attach` sets
    /// it, sends read as terminal (the source's default channel).
    pub(crate) client_kind: Option<UserEntrySource>,
    /// This connection's write path, set by the server before dispatch
    /// runs; `attach` subscribes it to the session's fan-out.
    pub(crate) sink: Option<fanout::SharedSink>,
    /// The fan-out subscription this connection owns (dropped on a new
    /// attach or when the connection's state is discarded).
    pub(crate) subscription: Option<fanout::Subscription>,
    /// Frames an action wants sent *after* its response (the attach
    /// snapshot event rides behind the answer, daemon-host.ts L1459).
    pub(crate) pending_events: Vec<Vec<u8>>,
    /// View-only binding: set when the attached chat belongs to a worker
    /// session (arrives with the workers slice); notices stay postable.
    pub read_only: bool,
    /// The workspace this connection is bound to, set by `attach` (and
    /// re-set when `session.load` switches chats, L3633). Every
    /// post-attach action must echo this key (daemon-host.ts L3478).
    pub binding_key: Option<String>,
    /// The action asked the host to stop (the `stop` arm). The connection
    /// performs the request after the response is written: the source
    /// wrote the ack before `setImmediate(requestStop)` (L3211-3212), and
    /// a process that exits first would lose the answer.
    pub(crate) shutdown_after_response: bool,
    /// Whether this connection arrived through the remote TCP door. The
    /// server sets it for `Admission::Remote`; identity and process
    /// actions stay on the host machine even for a signed-in session:
    /// the account is the trust boundary for content, never for the
    /// machine credentials.
    pub remote: bool,
    /// This connection's roster handle (server wiring): the id
    /// `register` minted, so a request that restates `clientName` can
    /// fill this entry and the status arm can read the identity back.
    /// `None` on doors that never join the roster (the per-request
    /// HTTP action door).
    pub(crate) roster_id: Option<u64>,
    /// This connection's own pace: one token bucket, answered as a
    /// refusal when a stream outpaces the host.
    pub(crate) rate: crate::dispatch::rate::RateGate,
    /// Who this connection is for the audit trail: empty on the host
    /// pipe (reads back as `local`), the device session id once a
    /// remote door has admitted it.
    actor: String,
    /// Which account this connection acts for: empty on the host pipe
    /// (no account signed in), the `usr-` id once a remote door
    /// admitted one. Audit evidence and session ownership read it.
    user: String,
    /// Whether this connection IS the machine identity (the host
    /// pipe's operator, or the control plane's credential knock) —
    /// set only by `trust_machine_identity`. Deliberately separate
    /// from `user`: an empty user also arrives via legacy
    /// empty-user session rows, and those must never inherit the
    /// machine's scope or keys by sentinel accident.
    machine_identity: bool,
    /// The role behind this connection's account (`""` on the pipe or
    /// for an unknown account).
    role: String,
    /// The capability keys that role carries: loaded once at admission,
    /// empty until then — the gate denies by default.
    capabilities: BTreeSet<String>,
    /// Test seam for the restart path: `None` (the production state)
    /// spawns the real replacement; a test installs a recorder so no
    /// test process is ever launched from an arm.
    pub restart_spawn: Option<RestartSpawn>,
}

impl DispatchState {
    /// A fresh connection holds no chat yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The id `session.load` last succeeded with (tests and diagnostics).
    pub fn current_session(&self) -> Option<&str> {
        self.current_session.as_deref()
    }

    /// Hands dispatch the connection's write path (server wiring; tests
    /// pass a recording sink).
    pub fn set_sink(&mut self, sink: fanout::SharedSink) {
        self.sink = Some(sink);
    }

    /// The frames queued behind the current response, drained by the
    /// connection after it writes it.
    pub fn take_pending_events(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.pending_events)
    }

    /// Whether the action that just ran asked for a shutdown; the
    /// connection calls `Host::request_shutdown` once the response is out.
    pub fn take_shutdown_request(&mut self) -> bool {
        let requested = self.shutdown_after_response;
        self.shutdown_after_response = false;
        requested
    }

    /// Who this connection is for the audit trail: `local` on the host
    /// pipe, the device session id on a remote door.
    pub fn actor(&self) -> &str {
        if self.actor.is_empty() {
            "local"
        } else {
            &self.actor
        }
    }

    /// Whether admission minted a session for this connection: the raw
    /// actor field, before [`Self::actor`] reads an empty one back as
    /// `local`. The pipe without a `login` has none; a `login` on any
    /// door does.
    pub fn has_session(&self) -> bool {
        !self.actor.is_empty()
    }

    /// Records the authenticated identity for audit evidence.
    pub fn set_actor(&mut self, actor: impl Into<String>) {
        self.actor = actor.into();
    }

    /// The account behind this connection: `""` on the host pipe, the
    /// `usr-` id once a remote door has admitted one.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Records the authenticated account for audit evidence and for the
    /// ownership stamp on sessions this connection creates. Naming an
    /// account ends any machine identity: a pipe connection that
    /// signs in stops speaking for the machine from that moment.
    pub fn set_user(&mut self, user: impl Into<String>) {
        self.user = user.into();
        if !self.user.is_empty() {
            self.machine_identity = false;
        }
    }

    /// The capability keys this connection's account holds (empty until
    /// admission loads them; the gate denies by default).
    pub fn allows(&self, key: &str) -> bool {
        self.capabilities.contains(key)
    }

    /// The ownership scope this connection acts under (see
    /// [`SessionScope`]): the one predicate picker, attach, load and
    /// the decision actions all read, so no surface re-derives it
    /// from the door or re-looks-up the account.
    pub fn session_scope(&self) -> SessionScope {
        if self.machine_identity
            || self.allows(openbutler_protocol::Capability::SessionsAny.as_str())
        {
            SessionScope::Unrestricted
        } else {
            SessionScope::OwnedBy(self.user.clone())
        }
    }

    /// Whether this connection is the machine identity itself (no
    /// account signed in) — the host pipe's operator, as opposed to
    /// a named account that signed in through the same door. Set
    /// only by `trust_machine_identity`; an empty `user` alone
    /// (legacy empty-user sessions) never qualifies.
    pub fn is_machine_identity(&self) -> bool {
        self.machine_identity
    }

    /// Records the account's role at admission (empty on the pipe).
    pub fn set_role(&mut self, role: &str) {
        self.role = role.to_owned();
    }

    /// The capability keys this connection holds, sorted — the list the
    /// status answer carries, so a client renders what it may see from the
    /// host instead of guessing from the catalog.
    pub fn capabilities(&self) -> Vec<String> {
        self.capabilities.iter().cloned().collect()
    }

    /// The capability set admission loaded; an empty set denies everything.
    pub fn set_capabilities(&mut self, capabilities: impl IntoIterator<Item = String>) {
        self.capabilities = capabilities.into_iter().collect();
    }

    /// The host pipe's setup: the machine's own identity is the local
    /// admin - the maintenance, configuration and read surface, never
    /// the account surface. The status screen reports exactly these
    /// keys so the operator sees what this connection may do.
    pub fn trust_machine_identity(&mut self) {
        self.machine_identity = true;
        self.set_capabilities(
            openbutler_protocol::Capability::MACHINE_ADMIN
                .iter()
                .map(|key| key.as_str().to_owned()),
        );
    }

    /// The role behind this connection (`""` on the pipe or for an
    /// unknown account).
    pub fn role(&self) -> &str {
        &self.role
    }

    /// Marks the connection as remote (the server, before the first frame).
    pub fn set_remote(&mut self, remote: bool) {
        self.remote = remote;
    }

    /// Records the roster entry this connection registered as (server
    /// wiring, right after `Clients::register`).
    pub fn set_roster_id(&mut self, id: u64) {
        self.roster_id = Some(id);
    }
}
