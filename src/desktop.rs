//! Desktop state and a single cancellable SSH worker with bounded user input.
//!
//! The worker never holds the model mutex during SSH or snapshot requests.
//! A replaced request cannot publish into the next connection's view.

use std::{collections, env, path, sync, thread, time};

use anyhow::Context;

use crate::{
    core, input, inspect, reconnect, saved, session, sessions, snapshot, ssh, terminal, ui, window,
};

#[derive(Clone)]
pub struct Connection {
    pub options: ssh::Options,
    /// Hidden tmux session owned by one server workspace.
    pub session: core::SessionName,
    /// User-visible logical session, implemented as one uniquely named window.
    pub window: core::SessionName,
    pub socket: Option<String>,
    pub history: usize,
    pub access: session::Access,
    /// Retry transport loss automatically. Only transport loss: authentication,
    /// trust, missing-session, and detach never retry regardless of this.
    pub reconnect: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ServerKey {
    host: String,
    port: u16,
    user: String,
    known_hosts: path::PathBuf,
    files: Vec<path::PathBuf>,
    agent: bool,
    identities_only: bool,
    host_key_alias: Option<String>,
    strict_host_key_checking: ssh::StrictHostKeyChecking,
    jumps: Vec<ServerKey>,
    socket: Option<String>,
    control_session: String,
}

impl Connection {
    pub(crate) fn server_key(&self) -> ServerKey {
        fn endpoint(options: &ssh::Options, socket: Option<String>) -> ServerKey {
            ServerKey {
                host: options.host.clone(),
                port: options.port,
                user: options.user.clone(),
                known_hosts: options.known_hosts.clone(),
                files: options.authentication.files.clone(),
                agent: options.authentication.agent,
                identities_only: options.authentication.identities_only,
                host_key_alias: options.host_key_alias.clone(),
                strict_host_key_checking: options.strict_host_key_checking,
                jumps: options
                    .jumps
                    .iter()
                    .map(|jump| endpoint(jump, None))
                    .collect(),
                socket,
                control_session: String::new(),
            }
        }
        let mut key = endpoint(&self.options, self.socket.clone());
        key.control_session = self.session.as_str().to_owned();
        key
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Connecting,
    Watching,
    Resynchronizing,
    /// Waiting out a backoff delay before another attachment attempt. The last
    /// view stays readable; nothing typed here is queued for later delivery.
    Reconnecting,
    Disconnected,
    Failed,
    Demo,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Not connected",
            Self::Connecting => "Connecting",
            Self::Watching => "Connected",
            Self::Resynchronizing => "Resynchronizing",
            Self::Reconnecting => "Reconnecting",
            Self::Disconnected => "Disconnected",
            Self::Failed => "Connection failed",
            Self::Demo => "Demo data",
        }
    }
}

/// Visible retry state. The UI shows the attempt and the remaining wait so an
/// automatic reconnection is never something happening silently behind the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Retry {
    pub attempt: u32,
    pub resume_at: time::Instant,
    pub failure: reconnect::Failure,
}

impl Retry {
    pub fn remaining(self) -> time::Duration {
        self.resume_at
            .saturating_duration_since(time::Instant::now())
    }
}

const MAX_PENDING_ACTIONS: usize = 64;
const MAX_PENDING_BYTES: usize = 128 * 1024;
const MAX_PENDING_OPTION_EDITS: usize = 64;
const OPTION_REFRESH_INTERVAL: time::Duration = time::Duration::from_secs(15);
/// How often a changed managed session is recorded on its server.
const SAVE_INTERVAL: time::Duration = time::Duration::from_secs(300);
/// The first record after attaching: soon, so a session restored or created
/// moments ago is on disk before the next surprise, but not on every glance.
const FIRST_SAVE_DELAY: time::Duration = time::Duration::from_secs(30);
/// A background save is read back after this long.
const SAVE_CHECK_DELAY: time::Duration = time::Duration::from_secs(10);
/// A capture that raced a layout change tries again after this long.
const SAVE_RETRY_DELAY: time::Duration = time::Duration::from_secs(60);

/// A UI action is bound to the exact connection and reconstructed view in which
/// it originated. Pane IDs alone are unsafe across a new tmux server/connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target {
    epoch: u64,
    generation: u64,
    pane: tmuxctl::PaneId,
}

impl Target {
    pub fn pane(self) -> tmuxctl::PaneId {
        self.pane
    }

    #[cfg(test)]
    pub(crate) fn dummy() -> Self {
        Self {
            epoch: 1,
            generation: 1,
            pane: tmuxctl::PaneId(1),
        }
    }
}

struct Pending {
    target: Target,
    action: input::Action,
    queued_at: time::Instant,
}

struct PendingConfirmation {
    actions: usize,
    started_at: time::Instant,
}

enum OptionEdit {
    Set {
        window: tmuxctl::WindowId,
        previous: Option<core::UserOptionName>,
        option: core::UserOption,
    },
    Delete {
        window: tmuxctl::WindowId,
        name: core::UserOptionName,
    },
}

impl OptionEdit {
    fn window(&self) -> tmuxctl::WindowId {
        match self {
            Self::Set { window, .. } | Self::Delete { window, .. } => *window,
        }
    }
}

/// A short-lived request. Each request has its own worker so selecting another
/// host starts immediately; the old epoch can never publish a late answer.
enum Query {
    ListSessions(Connection),
    MigrateSession(Connection, sessions::OtherSession),
    TerminateSession(Connection, sessions::OtherSession),
    /// Explicitly start a session, which starts a server if none is running.
    /// Only a button produces this; no failure path ever does.
    CreateSession(Connection, core::Size, sessions::Restore),
}

/// The outcome of the last discovery request, for the connection form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Discovery {
    Running,
    Sessions(sessions::Listing),
    Created(String),
    Failed(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MovedSession {
    pub source: tmuxctl::WindowId,
    pub name: String,
    pub window: tmuxctl::WindowId,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct InputBacklog {
    /// Actions accepted by the UI but not written to tmux yet.
    pub queued: usize,
    /// Actions dispatched to the control worker but not acknowledged by tmux.
    pub in_flight: usize,
    /// The local queue cannot accept another action.
    pub full: bool,
}

impl InputBacklog {
    pub fn total(self) -> usize {
        self.queued + self.in_flight
    }
}

pub(crate) struct State {
    /// Bumped immediately before a worker asks the GUI to reconsider this
    /// client. The workspace uses it to discard duplicate and hidden-tab wakes.
    revision: u64,
    epoch: u64,
    pending: Option<Connection>,
    stopping: bool,
    pub generation: u64,
    /// Which tmux server and session the published view came from (see
    /// [`inspect::Identity::token`]). Window and pane ids are only meaningful
    /// within it.
    pub instance: Option<String>,
    /// Effective host-workspace policy for the current/pending attachment.
    connection: Option<Connection>,
    pub phase: Phase,
    pub view: Option<snapshot::View>,
    pub error: Option<String>,
    pub access: session::Access,
    pub allow_resize: bool,
    /// Set while an automatic reconnection is scheduled. Cleared as soon as an
    /// attempt starts, so a stale countdown is never displayed.
    pub retry: Option<Retry>,
    /// A one-shot report that the reattached session is not the one that was
    /// lost, or that its scrollback is shorter than what was on screen.
    pub continuity: Option<String>,
    /// How the last attachment ended, once it has ended.
    pub failure: Option<reconnect::Failure>,
    /// The last session-discovery result, shown on the connection form.
    pub discovery: Option<Discovery>,
    /// Migration, termination, and creation are not cancellable host lookups;
    /// the form keeps their destination fixed until they finish.
    pub changing_sessions: bool,
    /// Last interactive-command round trip, from traffic we already send.
    pub last_rtt: Option<time::Duration>,
    /// Breakdown for the last acknowledged ordinary-input transaction.
    pub input_latency: Option<inspect::InputLatency>,
    /// Last periodically observed, explicitly set window user options.
    pub window_options: collections::BTreeMap<tmuxctl::WindowId, Vec<core::UserOption>>,
    option_edits: collections::VecDeque<OptionEdit>,
    /// Pending in-band `rename-window` (window, new name, previous name).
    rename: Option<(tmuxctl::WindowId, core::SessionName, String)>,
    /// Explicit in-band creation of another logical session/window.
    create_window: Option<core::SessionName>,
    /// The rename is queued or waiting for tmux's bounded reply.
    pub renaming: bool,
    /// Name tmux accepted, for the tab label and saved workspace.
    renamed: Option<(tmuxctl::WindowId, String)>,
    /// Previous session name, restored if tmux rejected the rename.
    rename_revert: Option<(tmuxctl::WindowId, String)>,
    /// Completed explicit migration waiting for the workspace to reconcile
    /// any saved v0.3 record and update the composer.
    migrated: Option<sessions::Migration>,
    /// Completed pane handoff waiting for the workspace to open its new tab.
    moved_session: Option<MovedSession>,
    /// An orderly end of the managed session after its final pane exited.
    /// The workspace consumes this separately from connection failures.
    session_closed: bool,
    actions: collections::VecDeque<Pending>,
    action_bytes: usize,
    input_confirmations: collections::VecDeque<PendingConfirmation>,
    io_wake: Option<ssh::Wake>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            revision: 0,
            epoch: 0,
            pending: None,
            stopping: false,
            generation: 0,
            instance: None,
            connection: None,
            phase: Phase::Idle,
            view: None,
            error: None,
            access: session::Access::ReadOnly,
            allow_resize: false,
            retry: None,
            continuity: None,
            failure: None,
            discovery: None,
            changing_sessions: false,
            last_rtt: None,
            input_latency: None,
            window_options: collections::BTreeMap::new(),
            option_edits: collections::VecDeque::new(),
            rename: None,
            create_window: None,
            renaming: false,
            renamed: None,
            rename_revert: None,
            migrated: None,
            moved_session: None,
            session_closed: false,
            actions: collections::VecDeque::new(),
            action_bytes: 0,
            input_confirmations: collections::VecDeque::new(),
            io_wake: None,
        }
    }
}

impl State {
    fn cancel(&mut self) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("connection epoch exhausted");
        self.pending = None;
        self.error = None;
        self.retry = None;
        self.continuity = None;
        self.failure = None;
        self.input_latency = None;
        self.window_options.clear();
        self.option_edits.clear();
        self.rename = None;
        self.create_window = None;
        self.renaming = false;
        self.renamed = None;
        self.rename_revert = None;
        self.migrated = None;
        self.moved_session = None;
        self.session_closed = false;
        self.changing_sessions = false;
        self.discard_actions();
        self.access = session::Access::ReadOnly;
        self.allow_resize = false;
        if let Some(wake) = self.io_wake.take() {
            wake.notify();
        }
        if let Some(ref mut view) = self.view {
            view.disconnect();
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// An interactive demo view for tests that need input tokens without a
    /// network connection. Never reachable from a running application.
    #[cfg(test)]
    pub(crate) fn interactive_demo() -> anyhow::Result<Self> {
        Ok(Self {
            phase: Phase::Watching,
            view: Some(demo_view()?),
            access: session::Access::Interactive,
            ..Self::default()
        })
    }

    pub(crate) fn input_ready(&self) -> bool {
        self.phase == Phase::Watching
            && self.access == session::Access::Interactive
            && self
                .view
                .as_ref()
                .is_some_and(|view| view.status() == snapshot::Status::Watching)
    }

    pub(crate) fn target(&self, pane: tmuxctl::PaneId) -> Option<Target> {
        (self.input_ready() && self.view.as_ref()?.panes().contains_key(&pane)).then_some(Target {
            epoch: self.epoch,
            generation: self.generation,
            pane,
        })
    }

    fn discard_actions(&mut self) {
        self.actions.clear();
        self.action_bytes = 0;
        self.input_confirmations.clear();
    }

    pub(crate) fn input_backlog(&self) -> InputBacklog {
        InputBacklog {
            queued: self
                .actions
                .iter()
                .filter(|pending| {
                    matches!(
                        pending.action,
                        input::Action::Bytes(_) | input::Action::Key(..)
                    )
                })
                .count(),
            in_flight: self
                .input_confirmations
                .iter()
                .map(|pending| pending.actions)
                .sum(),
            full: self.actions.len() >= MAX_PENDING_ACTIONS
                || self.action_bytes >= MAX_PENDING_BYTES,
        }
    }

    pub(crate) fn input_wait(&self) -> Option<time::Duration> {
        let dispatched = self
            .input_confirmations
            .front()
            .map(|pending| pending.started_at);
        let queued = self.actions.front().map(|pending| pending.queued_at);
        [dispatched, queued]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.elapsed())
    }

    pub(crate) fn enqueue(&mut self, target: Target, action: input::Action) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.target(target.pane) == Some(target),
            "input was not sent: the connection or layout is no longer current"
        );
        anyhow::ensure!(
            !action.changes_window_size() || self.allow_resize,
            "remote resizing is disabled; it changes the shared tmux layout"
        );
        session::validate_action(
            self.view.as_ref().expect("target validated"),
            target.pane,
            &action,
        )?;
        let size = action.size();
        anyhow::ensure!(
            self.actions.len() < MAX_PENDING_ACTIONS
                && self.action_bytes + size <= MAX_PENDING_BYTES,
            "input queue is full; this action was not sent"
        );
        // Coalesce ordinary text, without moving it past a key/paste/resize.
        if let input::Action::Bytes(ref bytes) = action
            && let Some(Pending {
                target: previous,
                action: input::Action::Bytes(queued),
                ..
            }) = self.actions.back_mut()
            && *previous == target
            && queued.len() + bytes.len() <= crate::command::MAX_INPUT_BYTES
        {
            queued.extend_from_slice(bytes);
        } else {
            self.actions.push_back(Pending {
                target,
                action,
                queued_at: time::Instant::now(),
            });
        }
        self.action_bytes += size;
        if let Some(ref wake) = self.io_wake {
            wake.notify();
        }
        Ok(())
    }

    fn accepts(&self, epoch: u64) -> bool {
        !self.stopping && self.epoch == epoch
    }

    /// Take a fresh epoch for the next attachment attempt, unless the user has
    /// already superseded this connection. Every outstanding input token becomes
    /// invalid, so nothing produced against the lost attachment can be delivered.
    ///
    /// Unlike `cancel`, this keeps the user's per-connection resize consent: it
    /// is the same profile and session, and every resize is still guarded
    /// server-side against the exact geometry it was aimed at.
    fn renew(&mut self, previous: u64) -> Option<u64> {
        if !self.accepts(previous) {
            return None;
        }
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("connection epoch exhausted");
        self.discard_actions();
        self.option_edits.clear();
        self.retry = None;
        Some(self.epoch)
    }
}

type Shared = sync::Arc<(sync::Mutex<State>, sync::Condvar)>;
type Wake = sync::Arc<dyn Fn() + Send + Sync>;

pub struct Client {
    shared: Shared,
    worker: Option<thread::JoinHandle<()>>,
    wake: Wake,
}

impl Client {
    pub fn new(wake: Wake) -> std::io::Result<Self> {
        let shared = sync::Arc::new((sync::Mutex::new(State::default()), sync::Condvar::new()));
        let notify_shared = sync::Arc::clone(&shared);
        let notify: Wake = sync::Arc::new(move || {
            let mut state = notify_shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            state.revision = state.revision.wrapping_add(1);
            drop(state);
            wake();
        });
        let worker_shared = sync::Arc::clone(&shared);
        let worker_wake = sync::Arc::clone(&notify);
        let worker = thread::Builder::new()
            .name("starcom-ssh".to_owned())
            .spawn(move || worker_loop(worker_shared, worker_wake))?;
        Ok(Self {
            shared,
            worker: Some(worker),
            wake: notify,
        })
    }

    pub fn connect(&self, connection: Connection) -> anyhow::Result<()> {
        connection.options.validate()?;
        anyhow::ensure!(
            connection.history <= snapshot::MAX_HISTORY_LINES,
            "history exceeds budget"
        );
        let mut state = self.lock();
        state.cancel();
        state.access = connection.access;
        state.connection = Some(connection.clone());
        state.phase = Phase::Connecting;
        state.pending = Some(connection);
        drop(state);
        self.shared.1.notify_one();
        (self.wake)();
        Ok(())
    }

    pub(crate) fn reconnect(&self, mut requested: Connection) -> anyhow::Result<()> {
        requested.options.validate()?;
        anyhow::ensure!(
            requested.history <= snapshot::MAX_HISTORY_LINES,
            "history exceeds budget"
        );
        let mut state = self.lock();
        if let Some(current) = state.connection.as_ref() {
            anyhow::ensure!(
                current.server_key() == requested.server_key(),
                "cannot reconnect a different server route"
            );
            requested.history = requested.history.max(current.history);
            requested.reconnect |= current.reconnect;
            if current.access == session::Access::Interactive {
                requested.access = session::Access::Interactive;
            }
        }
        state.cancel();
        state.access = requested.access;
        state.connection = Some(requested.clone());
        state.phase = Phase::Connecting;
        state.pending = Some(requested);
        drop(state);
        self.shared.1.notify_one();
        (self.wake)();
        Ok(())
    }

    /// Merge per-tab preferences into the one server-workspace attachment.
    /// Security and routing identity were compared before this call; history,
    /// interactivity, and reconnect are monotonic workspace-wide policies.
    pub(crate) fn ensure_policy(&self, requested: Connection) -> anyhow::Result<()> {
        let mut state = self.lock();
        let Some(current) = state.connection.as_ref() else {
            // Test connectors may deliberately avoid starting a worker.
            return Ok(());
        };
        anyhow::ensure!(
            current.server_key() == requested.server_key(),
            "cannot merge different server routes"
        );
        let mut merged = current.clone();
        merged.history = merged.history.max(requested.history);
        merged.reconnect |= requested.reconnect;
        if requested.access == session::Access::Interactive {
            merged.access = session::Access::Interactive;
        }
        if merged.history == current.history
            && merged.reconnect == current.reconnect
            && merged.access == current.access
        {
            return Ok(());
        }
        state.cancel();
        state.access = merged.access;
        state.connection = Some(merged.clone());
        state.phase = Phase::Connecting;
        state.pending = Some(merged);
        drop(state);
        self.shared.1.notify_one();
        (self.wake)();
        Ok(())
    }

    /// Ask which managed windows exist. This opens one short-lived connection
    /// when the server workspace is not already attached and cannot start tmux.
    pub fn list_sessions(&self, connection: Connection) -> anyhow::Result<()> {
        self.query(Query::ListSessions(connection))
    }

    /// Explicitly migrate every window from one non-managed tmux session.
    pub fn migrate_session(
        &self,
        connection: Connection,
        source: sessions::OtherSession,
    ) -> anyhow::Result<()> {
        self.query(Query::MigrateSession(connection, source))
    }

    /// Explicitly terminate one selected non-managed tmux session.
    pub fn terminate_session(
        &self,
        connection: Connection,
        source: sessions::OtherSession,
    ) -> anyhow::Result<()> {
        self.query(Query::TerminateSession(connection, source))
    }

    /// Explicitly bootstrap a managed session/window. This may start tmux,
    /// which is why only a deliberate action reaches it.
    /// Create a logical session. When the server's managed session is
    /// missing, `restore` decides whether the windows recorded on the server
    /// come back with it.
    pub fn create_session(
        &self,
        connection: Connection,
        size: core::Size,
        restore: sessions::Restore,
    ) -> anyhow::Result<()> {
        self.query(Query::CreateSession(connection, size, restore))
    }

    fn query(&self, request: Query) -> anyhow::Result<()> {
        let changing_sessions = !matches!(&request, Query::ListSessions(_));
        let connection = match request {
            Query::ListSessions(ref connection)
            | Query::MigrateSession(ref connection, _)
            | Query::TerminateSession(ref connection, _)
            | Query::CreateSession(ref connection, _, _) => connection,
        };
        connection.options.validate()?;
        let mut state = self.lock();
        anyhow::ensure!(
            !matches!(
                state.phase,
                Phase::Connecting | Phase::Watching | Phase::Resynchronizing | Phase::Reconnecting
            ),
            "disconnect before asking the host about its sessions"
        );
        anyhow::ensure!(
            !state.changing_sessions,
            "wait for the current session change to finish"
        );
        state.epoch = state
            .epoch
            .checked_add(1)
            .context("connection epoch exhausted")?;
        let epoch = state.epoch;
        state.discovery = Some(Discovery::Running);
        state.changing_sessions = changing_sessions;
        state.migrated = None;
        drop(state);
        (self.wake)();
        let shared = sync::Arc::clone(&self.shared);
        let wake = sync::Arc::clone(&self.wake);
        if let Err(error) = thread::Builder::new()
            .name("starcom-query".to_owned())
            .spawn(move || run_query(shared, wake, epoch, request))
        {
            let mut state = self.lock();
            if state.accepts(epoch) {
                state.discovery = None;
                state.changing_sessions = false;
            }
            return Err(error).context("start session query");
        }
        Ok(())
    }

    pub fn discovery(&self) -> Option<Discovery> {
        self.lock().discovery.clone()
    }

    /// Invalidate a short-lived query. The old worker may still be unwinding a
    /// blocking resolver or connect call, but it cannot publish and does not
    /// delay the replacement request.
    pub fn cancel_discovery(&self) {
        let mut state = self.lock();
        if state.changing_sessions {
            return;
        }
        state.epoch = state
            .epoch
            .checked_add(1)
            .expect("connection epoch exhausted");
        state.discovery = None;
        state.migrated = None;
        drop(state);
        (self.wake)();
    }

    pub fn disconnect(&self) {
        let mut state = self.lock();
        state.cancel();
        state.connection = None;
        state.phase = Phase::Disconnected;
        drop(state);
        self.shared.1.notify_one();
        (self.wake)();
    }

    pub fn demo(&self) -> anyhow::Result<()> {
        let view = demo_view()?;
        let mut state = self.lock();
        state.cancel();
        state.view = Some(view);
        state.generation += 1;
        state.phase = Phase::Demo;
        drop(state);
        self.shared.1.notify_one();
        (self.wake)();
        Ok(())
    }

    /// Obtain a token only after restoration. Keep it with any delayed GUI
    /// action; never recreate a token on retry.
    pub fn target(&self, pane: tmuxctl::PaneId) -> Option<Target> {
        self.lock().target(pane)
    }

    pub fn submit(&self, target: Target, action: input::Action) -> anyhow::Result<()> {
        self.lock().enqueue(target, action)
    }

    /// Queue one rename on the existing control attachment. The command is
    /// never retried: an uncertain completion instead reconnects to the
    /// optimistically saved new name.
    pub(crate) fn rename_window(
        &self,
        window: tmuxctl::WindowId,
        name: core::SessionName,
        previous: String,
    ) -> anyhow::Result<()> {
        let mut state = self.lock();
        anyhow::ensure!(
            matches!(
                state.phase,
                Phase::Connecting | Phase::Watching | Phase::Resynchronizing | Phase::Reconnecting
            ),
            "connect with an interactive session to rename it"
        );
        anyhow::ensure!(
            state.access == session::Access::Interactive,
            "read-only sessions cannot be renamed"
        );
        anyhow::ensure!(!state.renaming, "a session rename is already running");
        anyhow::ensure!(
            !state
                .view
                .as_ref()
                .is_some_and(|view| view.name_in_use(name.as_str(), Some(window))),
            "a logical session named '{}' already exists",
            name.as_str()
        );
        state.rename = Some((window, name, previous));
        state.renaming = true;
        state.renamed = None;
        state.rename_revert = None;
        if let Some(ref wake) = state.io_wake {
            wake.notify();
        }
        drop(state);
        self.shared.1.notify_one();
        Ok(())
    }

    /// Ask the server's attachment for a new window. While an attachment is
    /// starting (a policy upgrade restarts it) the request waits for its
    /// snapshot; the worker still refuses a name another client took.
    pub(crate) fn create_window(&self, name: core::SessionName) -> anyhow::Result<()> {
        let mut state = self.lock();
        anyhow::ensure!(
            matches!(
                state.phase,
                Phase::Connecting | Phase::Reconnecting | Phase::Watching | Phase::Resynchronizing
            ),
            "connect before creating another session"
        );
        anyhow::ensure!(
            state.access == session::Access::Interactive,
            "read-only sessions cannot create windows"
        );
        anyhow::ensure!(
            state.create_window.is_none(),
            "a session is already being created"
        );
        if let Some(view) = state.view.as_ref() {
            anyhow::ensure!(
                !view.name_in_use(name.as_str(), None),
                "a logical session named '{}' already exists",
                name.as_str()
            );
        }
        state.create_window = Some(name);
        if let Some(ref wake) = state.io_wake {
            wake.notify();
        }
        drop(state);
        self.shared.1.notify_one();
        Ok(())
    }

    pub fn set_window_option(
        &self,
        window: tmuxctl::WindowId,
        previous: Option<core::UserOptionName>,
        option: core::UserOption,
    ) -> anyhow::Result<()> {
        let mut state = self.lock();
        anyhow::ensure!(
            state.input_ready(),
            "connect interactively before editing options"
        );
        anyhow::ensure!(
            state
                .view
                .as_ref()
                .is_some_and(|view| view.windows().contains_key(&window)),
            "the option's window is unavailable"
        );
        anyhow::ensure!(
            state.option_edits.len() < MAX_PENDING_OPTION_EDITS,
            "too many option edits are pending"
        );
        let options = state
            .window_options
            .get(&window)
            .map_or(&[][..], Vec::as_slice);
        let adds_option =
            previous.is_none() && !options.iter().any(|existing| existing.name == option.name);
        anyhow::ensure!(
            !adds_option || options.len() < core::MAX_USER_OPTIONS,
            "a window can expose at most {} options",
            core::MAX_USER_OPTIONS
        );
        state.option_edits.push_back(OptionEdit::Set {
            window,
            previous,
            option,
        });
        if let Some(ref wake) = state.io_wake {
            wake.notify();
        }
        drop(state);
        self.shared.1.notify_one();
        Ok(())
    }

    pub fn delete_window_option(
        &self,
        window: tmuxctl::WindowId,
        name: core::UserOptionName,
    ) -> anyhow::Result<()> {
        let mut state = self.lock();
        anyhow::ensure!(
            state.input_ready(),
            "connect interactively before editing options"
        );
        anyhow::ensure!(
            state
                .view
                .as_ref()
                .is_some_and(|view| view.windows().contains_key(&window)),
            "the option's window is unavailable"
        );
        anyhow::ensure!(
            state.option_edits.len() < MAX_PENDING_OPTION_EDITS,
            "too many option edits are pending"
        );
        state
            .option_edits
            .push_back(OptionEdit::Delete { window, name });
        if let Some(ref wake) = state.io_wake {
            wake.notify();
        }
        drop(state);
        self.shared.1.notify_one();
        Ok(())
    }

    pub(crate) fn take_renamed(&self) -> Option<(tmuxctl::WindowId, String)> {
        self.lock().renamed.take()
    }

    pub(crate) fn take_rename_revert(&self) -> Option<(tmuxctl::WindowId, String)> {
        self.lock().rename_revert.take()
    }

    pub(crate) fn take_migrated(&self) -> Option<sessions::Migration> {
        self.lock().migrated.take()
    }

    pub(crate) fn take_moved_session(&self) -> Option<MovedSession> {
        self.lock().moved_session.take()
    }

    pub(crate) fn take_closed_windows(&self) -> collections::BTreeSet<tmuxctl::WindowId> {
        self.lock()
            .view
            .as_mut()
            .map(snapshot::View::take_closed_windows)
            .unwrap_or_default()
    }

    pub(crate) fn take_session_closed(&self) -> bool {
        std::mem::take(&mut self.lock().session_closed)
    }

    /// Admit a GUI frame atomically, so a full queue cannot accept half of a
    /// committed UTF-8 string or reorder a paste and its following keys.
    pub(crate) fn submit_batch(&self, actions: Vec<(Target, input::Action)>) -> anyhow::Result<()> {
        let mut state = self.lock();
        let size: usize = actions.iter().map(|(_, action)| action.size()).sum();
        anyhow::ensure!(
            state.actions.len() + actions.len() <= MAX_PENDING_ACTIONS
                && state.action_bytes + size <= MAX_PENDING_BYTES,
            "input queue is full; this frame's actions were not sent"
        );
        for (target, action) in &actions {
            anyhow::ensure!(
                state.target(target.pane) == Some(*target),
                "input target changed; nothing was sent"
            );
            anyhow::ensure!(
                !action.changes_window_size() || state.allow_resize,
                "remote resizing is disabled"
            );
            session::validate_action(
                state.view.as_ref().expect("target checked"),
                target.pane,
                action,
            )?;
        }
        for (target, action) in actions {
            state.enqueue(target, action)?;
        }
        Ok(())
    }

    /// Explicit per-connection consent; automatic window sizing remains off.
    pub fn allow_remote_resize(&self, allow: bool) {
        let mut state = self.lock();
        state.allow_resize = allow;
    }

    pub fn phase(&self) -> Phase {
        self.lock().phase
    }

    /// Unblock a socket wait so the worker can notice a machine suspend.
    /// Does not enqueue input and does not change the connection epoch.
    pub(crate) fn nudge(&self) {
        if let Some(ref wake) = self.lock().io_wake {
            wake.notify();
        }
    }

    /// Bumped for every reconstructed view. A change means the models were
    /// rebuilt from a fresh snapshot, never appended to the previous ones.
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// The scheduled reconnection attempt, when one is pending.
    pub fn retry(&self) -> Option<Retry> {
        self.lock().retry
    }

    /// How the last attachment ended. `None` while an attachment is healthy.
    pub fn failure(&self) -> Option<reconnect::Failure> {
        self.lock().failure
    }

    /// The last failure's text, as shown to the user. Bounded, and already
    /// escaped where it came from the remote host.
    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    /// A one-shot report that the reattached session or its scrollback is not
    /// continuous with what was on screen before.
    pub fn continuity(&self) -> Option<String> {
        self.lock().continuity.clone()
    }

    /// Inspect models without exposing the lock or allowing a borrowed view to
    /// outlive it. No networking runs under this lock.
    pub fn with_view<R>(&self, read: impl FnOnce(Option<&snapshot::View>) -> R) -> R {
        read(self.lock().view.as_ref())
    }

    pub fn window_options(&self, window: tmuxctl::WindowId) -> Vec<core::UserOption> {
        self.lock()
            .window_options
            .get(&window)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn lock(&self) -> sync::MutexGuard<'_, State> {
        self.shared
            .0
            .lock()
            .unwrap_or_else(sync::PoisonError::into_inner)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut state = self.lock();
        state.cancel();
        state.stopping = true;
        drop(state);
        self.shared.1.notify_one();
        // Normal channel polling stops within its bounded wait. DNS and local
        // file/agent setup may block outside network operation deadlines; do not freeze window
        // closure waiting for those. Only the long-lived attachment worker is
        // retained here; superseded query workers own no Client reference and
        // cannot publish after the epoch changes.
        if let Some(worker) = self.worker.take()
            && worker.is_finished()
        {
            let _ = worker.join();
        }
    }
}

/// Why one attachment stopped running.
enum Outcome {
    /// The user replaced or cancelled this connection. Say nothing further.
    Cancelled,
    /// tmux ended the control session and said why.
    Ended(reconnect::Failure),
    /// The attached session's final window closed. The workspace removes the
    /// corresponding logical tab rather than presenting a reconnect failure.
    SessionClosed,
    /// A non-idempotent rename was delivered but its final reply was not
    /// observed. Reconnect once to the already-saved new name; never resend it.
    RenameReconnect,
}

fn worker_loop(shared: Shared, wake: Wake) {
    loop {
        let (mut epoch, mut connection) = {
            let state = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            let mut state = shared
                .1
                .wait_while(state, |state| !state.stopping && state.pending.is_none())
                .unwrap_or_else(sync::PoisonError::into_inner);
            if state.stopping {
                return;
            }
            (
                state.epoch,
                state.pending.take().expect("request checked above"),
            )
        };
        // One backoff schedule per user-requested connection, so a session that
        // flaps repeatedly keeps backing off instead of hammering every 500 ms.
        let mut backoff = reconnect::Backoff::new(jitter_seed(epoch));
        let mut previous_identity = None;
        loop {
            let generation = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner)
                .generation;
            let result = watch(
                &shared,
                &wake,
                epoch,
                &mut connection,
                &mut previous_identity,
                &mut backoff,
            );
            let (failure, detail) = match result {
                Ok(Outcome::Cancelled) => break,
                Ok(Outcome::SessionClosed) => {
                    report_session_closed(&shared, &wake, epoch);
                    break;
                }
                Ok(Outcome::RenameReconnect) => match renew_epoch(&shared, &wake, epoch) {
                    Some(renewed) => {
                        epoch = renewed;
                        continue;
                    }
                    None => break,
                },
                Ok(Outcome::Ended(failure)) => (failure, failure.summary().to_owned()),
                Err(error) => {
                    let failure = reconnect::classify(&error);
                    let session_ended = closed_by_failure(
                        &shared
                            .0
                            .lock()
                            .unwrap_or_else(sync::PoisonError::into_inner),
                        epoch,
                        generation,
                        failure,
                    );
                    if session_ended {
                        report_session_closed(&shared, &wake, epoch);
                        break;
                    }
                    (
                        failure,
                        // Do not emit credentials or remote output to logs. Error
                        // display is plain GUI text, bounded independently of the wire.
                        format!("{error:#}").chars().take(2048).collect(),
                    )
                }
            };
            let retriable = failure.retriable() && connection.reconnect;
            let exhausted = retriable && !backoff.automatic_retry_available();
            let delay = (retriable && !exhausted).then(|| backoff.next_delay());
            let detail = if exhausted {
                format!(
                    "{detail} Automatic reconnect paused after {} retries; use Reconnect to try again.",
                    reconnect::MAX_AUTOMATIC_RETRIES
                )
            } else {
                detail
            };
            let scheduled = report_failure(
                &shared,
                &wake,
                epoch,
                failure,
                &detail,
                delay.map(|delay| (backoff.attempt(), delay)),
            );
            // "That session does not exist" is the one failure where the list of
            // sessions is the missing information. The user already asked to
            // connect and already authenticated, so ask once and show it rather
            // than making them press a button to learn what went wrong. Every
            // other failure either cannot list (auth, trust) or already says
            // what happened, so nothing else triggers this.
            if scheduled.is_none() && failure == reconnect::Failure::MissingSession {
                list_after_missing_session(&shared, &wake, epoch, &connection);
            }
            let Some(next) = scheduled else {
                break;
            };
            if !wait_for_retry(&shared, epoch, next) {
                break;
            }
            match renew_epoch(&shared, &wake, epoch) {
                Some(renewed) => epoch = renewed,
                None => break,
            }
        }
    }
}

fn run_query(shared: Shared, wake: Wake, epoch: u64, query: Query) {
    let outcome = match query {
        Query::ListSessions(ref connection) => {
            // Picking another host bumps the epoch; stop asking this one.
            let current = || {
                shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner)
                    .accepts(epoch)
            };
            sessions::list(&connection.options, connection.socket.as_deref(), &current)
                .map(Discovery::Sessions)
        }
        Query::MigrateSession(ref connection, ref source) => {
            sessions::migrate(&connection.options, connection.socket.as_deref(), source).map(
                |migration| {
                    let listing = migration.listing.clone();
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.migrated = Some(migration);
                    }
                    Discovery::Sessions(listing)
                },
            )
        }
        Query::TerminateSession(ref connection, ref source) => {
            sessions::terminate(&connection.options, connection.socket.as_deref(), source)
                .map(Discovery::Sessions)
        }
        Query::CreateSession(ref connection, size, restore) => sessions::create(
            &connection.options,
            connection.socket.as_deref(),
            &connection.window,
            size,
            restore,
        )
        .map(|()| Discovery::Created(connection.window.as_str().to_owned())),
    };
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    if state.accepts(epoch) {
        state.changing_sessions = false;
        state.discovery = Some(match outcome {
            Ok(discovery) => discovery,
            // Bounded plain text for a GUI label; the remote half is already
            // escaped where it was read.
            Err(error) => Discovery::Failed(format!("{error:#}").chars().take(1024).collect()),
        });
    }
    drop(state);
    wake();
}

/// The attempt that started at `generation` failed in a way that means its
/// last pane exited. Only a view this attempt published can say so: while
/// reattaching, `state.view` is still the previous attachment's frozen view,
/// and an attach error says nothing about whether its one pane still runs.
fn closed_by_failure(
    state: &State,
    epoch: u64,
    generation: u64,
    failure: reconnect::Failure,
) -> bool {
    state.accepts(epoch)
        && state.generation != generation
        && ended_last_pane(state.view.as_ref(), failure)
}

fn ended_last_pane(view: Option<&snapshot::View>, failure: reconnect::Failure) -> bool {
    view.is_some_and(|view| {
        (view.window_closed() && view.windows().len() == 1)
            // On the affected tmux path the final pane produces neither
            // `%window-close` nor `%exit`; the local tmux front-end instead
            // ends mid-control framing. Restrict that fallback to a coherent
            // one-pane snapshot and a protocol teardown, so an ordinary SSH
            // transport loss still reconnects and an explicit detach remains.
            || (failure == reconnect::Failure::Protocol && view.panes().len() == 1)
    })
}

fn report_session_closed(shared: &Shared, wake: &Wake, epoch: u64) {
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    if state.accepts(epoch) {
        state.phase = Phase::Disconnected;
        state.failure = Some(reconnect::Failure::MissingSession);
        state.error = None;
        state.io_wake = None;
        state.discard_actions();
        state.option_edits.clear();
        state.session_closed = true;
    }
    drop(state);
    wake();
}

/// Decorrelate one tab's retry schedule from another's. This is a scheduling
/// nicety, not a secret: nothing about the connection is derivable from it.
fn jitter_seed(epoch: u64) -> u64 {
    let since = time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos() as u64);
    since.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ epoch.wrapping_add(1)
}

/// Publish why the attachment ended. Returns the instant of the next attempt
/// when one is scheduled, or None when this connection is finished.
fn report_failure(
    shared: &Shared,
    wake: &Wake,
    epoch: u64,
    failure: reconnect::Failure,
    detail: &str,
    retry: Option<(u32, time::Duration)>,
) -> Option<time::Instant> {
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    if !state.accepts(epoch) {
        return None;
    }
    // The last view stays readable and copyable; only its liveness is revoked.
    if let Some(ref mut view) = state.view {
        view.disconnect();
    }
    // Nothing typed against the lost attachment is kept for later delivery.
    state.discard_actions();
    state.option_edits.clear();
    state.io_wake = None;
    let scheduled = retry.map(|(attempt, delay)| {
        let resume_at = time::Instant::now() + delay;
        state.phase = Phase::Reconnecting;
        state.retry = Some(Retry {
            attempt,
            resume_at,
            failure,
        });
        resume_at
    });
    if scheduled.is_none() {
        state.retry = None;
        if let Some((window, _, previous)) = state.rename.take() {
            state.rename_revert = Some((window, previous));
        }
        state.renaming = false;
        state.phase = match failure {
            // An orderly detach is not an error to apologize for.
            reconnect::Failure::Detached => Phase::Disconnected,
            _ => Phase::Failed,
        };
    }
    state.failure = Some(failure);
    state.error = Some(
        format!("{} {detail}", failure.summary())
            .chars()
            .take(2048)
            .collect(),
    );
    drop(state);
    wake();
    scheduled
}

/// Ask the host what sessions it does have, after an attach found none.
///
/// This is a read-only `tmux -N` query on its own short-lived connection: it
/// cannot start a server, and it never becomes an attachment. It runs only
/// after a user-initiated connect failed for this one reason.
fn list_after_missing_session(shared: &Shared, wake: &Wake, epoch: u64, connection: &Connection) {
    {
        let mut state = shared
            .0
            .lock()
            .unwrap_or_else(sync::PoisonError::into_inner);
        if !state.accepts(epoch) {
            return;
        }
        state.discovery = Some(Discovery::Running);
    }
    wake();
    let found = sessions::discover(&connection.options, connection.socket.as_deref());
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    if !state.accepts(epoch) {
        return;
    }
    state.discovery = Some(match found {
        Ok(found) => Discovery::Sessions(found),
        // The attach failure is the headline; this is a failed follow-up, so
        // do not overwrite the error the user is already reading.
        Err(error) => Discovery::Failed(format!("{error:#}").chars().take(1024).collect()),
    });
    drop(state);
    wake();
}

/// Sleep until `until`, waking immediately if the user cancels or reconnects.
/// Returns false when this connection was superseded while waiting.
fn wait_for_retry(shared: &Shared, epoch: u64, until: time::Instant) -> bool {
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    loop {
        if !state.accepts(epoch) {
            return false;
        }
        let Some(remaining) = until.checked_duration_since(time::Instant::now()) else {
            return true;
        };
        if remaining.is_zero() {
            return true;
        }
        state = shared
            .1
            .wait_timeout(state, remaining)
            .unwrap_or_else(sync::PoisonError::into_inner)
            .0;
    }
}

/// Move to a fresh epoch and announce the attempt. Returns None if the user
/// superseded this connection between the wait and the retry.
fn renew_epoch(shared: &Shared, wake: &Wake, epoch: u64) -> Option<u64> {
    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(sync::PoisonError::into_inner);
    let renewed = state.renew(epoch)?;
    state.phase = Phase::Connecting;
    drop(state);
    wake();
    Some(renewed)
}

fn take_ordinary_input(
    state: &mut State,
) -> anyhow::Result<Option<(input::Target, Vec<input::Action>, time::Duration)>> {
    // A rename is a session-scoped ordering barrier. Once requested, drain
    // input already on the wire instead of letting newly typed input postpone
    // it indefinitely.
    if !state.input_ready() || state.rename.is_some() || state.create_window.is_some() {
        return Ok(None);
    }
    loop {
        let Some(front) = state.actions.front() else {
            return Ok(None);
        };
        if !matches!(
            front.action,
            input::Action::Bytes(_) | input::Action::Key(..)
        ) {
            return Ok(None);
        }
        let pending = state.actions.pop_front().expect("front checked");
        state.action_bytes -= pending.action.size();
        if state.target(pending.target.pane) != Some(pending.target) {
            continue;
        }
        let target = session::action_target(
            state.view.as_ref().expect("input-ready view"),
            pending.target.pane,
        )?;
        let queue = time::Instant::now().saturating_duration_since(pending.queued_at);
        let mut actions = vec![pending.action];
        while actions.len() < 32
            && state.actions.front().is_some_and(|next| {
                next.target == pending.target
                    && matches!(
                        next.action,
                        input::Action::Bytes(_) | input::Action::Key(..)
                    )
            })
        {
            let next = state.actions.pop_front().expect("front checked");
            state.action_bytes -= next.action.size();
            actions.push(next.action);
        }
        return Ok(Some((target, actions, queue)));
    }
}

fn pop_synchronous_action(state: &mut State) -> Option<Pending> {
    if state.actions.front().is_some_and(|pending| {
        matches!(
            pending.action,
            input::Action::Bytes(_) | input::Action::Key(..)
        )
    }) {
        return None;
    }
    let pending = state.actions.pop_front()?;
    state.action_bytes -= pending.action.size();
    Some(pending)
}

fn slow_input(latency: inspect::InputLatency) -> bool {
    latency.queue >= time::Duration::from_millis(100)
        || latency.control >= time::Duration::from_millis(100)
        || latency.max_output_lag_ms >= 100
}

fn watch(
    shared: &Shared,
    wake: &Wake,
    epoch: u64,
    connection: &mut Connection,
    previous: &mut Option<inspect::Identity>,
    backoff: &mut reconnect::Backoff,
) -> anyhow::Result<Outcome> {
    let connection_timer = navigato_support::timer(navigato_support::Metric::Connection);
    let attached = session::Session::attach_with_access(
        &connection.options,
        &connection.session,
        connection.socket.as_deref(),
        connection.history,
        connection.access,
    )?;
    let (mut inspector, mut view) = attached.into_parts();
    let session_id = view.session;
    // Attaching is by name, so a restarted server hands back a session that
    // merely shares that name. A session id alone cannot see that: a fresh tmux
    // server numbers its first session $0 again. Compare the whole identity.
    let identity = inspector.identity()?;
    anyhow::ensure!(
        identity.session == session_id,
        "the attached session changed while identifying it"
    );
    let continuity = match *previous {
        Some(lost) if lost != identity => Some(if lost.server == identity.server {
            format!(
                "Reattached to a different tmux session ({} replaced {}). The earlier session and its scrollback are gone.",
                identity.session, lost.session
            )
        } else {
            "The remote tmux server restarted. This is a new session that only shares the old name; the earlier session and its scrollback are gone."
                .to_owned()
        }),
        _ => None,
    };
    drop(connection_timer);
    navigato_support::feature(navigato_support::Feature::Remote);
    if !connection.options.jumps.is_empty() {
        navigato_support::feature(navigato_support::Feature::Jump);
    }
    *previous = Some(identity);
    // Only an interactive attachment writes the record: read-only changes
    // nothing on the server, files included.
    let mut saver = (connection.access == session::Access::Interactive).then(|| Saver {
        file: saved::file_name(connection.socket.as_deref()),
        instance: identity.token(),
        due: time::Instant::now() + FIRST_SAVE_DELAY,
        pending: None,
        stored: None,
        failed: false,
    });
    {
        let mut state = shared
            .0
            .lock()
            .unwrap_or_else(sync::PoisonError::into_inner);
        if !state.accepts(epoch) {
            return Ok(Outcome::Cancelled);
        }
        if let Some(ref previous) = state.view {
            view.preserve_history_offsets(previous);
        }
        state.view = Some(view);
        state.instance = Some(identity.token());
        state.access = connection.access;
        state.io_wake = Some(inspector.waker());
        state.generation += 1;
        state.last_rtt = inspector.last_rtt;
        state.phase = Phase::Watching;
        state.retry = None;
        state.error = None;
        state.failure = None;
        state.continuity = continuity;
        if connection.access == session::Access::Interactive {
            state.allow_resize = true;
        }
    }
    // A fully restored attachment earns a fresh schedule: the next drop starts
    // from the short delay again instead of inheriting an old backoff.
    backoff.reset();
    let mut last_alive = reconnect::AliveClock::now();
    let mut next_option_refresh = time::Instant::now();
    wake();
    loop {
        let create = {
            let mut state = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            if !state.accepts(epoch) {
                return Ok(Outcome::Cancelled);
            }
            inspector
                .input_idle()
                .then(|| state.create_window.take())
                .flatten()
        };
        if let Some(name) = create {
            match inspector.new_window(&name) {
                Ok((_window, notifications)) => {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        if let Some(ref mut view) = state.view {
                            for event in notifications {
                                view.apply(event);
                            }
                            view.invalidate();
                        }
                        state.phase = Phase::Resynchronizing;
                        state.last_rtt = inspector.last_rtt;
                        state.error = None;
                    }
                    drop(state);
                    wake();
                    continue;
                }
                Err(error) if reconnect::classify(&error) == reconnect::Failure::Transport => {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.error = Some(
                            "The new session may have been created, but its completion was not observed; reconnecting without retrying it."
                                .to_owned(),
                        );
                    }
                    drop(state);
                    wake();
                    return Err(error);
                }
                Err(error) => {
                    let raced = error.to_string().contains("another tmux client");
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.error = Some(format!("Could not create session: {error}"));
                        if raced {
                            state.view.as_mut().expect("view published").invalidate();
                            state.phase = Phase::Resynchronizing;
                        }
                    }
                    drop(state);
                    wake();
                    continue;
                }
            }
        }
        // Rename before resync/input. It is session-scoped and does not depend
        // on the current pane geometry.
        let rename = {
            let mut state = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            if !state.accepts(epoch) {
                return Ok(Outcome::Cancelled);
            }
            inspector
                .input_idle()
                .then(|| state.rename.take())
                .flatten()
        };
        if let Some((window, name, previous)) = rename {
            // Once written, the command must never be replayed. Point any
            // recovery at the optimistic name before attempting delivery.
            connection.window = name.clone();
            let result =
                inspector.rename_window(window, &name, &core::SessionName::new(previous.clone())?);
            match result {
                Ok(notifications) => {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.renaming = false;
                        if let Some(ref mut configured) = state.connection {
                            configured.window = name.clone();
                        }
                        state.renamed = Some((window, name.as_str().to_owned()));
                        state.rename_revert = None;
                        state.last_rtt = inspector.last_rtt;
                        state.error = None;
                        if let Some(ref mut view) = state.view {
                            for event in notifications {
                                view.apply(event);
                            }
                        }
                    }
                    // `wake` increments the revision by taking this same
                    // mutex. Calling it with the guard alive self-deadlocks
                    // the worker and then blocks the UI behind it.
                    drop(state);
                    wake();
                }
                Err(error) if reconnect::classify(&error) == reconnect::Failure::Transport => {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.renaming = false;
                        if let Some(ref mut configured) = state.connection {
                            configured.window = name.clone();
                        }
                        // Delivery is uncertain, so recovery must target the new
                        // name and the workspace must persist that same target.
                        // The command itself is never replayed.
                        state.renamed = Some((window, name.as_str().to_owned()));
                        state.error = Some(
                            "The rename was delivered but its completion was not observed; reconnecting to the new name."
                                .to_owned(),
                        );
                    }
                    drop(state);
                    wake();
                    return Ok(Outcome::RenameReconnect);
                }
                Err(error) => {
                    let raced = error.to_string().contains("another tmux client");
                    connection.window = core::SessionName::new(previous.clone())?;
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if state.accepts(epoch) {
                        state.renaming = false;
                        state.error = Some(format!("Could not rename session: {error}"));
                        if raced {
                            state.view.as_mut().expect("view published").invalidate();
                            state.phase = Phase::Resynchronizing;
                        }
                        if let Some(ref mut configured) = state.connection {
                            configured.window = core::SessionName::new(previous.clone())?;
                        }
                        state.rename_revert = Some((window, previous));
                    }
                    drop(state);
                    wake();
                }
            }
            continue;
        }

        // Ordinary input is the latency-sensitive path. Keep several guarded
        // transactions in flight, but never move one across a paste, resize,
        // layout action, or rename. UI wakes interrupt `poll_input`, allowing a
        // newly typed key to be written without waiting for an earlier reply.
        while inspector.can_pipeline_input() {
            let next = {
                let mut state = shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner);
                if !state.accepts(epoch) {
                    return Ok(Outcome::Cancelled);
                }
                take_ordinary_input(&mut state)?
            };
            let Some((target, actions, queue)) = next else {
                break;
            };
            let action_count = actions.len();
            {
                let mut state = shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner);
                if !state.accepts(epoch) {
                    return Ok(Outcome::Cancelled);
                }
                state.input_confirmations.push_back(PendingConfirmation {
                    actions: action_count,
                    started_at: time::Instant::now(),
                });
            }
            wake();
            inspector.start_input(target, &actions, queue)?;
        }
        if !inspector.input_idle() {
            let progress = inspector.poll_input()?;
            let had_network = progress.received;
            let mut state = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            if !state.accepts(epoch) {
                return Ok(Outcome::Cancelled);
            }
            let mut changed = !progress.notifications.is_empty();
            if let Some(ref mut view) = state.view {
                for event in progress.notifications {
                    view.apply(event);
                }
            }
            for completion in progress.completions {
                changed = true;
                let pending = state
                    .input_confirmations
                    .pop_front()
                    .ok_or_else(|| anyhow::anyhow!("input acknowledgment without dispatch"))?;
                anyhow::ensure!(
                    pending.actions == completion.actions,
                    "input acknowledgment action count changed"
                );
                state.last_rtt = Some(completion.latency.control);
                state.input_latency = Some(completion.latency);
                if slow_input(completion.latency) {
                    log::warn!(
                        "slow terminal input: queue={}ms control={}ms output={}B/{} events tmux_lag={}ms",
                        completion.latency.queue.as_millis(),
                        completion.latency.control.as_millis(),
                        completion.latency.output_bytes,
                        completion.latency.output_events,
                        completion.latency.max_output_lag_ms,
                    );
                }
                if !completion.applied {
                    state.error = Some(
                        "tmux blocked input because the pane or layout changed. Nothing was retried."
                            .to_owned(),
                    );
                    if let Some(ref mut view) = state.view {
                        view.invalidate();
                    }
                }
            }
            drop(state);
            // `poll_input` also returns when the UI wakes the SSH channel. A
            // local wake is not evidence that the remote stream survived a
            // suspend.
            if had_network {
                last_alive = reconnect::AliveClock::now();
            }
            if changed {
                wake();
            }
            continue;
        }
        let status = {
            let state = shared
                .0
                .lock()
                .unwrap_or_else(sync::PoisonError::into_inner);
            if !state.accepts(epoch) {
                return Ok(Outcome::Cancelled);
            }
            state.view.as_ref().expect("view published").status()
        };
        match status {
            snapshot::Status::Disconnected => {
                // tmux ended the control session. Its reason decides whether
                // reattaching would restore this session or silently land on a
                // different one; the caller applies the retry policy.
                let state = shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner);
                if !state.accepts(epoch) {
                    return Ok(Outcome::Cancelled);
                }
                let view = state.view.as_ref().expect("view published");
                if view.session_closed() {
                    return Ok(Outcome::SessionClosed);
                }
                let failure = reconnect::classify_exit(
                    view.exit_reason().and_then(snapshot::ExitReason::as_deref),
                );
                drop(state);
                return Ok(Outcome::Ended(failure));
            }
            snapshot::Status::NeedsResync => {
                {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    if !state.actions.is_empty() {
                        state.error = Some(
                            "Layout changed; queued input was discarded, not replayed.".to_owned(),
                        );
                    }
                    state.discard_actions();
                    state.phase = Phase::Resynchronizing;
                }
                wake();
                let mut restored =
                    session::restore(&mut inspector, session_id, connection.history)?;
                if connection.access == session::Access::Interactive {
                    for event in inspector.enable_input(&restored)? {
                        restored.apply(event);
                    }
                }
                let mut state = shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner);
                if !state.accepts(epoch) {
                    return Ok(Outcome::Cancelled);
                }
                if let Some(ref previous) = state.view {
                    restored.preserve_history_offsets(previous);
                }
                state.view = Some(restored);
                state.generation += 1;
                state.last_rtt = inspector.last_rtt;
                state.phase = Phase::Watching;
                state.continuity = None;
                // A successful replacement snapshot resolves transient layout
                // and guarded-action errors from the stale view.
                state.error = None;
                drop(state);
                next_option_refresh = time::Instant::now();
                last_alive = reconnect::AliveClock::now();
                wake();
            }
            snapshot::Status::Watching => {
                if last_alive.suspended() {
                    return Err(ssh::Error::timeout(
                        "the machine slept; the control stream is not known to have survived",
                    )
                    .into());
                }
                let pending = {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    // Ordinary input has exactly one delivery path. It may be
                    // temporarily blocked by a phase transition or ordering
                    // barrier; leave it queued for that pipeline.
                    if let Some(pending) = pop_synchronous_action(&mut state) {
                        if let input::Action::ClientSize(size) = pending.action {
                            if !state.allow_resize {
                                continue;
                            }
                            drop(state);
                            let mut notifications = inspector.set_client_size(size)?;
                            // SIGWINCH redraws must complete before restore's
                            // no-output+capture, or a TUI is frozen mid-frame
                            // (wrapped tables, missing lines).
                            notifications.extend(
                                inspector.drain_notifications(inspector.resize_drain_until())?,
                            );
                            last_alive = reconnect::AliveClock::now();
                            let mut state = shared
                                .0
                                .lock()
                                .unwrap_or_else(sync::PoisonError::into_inner);
                            if !state.accepts(epoch) {
                                return Ok(Outcome::Cancelled);
                            }
                            if let Some(ref mut view) = state.view {
                                for event in notifications {
                                    view.apply_redraw(event);
                                }
                                view.invalidate();
                            }
                            state.phase = Phase::Resynchronizing;
                            state.discard_actions();
                            state.last_rtt = inspector.last_rtt;
                            continue;
                        }
                        if state.target(pending.target.pane) != Some(pending.target)
                            || (pending.action.changes_window_size() && !state.allow_resize)
                        {
                            continue;
                        }
                        let target = session::action_target(
                            state.view.as_ref().expect("view published"),
                            pending.target.pane,
                        )?;
                        let move_name =
                            if matches!(&pending.action, input::Action::MoveToNewSession) {
                                let existing = state
                                    .view
                                    .as_ref()
                                    .expect("view published")
                                    .windows()
                                    .values()
                                    .cloned()
                                    .collect();
                                Some(inspect::move_session_name(&existing, target.pane)?)
                            } else {
                                None
                            };
                        let resizing = pending.action.changes_layout();
                        let actions = vec![pending.action];
                        Some((target, actions, resizing, move_name))
                    } else {
                        None
                    }
                };
                if let Some((target, actions, resizing, move_name)) = pending {
                    // The pop above is the dispatch boundary. Cancellation may
                    // follow while I/O is in flight; these actions are NEVER requeued.
                    if matches!(actions.as_slice(), [input::Action::MoveToNewSession]) {
                        let moved = inspector.move_to_new_session(
                            target,
                            move_name.expect("pane move has a generated name"),
                        )?;
                        let mut state = shared
                            .0
                            .lock()
                            .unwrap_or_else(sync::PoisonError::into_inner);
                        if !state.accepts(epoch) {
                            return Ok(Outcome::Cancelled);
                        }
                        for event in moved.notifications {
                            state.view.as_mut().expect("view published").apply(event);
                        }
                        if !moved.applied {
                            state.error = Some(
                                "tmux blocked the pane move because its layout changed. Nothing was retried."
                                    .to_owned(),
                            );
                            state
                                .view
                                .as_mut()
                                .expect("view published")
                                .invalidate_window(target.window);
                            state.phase = Phase::Resynchronizing;
                        } else {
                            state.moved_session = Some(MovedSession {
                                source: target.window,
                                name: moved.name.as_str().to_owned(),
                                window: moved.window,
                            });
                            state.discard_actions();
                            state
                                .view
                                .as_mut()
                                .expect("view published")
                                .invalidate_window(target.window);
                            state.phase = Phase::Resynchronizing;
                        }
                        state.last_rtt = inspector.last_rtt;
                        drop(state);
                        wake();
                        continue;
                    }
                    let mut outcome = inspector.interact(target, &actions)?;
                    if resizing && outcome.applied {
                        outcome
                            .notifications
                            .extend(inspector.drain_notifications(inspector.resize_drain_until())?);
                    }
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    let view = state.view.as_mut().expect("view published");
                    for event in outcome.notifications {
                        if resizing && outcome.applied {
                            view.apply_redraw(event);
                        } else {
                            view.apply(event);
                        }
                    }
                    if resizing && outcome.applied {
                        state
                            .view
                            .as_mut()
                            .expect("view published")
                            .invalidate_window(target.window);
                        state.phase = Phase::Resynchronizing;
                        if !state.actions.is_empty() {
                            state.error = Some(
                                "Layout changed; queued input was discarded, not replayed."
                                    .to_owned(),
                            );
                        }
                        state.discard_actions();
                    }
                    if !outcome.applied {
                        state.error = Some("tmux blocked this action: the pane changed, is in a mode, or synchronize-panes/zoom is enabled. Nothing was retried.".to_owned());
                        state
                            .view
                            .as_mut()
                            .expect("view published")
                            .invalidate_window(target.window);
                    }
                    state.last_rtt = inspector.last_rtt;
                    drop(state);
                    last_alive = reconnect::AliveClock::now();
                    wake();
                    continue;
                }
                let option_edit = {
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    state.option_edits.pop_front()
                };
                if let Some(edit) = option_edit {
                    let window = edit.window();
                    let result = match &edit {
                        OptionEdit::Set {
                            previous, option, ..
                        } => inspector.set_window_option(window, previous.as_ref(), option),
                        OptionEdit::Delete { name, .. } => {
                            inspector.unset_window_option(window, name)
                        }
                    }?;
                    let (applied, notifications) = result;
                    let mut state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    if let Some(ref mut view) = state.view {
                        for event in notifications {
                            view.apply(event);
                        }
                        if !applied {
                            view.invalidate_window(window);
                            state.phase = Phase::Resynchronizing;
                        }
                    }
                    if applied {
                        let options = state.window_options.entry(window).or_default();
                        match edit {
                            OptionEdit::Set {
                                previous, option, ..
                            } => {
                                if let Some(previous) = previous
                                    && previous != option.name
                                {
                                    options.retain(|existing| existing.name != previous);
                                }
                                if let Some(existing) = options
                                    .iter_mut()
                                    .find(|existing| existing.name == option.name)
                                {
                                    *existing = option;
                                } else {
                                    options.push(option);
                                    options.sort_by(|left, right| left.name.cmp(&right.name));
                                }
                            }
                            OptionEdit::Delete { name, .. } => {
                                options.retain(|option| option.name != name);
                            }
                        }
                        state.error = None;
                    } else {
                        state.window_options.remove(&window);
                    }
                    state.last_rtt = inspector.last_rtt;
                    drop(state);
                    next_option_refresh = time::Instant::now() + OPTION_REFRESH_INTERVAL;
                    last_alive = reconnect::AliveClock::now();
                    wake();
                    continue;
                }
                if time::Instant::now() >= next_option_refresh {
                    let windows: Vec<_> = {
                        let state = shared
                            .0
                            .lock()
                            .unwrap_or_else(sync::PoisonError::into_inner);
                        if !state.accepts(epoch) {
                            return Ok(Outcome::Cancelled);
                        }
                        state
                            .view
                            .as_ref()
                            .expect("view published")
                            .windows()
                            .keys()
                            .copied()
                            .collect()
                    };
                    if !windows.is_empty() {
                        let options_snapshot = inspector.window_user_options(&windows)?;
                        let mut state = shared
                            .0
                            .lock()
                            .unwrap_or_else(sync::PoisonError::into_inner);
                        if !state.accepts(epoch) {
                            return Ok(Outcome::Cancelled);
                        }
                        let changed = state.window_options != options_snapshot.options;
                        let had_notifications = !options_snapshot.notifications.is_empty();
                        state.window_options = options_snapshot.options;
                        if let Some(ref mut view) = state.view {
                            for event in options_snapshot.notifications {
                                view.apply(event);
                            }
                        }
                        state.last_rtt = inspector.last_rtt;
                        drop(state);
                        last_alive = reconnect::AliveClock::now();
                        if changed || had_notifications {
                            wake();
                        }
                    }
                    next_option_refresh = time::Instant::now() + OPTION_REFRESH_INTERVAL;
                    continue;
                }
                if let Some(ref mut saver) = saver
                    && time::Instant::now() >= saver.due
                {
                    if let Some(outcome) = save_step(shared, wake, epoch, &mut inspector, saver)? {
                        return Ok(outcome);
                    }
                    last_alive = reconnect::AliveClock::now();
                    continue;
                }
                // Socket readiness wait, not a repaint timer. Idle reads do not
                // wake the UI. All network I/O is outside the model mutex.
                // A pending DECSET 2026 update must expire in 150ms even with
                // no further output, or Grok/OpenTUI redraws stay invisible.
                let wait_until = {
                    let state = shared
                        .0
                        .lock()
                        .unwrap_or_else(sync::PoisonError::into_inner);
                    if !state.accepts(epoch) {
                        return Ok(Outcome::Cancelled);
                    }
                    state
                        .view
                        .as_ref()
                        .and_then(snapshot::View::sync_deadline)
                        .unwrap_or_else(|| time::Instant::now() + time::Duration::from_secs(30))
                        .min(next_option_refresh)
                        .min(
                            saver
                                .as_ref()
                                .map_or(next_option_refresh, |saver| saver.due),
                        )
                };
                let notifications = inspector.poll(wait_until)?;
                let mut state = shared
                    .0
                    .lock()
                    .unwrap_or_else(sync::PoisonError::into_inner);
                if !state.accepts(epoch) {
                    return Ok(Outcome::Cancelled);
                }
                let view = state.view.as_mut().expect("view published");
                let seq = view.display_seq();
                let had_output = !notifications.is_empty();
                for notification in notifications {
                    view.apply(notification);
                }
                view.flush_expired_sync();
                let changed = view.display_seq() != seq;
                drop(state);
                // Idle and nudge wakes are not I/O. Stamping last_alive here
                // hid laptop suspend: the worker reset the clock and sat on a
                // dead socket until TCP noticed, instead of reconnecting.
                if had_output {
                    last_alive = reconnect::AliveClock::now();
                }
                if changed {
                    wake();
                }
            }
        }
    }
}

/// Keeps the server's saved-sessions record current for one attachment.
struct Saver {
    file: String,
    instance: String,
    due: time::Instant,
    /// Written in the background; not yet seen on the server.
    pending: Option<String>,
    /// The fingerprint the server is known to hold.
    stored: Option<String>,
    /// A failure was already reported; report the next one only after a
    /// success.
    failed: bool,
}

const SAVE_FAILED: &str = "Could not record this server's sessions in ~/.local/state/starcom on \
     the server, so a restore after a reboot would use an older record.";

/// One step of keeping the record current: check a background write, or
/// capture the session and write it if it changed. Returns an outcome only
/// when the epoch moved on.
fn save_step(
    shared: &Shared,
    wake: &Wake,
    epoch: u64,
    inspector: &mut inspect::Inspector,
    saver: &mut Saver,
) -> anyhow::Result<Option<Outcome>> {
    let lock = || {
        shared
            .0
            .lock()
            .unwrap_or_else(sync::PoisonError::into_inner)
    };
    let apply = |state: &mut State, notifications: Vec<tmuxctl::Notification>| {
        if notifications.is_empty() {
            return;
        }
        if let Some(ref mut view) = state.view {
            for event in notifications {
                view.apply(event);
            }
        }
        wake();
    };
    let now = time::Instant::now();
    if let Some(expected) = saver.pending.take() {
        let (mark, notifications) = inspector.saved_mark()?;
        let mut state = lock();
        if !state.accepts(epoch) {
            return Ok(Some(Outcome::Cancelled));
        }
        apply(&mut state, notifications);
        if mark.as_deref() == Some(expected.as_str()) {
            saver.stored = Some(expected);
            saver.failed = false;
        } else if !saver.failed {
            saver.failed = true;
            state.error = Some(SAVE_FAILED.to_owned());
            wake();
        }
        saver.due = now + SAVE_INTERVAL;
        return Ok(None);
    }
    let captured = {
        let state = lock();
        if !state.accepts(epoch) {
            return Ok(Some(Outcome::Cancelled));
        }
        match state.view.as_ref() {
            Some(view) if view.status() == snapshot::Status::Watching => Some(Captured {
                windows: view.windows().clone(),
                panes: view
                    .panes()
                    .values()
                    .map(|pane| {
                        let rect = saved::Rect {
                            left: pane.state.left,
                            top: pane.state.top,
                            width: pane.state.size.columns(),
                            height: pane.state.size.rows(),
                        };
                        (pane.state.pane, pane.state.window, rect)
                    })
                    .collect(),
                notes: state.window_options.clone(),
            }),
            _ => None,
        }
    };
    let Some(captured) = captured else {
        saver.due = now + SAVE_RETRY_DELAY;
        return Ok(None);
    };
    let directories = inspector.pane_directories()?;
    {
        let mut state = lock();
        if !state.accepts(epoch) {
            return Ok(Some(Outcome::Cancelled));
        }
        apply(&mut state, directories.notifications);
    }
    let saved_at = time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let Some(record) = build_record(&captured, &directories.panes, saved_at, &saver.instance)
    else {
        // The panes changed between the view and the directory listing.
        saver.due = now + SAVE_RETRY_DELAY;
        return Ok(None);
    };
    saver.due = now + SAVE_INTERVAL;
    let fingerprint = record.fingerprint();
    if record.windows.is_empty() || saver.stored.as_ref() == Some(&fingerprint) {
        return Ok(None);
    }
    // Another Starcom attached to this server may have recorded it already.
    let (mark, notifications) = inspector.saved_mark()?;
    {
        let mut state = lock();
        if !state.accepts(epoch) {
            return Ok(Some(Outcome::Cancelled));
        }
        apply(&mut state, notifications);
    }
    if mark.as_ref() == Some(&fingerprint) {
        saver.stored = Some(fingerprint);
        return Ok(None);
    }
    let content = record.render();
    if content.len() > saved::MAX_BYTES {
        if !saver.failed {
            saver.failed = true;
            let mut state = lock();
            if state.accepts(epoch) {
                state.error = Some(
                    "This server's sessions are too large to record for a restore after a reboot."
                        .to_owned(),
                );
                wake();
            }
        }
        return Ok(None);
    }
    let notifications =
        inspector.write_saved(&content, &saver.file, &saver.instance, &fingerprint)?;
    {
        let mut state = lock();
        if !state.accepts(epoch) {
            return Ok(Some(Outcome::Cancelled));
        }
        apply(&mut state, notifications);
    }
    saver.pending = Some(fingerprint);
    saver.due = now + SAVE_CHECK_DELAY;
    Ok(None)
}

/// The parts of a live view a saved record is built from.
struct Captured {
    windows: collections::BTreeMap<tmuxctl::WindowId, String>,
    panes: Vec<(tmuxctl::PaneId, tmuxctl::WindowId, saved::Rect)>,
    notes: collections::BTreeMap<tmuxctl::WindowId, Vec<core::UserOption>>,
}

/// `None` when the directory listing does not describe exactly the view's
/// panes: the layout changed in between, and the next attempt will see it.
fn build_record(
    captured: &Captured,
    directories: &collections::BTreeMap<tmuxctl::PaneId, (bool, String)>,
    saved_at: u64,
    instance: &str,
) -> Option<saved::Saved> {
    if directories.len() != captured.panes.len()
        || captured
            .panes
            .iter()
            .any(|&(pane, _, _)| !directories.contains_key(&pane))
    {
        return None;
    }
    let mut names = collections::BTreeSet::new();
    let mut windows = Vec::new();
    for (&window, name) in &captured.windows {
        // A name Starcom could not open as a tab is not recreated either.
        if core::SessionName::new(name.clone()).is_err() || !names.insert(name.as_str()) {
            continue;
        }
        let members: Vec<_> = captured
            .panes
            .iter()
            .filter(|&&(_, owner, _)| owner == window)
            .map(|&(pane, _, rect)| (pane, rect))
            .collect();
        if members.is_empty() {
            continue;
        }
        let rects: Vec<_> = members.iter().map(|&(_, rect)| rect).collect();
        let (layout, order) = match saved::arrange(&rects) {
            Some((layout, order)) => (Some(layout), order),
            None => {
                let mut order: Vec<_> = (0..members.len()).collect();
                order.sort_by_key(|&index| (rects[index].top, rects[index].left));
                (None, order)
            }
        };
        let width = rects.iter().map(|rect| rect.left + rect.width).max()?;
        let height = rects.iter().map(|rect| rect.top + rect.height).max()?;
        windows.push(saved::Window {
            name: name.clone(),
            width,
            height,
            layout,
            panes: order
                .into_iter()
                .map(|index| {
                    let (active, ref path) = directories[&members[index].0];
                    saved::Pane {
                        path: path.clone(),
                        active,
                    }
                })
                .collect(),
            notes: captured
                .notes
                .get(&window)
                .map(|notes| {
                    notes
                        .iter()
                        .map(|note| (note.name.as_str().to_owned(), note.value.clone()))
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    let record = saved::Saved {
        saved_at,
        instance: instance.to_owned(),
        windows,
    };
    record.validate().ok()?;
    Some(record)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Startup {
    ConnectionForm,
    Demo,
}

pub fn run(startup: Startup) -> anyhow::Result<()> {
    window::run(startup)
}

pub fn save_demo(path: &path::Path) -> anyhow::Result<()> {
    let mut state = State {
        view: Some(demo_view()?),
        generation: 1,
        phase: Phase::Demo,
        ..State::default()
    };
    let mut ui = ui::DesktopUi::default();
    ui.form.user = "demo".to_owned();
    window::save_snapshot(&mut state, &mut ui, path)
}

pub(crate) fn home_path() -> Option<path::PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(path::PathBuf::from)
}

/// Local account name, used when `User` is omitted from the SSH profile.
/// Same default `ssh` uses: `$USER` / `%USERNAME%`, then `$LOGNAME`.
pub(crate) fn local_user() -> String {
    env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
        .or_else(|_| env::var("LOGNAME"))
        .unwrap_or_default()
}

pub(crate) fn demo_view() -> anyhow::Result<snapshot::View> {
    let mut panes = Vec::new();
    for (id, window_id, left, columns, rows) in [(0, 0, 0, 54, 27), (1, 0, 55, 54, 27)] {
        let state = snapshot::State::parse(&format!(
            "%{id}|@{window_id}|{columns}|{rows}|{left}|0|0|0|0|0|2000|||0|{}|1|0|0|0|1|0|0|0|0|0|1|",
            rows - 1
        ))?;
        let mut terminal = terminal::Terminal::new(state.size, 300);
        if id == 0 {
            // Cyan "Starcom" is what the Xvfb smoke test copies.
            terminal.feed(b"\r\n\x1b[36mStarcom\x1b[0m  /  terminal workspace\r\n\r\n");
            terminal
                .feed(b"\x1b[90mThis is built-in demo data, not an SSH session.\x1b[0m\r\n\r\n");
            terminal.feed(b"\x1b[32mdemo@workstation\x1b[0m:~/starcom$ cargo test\r\n\r\n");
            terminal.feed(
                format!(
                    "  \x1b[32mCompiling\x1b[0m starcom v{}\r\n  \x1b[32mFinished\x1b[0m test profile\r\n\r\n",
                    env!("CARGO_PKG_VERSION")
                )
                .as_bytes(),
            );
            for name in [
                "control framing",
                "snapshot -> live",
                "Unicode selection",
                "independent panes",
            ] {
                terminal.feed(format!("test {name:<28} ... \x1b[32mok\x1b[0m\r\n").as_bytes());
            }
            terminal
                .feed(b"\r\n\x1b[36mDrag to select. Selection copies on release.\x1b[0m\r\n\r\n");
            terminal.feed(b"The window is a client; tmux owns your jobs.\r\n\r\n");
            terminal.feed(b"\x1b[32mdemo@workstation\x1b[0m:~/starcom$ ");
        } else {
            for line in 1..=80 {
                terminal.feed(format!("\x1b[90m[12:{:02}:{:02}]\x1b[0m  worker  \x1b[32mready\x1b[0m  batch {line:03}\r\n", line / 60, line % 60).as_bytes());
            }
            terminal.feed(b"\r\n\x1b[33mScroll upward to inspect retained output.\x1b[0m\r\n\r\n");
        }
        panes.push(snapshot::Pane {
            state,
            terminal,
            history_may_be_truncated: false,
        });
    }
    snapshot::View::new(tmuxctl::SessionId(0), panes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_or_replaced_epochs_cannot_publish() {
        let mut state = State::default();
        assert!(state.accepts(0));
        state.cancel();
        assert!(!state.accepts(0));
        assert!(state.accepts(1));
        state.stopping = true;
        assert!(!state.accepts(1));
    }

    #[test]
    fn demo_and_disconnect_need_no_network() {
        let client = Client::new(sync::Arc::new(|| {})).unwrap();
        client.demo().unwrap();
        assert_eq!(client.phase(), Phase::Demo);
        client.with_view(|view| assert_eq!(view.unwrap().panes().len(), 2));
        client.disconnect();
        assert_eq!(client.phase(), Phase::Disconnected);
        client.with_view(|view| assert_eq!(view.unwrap().status(), snapshot::Status::Disconnected));
    }

    fn editable() -> State {
        State::interactive_demo().unwrap()
    }

    #[test]
    fn queue_is_bounded_and_cancellation_invalidates_all_actions() {
        let mut state = editable();
        let target = state.target(tmuxctl::PaneId(0)).unwrap();
        for _ in 0..MAX_PENDING_ACTIONS {
            state
                .enqueue(
                    target,
                    input::Action::Key(input::Key::Enter, input::Modifiers::default()),
                )
                .unwrap();
        }
        assert!(
            state
                .enqueue(target, input::Action::Bytes(b"overflow".to_vec()))
                .is_err()
        );
        assert_eq!(state.actions.len(), MAX_PENDING_ACTIONS);
        state.cancel();
        assert!(state.actions.is_empty());
        assert_eq!(state.action_bytes, 0);
        assert!(
            state
                .enqueue(target, input::Action::Bytes(b"stale".to_vec()))
                .is_err()
        );
    }

    #[test]
    fn cancellation_clears_rename_progress() {
        let client = Client::new(sync::Arc::new(|| {})).unwrap();
        *client.lock() = editable();
        client.lock().renaming = true;
        assert!(client.lock().renaming);
        client.disconnect();
        assert!(!client.lock().renaming);
    }

    #[test]
    fn rename_can_queue_behind_an_interactive_attachment() {
        let client = Client::new(sync::Arc::new(|| {})).unwrap();
        {
            let mut state = client.lock();
            state.phase = Phase::Connecting;
            state.access = session::Access::Interactive;
        }
        client
            .rename_window(
                tmuxctl::WindowId(0),
                core::SessionName::new("renamed").unwrap(),
                "pane-1".to_owned(),
            )
            .unwrap();
        let state = client.lock();
        assert!(state.renaming);
        assert_eq!(state.rename.as_ref().unwrap().1.as_str(), "renamed");
    }

    #[test]
    fn protocol_teardown_closes_only_a_last_known_pane() {
        let mut state = editable();
        assert!(!ended_last_pane(
            state.view.as_ref(),
            reconnect::Failure::Protocol
        ));
        let keep = *state.view.as_ref().unwrap().panes().keys().next().unwrap();
        state
            .view
            .as_mut()
            .unwrap()
            .panes_mut()
            .retain(|pane, _| *pane == keep);
        assert!(ended_last_pane(
            state.view.as_ref(),
            reconnect::Failure::Protocol
        ));
        assert!(!ended_last_pane(
            state.view.as_ref(),
            reconnect::Failure::Transport
        ));
    }

    #[test]
    fn a_record_describes_every_window_its_panes_and_notes() {
        let rect = |left, top, width, height| saved::Rect {
            left,
            top,
            width,
            height,
        };
        let (work, logs, bad) = (
            tmuxctl::WindowId(1),
            tmuxctl::WindowId(2),
            tmuxctl::WindowId(3),
        );
        let captured = Captured {
            windows: collections::BTreeMap::from([
                (work, "work".to_owned()),
                (logs, "logs".to_owned()),
                (bad, String::new()),
            ]),
            panes: vec![
                // Listed right pane first; the record follows the layout.
                (tmuxctl::PaneId(5), work, rect(41, 0, 39, 24)),
                (tmuxctl::PaneId(4), work, rect(0, 0, 40, 24)),
                (tmuxctl::PaneId(6), logs, rect(0, 0, 80, 24)),
                (tmuxctl::PaneId(7), bad, rect(0, 0, 80, 24)),
            ],
            notes: collections::BTreeMap::from([(
                work,
                vec![
                    core::UserOption::new(
                        core::UserOptionName::new("ticket").unwrap(),
                        "ABC-12".into(),
                    )
                    .unwrap(),
                ],
            )]),
        };
        let directories = collections::BTreeMap::from([
            (tmuxctl::PaneId(4), (false, "/src".to_owned())),
            (tmuxctl::PaneId(5), (true, "/src/docs".to_owned())),
            (tmuxctl::PaneId(6), (true, String::new())),
            (tmuxctl::PaneId(7), (true, "/".to_owned())),
        ]);
        let record = build_record(&captured, &directories, 7, "1-0-2").unwrap();
        assert_eq!(record.windows.len(), 2, "an unnamed window is not recorded");
        let first = &record.windows[0];
        assert_eq!(
            (first.name.as_str(), first.width, first.height),
            ("work", 80, 24)
        );
        assert!(
            first
                .layout
                .as_deref()
                .unwrap()
                .ends_with("{40x24,0,0,0,39x24,41,0,1}")
        );
        assert_eq!(
            first.panes,
            [
                saved::Pane {
                    path: "/src".into(),
                    active: false
                },
                saved::Pane {
                    path: "/src/docs".into(),
                    active: true
                }
            ]
        );
        assert_eq!(first.notes, [("@ticket".to_owned(), "ABC-12".to_owned())]);
        assert_eq!(record.windows[1].layout, None);
        assert_eq!(record.windows[1].panes[0].path, "");
        assert_eq!(saved::parse(&record.render()).unwrap(), record);

        // A pane that appeared between the view and the listing: try later.
        let mut raced = directories.clone();
        raced.insert(tmuxctl::PaneId(8), (false, "/".to_owned()));
        assert!(build_record(&captured, &raced, 7, "1-0-2").is_none());
    }

    #[test]
    fn a_failed_reattach_does_not_close_the_previous_one_pane_session() {
        let mut state = State::interactive_demo().unwrap();
        let pane = snapshot::Pane::restore(
            snapshot::State::parse("%1|@2|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|0|0|0|0|0|1|")
                .unwrap(),
            &[String::new(), String::new(), String::new()],
            &[],
            &[],
            0,
        )
        .unwrap();
        state.view = Some(snapshot::View::new(tmuxctl::SessionId(0), vec![pane]).unwrap());
        let epoch = state.epoch();
        let generation = state.generation;
        assert!(
            !closed_by_failure(&state, epoch, generation, reconnect::Failure::Protocol),
            "the frozen view from the previous attachment stays a red tab"
        );
        state.generation += 1;
        assert!(
            closed_by_failure(&state, epoch, generation, reconnect::Failure::Protocol),
            "a one-pane view this attempt published may still end mid-framing"
        );
        assert!(!closed_by_failure(
            &state,
            epoch,
            generation,
            reconnect::Failure::Transport
        ));
    }

    #[test]
    fn one_closed_window_does_not_close_its_shared_server_workspace() {
        let mut state = editable();
        let pane = |pane, window| {
            let state = snapshot::State::parse(&format!(
                "%{pane}|@{window}|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|0|0|0|0|0|1|"
            ))
            .unwrap();
            snapshot::Pane::restore(
                state,
                &[String::new(), String::new(), String::new()],
                &[],
                &[],
                0,
            )
            .unwrap()
        };
        state.view = Some(
            snapshot::View::new_named(
                tmuxctl::SessionId(0),
                vec![pane(1, 2), pane(2, 3)],
                collections::BTreeMap::from([
                    (tmuxctl::WindowId(2), "one".to_owned()),
                    (tmuxctl::WindowId(3), "two".to_owned()),
                ]),
            )
            .unwrap(),
        );
        state
            .view
            .as_mut()
            .unwrap()
            .apply(tmuxctl::Notification::WindowClose(tmuxctl::WindowId(2)));
        assert!(!ended_last_pane(
            state.view.as_ref(),
            reconnect::Failure::Protocol
        ));
    }

    #[test]
    fn queue_coalesces_bytes_without_crossing_a_key_or_pane_boundary() {
        let mut state = editable();
        let a = state.target(tmuxctl::PaneId(0)).unwrap();
        let b = state.target(tmuxctl::PaneId(1)).unwrap();
        for bytes in [b"one".to_vec(), b"two".to_vec()] {
            state.enqueue(a, input::Action::Bytes(bytes)).unwrap();
        }
        state
            .enqueue(
                a,
                input::Action::Key(input::Key::Enter, input::Modifiers::default()),
            )
            .unwrap();
        state
            .enqueue(b, input::Action::Bytes(b"three".to_vec()))
            .unwrap();
        assert_eq!(state.actions.len(), 3);
        assert!(
            matches!(&state.actions[0].action, input::Action::Bytes(bytes) if bytes == b"onetwo")
        );
        assert_eq!(state.actions[2].target, b);
        assert_eq!(state.action_bytes, 6 + 32 + 5);
    }

    #[test]
    fn ordinary_input_batches_stop_at_synchronous_barriers() {
        let mut state = editable();
        let target = state.target(tmuxctl::PaneId(0)).unwrap();
        state
            .enqueue(target, input::Action::Bytes(b"hello".to_vec()))
            .unwrap();
        state
            .enqueue(
                target,
                input::Action::Key(input::Key::Enter, input::Modifiers::default()),
            )
            .unwrap();
        state
            .enqueue(
                target,
                input::Action::Paste(input::Paste::new("barrier").unwrap()),
            )
            .unwrap();
        state
            .enqueue(target, input::Action::Bytes(b"later".to_vec()))
            .unwrap();

        let (_, actions, _) = take_ordinary_input(&mut state).unwrap().unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(&actions[0], input::Action::Bytes(bytes) if bytes == b"hello"));
        assert!(matches!(
            actions[1],
            input::Action::Key(input::Key::Enter, _)
        ));
        assert!(matches!(state.actions[0].action, input::Action::Paste(_)));
        assert!(matches!(state.actions[1].action, input::Action::Bytes(_)));
        assert_eq!(state.action_bytes, "barrier".len() + "later".len());
    }

    #[test]
    fn input_backlog_counts_queued_and_written_actions() {
        let mut state = editable();
        let target = state.target(tmuxctl::PaneId(0)).unwrap();
        state
            .enqueue(target, input::Action::Bytes(b"one".to_vec()))
            .unwrap();
        assert!(
            state.input_wait().is_some(),
            "locally queued input starts the wait clock before dispatch"
        );
        state
            .enqueue(target, input::Action::Bytes(b"two".to_vec()))
            .unwrap();
        state
            .enqueue(
                target,
                input::Action::Key(input::Key::Enter, input::Modifiers::default()),
            )
            .unwrap();
        state
            .enqueue(
                target,
                input::Action::Paste(input::Paste::new("not ordinary").unwrap()),
            )
            .unwrap();
        state.input_confirmations.push_back(PendingConfirmation {
            actions: 3,
            started_at: time::Instant::now(),
        });

        assert_eq!(
            state.input_backlog(),
            InputBacklog {
                queued: 2,
                in_flight: 3,
                full: false,
            }
        );
        assert_eq!(state.input_backlog().total(), 5);
        assert!(state.input_wait().is_some());
        state.discard_actions();
        assert_eq!(state.input_backlog(), InputBacklog::default());
        assert!(state.input_wait().is_none());
    }

    #[test]
    fn queued_rename_is_an_input_pipeline_barrier() {
        let mut state = editable();
        let target = state.target(tmuxctl::PaneId(0)).unwrap();
        state
            .enqueue(target, input::Action::Bytes(b"held".to_vec()))
            .unwrap();
        state.rename = Some((
            tmuxctl::WindowId(0),
            core::SessionName::new("renamed").unwrap(),
            "old".to_owned(),
        ));
        assert!(take_ordinary_input(&mut state).unwrap().is_none());
        assert_eq!(state.actions.len(), 1);
    }

    #[test]
    fn ordinary_input_never_enters_the_synchronous_action_path() {
        let mut state = editable();
        let target = state.target(tmuxctl::PaneId(0)).unwrap();
        state
            .enqueue(target, input::Action::Bytes(b"held".to_vec()))
            .unwrap();
        assert!(pop_synchronous_action(&mut state).is_none());
        assert_eq!(state.actions.len(), 1);
        assert_eq!(state.action_bytes, 4);
    }

    #[test]
    fn orderly_final_session_close_is_a_workspace_event() {
        let client = Client::new(sync::Arc::new(|| {})).unwrap();
        report_session_closed(&client.shared, &client.wake, 0);
        assert!(client.take_session_closed());
        assert!(!client.take_session_closed());
    }

    #[test]
    fn a_gui_batch_is_rejected_as_a_whole_when_it_would_overflow() {
        let client = Client::new(sync::Arc::new(|| {})).unwrap();
        *client.lock() = editable();
        let target = client.target(tmuxctl::PaneId(0)).unwrap();
        let actions = (0..=MAX_PENDING_ACTIONS)
            .map(|_| {
                (
                    target,
                    input::Action::Key(input::Key::Enter, input::Modifiers::default()),
                )
            })
            .collect();
        assert!(client.submit_batch(actions).is_err());
        assert!(client.lock().actions.is_empty());
        assert_eq!(client.lock().action_bytes, 0);
    }
}
