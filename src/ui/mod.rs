//! Connection form and terminal workspace for one connection tab.

pub(crate) mod bend;
mod gesture;
pub(crate) mod grid;
pub(crate) mod input;
mod layout;
mod terminal;

use std::{collections, fs, path, sync, thread, time};

use crate::{
    core, desktop, input as terminal_input, reconnect, saved, session, sessions, snapshot, ssh,
    ssh_config, store,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Screen {
    Connection,
    Terminal,
}

enum UploadEvent {
    Progress { name: String, done: u64, total: u64 },
    Done(Vec<String>),
    Failed(String),
}

struct Upload {
    events: sync::mpsc::Receiver<UploadEvent>,
    /// The exact pane generation on which the files were dropped. Completion
    /// must never mint a fresh target after a reconnect or layout change.
    target: desktop::Target,
    cancel: sync::Arc<sync::atomic::AtomicBool>,
}

/// A drop that is waiting for Yes/No because a file is over `MAX_FILE_BYTES`.
struct PendingDrop {
    files: Vec<path::PathBuf>,
    label: String,
    target: desktop::Target,
    options: ssh::Options,
    allow_oversize: bool,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.cancel.store(true, sync::atomic::Ordering::Release);
    }
}

pub struct Form {
    destination: String,
    host: String,
    pub user: String,
    session: String,
    port: u16,
    identity: String,
    identity_files: Vec<String>,
    identities_only: bool,
    host_key_alias: Option<String>,
    strict_host_key_checking: ssh::StrictHostKeyChecking,
    jumps: Vec<ssh::Options>,
    known_hosts: String,
    socket: String,
    history: usize,
    interactive: bool,
    reconnect: bool,
    unsupported: Vec<String>,
    profile_error: Option<String>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            destination: String::new(),
            host: String::new(),
            user: desktop::local_user(),
            session: String::new(),
            port: 22,
            identity: String::new(),
            identity_files: Vec::new(),
            identities_only: false,
            host_key_alias: None,
            strict_host_key_checking: ssh::StrictHostKeyChecking::Yes,
            jumps: Vec::new(),
            known_hosts: desktop::home_path()
                .map(|path| path.join(".ssh/known_hosts").to_string_lossy().into_owned())
                .unwrap_or_default(),
            socket: String::new(),
            history: store::DEFAULT_HISTORY,
            interactive: true,
            reconnect: true,
            unsupported: Vec::new(),
            profile_error: None,
        }
    }
}

impl Form {
    pub fn destination(&self) -> &str {
        self.destination.trim()
    }

    /// The non-secret half of this form: where to connect and how, never
    /// anything that would let a reader of the saved file connect.
    pub(crate) fn saved(&self) -> store::Tab {
        store::Tab {
            destination: self.destination.clone(),
            host: self.host.clone(),
            user: self.user.clone(),
            session: self.session.clone(),
            legacy: false,
            window: None,
            pane: None,
            instance: String::new(),
            port: self.port,
            identity: self.identity.clone(),
            known_hosts: self.known_hosts.clone(),
            socket: self.socket.clone(),
            history: self.history,
            interactive: self.interactive,
            reconnect: self.reconnect,
        }
    }

    /// Fill a form from a saved tab. The workspace decides whether to reconnect
    /// it after current SSH policy has been applied.
    pub(crate) fn restore(saved: store::Tab) -> Self {
        let destination = if saved.destination.trim().is_empty() {
            saved.host.clone()
        } else {
            saved.destination.clone()
        };
        Self {
            destination,
            host: saved.host,
            user: if saved.user.trim().is_empty() {
                desktop::local_user()
            } else {
                saved.user
            },
            session: saved.session,
            port: saved.port,
            identity: saved.identity,
            identity_files: Vec::new(),
            identities_only: false,
            host_key_alias: None,
            strict_host_key_checking: ssh::StrictHostKeyChecking::Yes,
            jumps: Vec::new(),
            known_hosts: saved.known_hosts,
            socket: saved.socket,
            history: saved.history.min(snapshot::MAX_HISTORY_LINES),
            interactive: saved.interactive,
            reconnect: saved.reconnect,
            unsupported: Vec::new(),
            profile_error: None,
        }
    }

    fn apply_profile(
        &mut self,
        profile: ssh_config::Profile,
        default_identities: Vec<path::PathBuf>,
    ) {
        self.host.clone_from(&profile.host);
        self.user = profile
            .user
            .clone()
            .filter(|user| !user.is_empty())
            .unwrap_or_else(desktop::local_user);
        self.port = profile.port.unwrap_or(22);
        self.apply_routing(&profile, default_identities);
        self.profile_error = None;
    }

    /// Routing and identity policy from the config, not from the saved tab.
    /// A restored tab must not skip a new IdentityFile or IdentitiesOnly.
    fn apply_routing(
        &mut self,
        profile: &ssh_config::Profile,
        default_identities: Vec<path::PathBuf>,
    ) {
        self.identity_files = profile
            .identities
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        if self.identity_files.is_empty() {
            self.identity_files = default_identities
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
        }
        self.identities_only = profile.identities_only;
        self.host_key_alias.clone_from(&profile.host_key_alias);
        self.strict_host_key_checking = profile.strict_host_key_checking;
        if let Some(ref known_hosts) = profile.known_hosts {
            self.known_hosts = known_hosts.to_string_lossy().into_owned();
        }
        self.unsupported.clone_from(&profile.unsupported);
    }

    fn host_ready(&self) -> bool {
        self.profile_error.is_none() && self.unsupported.is_empty() && !self.host.trim().is_empty()
    }

    /// Listing does not attach, so it does not need a session name.
    fn listing(&self) -> anyhow::Result<desktop::Connection> {
        self.connection_named("_")
    }

    fn connection(&self) -> anyhow::Result<desktop::Connection> {
        anyhow::ensure!(!self.session.trim().is_empty(), "choose a session");
        self.connection_named(self.session.trim())
    }

    fn connection_named(&self, session: &str) -> anyhow::Result<desktop::Connection> {
        fn local_path(text: &str) -> anyhow::Result<path::PathBuf> {
            if let Some(tail) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
                return desktop::home_path()
                    .map(|home| home.join(tail))
                    .ok_or_else(|| anyhow::anyhow!("home directory is unavailable"));
            }
            Ok(path::PathBuf::from(text))
        }

        anyhow::ensure!(
            self.unsupported.is_empty(),
            "this SSH profile uses unsupported policy: {}",
            self.unsupported.join(", ")
        );
        anyhow::ensure!(self.profile_error.is_none(), "fix the SSH profile first");
        let mut files = Vec::new();
        if !self.identity.trim().is_empty() {
            files.push(local_path(&self.identity)?);
        }
        for path in &self.identity_files {
            let path = local_path(path)?;
            if !files.contains(&path) {
                files.push(path);
            }
        }
        let authentication = ssh::Authentication {
            files,
            agent: true,
            identities_only: self.identities_only,
        };
        let user = self.user.trim();
        let user = if user.is_empty() {
            desktop::local_user()
        } else {
            user.to_owned()
        };
        let options = ssh::Options {
            host: self.host.trim().to_owned(),
            user,
            port: self.port,
            authentication,
            known_hosts: local_path(&self.known_hosts)?,
            host_key_alias: self.host_key_alias.clone(),
            strict_host_key_checking: self.strict_host_key_checking,
            timeout: time::Duration::from_secs(30),
            jumps: self.jumps.clone(),
        };
        options.validate()?;
        Ok(desktop::Connection {
            options,
            session: core::SessionName::new(sessions::MANAGED_SESSION)?,
            window: core::SessionName::new(session)?,
            socket: (!self.socket.is_empty()).then(|| self.socket.clone()),
            history: self.history,
            access: if self.interactive {
                session::Access::Interactive
            } else {
                session::Access::ReadOnly
            },
            reconnect: self.reconnect,
        })
    }
}

/// One terminal step in the order the user produced it. A clipboard read cannot
/// happen inside the egui closure, so a paste request stays an ordered step
/// rather than replacing the frame's other input.
pub(crate) enum Step {
    Send(desktop::Target, terminal_input::Action),
    RequestPaste(desktop::Target),
}

pub(crate) enum WindowOptionEdit {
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

pub enum Action {
    None,
    Connect(desktop::Connection),
    /// Ask which windows exist in Starcom's managed tmux session.
    ListSessions(desktop::Connection),
    /// Explicitly create a logical session/window, which may start a server.
    CreateSession(desktop::Connection),
    /// Move every window from a user-selected non-managed tmux session.
    MigrateSession(desktop::Connection, sessions::OtherSession),
    /// Terminate one user-selected non-managed tmux session.
    TerminateSession(desktop::Connection, sessions::OtherSession),
    /// Invalidate a session query when its host is no longer selected.
    CancelDiscovery,
    Disconnect,
    /// Rename this logical session's tmux window.
    RenameSession(String),
    EditWindowOption {
        edit: WindowOptionEdit,
        steps: Vec<Step>,
    },
    /// Every terminal step this frame produced, in order. Never a subset: a
    /// frame that cannot deliver all of its steps reports that to the user.
    Frame(Vec<Step>),
    ReloadConfig,
}

#[derive(Clone)]
struct OptionDraft {
    /// Stable egui identity. Rows move when the always-empty entry is inserted
    /// at the top, so their vector index cannot be their widget identity.
    id: u64,
    original: Option<core::UserOptionName>,
    name: String,
    value: String,
    dirty: bool,
}

fn filter_option_name(name: &mut String) {
    name.retain(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    name.truncate(name.len().min(core::MAX_USER_OPTION_NAME));
}

fn filter_option_value(value: &mut String) {
    value.retain(|ch| !ch.is_control());
    while value.len() > core::MAX_USER_OPTION_VALUE {
        value.pop();
    }
}

fn draft_options(rows: &[OptionDraft]) -> Option<Vec<core::UserOption>> {
    let mut options = Vec::new();
    let mut names = collections::BTreeSet::new();
    for row in rows.iter().filter(|row| !row.is_empty()) {
        let name = core::UserOptionName::new(row.name.clone()).ok()?;
        if !names.insert(name.clone()) {
            return None;
        }
        options.push(core::UserOption::new(name, row.value.clone()).ok()?);
    }
    options.sort_by(|left, right| left.name.cmp(&right.name));
    Some(options)
}

fn fresh_option_row_id(next: &mut u64) -> u64 {
    let id = *next;
    *next = next.wrapping_add(1);
    id
}

fn ensure_new_option_row(rows: &mut Vec<OptionDraft>, next: &mut u64) {
    if rows.first().is_none_or(|row| !row.is_empty()) {
        rows.insert(0, OptionDraft::empty(fresh_option_row_id(next)));
    }
}

impl OptionDraft {
    fn empty(id: u64) -> Self {
        Self {
            id,
            original: None,
            name: String::new(),
            value: String::new(),
            dirty: false,
        }
    }

    fn from_remote(option: &core::UserOption, id: u64) -> Self {
        Self {
            id,
            original: Some(option.name.clone()),
            name: option.name.suffix().to_owned(),
            value: option.value.clone(),
            dirty: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.original.is_none() && self.name.is_empty() && self.value.is_empty()
    }
}

pub struct DesktopUi {
    pub form: Form,
    pub config: sync::Arc<ssh_config::Config>,
    pub config_load_error: Option<String>,
    screen: Screen,
    profile_source: String,
    font_size: f32,
    generation: u64,
    windows: collections::BTreeMap<tmuxctl::WindowId, layout::Node>,
    zoomed_windows: collections::BTreeSet<tmuxctl::WindowId>,
    window: Option<tmuxctl::WindowId>,
    /// The tmux server and session `window` and `selected` were bound in
    /// (desktop `State::instance`). Ids from any other instance are dropped.
    window_instance: Option<String>,
    options_open: bool,
    /// Local chrome height reserved below the terminal. Added back when
    /// deriving tmux's client size so toggling metadata does not resize panes.
    option_panel_height: f32,
    options_window: Option<tmuxctl::WindowId>,
    option_rows: Vec<OptionDraft>,
    next_option_row_id: u64,
    /// Last pane the user selected, independent of transient keyboard focus.
    /// It survives tab/window focus changes and is persisted as a resume hint.
    selected: Option<tmuxctl::PaneId>,
    focused: Option<tmuxctl::PaneId>,
    pane_ui: collections::BTreeMap<tmuxctl::PaneId, terminal::PaneUi>,
    notice: Option<String>,
    notice_until: Option<time::Instant>,
    /// Restore keyboard focus the next time this tab's panes are painted.
    restore_focus: bool,
    /// Name for an as-yet-uncreated session, kept apart from the selected one
    /// so typing it cannot be overwritten by the live listing.
    create_name: String,
    /// Session we just asked to create; shown in the list and attached as soon
    /// as the host confirms it.
    creating: Option<String>,
    /// A non-managed tmux session selected for migration or termination.
    selected_other: Option<tmuxctl::SessionId>,
    /// Recovery asked for while `~/.ssh/config` was unreadable; it runs after
    /// the config is read again, if it loads.
    recover_after_reload: Option<RecoverKind>,
    /// Creating a missing managed session also recreates the windows
    /// recorded on the server. On unless unchecked on the + screen.
    restore_saved: bool,
    /// Migration selects its first managed window and connects on the next
    /// form frame through the ordinary attachment path.
    connect_after_migration: bool,
    /// In-flight SFTP upload from a file drop. The control worker is not
    /// involved; progress and completion are polled on the next frames.
    upload: Option<Upload>,
    upload_progress: Option<(String, u64, u64)>,
    drop_prompt: Option<PendingDrop>,
    /// Whether a local SSH agent looked reachable, and when that was last
    /// asked. A hint for the form only; the connection still authenticates as
    /// configured. Rechecked while the form is open so that starting an agent
    /// clears the warning without restarting Starcom.
    agent_available: bool,
    agent_checked: time::Instant,
    /// Destination we last asked the host to list sessions for. Empty means
    /// never listed. Restored tabs copy the destination here because startup
    /// attaches directly instead of performing a redundant discovery request.
    listed_destination: String,
    /// List as soon as a host is chosen or a custom destination is committed.
    auto_list: bool,
    /// Put typing in the new-session field after a host is chosen. This stays
    /// armed across egui layout passes until that field is actually painted.
    focus_new_session: bool,
    /// Sessions already open in this Starcom workspace on the same endpoint.
    /// The remote attached count is checked separately, so ordinary tmux
    /// clients are also shown as in use.
    unavailable_sessions: collections::BTreeSet<String>,
    /// SSH destinations with a live tab in this workspace. Literal Host
    /// buttons use this to make already-open servers easy to spot.
    connected_servers: collections::BTreeSet<String>,
    /// Last cell size sent to tmux, so we do not spam refresh-client -C.
    client_cells: Option<core::Size>,
    pending_client_cells: Option<(core::Size, time::Instant)>,
    /// The status marker advances once per displayed activity burst, not with
    /// every output packet. Continuous output therefore cannot spin it.
    refresh_tick: u64,
    refresh_started: Option<time::Instant>,
    last_refresh: Option<(u64, u64)>,
    /// A sidebar lifecycle button is painted before the terminal. Carry its
    /// action into `show_terminal` so connection changes retain the same
    /// atomic input handling as buttons painted over the main area did.
    sidebar_action: Option<Action>,
}

impl Default for DesktopUi {
    fn default() -> Self {
        Self::with_config(sync::Arc::new(ssh_config::Config::default()), None)
    }
}

impl DesktopUi {
    pub fn with_config(
        config: sync::Arc<ssh_config::Config>,
        config_load_error: Option<String>,
    ) -> Self {
        Self {
            form: Form::default(),
            config,
            config_load_error,
            screen: Screen::Connection,
            profile_source: String::new(),
            font_size: 14.0,
            generation: u64::MAX,
            windows: collections::BTreeMap::new(),
            zoomed_windows: collections::BTreeSet::new(),
            window: None,
            window_instance: None,
            options_open: false,
            option_panel_height: 0.0,
            options_window: None,
            option_rows: vec![OptionDraft::empty(0)],
            next_option_row_id: 1,
            selected: None,
            focused: None,
            pane_ui: collections::BTreeMap::new(),
            notice: None,
            notice_until: None,
            restore_focus: false,
            create_name: String::new(),
            creating: None,
            selected_other: None,
            recover_after_reload: None,
            restore_saved: true,
            connect_after_migration: false,
            upload: None,
            upload_progress: None,
            drop_prompt: None,
            agent_available: ssh::agent_available(),
            agent_checked: time::Instant::now(),
            listed_destination: String::new(),
            auto_list: false,
            focus_new_session: false,
            unavailable_sessions: collections::BTreeSet::new(),
            connected_servers: collections::BTreeSet::new(),
            client_cells: None,
            pending_client_cells: None,
            refresh_tick: 0,
            refresh_started: None,
            last_refresh: None,
            sidebar_action: None,
        }
    }

    /// Whether an SSH agent looks reachable, re-asked at most once a second.
    ///
    /// The form is drawn every frame and the probe touches the filesystem, so
    /// it is throttled; a second of staleness on a warning label is invisible,
    /// while never re-asking would leave the warning up after the user starts
    /// an agent.
    fn agent_probe(&mut self) -> bool {
        const INTERVAL: time::Duration = time::Duration::from_secs(1);
        let now = time::Instant::now();
        if now.duration_since(self.agent_checked) >= INTERVAL {
            self.agent_available = ssh::agent_available();
            self.agent_checked = now;
        }
        self.agent_available
    }

    /// Restore a saved tab into this UI's form using current SSH policy.
    pub(crate) fn restore(&mut self, saved: store::Tab) {
        self.window = saved.window.map(tmuxctl::WindowId);
        self.window_instance = (!saved.instance.is_empty()).then(|| saved.instance.clone());
        self.selected = saved.pane.map(tmuxctl::PaneId);
        self.focused = None;
        self.form = Form::restore(saved);
        self.profile_source = self.form.destination().to_owned();
        // Restoring a tab must not contact the host. Pretend we already listed
        // so the form does not fire SSH on first paint.
        self.listed_destination = self.form.destination().to_owned();
        self.auto_list = false;
        self.screen = Screen::Connection;
        if !self.profile_source.is_empty() && !self.block_without_config() {
            match self.config.resolve(&self.profile_source) {
                Ok(profile) => self
                    .form
                    .apply_routing(&profile, self.config.default_identities()),
                Err(error) => self.form.profile_error = Some(error.to_string()),
            }
            self.refresh_route();
        }
    }

    /// Build the saved attachment and show its terminal while the worker
    /// reconnects. Invalid or incomplete saved forms stay on the connection
    /// screen so the user can repair them.
    pub(crate) fn resume(&mut self) -> anyhow::Result<desktop::Connection> {
        let connection = self.form.connection()?;
        self.open_terminal();
        Ok(connection)
    }

    /// Resolve the selected server independently of either kind of session
    /// selection. Picking a legacy session deliberately clears the managed
    /// window name, but must not make already-open windows look available.
    pub(crate) fn server_connection(&self) -> anyhow::Result<desktop::Connection> {
        self.form.listing()
    }

    pub(crate) fn saved(&self) -> store::Tab {
        let mut saved = self.form.saved();
        saved.window = self.window.map(|window| window.0);
        saved.pane = self.focused.or(self.selected).map(|pane| pane.0);
        if saved.window.is_some() || saved.pane.is_some() {
            saved.instance = self.window_instance.clone().unwrap_or_default();
        }
        saved
    }

    /// Drop the window and pane ids when the attached tmux server or session
    /// is not the one they were bound in. A restarted server numbers windows
    /// from @0 again, so an old id can name an unrelated window; the tab
    /// follows its unique name instead, as on a first attach. Called for every
    /// tab, because hidden tabs are not rebuilt until shown and their names
    /// still follow their window.
    pub(crate) fn forget_foreign_ids(&mut self, state: &desktop::State) {
        let Some(ref instance) = state.instance else {
            return;
        };
        if self.window_instance.as_ref() == Some(instance) {
            return;
        }
        self.window = None;
        self.selected = None;
        self.focused = None;
        self.window_instance = None;
    }

    pub(crate) fn set_unavailable_sessions(&mut self, sessions: collections::BTreeSet<String>) {
        self.unavailable_sessions = sessions;
    }

    pub(crate) fn set_connected_servers(&mut self, servers: collections::BTreeSet<String>) {
        self.connected_servers = servers;
    }

    pub(crate) fn migration_completed(&mut self, migration: &sessions::Migration) {
        if let Some(window) = migration.windows.first() {
            self.form.session.clone_from(&window.name);
            self.selected_other = None;
            self.connect_after_migration = true;
        }
        let count = migration.windows.len();
        let noun = if count == 1 { "window" } else { "windows" };
        self.notice = Some(format!(
            "Migrated '{}' into {count} Starcom {noun}.",
            migration.source
        ));
    }

    pub(crate) fn server_name(&self) -> &str {
        let destination = self.form.destination();
        if destination.is_empty() {
            self.form.host.trim()
        } else {
            destination
        }
    }

    pub fn open_terminal(&mut self) {
        self.screen = Screen::Terminal;
    }

    fn start_creating(&mut self, name: String) {
        // Creation is allowed before the automatic listing has completed. Tie
        // its completion to this host now; otherwise a successful one-shot
        // create can be ignored because `listed_destination` is still empty.
        self.listed_destination = self.form.destination().to_owned();
        self.form.session.clone_from(&name);
        self.creating = Some(name);
    }

    pub(crate) fn restore_choice(&self) -> sessions::Restore {
        if self.restore_saved {
            sessions::Restore::Saved
        } else {
            sessions::Restore::Fresh
        }
    }

    #[cfg(test)]
    pub(crate) fn form_connection(&self) -> anyhow::Result<desktop::Connection> {
        self.form.connection()
    }

    #[cfg(test)]
    pub(crate) fn showing_form(&self) -> bool {
        self.screen == Screen::Connection
    }

    /// Show the connection form after a failed registered tab is moved back to
    /// the `+` composer. The entered fields stay available for repair/retry.
    pub(crate) fn return_to_form(&mut self) {
        self.screen = Screen::Connection;
        self.cancel_transient();
        self.cancel_upload();
    }

    pub(crate) fn reset_client_size(&mut self) {
        self.client_cells = None;
        self.pending_client_cells = None;
    }

    pub(crate) fn set_font_size(&mut self, size: u16) {
        let size = f32::from(size);
        if self.font_size != size {
            self.font_size = size;
            self.reset_client_size();
        }
    }

    pub(crate) fn show_sidebar_controls(
        &mut self,
        ui: &mut egui::Ui,
        state: &desktop::State,
        effect: Option<store::PaintEffect>,
        effect_on: bool,
        toggle_effect: &mut bool,
    ) -> bool {
        self.sync_option_rows(state);
        let mut settings_clicked = false;
        ui.horizontal(|ui| {
            let available = ui.available_width();
            let extra = (available - 4.0 * SIDEBAR_ICON).max(0.0);
            let gap = SIDEBAR_ICON_GAP.min(extra / 3.0);
            ui.spacing_mut().item_spacing.x = gap;
            let cell = (available - 3.0 * gap) / 4.0;

            sidebar_footer_slot(ui, cell, |ui| {
                let logical_missing = !self.window_available(state)
                    && matches!(
                        state.phase,
                        desktop::Phase::Watching | desktop::Phase::Resynchronizing
                    );
                let name_taken = state
                    .view
                    .as_ref()
                    .is_some_and(|view| view.name_in_use(self.session_name(), self.window));
                let recreate = can_recreate_missing_session(state, logical_missing);
                let recover = matches!(
                    state.phase,
                    desktop::Phase::Failed | desktop::Phase::Disconnected
                ) || (logical_missing && recreate);
                if recover {
                    let kind = if recreate {
                        RecoverKind::Recreate
                    } else {
                        RecoverKind::Reconnect
                    };
                    let recreate_blocked = recreate && name_taken;
                    if ui
                        .add_enabled_ui(!state.changing_sessions && !recreate_blocked, |ui| {
                            sidebar_icon(
                                ui,
                                "sidebar-refresh",
                                kind.glyph(),
                                egui::Sense::click(),
                                IconFill::Widget,
                                kind.label(),
                            )
                        })
                        .inner
                        .on_disabled_hover_text(if recreate_blocked {
                            "A logical session with this name already exists."
                        } else {
                            "Wait for the current request to finish."
                        })
                        .on_hover_text(kind.hover())
                        .clicked()
                    {
                        self.queue_sidebar_recover(kind);
                    }
                } else {
                    let chosen = effect.is_some();
                    let running = chosen && effect_on;
                    let response = sidebar_icon(
                        ui,
                        "sidebar-refresh",
                        SidebarGlyph::Refresh {
                            tick: self.refresh_tick,
                            active: running,
                        },
                        if chosen {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        },
                        effect_color(effect)
                            .filter(|_| running)
                            .map(|color| IconFill::Accent {
                                color,
                                selected: true,
                            })
                            .unwrap_or(IconFill::Widget),
                        "Refresh",
                    );
                    if response
                        .on_hover_text(effect_hover(effect, running))
                        .clicked()
                    {
                        *toggle_effect = true;
                    }
                }
            });

            sidebar_footer_slot(ui, cell, |ui| {
                settings_clicked = settings_button(ui).clicked();
            });

            sidebar_footer_slot(ui, cell, |ui| {
                let option_count = self
                    .option_rows
                    .iter()
                    .filter(|row| !row.name.is_empty())
                    .count();
                let options_loaded = self
                    .window
                    .is_some_and(|window| state.window_options.contains_key(&window));
                if ui
                    .add_enabled_ui(options_loaded, |ui| {
                        sidebar_icon(
                            ui,
                            "sidebar-notes",
                            SidebarGlyph::Notes {
                                open: self.options_open,
                                count: option_count,
                            },
                            egui::Sense::click(),
                            IconFill::Accent {
                                color: NOTES_COLOR,
                                selected: self.options_open,
                            },
                            "Notes",
                        )
                    })
                    .inner
                    .on_disabled_hover_text("Notes are not available yet")
                    .on_hover_text("Show notes attached to this session")
                    .clicked()
                {
                    self.options_open = !self.options_open;
                }
            });

            sidebar_footer_slot(ui, cell, |ui| {
                if sidebar_icon(
                    ui,
                    "sidebar-leave",
                    SidebarGlyph::Leave,
                    egui::Sense::click(),
                    IconFill::Accent {
                        color: LEAVE_COLOR,
                        selected: false,
                    },
                    "Leave",
                )
                .on_hover_text("Close this session locally. Remote jobs keep running.")
                .clicked()
                {
                    self.sidebar_action = Some(Action::Disconnect);
                }
            });
        });
        settings_clicked
    }

    fn queue_sidebar_recover(&mut self, kind: RecoverKind) {
        if self.config_load_error.is_some() {
            // Re-read ~/.ssh/config first; the next frame recovers only if
            // it loads now.
            self.sidebar_action = Some(Action::ReloadConfig);
            self.recover_after_reload = Some(kind);
            return;
        }
        match self.form.connection() {
            Ok(connection) => {
                self.notice = None;
                match kind {
                    RecoverKind::Recreate => {
                        self.start_creating(self.session_name().to_owned());
                        self.sidebar_action = Some(Action::CreateSession(connection));
                    }
                    RecoverKind::Reconnect => {
                        self.sidebar_action = Some(Action::Connect(connection));
                    }
                }
            }
            Err(error) => self.notice = Some(error.to_string()),
        }
    }

    pub(crate) fn show_sidebar_settings(ui: &mut egui::Ui) -> bool {
        ui.horizontal(|ui| settings_button(ui).clicked()).inner
    }

    fn show_status_contents(&mut self, ui: &mut egui::Ui, state: &mut desktop::State) {
        ui.horizontal(|ui| {
            let mut has_content = false;
            if let Some((ref name, done, total)) = self.upload_progress {
                let frac = if total == 0 {
                    1.0
                } else {
                    done as f32 / total as f32
                };
                ui.add(
                    egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                        .desired_width(ui.available_width().min(200.0))
                        .desired_height(16.0)
                        .text(upload_label(name, done, total)),
                );
                if click_button(ui, "Cancel")
                    .on_hover_text("Stop this upload. Partial remote files are removed.")
                    .clicked()
                {
                    self.upload = None;
                    self.upload_progress = None;
                    self.notice = Some("Upload cancelled.".to_owned());
                    self.notice_until = None;
                }
                has_content = true;
            } else if let Some(prompt) = self.drop_prompt.as_ref() {
                ui.add(egui::Label::new(egui::RichText::new(&prompt.label).small()).truncate());
                if click_button(ui, "Yes").clicked() {
                    if let Some(pending) = self.drop_prompt.take() {
                        self.start_upload(state, pending);
                    }
                } else if click_button(ui, "No").clicked() {
                    self.drop_prompt = None;
                }
                has_content = true;
            } else if let Some(ref notice) = self.notice {
                ui.add(egui::Label::new(notice).truncate())
                    .on_hover_text(notice);
                has_content = true;
            }
            if state.renaming {
                if has_content {
                    ui.separator();
                }
                ui.label(egui::RichText::new("Renaming…").color(ui.visuals().warn_fg_color));
                has_content = true;
            }
            if let Some(retry) = state.retry {
                ui.ctx()
                    .request_repaint_after(retry.remaining().min(time::Duration::from_millis(250)));
                if has_content {
                    ui.separator();
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "Reconnecting: attempt {} in {:.0}s. Nothing you type now is queued.",
                            retry.attempt,
                            retry.remaining().as_secs_f32().ceil()
                        ))
                        .color(ui.visuals().warn_fg_color)
                        .small(),
                    )
                    .truncate(),
                );
                has_content = true;
            }
            if let Some(ref continuity) = state.continuity {
                if has_content {
                    ui.separator();
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(continuity.as_str())
                            .color(ui.visuals().warn_fg_color)
                            .small(),
                    )
                    .truncate(),
                );
                has_content = true;
            }
            if let Some(ref error) = state.error
                && self.notice.as_deref() != Some(error.as_str())
            {
                if has_content {
                    ui.separator();
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(error.as_str())
                            .color(ui.visuals().error_fg_color)
                            .small(),
                    )
                    .truncate(),
                )
                .on_hover_text(error);
            }
        });
    }

    pub fn cancel_transient(&mut self) {
        self.creating = None;
        self.sidebar_action = None;
    }

    pub fn cancel_upload(&mut self) {
        self.upload = None;
        self.upload_progress = None;
        self.drop_prompt = None;
    }

    #[cfg(test)]
    pub(crate) fn arm_dummy_upload(&mut self) -> sync::Arc<sync::atomic::AtomicBool> {
        let (tx, rx) = sync::mpsc::sync_channel(4);
        std::mem::forget(tx);
        let cancel = sync::Arc::new(sync::atomic::AtomicBool::new(false));
        self.upload = Some(Upload {
            events: rx,
            target: desktop::Target::dummy(),
            cancel: sync::Arc::clone(&cancel),
        });
        self.upload_progress = Some(("file.bin".to_owned(), 0, 1));
        cancel
    }

    #[cfg(test)]
    pub(crate) fn has_in_flight_upload(&self) -> bool {
        self.upload.is_some()
    }

    pub(crate) fn session_name(&self) -> &str {
        self.form.session.trim()
    }

    pub(crate) fn window_available(&self, state: &desktop::State) -> bool {
        let Some(view) = state.view.as_ref() else {
            return false;
        };
        match self.window {
            Some(window) => view.windows().contains_key(&window),
            None => view.window_named(self.session_name()).is_some(),
        }
    }

    pub(crate) fn current_window(&self) -> Option<tmuxctl::WindowId> {
        self.window
    }

    pub(crate) fn option_names(&self, state: &desktop::State) -> Vec<String> {
        self.window
            .and_then(|window| state.window_options.get(&window))
            .into_iter()
            .flatten()
            .map(|option| option.name.as_str().to_owned())
            .collect()
    }

    pub(crate) fn display_seq(&self, view: &snapshot::View) -> u64 {
        self.window
            .or_else(|| view.window_named(self.session_name()))
            .map_or_else(
                || view.display_seq(),
                |window| view.window_display_seq(window),
            )
    }

    /// Like [`Self::display_seq`], but moved only by pane output.
    pub(crate) fn output_seq(&self, view: &snapshot::View) -> u64 {
        self.window
            .or_else(|| view.window_named(self.session_name()))
            .map_or_else(
                || view.output_seq(),
                |window| view.window_output_seq(window),
            )
    }

    pub(crate) fn set_session_name(&mut self, name: String) {
        self.form.session = name;
    }

    pub(crate) fn arm_focus_restore(&mut self) {
        self.restore_focus = true;
    }

    /// A dialog over the workspace owns the keyboard: the terminal gives up
    /// focus, so Escape or Space meant for the dialog never reaches the
    /// remote program.
    pub(crate) fn yield_terminal_focus(&self, ctx: &egui::Context) {
        if let Some(pane) = self.focused {
            let id = terminal::focus_id(self.generation, pane);
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
    }

    pub fn refresh_profile(&mut self) {
        let destination = self.form.destination().to_owned();
        self.profile_source = destination.clone();
        self.form.unsupported.clear();
        self.form.profile_error = None;
        self.form.jumps.clear();
        if !destination.is_empty() && self.block_without_config() {
            return;
        }
        if destination.is_empty() {
            self.form.host.clear();
            self.form.identity_files.clear();
            self.form.identities_only = false;
            self.form.host_key_alias = None;
            self.form.strict_host_key_checking = ssh::StrictHostKeyChecking::Yes;
            return;
        }
        match self.config.resolve(&destination) {
            Ok(profile) => self
                .form
                .apply_profile(profile, self.config.default_identities()),
            Err(error) => {
                self.form.host = destination;
                self.form.profile_error = Some(error.to_string());
            }
        }
        self.refresh_route();
    }

    /// Refuse to resolve a destination while `~/.ssh/config` cannot be read.
    /// An empty config would connect directly, without its ProxyJump, alias,
    /// or policy, so the form stays blocked until the file loads.
    fn block_without_config(&mut self) -> bool {
        if self.config_load_error.is_none() {
            return false;
        }
        self.form.profile_error =
            Some("SSH config could not be read; Starcom will not connect without it".to_owned());
        true
    }

    fn refresh_route(&mut self) {
        self.form.jumps.clear();
        if self.form.profile_error.is_some() || !self.form.unsupported.is_empty() {
            return;
        }
        match self.config.connection(
            self.form.destination(),
            &desktop::local_user(),
            time::Duration::from_secs(30),
        ) {
            Ok(options) => self.form.jumps = options.jumps,
            Err(error) => self.form.profile_error = Some(error.to_string()),
        }
    }

    pub fn terminal_focused(&self, ctx: &egui::Context) -> bool {
        self.screen == Screen::Terminal
            && self.focused.is_some_and(|pane| {
                ctx.memory(|memory| memory.has_focus(terminal::focus_id(self.generation, pane)))
            })
    }

    /// Resolve one clipboard read into an ordered action. Returning None never
    /// means "silently dropped": every path that declines to send leaves a
    /// notice for the user.
    pub(crate) fn clipboard_paste(
        &mut self,
        state: &desktop::State,
        target: desktop::Target,
        text: &str,
    ) -> Option<terminal_input::Action> {
        if state.target(target.pane()) != Some(target) {
            self.notice = Some("Paste target changed; nothing was sent.".to_owned());
            return None;
        }
        match terminal_input::Paste::new(text) {
            Ok(paste) => Some(terminal_input::Action::Paste(paste)),
            Err(error) => {
                self.notice = Some(error.to_string());
                None
            }
        }
    }

    pub fn show(&mut self, root: &mut egui::Ui, state: &mut desktop::State) -> Action {
        self.show_with_focus_restore(root, state, true)
    }

    /// Paint normally while another workspace widget owns keyboard focus.
    /// A freshly reconstructed terminal otherwise requests focus after the tab
    /// bar has focused its inline rename editor in the same frame.
    pub(crate) fn show_without_terminal_focus(
        &mut self,
        root: &mut egui::Ui,
        state: &mut desktop::State,
    ) -> Action {
        self.show_with_focus_restore(root, state, false)
    }

    fn show_with_focus_restore(
        &mut self,
        root: &mut egui::Ui,
        state: &mut desktop::State,
        restore_terminal_focus: bool,
    ) -> Action {
        if self.profile_source != self.form.destination() {
            self.refresh_profile();
        }
        // The workspace replaces a composer form once a view exists. Registered
        // tabs are put on the terminal screen as soon as Connect is scheduled.
        if state.view.is_some()
            && self.screen == Screen::Connection
            && self.generation != state.generation
        {
            self.open_terminal();
        }
        match self.screen {
            Screen::Connection => self.show_connection(root, state),
            Screen::Terminal => self.show_terminal(root, state, restore_terminal_focus),
        }
    }

    fn show_connection(&mut self, root: &mut egui::Ui, state: &desktop::State) -> Action {
        let mut action = Action::None;
        let mut chosen = None;
        let mut cancel_listing = false;
        egui::CentralPanel::default().show_inside(root, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(20.0);
                    ui.heading("Connect");
                    ui.weak("One Starcom tab is one named window on one host.");
                });
                ui.add_space(14.0);
                ui.scope(|ui| {
                    ui.set_max_width(680.0);
                    let idle = !matches!(
                        state.phase,
                        desktop::Phase::Connecting
                            | desktop::Phase::Watching
                            | desktop::Phase::Resynchronizing
                            | desktop::Phase::Reconnecting
                    );
                    let busy = matches!(state.discovery, Some(desktop::Discovery::Running));
                    let host_ready = self.form.host_ready();
                    let listing_here = self.listed_destination == self.form.destination();
                    let busy_here = busy && listing_here;

                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Host").size(18.0).strong());
                        if ui.small_button("Reload config").clicked() {
                            action = Action::ReloadConfig;
                        }
                    });
                    ui.add_space(6.0);
                    let mut aliases: Vec<String> =
                        self.connected_servers.iter().cloned().collect();
                    aliases.extend(
                        self.config
                            .aliases()
                            .iter()
                            .filter(|alias| !self.connected_servers.contains(*alias))
                            .take(32)
                            .cloned(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(10.0, 10.0);
                        ui.spacing_mut().button_padding = egui::vec2(16.0, 10.0);
                        if aliases.is_empty() {
                            ui.weak("No literal Host entries in ~/.ssh/config.");
                        }
                        for alias in &aliases {
                            let selected = self.form.destination() == alias;
                            let mut text = egui::RichText::new(alias).size(22.0).strong();
                            if self.connected_servers.contains(alias) {
                                text = text.color(egui::Color32::from_rgb(102, 210, 132));
                            }
                            if ui
                                .add_enabled(
                                    !state.changing_sessions,
                                    egui::Button::new(text)
                                        .selected(selected)
                                        .min_size(egui::vec2(0.0, 44.0))
                                        .corner_radius(8.0)
                                        .sense(egui::Sense::CLICK),
                                )
                                .clicked()
                            {
                                let changed_host = self.form.destination() != alias;
                                if selected {
                                    self.listed_destination.clear();
                                }
                                self.form.destination = alias.clone();
                                if changed_host {
                                    self.form.session.clear();
                                    self.selected_other = None;
                                    self.create_name.clear();
                                    cancel_listing = true;
                                }
                                self.refresh_profile();
                                self.auto_list = true;
                                self.focus_new_session = true;
                            }
                        }
                        let response = ui.add_enabled(
                            !state.changing_sessions,
                            egui::TextEdit::singleline(&mut self.form.destination)
                                .id(egui::Id::new("starcom-destination"))
                                .font(egui::FontId::proportional(22.0))
                                .margin(egui::Margin::symmetric(16, 10))
                                .desired_width(240.0)
                                .min_size(egui::vec2(240.0, 44.0))
                                .hint_text("hostname, address, or alias"),
                        );
                        if response.changed() {
                            self.form.session.clear();
                            self.selected_other = None;
                            self.create_name.clear();
                            cancel_listing = true;
                            self.refresh_profile();
                            self.auto_list = false;
                        }
                        let enter = response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter));
                        if enter {
                            // Enter is an explicit refresh even when the user
                            // recommits the same destination.
                            self.listed_destination.clear();
                            self.auto_list = true;
                            self.focus_new_session = true;
                        }
                    });

                    if let Some(ref error) = self.config_load_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    if let Some(ref error) = self.form.profile_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    if !self.form.unsupported.is_empty() {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!(
                                "Unsupported SSH policy: {}. Starcom will not silently bypass it.",
                                self.form.unsupported.join(", ")
                            ),
                        );
                    }
                    if !self.form.host.is_empty() {
                        let endpoint = format!(
                            "{}@{}:{}",
                            self.form.user, self.form.host, self.form.port
                        );
                        ui.weak(match self.form.host_key_alias {
                            Some(ref alias) => format!("{endpoint} (host key {alias})"),
                            None => endpoint,
                        });
                    }

                    if !self.form.jumps.is_empty() {
                        let route = self.form.jumps.iter()
                            .map(|hop| format!("{}@{}:{}", hop.user, hop.host, hop.port))
                            .collect::<Vec<_>>().join(" → ");
                        ui.weak(format!("Via {route}"));
                    }

                    let previous_font = ui.style().override_font_id.clone();
                    ui.style_mut().override_font_id = Some(egui::FontId::proportional(18.0));
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Sessions").size(20.0).strong());
                            if ui
                                .add_enabled(
                                    host_ready && idle && !busy_here,
                                    egui::Button::new("Refresh"),
                                )
                                .on_hover_text(
                                    "List managed windows and other tmux sessions. Uses tmux -N, \
                                     so it cannot start a server.",
                                )
                                .clicked()
                            {
                                self.listed_destination.clear();
                                self.auto_list = true;
                            }
                        });
                        match state.discovery {
                            None if self.form.destination().is_empty() => {
                                ui.weak("Pick a host to see its sessions.");
                            }
                            None => {
                                ui.weak("Sessions appear after the host is contacted.");
                            }
                            Some(desktop::Discovery::Running) if listing_here => {
                                ui.weak("Asking the host…");
                            }
                            Some(desktop::Discovery::Failed(ref detail)) if listing_here => {
                                self.creating = None;
                                ui.colored_label(ui.visuals().error_fg_color, detail);
                            }
                            Some(desktop::Discovery::Created(ref name)) if listing_here => {
                                chosen = Some(name.clone());
                                if self.creating.as_deref() == Some(name.as_str()) {
                                    self.creating = None;
                                    self.create_name.clear();
                                    self.form.session.clone_from(name);
                                    match self.form.connection() {
                                        Ok(connection) => {
                                            self.notice = None;
                                            action = Action::Connect(connection);
                                        }
                                        Err(error) => self.notice = Some(error.to_string()),
                                    }
                                }
                            }
                            Some(desktop::Discovery::Sessions(ref found)) if listing_here => {
                                if self.selected_other.is_some_and(|id| {
                                    !found.other.iter().any(|source| source.id == id)
                                }) {
                                    self.selected_other = None;
                                }
                                let in_use = |summary: &crate::sessions::Summary| {
                                    self.unavailable_sessions.contains(&summary.name)
                                };
                                let pending = self.creating.as_ref().filter(|name| {
                                    !found.managed.iter().any(|summary| summary.name == **name)
                                });
                                if found.managed.is_empty() {
                                    if let Some(ref saved) = found.saved {
                                        show_saved_record(ui, saved, &mut self.restore_saved);
                                    } else if let Some(ref error) = found.saved_error {
                                        ui.colored_label(
                                            ui.visuals().warn_fg_color,
                                            format!(
                                                "The sessions recorded on this host could not be read: {error}"
                                            ),
                                        );
                                    }
                                }
                                if found.managed.is_empty()
                                    && found.other.is_empty()
                                    && pending.is_none()
                                {
                                    ui.weak("No tmux sessions exist on this host yet.");
                                } else {
                                    if self.selected_other.is_none()
                                        && !found.managed.iter().any(|summary| {
                                        summary.name == self.form.session && !in_use(summary)
                                    })
                                        && pending.is_none()
                                    {
                                        chosen = found.managed
                                            .iter()
                                            .find(|summary| !in_use(summary))
                                            .map(|summary| summary.name.clone());
                                    }
                                    if let Some(name) = pending {
                                        let selected = self.form.session == *name;
                                        ui.add(
                                            egui::Button::new(name)
                                                .selected(selected)
                                                .sense(egui::Sense::CLICK),
                                        );
                                    }
                                    for summary in &found.managed {
                                        let unavailable = in_use(summary);
                                        let selected =
                                            !unavailable && self.form.session == summary.name;
                                        let pane_label = if summary.panes == 1 {
                                            "1 pane".to_owned()
                                        } else {
                                            format!("{} panes", summary.panes)
                                        };
                                        let mut text = format!("{} · {pane_label}", summary.name);
                                        if unavailable {
                                            text.push_str(" · in use");
                                        }
                                        let text = if unavailable {
                                            egui::RichText::new(text)
                                                .color(egui::Color32::from_rgb(102, 210, 132))
                                        } else {
                                            egui::RichText::new(text)
                                        };
                                        let response = ui
                                            .add_enabled(
                                                !unavailable,
                                                egui::Button::new(text)
                                                .selected(selected)
                                                .sense(egui::Sense::CLICK),
                                            )
                                            .on_disabled_hover_text(
                                                "This logical session is already open in Starcom.",
                                            );
                                        if response.clicked() {
                                            self.selected_other = None;
                                            chosen = Some(summary.name.clone());
                                        }
                                        if response.double_clicked()
                                            && !unavailable
                                            && idle
                                            && !busy_here
                                        {
                                            chosen = Some(summary.name.clone());
                                            self.form.session = summary.name.clone();
                                            match self.form.connection() {
                                                Ok(connection) => {
                                                    self.notice = None;
                                                    action = Action::Connect(connection);
                                                }
                                                Err(error) => {
                                                    self.notice = Some(error.to_string())
                                                }
                                            }
                                        }
                                    }
                                }
                                for source in &found.other {
                                    let mut label = source.name.clone();
                                    let panes = source.describe_panes();
                                    if !panes.is_empty() {
                                        label.push_str(" · ");
                                        label.push_str(&panes);
                                    }
                                    if source.attached > 0 {
                                        label.push_str(&format!(" · {} attached", source.attached));
                                    }
                                    if source.grouped {
                                        label.push_str(" · grouped");
                                    }
                                    let selected = self.selected_other == Some(source.id);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(label)
                                                    .color(ui.visuals().warn_fg_color),
                                            )
                                                .selected(selected)
                                                .sense(egui::Sense::CLICK),
                                        )
                                        .clicked()
                                    {
                                        self.selected_other = Some(source.id);
                                        self.form.session.clear();
                                    }
                                }
                            }
                            Some(_) => {
                                ui.weak("Sessions appear after the host is contacted.");
                            }
                        }
                        if host_ready {
                            ui.horizontal(|ui| {
                                let create = ui.add(
                                    egui::TextEdit::singleline(&mut self.create_name)
                                        .id(egui::Id::new("starcom-new-session"))
                                        .hint_text("new session")
                                        .desired_width(160.0)
                                        .min_size(egui::vec2(160.0, 28.0)),
                                );
                                if self.focus_new_session {
                                    create.request_focus();
                                    self.focus_new_session = false;
                                }
                                let create_taken = create_name_taken(
                                    &self.create_name,
                                    &self.unavailable_sessions,
                                    match state.discovery {
                                        Some(desktop::Discovery::Sessions(ref found))
                                            if listing_here =>
                                        {
                                            Some(found)
                                        }
                                        _ => None,
                                    },
                                );
                                let create_enabled = idle
                                    && !busy_here
                                    && !self.create_name.trim().is_empty()
                                    && !create_taken;
                                // Single-line TextEdit surrenders focus on Enter.
                                // That press is the same action as the button.
                                let typed_enter = create.lost_focus()
                                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                                if ui
                                    .add_enabled(
                                        create_enabled,
                                        egui::Button::new("Create").sense(egui::Sense::CLICK),
                                    )
                                    .on_hover_text(
                                        "Create a named window in Starcom's managed tmux session. \
                                         This starts tmux if needed.",
                                    )
                                    .on_disabled_hover_text(if create_taken {
                                        "A logical session with this name already exists."
                                    } else {
                                        "Create a named window in Starcom's managed tmux session. \
                                         This starts tmux if needed."
                                    })
                                    .clicked()
                                    || typed_enter && create_enabled
                                {
                                    match self.form.connection_named(self.create_name.trim()) {
                                        Ok(connection) => {
                                            self.notice = None;
                                            self.start_creating(
                                                self.create_name.trim().to_owned(),
                                            );
                                            action = Action::CreateSession(connection);
                                        }
                                        Err(error) => self.notice = Some(error.to_string()),
                                    }
                                }
                            });
                        }
                    });

                    ui.add_space(12.0);
                    let selected_other = match state.discovery {
                        Some(desktop::Discovery::Sessions(ref found)) if listing_here => self
                            .selected_other
                            .and_then(|id| found.other.iter().find(|source| source.id == id))
                            .cloned(),
                        _ => None,
                    };
                    if self.connect_after_migration && idle {
                        self.connect_after_migration = false;
                        match self.form.connection() {
                            Ok(connection) => {
                                self.notice = None;
                                action = Action::Connect(connection);
                            }
                            Err(error) => self.notice = Some(error.to_string()),
                        }
                    }
                    ui.horizontal(|ui| {
                        if let Some(ref source) = selected_other {
                            let migrate = ui
                                .add_enabled(
                                    idle && !busy_here && !source.grouped,
                                    egui::Button::new("Migrate")
                                        .min_size(egui::vec2(112.0, 28.0))
                                        .sense(egui::Sense::CLICK),
                                )
                                .on_hover_text(if source.grouped {
                                    "Grouped tmux sessions are not migrated because their window links change together."
                                } else {
                                    "Move every window into Starcom's managed tmux session, then connect to the first one."
                                });
                            if migrate.clicked() {
                                match self.form.listing() {
                                    Ok(connection) => {
                                        self.notice = None;
                                        action = Action::MigrateSession(
                                            connection,
                                            source.clone(),
                                        );
                                    }
                                    Err(error) => self.notice = Some(error.to_string()),
                                }
                            }
                            if ui
                                .add_enabled(
                                    idle && !busy_here,
                                    egui::Button::new(
                                        egui::RichText::new("Terminate")
                                            .color(ui.visuals().error_fg_color),
                                    )
                                    .sense(egui::Sense::CLICK),
                                )
                                .on_hover_text(
                                    "Kill this tmux session and its unshared windows and panes.",
                                )
                                .clicked()
                            {
                                match self.form.listing() {
                                    Ok(connection) => {
                                        self.notice = None;
                                        action = Action::TerminateSession(
                                            connection,
                                            source.clone(),
                                        );
                                    }
                                    Err(error) => self.notice = Some(error.to_string()),
                                }
                            }
                            return;
                        }
                        let connecting = state.phase == desktop::Phase::Connecting;
                        let session_unavailable = self
                            .unavailable_sessions
                            .contains(self.form.session.trim())
                            || matches!(
                                state.discovery,
                                Some(desktop::Discovery::Sessions(ref found)) if listing_here
                                    && found.managed.iter().any(|summary| {
                                        summary.name == self.form.session
                                            && self.unavailable_sessions.contains(&summary.name)
                                    })
                            );
                        let can_connect = host_ready
                            && !self.form.session.trim().is_empty()
                            && !session_unavailable
                            && idle
                            && !connecting;
                        let connect_label = if connecting {
                            "   Connecting…"
                        } else {
                            "Connect"
                        };
                        if connecting {
                            ui.ctx()
                                .request_repaint_after(time::Duration::from_millis(50));
                        }
                        let connect = ui.add_enabled(
                            can_connect || connecting,
                            egui::Button::new(connect_label)
                                .selected(connecting)
                                .min_size(egui::vec2(112.0, 28.0))
                                .sense(egui::Sense::CLICK),
                        );
                        if connecting {
                            let indicator = egui::Rect::from_center_size(
                                egui::pos2(
                                    connect.rect.left() + 14.0,
                                    connect.rect.center().y,
                                ),
                                egui::vec2(14.0, 14.0),
                            );
                            paint_activity_indicator(ui, indicator, ui.ctx().time());
                        }
                        if connect.clicked() && !connecting {
                            match self.form.connection() {
                                Ok(connection) => {
                                    self.notice = None;
                                    action = Action::Connect(connection);
                                }
                                Err(error) => self.notice = Some(error.to_string()),
                            }
                        }
                        if matches!(
                            state.phase,
                            desktop::Phase::Connecting
                                | desktop::Phase::Watching
                                | desktop::Phase::Resynchronizing
                        ) && ui.button("Back to terminal").clicked()
                        {
                            self.open_terminal();
                        }
                    });
                    if let Some(ref error) = state.error {
                        ui.add_space(6.0);
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    ui.style_mut().override_font_id = previous_font;

                    ui.add_space(10.0);
                    ui.checkbox(&mut self.form.interactive, "Allow terminal input");
                    ui.checkbox(
                        &mut self.form.reconnect,
                        "Reconnect automatically after connection loss",
                    )
                    .on_hover_text(
                        "Only transport loss is retried. Authentication, host-key, \
                         missing-session and detach failures always stop and wait for you.",
                    );
                    let mut keys = Vec::new();
                    if !self.form.identity.trim().is_empty() {
                        keys.push(self.form.identity.trim().to_owned());
                    }
                    for path in &self.form.identity_files {
                        if !keys.iter().any(|shown| shown == path) {
                            keys.push(path.clone());
                        }
                    }
                    if !keys.is_empty() {
                        ui.weak(format!("Keys: {}", keys.join(", ")));
                    }
                    if self.form.identities_only {
                        ui.weak("IdentitiesOnly: the SSH agent will not be used.");
                    } else if !self.agent_probe() && self.form.identity_files.is_empty() {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "No SSH agent found and no IdentityFile. Start an agent \
                             and add a key, or add IdentityFile to ~/.ssh/config.",
                        );
                    }
                    ui.collapsing("Advanced", |ui| {
                        field(ui, "Extra identity file", &mut self.form.identity);
                        field(ui, "User", &mut self.form.user);
                        field(ui, "Host name / address", &mut self.form.host);
                        field(ui, "Known hosts", &mut self.form.known_hosts);
                        field(
                            ui,
                            "Remote tmux socket (optional)",
                            &mut self.form.socket,
                        );
                        ui.horizontal(|ui| {
                            ui.label("Port");
                            ui.add(egui::DragValue::new(&mut self.form.port).range(1..=65535));
                        });
                        ui.horizontal(|ui| {
                            ui.label("History lines");
                            ui.add(
                                egui::DragValue::new(&mut self.form.history)
                                    .range(0..=snapshot::MAX_HISTORY_LINES),
                            );
                        });
                    });
                    if let Some(ref notice) = self.notice {
                        ui.colored_label(ui.visuals().warn_fg_color, notice);
                    }
                    ui.add_space(8.0);
                    ui.weak("The remote host needs only stock SSH and tmux. Host keys are never accepted automatically.");
                });
            });
        });
        if let Some(name) = chosen {
            self.selected_other = None;
            self.form.session = name;
        }
        if matches!(action, Action::None) && self.auto_list {
            self.auto_list = false;
            let dest = self.form.destination().to_owned();
            let idle = !matches!(
                state.phase,
                desktop::Phase::Connecting
                    | desktop::Phase::Watching
                    | desktop::Phase::Resynchronizing
                    | desktop::Phase::Reconnecting
            );
            let busy = matches!(state.discovery, Some(desktop::Discovery::Running));
            let busy_here = busy && dest == self.listed_destination;
            if !dest.is_empty()
                && dest != self.listed_destination
                && self.form.host_ready()
                && idle
                && !busy_here
            {
                self.listed_destination = dest;
                match self.form.listing() {
                    Ok(connection) => {
                        self.notice = None;
                        action = Action::ListSessions(connection);
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
        }
        if cancel_listing && matches!(action, Action::None) {
            action = Action::CancelDiscovery;
        }
        action
    }

    fn rebuild_layout(&mut self, state: &desktop::State) {
        if self.generation == state.generation {
            return;
        }
        self.forget_foreign_ids(state);
        let preferred = self.focused.or(self.selected);
        self.windows.clear();
        self.zoomed_windows.clear();
        self.focused = None;
        if let Some(ref view) = state.view {
            let mut grouped = collections::BTreeMap::<_, Vec<_>>::new();
            for pane in view.panes().values() {
                grouped.entry(pane.state.window).or_default().push(pane);
            }
            // A logical Starcom session is one tmux window. Keep the saved
            // window id after it disappears. Follow a unique name on first
            // attach or Recreate.
            let creating = self.creating.is_some();
            let saved = self.window.filter(|window| grouped.contains_key(window));
            let named = view.window_named(self.session_name());
            let follow_name = saved.is_none() && (self.window.is_none() || creating);
            if follow_name && named.is_some() {
                self.creating = None;
            }
            if let (Some(previous), Some(current)) = (self.window, named)
                && saved.is_none()
                && creating
                && previous != current
            {
                self.notice = Some(format!(
                    "The '{}' logical session was replaced with a new tmux window.",
                    self.session_name()
                ));
                self.notice_until = None;
            }
            let id = saved
                .or_else(|| follow_name.then_some(named).flatten())
                .or_else(|| {
                    (state.phase == desktop::Phase::Demo || self.session_name().is_empty())
                        .then(|| grouped.keys().next().copied())
                        .flatten()
                });
            if let Some(id) = id
                && let Some(panes) = grouped.get(&id)
            {
                if let Some(node) = layout::Node::from_panes_or_zoom(panes) {
                    if layout::Node::is_zoomed(panes) {
                        self.zoomed_windows.insert(id);
                    }
                    let visible = node.pane_ids();
                    self.focused = preferred
                        .filter(|pane| visible.contains(pane))
                        .or_else(|| visible.first().copied());
                    self.selected = self.focused;
                    self.windows.insert(id, node);
                } else {
                    self.selected = None;
                    self.notice =
                        Some(format!("Cannot reconstruct the pane layout in window {id}"));
                }
                self.window = Some(id);
                self.window_instance.clone_from(&state.instance);
            } else {
                self.selected = None;
            }
        }
        self.pane_ui.retain(|id, pane_ui| {
            let Some(view) = state.view.as_ref() else {
                return false;
            };
            if !view.panes().contains_key(id) {
                return false;
            }
            pane_ui.on_layout_rebuild();
            true
        });
        self.generation = state.generation;
    }

    fn note_refresh(&mut self, state: &desktop::State, scrolled: bool) -> bool {
        let refresh = state
            .view
            .as_ref()
            .map(|view| (state.generation, self.display_seq(view)));
        if refresh != self.last_refresh || scrolled {
            let now = time::Instant::now();
            let step_ready = self.refresh_started.is_none_or(|started| {
                now.saturating_duration_since(started) >= REFRESH_STEP_INTERVAL
            });
            if step_ready {
                self.refresh_tick = self.refresh_tick.wrapping_add(1);
                self.refresh_started = Some(now);
            }
            self.last_refresh = refresh;
            true
        } else {
            false
        }
    }

    fn sync_option_rows(&mut self, state: &desktop::State) {
        let remote = self
            .window
            .and_then(|window| state.window_options.get(&window))
            .cloned()
            .unwrap_or_default();
        if self.options_window != self.window {
            self.options_window = self.window;
            self.options_open = false;
            self.replace_option_rows(&remote);
            return;
        }
        let dirty = self.option_rows.iter().any(|row| row.dirty);
        if draft_options(&self.option_rows).as_deref() == Some(remote.as_slice()) {
            // The server has acknowledged the local draft (or nothing has
            // changed). Keep row identities intact so a periodic refresh
            // cannot take keyboard focus from an editor.
            for row in &mut self.option_rows {
                row.original = if row.is_empty() {
                    None
                } else {
                    Some(
                        core::UserOptionName::new(row.name.clone())
                            .expect("matching drafts were validated"),
                    )
                };
                row.dirty = false;
            }
        } else if !dirty {
            self.replace_option_rows(&remote);
        }
    }

    fn replace_option_rows(&mut self, remote: &[core::UserOption]) {
        let empty_id = self
            .option_rows
            .iter()
            .find(|row| row.is_empty())
            .map(|row| row.id)
            .unwrap_or_else(|| fresh_option_row_id(&mut self.next_option_row_id));
        let mut existing: collections::BTreeMap<_, _> = self
            .option_rows
            .iter()
            .filter_map(|row| row.original.clone().map(|name| (name, row.id)))
            .collect();
        let mut rows = Vec::with_capacity(remote.len() + 1);
        rows.push(OptionDraft::empty(empty_id));
        for option in remote {
            let id = existing
                .remove(&option.name)
                .unwrap_or_else(|| fresh_option_row_id(&mut self.next_option_row_id));
            rows.push(OptionDraft::from_remote(option, id));
        }
        self.option_rows = rows;
    }

    fn show_option_panel(&mut self, root: &mut egui::Ui, state: &desktop::State) -> Action {
        if !self.options_open {
            self.option_panel_height = 0.0;
            return Action::None;
        }
        let count = self
            .option_rows
            .iter()
            .filter(|row| !row.name.is_empty())
            .count();
        const FRAME_MARGIN: f32 = 8.0;
        const ROW_GAP: f32 = 2.0;
        let rows = self.option_rows.len();
        let row_height = root.spacing().interact_size.y;
        let desired_height =
            FRAME_MARGIN + rows as f32 * row_height + rows.saturating_sub(1) as f32 * ROW_GAP;
        let minimum_height = FRAME_MARGIN + row_height;
        let height = desired_height.min((root.available_height() - 120.0).max(minimum_height));
        self.option_panel_height = height;
        let editable = self.form.interactive && state.input_ready() && self.window.is_some();
        let mut submit = None;
        let mut delete = None;
        egui::Panel::bottom("window-options")
            .resizable(false)
            .exact_size(height)
            .frame(
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .fill(root.visuals().panel_fill),
            )
            .show_inside(root, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = ROW_GAP;
                        for index in 0..self.option_rows.len() {
                            let row_id = self.option_rows[index].id;
                            ui.push_id(row_id, |ui| {
                                let row = &mut self.option_rows[index];
                                ui.horizontal(|ui| {
                                    let name_id = ui.id().with("name");
                                    let value_id = ui.id().with("value");
                                    // Read Enter and focus before TextEdit gets
                                    // a chance to consume/surrender either.
                                    let enter_pressed =
                                        ui.input(|input| input.key_pressed(egui::Key::Enter));
                                    let focused_before = ui.memory(|memory| {
                                        memory.has_focus(name_id) || memory.has_focus(value_id)
                                    });
                                    let row_editable = editable
                                        && (row.original.is_some()
                                            || count < core::MAX_USER_OPTIONS);
                                    ui.label("@");
                                    let name = ui.add_enabled(
                                        row_editable,
                                        egui::TextEdit::singleline(&mut row.name)
                                            .id(name_id)
                                            .desired_width(160.0)
                                            .hint_text("name"),
                                    );
                                    if name.changed() {
                                        filter_option_name(&mut row.name);
                                        row.dirty = true;
                                    }
                                    let value_width = (ui.available_width() - 34.0).max(80.0);
                                    let value = ui.add_enabled(
                                        row_editable,
                                        egui::TextEdit::singleline(&mut row.value)
                                            .id(value_id)
                                            .desired_width(value_width)
                                            .hint_text("value"),
                                    );
                                    if value.changed() {
                                        filter_option_value(&mut row.value);
                                        row.dirty = true;
                                    }
                                    if ui
                                        .add_enabled(
                                            editable && !row.is_empty(),
                                            egui::Button::new("×").sense(egui::Sense::CLICK),
                                        )
                                        .on_hover_text("Delete this note")
                                        .clicked()
                                    {
                                        delete = Some(index);
                                    }
                                    let enter = enter_pressed
                                        && (focused_before
                                            || name.has_focus()
                                            || value.has_focus()
                                            || name.lost_focus()
                                            || value.lost_focus());
                                    let row_lost_focus = (name.lost_focus() || value.lost_focus())
                                        && !name.has_focus()
                                        && !value.has_focus();
                                    if row.dirty && (enter || row_lost_focus) {
                                        submit = Some(index);
                                    }
                                });
                            });
                        }
                    });
            });

        if let Some(index) = delete {
            let removed = self.option_rows.remove(index);
            ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
            if let (Some(window), Some(name)) = (self.window, removed.original) {
                return Action::EditWindowOption {
                    edit: WindowOptionEdit::Delete { window, name },
                    steps: Vec::new(),
                };
            }
            return Action::None;
        }
        let Some(index) = submit else {
            ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
            return Action::None;
        };
        let Some(window) = self.window else {
            ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
            return Action::None;
        };
        let row = self.option_rows[index].clone();
        let Ok(name) = core::UserOptionName::new(row.name) else {
            ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
            return Action::None;
        };
        if self.option_rows.iter().enumerate().any(|(other, row)| {
            other != index
                && !row.name.is_empty()
                && core::UserOptionName::new(row.name.clone()).ok().as_ref() == Some(&name)
        }) {
            self.notice = Some(format!("Note '{}' already exists.", name.as_str()));
            ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
            return Action::None;
        }
        ensure_new_option_row(&mut self.option_rows, &mut self.next_option_row_id);
        match core::UserOption::new(name, row.value) {
            Ok(option) => Action::EditWindowOption {
                edit: WindowOptionEdit::Set {
                    window,
                    previous: row.original,
                    option,
                },
                steps: Vec::new(),
            },
            Err(error) => {
                self.notice = Some(error.to_string());
                Action::None
            }
        }
    }

    fn show_terminal(
        &mut self,
        root: &mut egui::Ui,
        state: &mut desktop::State,
        restore_terminal_focus: bool,
    ) -> Action {
        if let Some(ref mut view) = state.view {
            view.flush_expired_sync();
        }
        let scrolled = root.input(|input| input.smooth_scroll_delta != egui::Vec2::ZERO);
        if self.note_refresh(state, scrolled) {
            // The sidebar was already painted this frame. Wake it once so its
            // activity marker can enter the timed repaint loop on the next frame.
            root.ctx().request_repaint();
        }
        let generation_changed = self.generation != state.generation;
        self.rebuild_layout(state);
        // The shared control stream is interactive when any logical tab on
        // this server needs input. Preserve each tab's own read-only promise
        // at the UI boundary.
        let input_ready = self.form.interactive && state.input_ready();
        // The pane holding keyboard focus before this frame's clicks.
        let mut typing_from = None;
        if self.restore_focus && self.focused.is_none() {
            self.focused = self.selected;
        }
        if restore_terminal_focus
            && (generation_changed || self.restore_focus)
            && let Some(pane) = self.focused
        {
            root.ctx().memory_mut(|memory| {
                memory.request_focus(terminal::focus_id(self.generation, pane))
            });
        }
        if restore_terminal_focus {
            self.restore_focus = false;
        }
        if let Some(until) = self.notice_until
            && until <= time::Instant::now()
        {
            self.notice = None;
            self.notice_until = None;
        } else if let Some(until) = self.notice_until {
            root.ctx()
                .request_repaint_after(until.saturating_duration_since(time::Instant::now()));
        }
        // Navigation and terminal steps are separate results, so a button press
        // can never quietly consume the keystrokes collected in the same frame.
        if let Some(kind) = self.recover_after_reload.take() {
            match self.config_load_error {
                None => self.queue_sidebar_recover(kind),
                Some(ref error) => self.notice = Some(error.clone()),
            }
        }
        let mut action = self.sidebar_action.take().unwrap_or(Action::None);
        if self.creating.as_deref() == Some(self.session_name())
            && matches!(state.discovery, Some(desktop::Discovery::Created(ref name)) if name == self.session_name())
        {
            self.creating = None;
            match self.form.connection() {
                Ok(connection) => action = Action::Connect(connection),
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        let mut steps: Vec<Step> = Vec::new();
        let connection_epoch = state.epoch();
        if let Some((target, paths)) = self.poll_upload(root.ctx()) {
            steps.extend(self.complete_upload(state, target, paths));
        }
        self.sync_option_rows(state);

        if state.renaming {
            root.ctx()
                .request_repaint_after(time::Duration::from_millis(100));
        }
        if matches!(
            state.phase,
            desktop::Phase::Connecting
                | desktop::Phase::Reconnecting
                | desktop::Phase::Resynchronizing
        ) {
            root.ctx()
                .request_repaint_after(time::Duration::from_millis(50));
        }
        let show_status = state.renaming
            || self.upload_progress.is_some()
            || self.drop_prompt.is_some()
            || self.notice.is_some()
            || state.retry.is_some()
            || state.continuity.is_some()
            || state.error.is_some();

        // Areas are viewport-relative by default. Capture the workspace left
        // after the sidebar was allocated so transient chrome stays over the
        // terminal rather than crossing into navigation.
        let main_rect = root.available_rect_before_wrap();
        let option_action = self.show_option_panel(root, state);
        if matches!(action, Action::None) && !matches!(option_action, Action::None) {
            action = option_action;
        }

        let bottom_offset = 8.0 + self.option_panel_height;
        if show_status {
            let max_width = (main_rect.width() - 16.0).max(80.0);
            // Above the terminal, below dialogs (Foreground).
            egui::Area::new(root.id().with("status-message"))
                .order(egui::Order::Middle)
                .pivot(egui::Align2::LEFT_BOTTOM)
                .fixed_pos(egui::pos2(
                    main_rect.left() + 8.0,
                    main_rect.bottom() - bottom_offset,
                ))
                .show(root.ctx(), |ui| {
                    ui.set_max_width(max_width);
                    egui::Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(6, 5))
                        .show(ui, |ui| self.show_status_contents(ui, state));
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show_inside(root, |ui| {
                if state.view.is_none() {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(640.0);
                        ui.add_space(90.0);
                        ui.heading(state.phase.label());
                        if let Some(ref error) = state.error {
                            ui.add_space(8.0);
                            ui.colored_label(ui.visuals().error_fg_color, error);
                        }
                        if matches!(
                            state.phase,
                            desktop::Phase::Connecting | desktop::Phase::Reconnecting
                        ) {
                            ui.add_space(8.0);
                            ui.label("Waiting for the first terminal snapshot…");
                        }
                    });
                    return;
                }
                if state.phase != desktop::Phase::Demo && !self.window_available(state) {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(640.0);
                        ui.add_space(90.0);
                        ui.heading("Logical session unavailable");
                        ui.add_space(8.0);
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!(
                                "The '{}' window no longer exists in the '{}' tmux session.",
                                self.session_name(),
                                sessions::MANAGED_SESSION,
                            ),
                        );
                        ui.label("This tab remains until you choose Leave.");
                    });
                    return;
                }
                let rect = ui.available_rect_before_wrap();
                let (cell_width, row_height) = terminal::cell_metrics(ui, self.font_size);
                let controls = input_ready;
                if input_ready {
                    // The option editor is local chrome, not a request to
                    // shrink the remote tmux client and rebuild every pane.
                    if let Ok(size) =
                        terminal_client_size(rect, self.option_panel_height, cell_width, row_height)
                        && self.client_cells != Some(size)
                    {
                        let stable = match self.pending_client_cells {
                            Some((pending, at)) if pending == size => {
                                at.elapsed() >= time::Duration::from_millis(200)
                            }
                            _ => {
                                self.pending_client_cells = Some((size, time::Instant::now()));
                                false
                            }
                        };
                        if !stable {
                            ui.ctx()
                                .request_repaint_after(time::Duration::from_millis(200));
                        } else {
                            let window = self.window;
                            let pane = self.focused.or_else(|| {
                                state.view.as_ref().and_then(|view| {
                                    view.panes().values().find_map(|pane| {
                                        (Some(pane.state.window) == window)
                                            .then_some(pane.state.pane)
                                    })
                                })
                            });
                            if let Some(pane) = pane
                                && let Some(target) = state.target(pane)
                            {
                                self.client_cells = Some(size);
                                self.pending_client_cells = None;
                                steps.push(Step::Send(
                                    target,
                                    terminal_input::Action::ClientSize(size),
                                ));
                            }
                        }
                    } else {
                        self.pending_client_cells = None;
                    }
                }
                if input_ready
                    && self.terminal_focused(ui.ctx())
                    && let Some(pane_id) = self.focused
                {
                    typing_from = Some(pane_id);
                    let (events, modifiers) =
                        ui.input(|input| (input.events.clone(), input.modifiers));
                    if events
                        .iter()
                        .any(|event| input::follows_live_tip(event, modifiers))
                    {
                        self.pane_ui.entry(pane_id).or_default().follow_live_tip();
                        if let Some(pane) = state
                            .view
                            .as_mut()
                            .and_then(|view| view.panes_mut().get_mut(&pane_id))
                        {
                            pane.terminal.scroll_history(0);
                        }
                    }
                }
                if let (Some(id), Some(view)) = (self.window, state.view.as_mut())
                    && let Some(node) = self.windows.get_mut(&id)
                {
                    let generation = self.generation;
                    let font_size = self.font_size;
                    let pane_ui = &mut self.pane_ui;
                    let zoomed = self.zoomed_windows.contains(&id);
                    let focused = &mut self.focused;
                    let notice = &mut self.notice;
                    let notice_until = &mut self.notice_until;
                    let mut resizes = Vec::new();
                    let mut pane_events = Vec::new();
                    let can_kill = view
                        .panes()
                        .values()
                        .filter(|pane| pane.state.window == id)
                        .count()
                        > 1;
                    let can_move_to_session = can_kill;
                    node.draw(
                        ui,
                        rect,
                        egui::Id::new(("split", id.0, generation, connection_epoch)),
                        controls,
                        cell_width,
                        row_height,
                        &mut resizes,
                        &mut |ui, rect, pane_id| {
                            let neighbors = layout::Neighbors::of(
                                view.panes()
                                    .values()
                                    .map(|pane| layout::PaneRect::from_state(&pane.state)),
                                pane_id,
                            );
                            if let Some(pane) = view.panes_mut().get_mut(&pane_id) {
                                let events = pane_ui.entry(pane_id).or_default().show(
                                    ui,
                                    rect,
                                    pane,
                                    generation,
                                    font_size,
                                    focused,
                                    notice,
                                    notice_until,
                                    controls,
                                    can_kill,
                                    can_move_to_session,
                                    neighbors,
                                    zoomed,
                                    !matches!(
                                        state.phase,
                                        desktop::Phase::Watching | desktop::Phase::Demo
                                    ),
                                );
                                pane_events
                                    .extend(events.into_iter().map(|action| (pane_id, action)));
                            }
                        },
                    );
                    for (pane, resize) in resizes {
                        if let Some(target) = state.target(pane) {
                            steps.push(Step::Send(target, terminal_input::Action::Resize(resize)));
                        }
                    }
                    for (pane, action) in pane_events {
                        if let Some(target) = state.target(pane) {
                            steps.push(Step::Send(target, action));
                        }
                    }
                }
            });

        // PaneUi clears keyboard focus when the app or another widget takes
        // it. Keep the last positive selection separately so shutdown and tab
        // switching do not forget which pane the user chose.
        if let Some(pane) = self.focused {
            self.selected = Some(pane);
        }

        let typing_to = self
            .terminal_focused(root.ctx())
            .then_some(self.focused)
            .flatten();
        // Focus that left the terminals takes the whole frame's keys with it:
        // an egui text field reads every event of the frame it was clicked in.
        if input_ready && matches!(action, Action::None) && typing_to.is_some() {
            let (events, modifiers) = root.input(|input| (input.events.clone(), input.modifiers));
            // A click that moved focus this frame splits its events: keys
            // before the first button event were typed where focus was then
            // (perhaps nowhere), not into the pane just clicked.
            let split = if typing_from == typing_to {
                0
            } else {
                events
                    .iter()
                    .position(|event| matches!(event, egui::Event::PointerButton { .. }))
                    .unwrap_or(0)
            };
            for (index, event) in events.iter().enumerate() {
                let pane = if index < split {
                    typing_from
                } else {
                    typing_to
                };
                let Some(target) = pane.and_then(|pane| state.target(pane)) else {
                    continue;
                };
                match input::translate(event, modifiers) {
                    Ok(Some(input::Event::Input(actions))) => {
                        steps.extend(actions.into_iter().map(|action| Step::Send(target, action)));
                    }
                    Ok(Some(input::Event::Copy)) => self.copy_pane(root.ctx(), state, pane),
                    Ok(Some(input::Event::Paste(paste))) => {
                        steps.push(Step::Send(target, terminal_input::Action::Paste(paste)));
                    }
                    // Keeps its place in the frame; the clipboard read that
                    // resolves it happens outside this closure.
                    Ok(Some(input::Event::RequestPaste)) => steps.push(Step::RequestPaste(target)),
                    Ok(None) => {}
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
        }

        match action {
            Action::None if !steps.is_empty() => Action::Frame(steps),
            Action::EditWindowOption {
                edit,
                steps: mut edit_steps,
            } => {
                edit_steps.extend(steps);
                Action::EditWindowOption {
                    edit,
                    steps: edit_steps,
                }
            }
            action => {
                if !steps.is_empty() {
                    // Only reachable if a navigation button and a terminal step land
                    // in one frame. Say so rather than discarding input in silence.
                    self.notice = Some(
                    "Terminal input was not sent because this frame changed the connection instead. Nothing was retried."
                        .to_owned(),
                );
                }
                action
            }
        }
    }

    pub(crate) fn take_dropped_files(&mut self, ctx: &egui::Context, state: &desktop::State) {
        let files: Vec<path::PathBuf> = ctx.input_mut(|input| {
            std::mem::take(&mut input.raw.dropped_files)
                .into_iter()
                .filter_map(|file| file.path)
                .collect()
        });
        if files.is_empty() {
            return;
        }
        if !self.form.interactive {
            self.notice = Some("This logical session is read-only.".to_owned());
            self.notice_until = None;
            return;
        }
        if state.phase == desktop::Phase::Demo {
            self.notice = Some("The demo has no remote host to upload to.".to_owned());
            self.notice_until = None;
            return;
        }
        if !matches!(
            state.phase,
            desktop::Phase::Watching | desktop::Phase::Resynchronizing
        ) {
            self.notice = Some("Connect before dropping files.".to_owned());
            self.notice_until = None;
            return;
        }
        if self.upload.is_some() {
            self.notice = Some("Already uploading.".to_owned());
            self.notice_until = None;
            return;
        }
        let Some(target) = self.focused.and_then(|pane| state.target(pane)) else {
            self.notice = Some("Click a live pane before dropping files.".to_owned());
            self.notice_until = None;
            return;
        };
        let options = match self.form.connection() {
            Ok(connection) => connection.options,
            Err(error) => {
                self.notice = Some(error.to_string());
                self.notice_until = None;
                return;
            }
        };
        let mut sized = Vec::new();
        for file in &files {
            let meta = match fs::metadata(file) {
                Ok(meta) if meta.is_file() => meta,
                _ => {
                    self.notice = Some(format!(
                        "{} is not a regular file; drop files only",
                        file.display()
                    ));
                    self.notice_until = None;
                    return;
                }
            };
            let name =
                crate::sftp::remote_file_name(file).unwrap_or_else(|_| file.display().to_string());
            sized.push((name, meta.len()));
        }
        if let Some(label) = crate::sftp::oversize_notice(&sized) {
            self.drop_prompt = Some(PendingDrop {
                files,
                label,
                target,
                options,
                allow_oversize: true,
            });
            self.notice = None;
            self.notice_until = None;
            return;
        }
        self.start_upload(
            state,
            PendingDrop {
                files,
                label: String::new(),
                target,
                options,
                allow_oversize: false,
            },
        );
    }

    fn start_upload(&mut self, state: &desktop::State, pending: PendingDrop) {
        if state.target(pending.target.pane()) != Some(pending.target) {
            self.notice = Some("The pane changed; drop the files again.".to_owned());
            self.notice_until = None;
            return;
        }
        let PendingDrop {
            files,
            target,
            options,
            allow_oversize,
            ..
        } = pending;
        let max_bytes = if allow_oversize {
            None
        } else {
            Some(crate::sftp::MAX_FILE_BYTES)
        };
        let (tx, rx) = sync::mpsc::sync_channel(4);
        let cancel = sync::Arc::new(sync::atomic::AtomicBool::new(false));
        let worker_cancel = sync::Arc::clone(&cancel);
        let worker = thread::Builder::new()
            .name("starcom-sftp".to_owned())
            .spawn(move || {
                let progress = tx.clone();
                let result = crate::sftp::put_files_while(
                    &options,
                    &files,
                    || !worker_cancel.load(sync::atomic::Ordering::Acquire),
                    max_bytes,
                    |update| {
                        let _ = progress.try_send(UploadEvent::Progress {
                            name: update.name.to_owned(),
                            done: update.done,
                            total: update.total,
                        });
                    },
                );
                let _ = tx.send(match result {
                    Ok(paths) => UploadEvent::Done(paths),
                    Err(error) => {
                        UploadEvent::Failed(format!("{error:#}").chars().take(1024).collect())
                    }
                });
            });
        match worker {
            Ok(_) => {
                navigato_support::feature(navigato_support::Feature::Upload);
                self.upload = Some(Upload {
                    events: rx,
                    target,
                    cancel,
                });
                self.upload_progress = Some(("…".to_owned(), 0, 0));
                self.notice = None;
                self.notice_until = None;
            }
            Err(error) => {
                self.notice = Some(format!("Could not start file upload: {error}"));
                self.notice_until = None;
            }
        }
    }

    pub(crate) fn poll_upload(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<(desktop::Target, Vec<String>)> {
        let upload = self.upload.as_ref()?;
        let target = upload.target;
        let mut last_progress = None;
        loop {
            match upload.events.try_recv() {
                Ok(UploadEvent::Progress { name, done, total }) => {
                    last_progress = Some((name, done, total));
                }
                Ok(UploadEvent::Done(paths)) => {
                    self.upload = None;
                    self.upload_progress = None;
                    return Some((target, paths));
                }
                Ok(UploadEvent::Failed(error)) => {
                    self.upload = None;
                    self.upload_progress = None;
                    self.notice = Some(error);
                    self.notice_until = None;
                    return None;
                }
                Err(sync::mpsc::TryRecvError::Empty) => break,
                Err(sync::mpsc::TryRecvError::Disconnected) => {
                    self.upload = None;
                    self.upload_progress = None;
                    self.notice = Some("Upload ended without a result.".to_owned());
                    self.notice_until = None;
                    return None;
                }
            }
        }
        if let Some(progress) = last_progress {
            self.upload_progress = Some(progress);
        }
        ctx.request_repaint_after(time::Duration::from_millis(50));
        None
    }

    pub(crate) fn complete_upload(
        &mut self,
        state: &desktop::State,
        target: desktop::Target,
        paths: Vec<String>,
    ) -> Vec<Step> {
        let n = paths.len();
        let label = if n == 1 { "file" } else { "files" };
        if state.target(target.pane()) != Some(target) {
            self.notice = Some(format!(
                "Uploaded {n} {label}, but the original pane changed; paths were not pasted."
            ));
            self.notice_until = Some(time::Instant::now() + time::Duration::from_secs(5));
            return Vec::new();
        }
        self.notice = Some(format!("Uploaded {n} {label}."));
        self.notice_until = Some(time::Instant::now() + time::Duration::from_secs(3));
        match paste_remote_paths(&paths)
            .and_then(|text| terminal_input::Paste::new(&text).map_err(anyhow::Error::from))
        {
            Ok(paste) => vec![Step::Send(target, terminal_input::Action::Paste(paste))],
            Err(error) => {
                self.notice = Some(error.to_string());
                Vec::new()
            }
        }
    }

    /// Keyboard copy prefers a live selection and otherwise copies the visible
    /// pane.
    fn copy_pane(
        &mut self,
        ctx: &egui::Context,
        state: &mut desktop::State,
        pane: Option<tmuxctl::PaneId>,
    ) {
        let Some(id) = pane else {
            self.notice = Some("Click a pane first.".to_owned());
            self.notice_until = None;
            return;
        };
        let Some(pane) = state
            .view
            .as_mut()
            .and_then(|view| view.panes_mut().get_mut(&id))
        else {
            self.notice = Some("Click a pane first.".to_owned());
            self.notice_until = None;
            return;
        };
        // Without a selection, what the pane shows: scrolled-back history
        // when the user is reading it, not the live screen behind it.
        let text = pane
            .terminal
            .selected_text()
            .unwrap_or_else(|| pane.terminal.visible_lines().join("\n"));
        terminal::copy(
            ctx,
            text,
            &mut self.notice,
            &mut self.notice_until,
            "Copied!",
        );
        pane.terminal.clear_selection();
    }

    #[cfg(test)]
    pub fn smoke_selection(&self, ctx: &egui::Context) -> (egui::Pos2, egui::Pos2) {
        let rect = self
            .pane_ui
            .values()
            .next()
            .map(|pane| pane.rect)
            .unwrap_or(egui::Rect::from_min_size(
                egui::pos2(20.0, 80.0),
                egui::vec2(500.0, 400.0),
            ));
        let font = egui::FontId::monospace(self.font_size);
        let width = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        let start = rect.min + egui::vec2(8.0 + width * 0.2, 48.0);
        let end = start + egui::vec2(width * 6.8, 0.0);
        (start, end)
    }
}

fn upload_label(name: &str, done: u64, total: u64) -> String {
    // Count characters, not bytes: a local file name can be any UTF-8.
    let short = match name.char_indices().rev().nth(22) {
        Some((start, _)) if name.chars().count() > 24 => format!("…{}", &name[start..]),
        _ => name.to_owned(),
    };
    if total >= 1024 * 1024 {
        format!(
            "{short}  {:.1}/{:.1} MiB",
            done as f32 / (1024.0 * 1024.0),
            total as f32 / (1024.0 * 1024.0)
        )
    } else {
        format!(
            "{short}  {:.0}/{:.0} KiB",
            done as f32 / 1024.0,
            total as f32 / 1024.0
        )
    }
}

fn paste_remote_paths(paths: &[String]) -> anyhow::Result<String> {
    let quoted: anyhow::Result<Vec<_>> = paths
        .iter()
        .map(|path| crate::command::shell_quote(path))
        .collect();
    quoted.map(|paths| paths.join(" "))
}

/// Click-only: arrows, Tab, and Escape must stay with the focused pane.
fn click_button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Button::new(text).sense(egui::Sense::CLICK))
}

/// A fixed-size three-dot activity mark. Only opacity changes, so tab and
/// button labels never pulse in width or shape.
pub(crate) fn paint_activity_indicator(ui: &egui::Ui, rect: egui::Rect, time: f64) {
    let step = (time * 5.0).floor() as u64;
    paint_activity_dots(ui, rect, step);
}

/// A refresh mark driven by visible changes rather than a permanent timer.
/// Each burst advances one edge around a seven-point star traversal. Brightness
/// increases continuously along the retained three-edge path, so every edge
/// participates in one length-based trail rather than having one opacity.
const REFRESH_STEP_INTERVAL: time::Duration = time::Duration::from_millis(850);

fn paint_refresh_indicator(
    ui: &egui::Ui,
    rect: egui::Rect,
    tick: u64,
    color: egui::Color32,
    complete: bool,
) {
    const EDGE_SEGMENTS: usize = 8;
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.42;
    let vertices: Vec<_> = (0..7)
        .map(|index| {
            let angle = index as f32 * std::f32::consts::TAU / 7.0 - std::f32::consts::FRAC_PI_2;
            center + egui::vec2(angle.cos(), angle.sin()) * radius
        })
        .collect();
    for vertex in &vertices {
        ui.painter()
            .circle_filled(*vertex, 1.15, color.gamma_multiply(0.24));
    }
    // The {7/3} star: each point joins the one three steps around.
    // Activity shows a moving run of those edges. An enabled effect draws
    // the whole star.
    let edges: Vec<usize> = if complete {
        (0..vertices.len()).collect()
    } else {
        (0..3)
            .rev()
            .map(|history| {
                (tick.wrapping_sub(1).wrapping_sub(history as u64) % vertices.len() as u64) as usize
            })
            .collect()
    };
    for (drawn, edge) in edges.iter().copied().enumerate() {
        let start = (edge * 3) % vertices.len();
        let end = ((edge + 1) * 3) % vertices.len();
        let trail_edge = if complete { 2 } else { drawn };
        for segment in 0..EDGE_SEGMENTS {
            let edge_start = segment as f32 / EDGE_SEGMENTS as f32;
            let edge_end = (segment + 1) as f32 / EDGE_SEGMENTS as f32;
            let strength = if complete {
                1.0
            } else {
                let trail_position = (trail_edge as f32 + (edge_start + edge_end) * 0.5) / 3.0;
                egui::lerp(0.08..=1.0, trail_position.powf(1.15))
            };
            let edge_vector = vertices[end] - vertices[start];
            ui.painter().line_segment(
                [
                    vertices[start] + edge_vector * edge_start,
                    vertices[start] + edge_vector * edge_end,
                ],
                egui::Stroke::new(1.35_f32, color.gamma_multiply(strength)),
            );
        }
    }
}

/// Glyph size and footer row height. Each of the four buttons stretches
/// across an equal share of the sidebar width.
const SIDEBAR_ICON: f32 = 26.0;
const SIDEBAR_ICON_GAP: f32 = 4.0;
const NOTES_COLOR: egui::Color32 = egui::Color32::from_rgb(105, 175, 245);
const LEAVE_COLOR: egui::Color32 = egui::Color32::from_rgb(238, 105, 112);
const LIGHT_BEND_COLOR: egui::Color32 = egui::Color32::from_rgb(72, 196, 232);
const MATRIX_COLOR: egui::Color32 = egui::Color32::from_rgb(72, 210, 130);
const RETRO_COLOR: egui::Color32 = egui::Color32::from_rgb(232, 164, 74);

fn effect_color(effect: Option<store::PaintEffect>) -> Option<egui::Color32> {
    match effect {
        None => None,
        Some(store::PaintEffect::Wave) => Some(LIGHT_BEND_COLOR),
        Some(store::PaintEffect::Matrix) => Some(MATRIX_COLOR),
        Some(store::PaintEffect::Retro) => Some(RETRO_COLOR),
    }
}

fn effect_hover(effect: Option<store::PaintEffect>, running: bool) -> &'static str {
    match (effect, running) {
        (None, _) => "Terminal refresh activity.",
        (Some(store::PaintEffect::Wave), true) => "Wave at 60 Hz. Click to turn it off.",
        (Some(store::PaintEffect::Wave), false) => "Wave is off. Click to turn it on.",
        (Some(store::PaintEffect::Matrix), true) => "Matrix at 60 Hz. Click to turn it off.",
        (Some(store::PaintEffect::Matrix), false) => "Matrix is off. Click to turn it on.",
        (Some(store::PaintEffect::Retro), true) => "Retro CRT at 60 Hz. Click to turn it off.",
        (Some(store::PaintEffect::Retro), false) => "Retro CRT is off. Click to turn it on.",
    }
}

#[derive(Clone, Copy)]
enum RecoverKind {
    Recreate,
    Reconnect,
}

impl RecoverKind {
    fn label(self) -> &'static str {
        match self {
            Self::Recreate => "Recreate",
            Self::Reconnect => "Reconnect",
        }
    }

    fn hover(self) -> &'static str {
        match self {
            Self::Recreate => {
                "Create a new empty window with this session name on the same server. If the \
                 server's tmux sessions are gone (a reboot, or tmux was stopped), every session \
                 Starcom recorded there comes back too, with its panes, directories, and notes."
            }
            Self::Reconnect => "Attempt to reconnect to this server.",
        }
    }

    fn glyph(self) -> SidebarGlyph {
        match self {
            Self::Recreate => SidebarGlyph::Recreate,
            Self::Reconnect => SidebarGlyph::Reconnect,
        }
    }
}

#[derive(Clone, Copy)]
enum SidebarGlyph {
    Refresh { tick: u64, active: bool },
    Recreate,
    Reconnect,
    Settings,
    Notes { open: bool, count: usize },
    Leave,
}

#[derive(Clone, Copy)]
enum IconFill {
    Widget,
    Accent {
        color: egui::Color32,
        selected: bool,
    },
}

fn sidebar_footer_slot(ui: &mut egui::Ui, cell_w: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui(egui::vec2(cell_w, SIDEBAR_ICON), add);
}

fn settings_button(ui: &mut egui::Ui) -> egui::Response {
    sidebar_icon(
        ui,
        "sidebar-settings",
        SidebarGlyph::Settings,
        egui::Sense::click(),
        IconFill::Widget,
        "Settings",
    )
    .on_hover_text("Settings")
}

fn sidebar_icon(
    ui: &mut egui::Ui,
    id: &'static str,
    glyph: SidebarGlyph,
    sense: egui::Sense,
    fill: IconFill,
    label: &str,
) -> egui::Response {
    let width = ui.available_width().max(SIDEBAR_ICON);
    let (_, rect) = ui.allocate_space(egui::vec2(width, SIDEBAR_ICON));
    let response = ui.interact(rect, egui::Id::new(id), sense);
    if sense.senses_click() && ui.is_enabled() && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_icon_chrome(ui, rect, &response, fill);
    let color = sidebar_glyph_color(ui, fill, &response);
    let glyph_rect =
        egui::Rect::from_center_size(rect.center(), egui::vec2(SIDEBAR_ICON, SIDEBAR_ICON));
    paint_sidebar_glyph(ui, glyph_rect, glyph, color);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    response
}

fn lift_color(color: egui::Color32, by: u8) -> egui::Color32 {
    egui::Color32::from_rgb(
        color.r().saturating_add(by),
        color.g().saturating_add(by),
        color.b().saturating_add(by),
    )
}

fn paint_icon_chrome(ui: &egui::Ui, rect: egui::Rect, response: &egui::Response, fill: IconFill) {
    let enabled = ui.is_enabled();
    let pressed = enabled && response.is_pointer_button_down_on();
    let hovered = enabled && (response.hovered() || pressed);
    let (fill, stroke) = match fill {
        IconFill::Widget => {
            let widgets = &ui.visuals().widgets;
            let mut fill = widgets.inactive.bg_fill;
            let mut stroke = widgets.inactive.bg_stroke;
            if !enabled {
                fill = ui.visuals().disable(fill);
                stroke.color = ui.visuals().disable(stroke.color);
            } else if pressed {
                fill = lift_color(widgets.hovered.bg_fill, 24);
                stroke = widgets.active.bg_stroke;
            } else if hovered {
                fill = lift_color(widgets.hovered.bg_fill, 20);
                stroke = widgets.hovered.bg_stroke;
            }
            (fill, stroke)
        }
        IconFill::Accent { color, selected } => {
            let mut fill = if selected {
                if hovered {
                    lift_color(color, 28)
                } else {
                    color
                }
            } else if hovered {
                color.gamma_multiply(if pressed { 0.50 } else { 0.38 })
            } else {
                color.gamma_multiply(0.10)
            };
            let mut stroke = if selected || hovered {
                color
            } else {
                color.gamma_multiply(0.72)
            };
            if !enabled {
                fill = ui.visuals().disable(fill);
                stroke = ui.visuals().disable(stroke);
            }
            (fill, egui::Stroke::new(1.0_f32, stroke))
        }
    };
    ui.painter()
        .rect(rect, 4.0, fill, stroke, egui::StrokeKind::Inside);
}

fn sidebar_glyph_color(ui: &egui::Ui, fill: IconFill, response: &egui::Response) -> egui::Color32 {
    let enabled = ui.is_enabled();
    let hovered = enabled && (response.hovered() || response.is_pointer_button_down_on());
    let color = match fill {
        IconFill::Widget => {
            if hovered {
                egui::Color32::WHITE
            } else {
                ui.visuals().strong_text_color()
            }
        }
        IconFill::Accent { color, selected } => {
            if selected {
                color
            } else if hovered {
                lift_color(color, 24)
            } else {
                color
            }
        }
    };
    if enabled {
        color
    } else {
        ui.visuals().disable(color)
    }
}

fn paint_sidebar_glyph(ui: &egui::Ui, rect: egui::Rect, glyph: SidebarGlyph, color: egui::Color32) {
    let painter = ui.painter();
    let stroke = egui::Stroke::new(1.5_f32, color);
    match glyph {
        SidebarGlyph::Refresh { tick, active } => {
            let ink = if active {
                ui.visuals().extreme_bg_color
            } else {
                color
            };
            paint_refresh_indicator(ui, rect.shrink(4.0), tick, ink, active);
        }
        SidebarGlyph::Recreate => {
            let window = rect.shrink2(egui::vec2(5.5, 5.0));
            painter.rect_stroke(window, 1.5, stroke, egui::StrokeKind::Outside);
            let center = rect.center();
            let arm = 3.6;
            painter.line_segment(
                [
                    egui::pos2(center.x - arm, center.y),
                    egui::pos2(center.x + arm, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - arm),
                    egui::pos2(center.x, center.y + arm),
                ],
                stroke,
            );
        }
        SidebarGlyph::Reconnect => {
            let center = rect.center();
            let radius = rect.width().min(rect.height()) * 0.32;
            let start = -0.75 * std::f32::consts::PI;
            let sweep = 1.5 * std::f32::consts::PI;
            const STEPS: i32 = 14;
            let mut previous = None;
            for step in 0..=STEPS {
                let angle = start + sweep * (step as f32 / STEPS as f32);
                let point = center + egui::vec2(angle.cos(), angle.sin()) * radius;
                if let Some(previous) = previous {
                    painter.line_segment([previous, point], stroke);
                }
                previous = Some(point);
            }
            let tip_angle = start + sweep;
            let tip = center + egui::vec2(tip_angle.cos(), tip_angle.sin()) * radius;
            let tangent = egui::vec2(-tip_angle.sin(), tip_angle.cos());
            let normal = egui::vec2(tip_angle.cos(), tip_angle.sin());
            painter.line_segment([tip, tip - tangent * 4.0 + normal * 2.2], stroke);
            painter.line_segment([tip, tip - tangent * 3.2 - normal * 2.6], stroke);
        }
        SidebarGlyph::Settings => {
            let center = rect.center();
            let teeth = (0..24)
                .map(|index| {
                    let angle =
                        index as f32 * std::f32::consts::TAU / 24.0 - std::f32::consts::FRAC_PI_2;
                    let radius = if matches!(index % 4, 1 | 2) { 7.2 } else { 5.6 };
                    center + egui::vec2(angle.cos(), angle.sin()) * radius
                })
                .collect();
            painter.add(egui::Shape::closed_line(teeth, stroke));
            painter.circle_stroke(center, 2.0, stroke);
        }
        SidebarGlyph::Notes { open, count } => {
            paint_notes_glyph(ui, rect, color, open, count);
        }
        SidebarGlyph::Leave => {
            let x = rect.shrink(7.0);
            painter.line_segment([x.left_top(), x.right_bottom()], stroke);
            painter.line_segment([x.right_top(), x.left_bottom()], stroke);
        }
    }
}

fn paint_notes_glyph(
    ui: &egui::Ui,
    rect: egui::Rect,
    accent: egui::Color32,
    open: bool,
    count: usize,
) {
    let ink = if open {
        ui.visuals().extreme_bg_color
    } else {
        accent
    };
    let stroke = egui::Stroke::new(1.5_f32, ink);
    let page = egui::Rect::from_center_size(rect.center(), egui::vec2(12.0, 14.0));
    let painter = ui.painter();
    painter.rect_stroke(page, 1.5, stroke, egui::StrokeKind::Outside);
    let count_text = if open { None } else { notes_count_text(count) };
    let left = page.left() + 2.5;
    let right = page.right() - 2.5;
    for (index, fraction) in [0.30, 0.50, 0.70].into_iter().enumerate() {
        let y = page.top() + page.height() * fraction;
        let end = if index == 2 {
            left + (right - left) * 0.62
        } else {
            right
        };
        painter.line_segment([egui::pos2(left, y), egui::pos2(end, y)], stroke);
    }
    let Some(text) = count_text else {
        return;
    };
    // A solid badge on the page's corner, dark digits on the accent color,
    // ringed with the panel color so it stands apart from the outline.
    let font = egui::FontId::proportional(10.0);
    let digits = egui::Color32::from_rgb(12, 18, 28);
    let galley = painter.layout_no_wrap(text, font, digits);
    let height = 11.0_f32;
    let width = (galley.size().x + 5.0).max(height);
    // Centered on the page's corner, pulled left only as far as two digits
    // need to stay inside the button.
    let center_x = (page.right() + 0.5).min(rect.right() - 0.5 - width / 2.0);
    let badge = egui::Rect::from_center_size(
        egui::pos2(center_x, page.top() + 1.5),
        egui::vec2(width, height),
    );
    painter.rect_filled(
        badge.expand(1.5),
        height / 2.0 + 1.5,
        ui.visuals().panel_fill,
    );
    painter.rect_filled(badge, height / 2.0, ink);
    painter.galley(badge.center() - galley.size() / 2.0, galley, digits);
}

fn notes_count_text(count: usize) -> Option<String> {
    match count {
        0 => None,
        1..=99 => Some(count.to_string()),
        _ => Some("99".to_owned()),
    }
}

fn paint_activity_dots(ui: &egui::Ui, rect: egui::Rect, step: u64) {
    let center = rect.center();
    let color = ui.visuals().strong_text_color();
    let spacing = rect.width().min(rect.height()) * 0.31;
    for index in 0..3 {
        let strength = if index as u64 == step % 3 { 1.0 } else { 0.28 };
        let dot = center + egui::vec2((index as f32 - 1.0) * spacing, 0.0);
        ui.painter()
            .circle_filled(dot, 1.7, color.gamma_multiply(strength));
    }
}

/// A compact segmented queue: one vertical segment per unacknowledged action.
/// Locally queued work is dim; work already written to tmux is bright.
const INPUT_BACKLOG_STROKE: f32 = 3.0;
const INPUT_BACKLOG_GAP: f32 = 1.0;
const INPUT_BACKLOG_RESERVED: usize = 4;
const INPUT_BACKLOG_MAX_WIDTH: f32 = 40.0;

fn input_backlog_width(total: usize) -> f32 {
    let slots = total.max(INPUT_BACKLOG_RESERVED);
    (slots as f32 * INPUT_BACKLOG_STROKE + slots.saturating_sub(1) as f32 * INPUT_BACKLOG_GAP)
        .min(INPUT_BACKLOG_MAX_WIDTH)
}

fn paint_input_backlog(ui: &egui::Ui, rect: egui::Rect, backlog: desktop::InputBacklog) {
    let total = backlog.total();
    if total == 0 {
        return;
    }
    let natural =
        total as f32 * INPUT_BACKLOG_STROKE + total.saturating_sub(1) as f32 * INPUT_BACKLOG_GAP;
    let (width, gap) = if natural <= rect.width() {
        (INPUT_BACKLOG_STROKE, INPUT_BACKLOG_GAP)
    } else {
        (rect.width() / total as f32, 0.0)
    };
    let bright = ui.visuals().selection.bg_fill;
    let dim = bright.gamma_multiply(0.4);
    for index in 0..total {
        let left = rect.left() + index as f32 * (width + gap);
        let segment = egui::Rect::from_min_max(
            egui::pos2(left, rect.top()),
            egui::pos2((left + width).min(rect.right()), rect.bottom()),
        );
        let color = if index < backlog.in_flight {
            bright
        } else {
            dim
        };
        ui.painter().rect_filled(segment, 0.5, color);
    }
}

fn latency_label(rtt: time::Duration) -> String {
    match rtt.as_millis() {
        0 => "<1 ms".to_owned(),
        millis => format!("{millis} ms"),
    }
}

/// Reserve the exact rendered width of two monospace digits and right-align
/// the current latency within it. Leading whitespace in a Label is not a
/// reliable geometry reservation.
fn latency_warning_threshold(last_rtt: Option<time::Duration>) -> time::Duration {
    const FLOOR: time::Duration = time::Duration::from_millis(50);
    last_rtt
        .map(|rtt| rtt.saturating_mul(5))
        .unwrap_or(FLOOR)
        .max(FLOOR)
}

fn latency_warning(
    last_rtt: Option<time::Duration>,
    waiting: Option<time::Duration>,
) -> Option<(time::Duration, time::Duration)> {
    let threshold = latency_warning_threshold(last_rtt);
    waiting
        .filter(|waiting| *waiting >= threshold)
        .map(|waiting| (waiting, threshold))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServerIndicator {
    Ping,
    Backlog,
    Wait,
}

fn server_indicator(backlog: desktop::InputBacklog, warning: bool) -> ServerIndicator {
    if warning || backlog.full {
        ServerIndicator::Wait
    } else if backlog.total() > 0 {
        ServerIndicator::Backlog
    } else {
        ServerIndicator::Ping
    }
}

/// Paint the compact server-wide latency shown beside a sidebar server name.
pub(crate) fn paint_server_latency(ui: &mut egui::Ui, state: &desktop::State) {
    let waiting = state.input_wait();
    let warning = latency_warning(state.last_rtt, waiting);
    if let (Some(waiting), None) = (waiting, warning) {
        let threshold = latency_warning_threshold(state.last_rtt);
        ui.ctx()
            .request_repaint_after(threshold.saturating_sub(waiting));
    }
    let backlog = state.input_backlog();
    let response = match server_indicator(backlog, warning.is_some()) {
        ServerIndicator::Wait => paint_latency(ui, state.last_rtt, true),
        ServerIndicator::Backlog => paint_server_backlog(ui, backlog),
        ServerIndicator::Ping => paint_latency(ui, state.last_rtt, false),
    };
    if let Some((waiting, threshold)) = warning {
        ui.ctx()
            .request_repaint_after(time::Duration::from_millis(100));
        response.on_hover_text(format!(
            "No tmux acknowledgment for {} ms; warning threshold {} ms",
            waiting.as_millis(),
            threshold.as_millis(),
        ));
    } else if backlog.full {
        response.on_hover_text(format!(
            "Input queue is full: {} queued locally, {} dispatched to the control stream",
            backlog.queued, backlog.in_flight,
        ));
    } else if backlog.total() > 0 {
        response.on_hover_text(format!(
            "{} terminal input actions awaiting confirmation: {} queued locally, {} dispatched to the control stream",
            backlog.total(),
            backlog.queued,
            backlog.in_flight,
        ));
    } else if state.last_rtt.is_some()
        && let Some(latency) = state.input_latency
    {
        response.on_hover_text(format!(
            "Last input: {} ms queued, {} ms awaiting tmux; {} bytes in {} output events; maximum tmux output lag {} ms",
            latency.queue.as_millis(),
            latency.control.as_millis(),
            latency.output_bytes,
            latency.output_events,
            latency.max_output_lag_ms,
        ));
    }
}

/// Paint a server's queue in the same fixed slot used by ping and WAIT.
fn paint_server_backlog(ui: &mut egui::Ui, backlog: desktop::InputBacklog) -> egui::Response {
    let reserved = latency_size(ui);
    let (rect, response) = ui.allocate_exact_size(reserved, egui::Sense::hover());
    let width = input_backlog_width(backlog.total()).min(rect.width());
    let bars = egui::Rect::from_center_size(rect.center(), egui::vec2(width, rect.height()));
    paint_input_backlog(ui, bars, backlog);
    response
}

fn create_name_taken(
    name: &str,
    unavailable: &collections::BTreeSet<String>,
    listing: Option<&sessions::Listing>,
) -> bool {
    let name = name.trim();
    !name.is_empty()
        && (unavailable.contains(name)
            || listing
                .is_some_and(|found| found.managed.iter().any(|summary| summary.name == name)))
}

/// What creating the missing managed session would bring back, and the
/// choice to bring it back.
fn show_saved_record(ui: &mut egui::Ui, saved: &saved::Summary, restore: &mut bool) {
    let now = time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut names = saved.names.join(", ");
    if names.chars().count() > 160 {
        names = names.chars().take(159).chain(['…']).collect();
    }
    let count = saved.names.len();
    ui.label(format!(
        "Recorded on this host {}: {count} session{} ({} pane{}): {names}",
        describe_age(now.saturating_sub(saved.saved_at)),
        if count == 1 { "" } else { "s" },
        saved.panes,
        if saved.panes == 1 { "" } else { "s" },
    ));
    ui.checkbox(restore, "Restore them with the next new session")
        .on_hover_text(
            "Starcom's tmux session on this host is gone, as after a reboot or a stopped tmux. \
             Creating a session recreates every recorded session with its panes, working \
             directories, layout, and notes. Programs that were running are not restarted.",
        );
}

fn describe_age(seconds: u64) -> String {
    match seconds {
        0..120 => "just now".to_owned(),
        120..7200 => format!("{} minutes ago", seconds / 60),
        7200..172_800 => format!("{} hours ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

fn can_recreate_missing_session(state: &desktop::State, logical_missing: bool) -> bool {
    // A live attachment whose named window is gone is still connected: recreate
    // that window on this client.
    logical_missing
        || state.failure == Some(reconnect::Failure::ServerExit)
        || (state.failure == Some(reconnect::Failure::MissingSession)
            && !matches!(state.discovery, Some(desktop::Discovery::Failed(_))))
}

fn terminal_client_size(
    rect: egui::Rect,
    local_bottom_chrome: f32,
    cell_width: f32,
    row_height: f32,
) -> Result<core::Size, core::InvalidValue> {
    let inner = rect.shrink(4.0);
    let columns = ((inner.width() / cell_width).floor() as usize).max(1);
    let rows = (((inner.height() + local_bottom_chrome) / row_height).floor() as usize).max(1);
    core::Size::new(columns, rows)
}

fn paint_latency(ui: &mut egui::Ui, rtt: Option<time::Duration>, warning: bool) -> egui::Response {
    let mut font = egui::TextStyle::Small.resolve(ui.style());
    font.family = egui::FontFamily::Monospace;
    let color = if warning {
        ui.visuals().error_fg_color
    } else {
        ui.visuals().text_color()
    };
    let reserved = ui
        .painter()
        .layout_no_wrap("00 ms".to_owned(), font.clone(), color);
    let galley = if warning {
        Some(ui.painter().layout_no_wrap("WAIT".to_owned(), font, color))
    } else {
        rtt.map(|value| {
            ui.painter()
                .layout_no_wrap(latency_label(value), font, color)
        })
    };
    let width = galley.as_ref().map_or(reserved.size().x, |text| {
        text.size().x.max(reserved.size().x)
    });
    let height = galley.as_ref().map_or(reserved.size().y, |text| {
        text.size().y.max(reserved.size().y)
    });
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    if let Some(galley) = galley {
        ui.painter().galley(
            egui::pos2(
                rect.right() - galley.size().x,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            color,
        );
    }
    response
}

fn latency_size(ui: &egui::Ui) -> egui::Vec2 {
    let mut font = egui::TextStyle::Small.resolve(ui.style());
    font.family = egui::FontFamily::Monospace;
    ui.painter()
        .layout_no_wrap("00 ms".to_owned(), font, ui.visuals().text_color())
        .size()
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(f32::INFINITY)
            .char_limit(4096),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconnect;

    /// `~/.ssh/<file>` after `expand_path`, including Windows separators.
    fn test_config(text: &str) -> ssh_config::Config {
        ssh_config::Config::parse(text, path::Path::new("/home/test")).unwrap()
    }

    #[test]
    fn upload_label_shortens_any_utf8_name_by_characters() {
        let name = "отчёт_о_производительности_за_ноябрь.png";
        let label = upload_label(name, 0, 10);
        let short = label.split("  ").next().unwrap();
        assert!(short.starts_with('…'));
        assert_eq!(short.chars().count(), 24);
        assert!(name.ends_with(&short['…'.len_utf8()..]));
        assert!(upload_label("short.png", 0, 10).starts_with("short.png"));
    }

    #[test]
    fn notes_count_text_omits_zero_and_caps_large_counts() {
        assert_eq!(notes_count_text(0), None);
        assert_eq!(notes_count_text(1).as_deref(), Some("1"));
        assert_eq!(notes_count_text(9).as_deref(), Some("9"));
        assert_eq!(notes_count_text(10).as_deref(), Some("10"));
        assert_eq!(notes_count_text(99).as_deref(), Some("99"));
        assert_eq!(notes_count_text(100).as_deref(), Some("99"));
    }

    #[test]
    fn input_backlog_is_pipe_width_and_stays_compact() {
        assert_eq!(input_backlog_width(0), 15.0);
        assert_eq!(input_backlog_width(1), 15.0);
        assert_eq!(input_backlog_width(4), 15.0);
        assert_eq!(input_backlog_width(5), 19.0);
        assert_eq!(input_backlog_width(8), 31.0);
        assert_eq!(input_backlog_width(64), 40.0);
    }

    #[test]
    fn server_indicator_prioritizes_wait_then_any_outstanding_backlog() {
        let backlog = |queued, in_flight, full| desktop::InputBacklog {
            queued,
            in_flight,
            full,
        };
        assert_eq!(
            server_indicator(backlog(0, 0, false), false),
            ServerIndicator::Ping
        );
        assert_eq!(
            server_indicator(backlog(0, 1, false), false),
            ServerIndicator::Backlog,
            "one unacked keystroke replaces ping"
        );
        assert_eq!(
            server_indicator(backlog(1, 0, false), false),
            ServerIndicator::Backlog,
            "a coalesced local burst replaces ping"
        );
        assert_eq!(
            server_indicator(backlog(0, 2, false), false),
            ServerIndicator::Backlog
        );
        assert_eq!(
            server_indicator(backlog(1, 0, true), false),
            ServerIndicator::Wait,
            "a full local queue shows WAIT"
        );
        assert_eq!(
            server_indicator(backlog(1, 0, false), true),
            ServerIndicator::Wait
        );
    }

    #[test]
    fn latency_labels_do_not_depend_on_leading_whitespace() {
        assert_eq!(latency_label(time::Duration::ZERO), "<1 ms");
        assert_eq!(latency_label(time::Duration::from_millis(1)), "1 ms");
        assert_eq!(latency_label(time::Duration::from_millis(9)), "9 ms");
        assert_eq!(latency_label(time::Duration::from_millis(10)), "10 ms");
        assert_eq!(latency_label(time::Duration::from_millis(125)), "125 ms");
    }

    #[test]
    fn latency_warning_is_relative_with_a_fifty_millisecond_floor() {
        let ms = time::Duration::from_millis;
        assert_eq!(latency_warning_threshold(None), ms(50));
        assert_eq!(latency_warning_threshold(Some(ms(4))), ms(50));
        assert_eq!(latency_warning_threshold(Some(ms(20))), ms(100));
        assert_eq!(latency_warning(Some(ms(10)), Some(ms(49))), None);
        assert_eq!(
            latency_warning(Some(ms(10)), Some(ms(50))),
            Some((ms(50), ms(50)))
        );
        assert_eq!(latency_warning(Some(ms(20)), Some(ms(99))), None);
        assert_eq!(
            latency_warning(Some(ms(20)), Some(ms(100))),
            Some((ms(100), ms(100)))
        );
    }

    fn tilde_identity(file: &str) -> String {
        path::PathBuf::from("/home/test")
            .join(format!(".ssh/{file}"))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn a_literal_alias_populates_the_connection_form() {
        let config = sync::Arc::new(test_config(
            "Host dev\nHostName 10.0.0.2\nUser alice\nPort 2222\nIdentityFile ~/.ssh/dev",
        ));
        let mut ui = DesktopUi::with_config(config, None);
        ui.form.destination = "dev".to_owned();
        ui.refresh_profile();
        assert_eq!(ui.form.host, "10.0.0.2");
        assert_eq!(ui.form.user, "alice");
        assert_eq!(ui.form.port, 2222);
        assert_eq!(ui.form.identity_files, [tilde_identity("dev")]);
        assert!(!ui.form.identities_only);
        assert!(ui.form.host_key_alias.is_none());
    }

    #[test]
    fn hostkeyalias_is_carried_onto_the_connection() {
        let mut form = Form {
            user: "alice".into(),
            known_hosts: "/tmp/known_hosts".into(),
            ..Form::default()
        };
        form.apply_profile(
            ssh_config::Profile {
                host: "10.2.3.4".into(),
                host_key_alias: Some("trusted.example".into()),
                ..ssh_config::Profile::default()
            },
            Vec::new(),
        );
        let connection = form.connection_named("work").unwrap();
        assert_eq!(connection.options.host, "10.2.3.4");
        assert_eq!(
            connection.options.host_key_alias.as_deref(),
            Some("trusted.example")
        );
    }

    #[test]
    fn a_host_without_user_uses_the_local_account() {
        let mut form = Form {
            user: "previous".into(),
            ..Form::default()
        };
        form.apply_profile(
            ssh_config::Profile {
                host: "zork.example".into(),
                ..ssh_config::Profile::default()
            },
            Vec::new(),
        );
        assert_eq!(form.user, desktop::local_user());
    }

    #[test]
    fn a_host_without_identityfile_uses_every_default_key() {
        let mut form = Form::default();
        form.apply_profile(
            ssh_config::Profile {
                host: "zork.example".into(),
                ..ssh_config::Profile::default()
            },
            vec![
                path::PathBuf::from("/home/test/.ssh/id_ed25519"),
                path::PathBuf::from("/home/test/.ssh/id_rsa"),
            ],
        );
        assert_eq!(form.host, "zork.example");
        assert_eq!(
            form.identity_files,
            ["/home/test/.ssh/id_ed25519", "/home/test/.ssh/id_rsa"]
        );
        assert!(!form.identities_only);
    }

    #[test]
    fn identities_only_restricts_the_agent_to_configured_keys() {
        let mut form = Form::default();
        form.apply_profile(
            ssh_config::Profile {
                host: "zork.example".into(),
                identities_only: true,
                ..ssh_config::Profile::default()
            },
            vec![path::PathBuf::from("/home/test/.ssh/id_ed25519")],
        );
        assert_eq!(form.identity_files, ["/home/test/.ssh/id_ed25519"]);
        assert!(form.identities_only);
        form.user = "alice".into();
        form.known_hosts = "/tmp/known_hosts".into();
        let connection = form.connection_named("work").unwrap();
        assert!(connection.options.authentication.agent);
        assert!(connection.options.authentication.identities_only);
        assert_eq!(
            connection.options.authentication.files,
            [path::PathBuf::from("/home/test/.ssh/id_ed25519")]
        );
    }

    #[test]
    fn extra_identity_is_tried_before_config_files_then_the_agent() {
        let form = Form {
            host: "zork.example".into(),
            user: "alice".into(),
            known_hosts: "/tmp/known_hosts".into(),
            identity: "/home/alice/.ssh/extra".into(),
            identity_files: vec![
                "/home/alice/.ssh/work".into(),
                "/home/alice/.ssh/extra".into(),
            ],
            ..Form::default()
        };
        let connection = form.connection_named("work").unwrap();
        assert_eq!(
            connection.options.authentication.files,
            [
                path::PathBuf::from("/home/alice/.ssh/extra"),
                path::PathBuf::from("/home/alice/.ssh/work"),
            ]
        );
        assert!(connection.options.authentication.agent);
    }

    #[test]
    fn restored_tabs_re_read_identity_policy_from_config() {
        let config = sync::Arc::new(test_config(
            "Host zork\nHostName zork.example\nIdentityFile ~/.ssh/work\nIdentityFile ~/.ssh/id_ed25519\nIdentitiesOnly yes\nProxyCommand custom-proxy\n",
        ));
        let mut ui = DesktopUi::with_config(config, None);
        ui.restore(store::Tab {
            destination: "zork".into(),
            host: "saved.example".into(),
            user: "alice".into(),
            session: "work".into(),
            port: 22,
            identity: "/home/alice/.ssh/extra".into(),
            known_hosts: "/tmp/known_hosts".into(),
            ..store::Tab::default()
        });
        assert_eq!(ui.form.host, "saved.example");
        assert_eq!(ui.form.identity, "/home/alice/.ssh/extra");
        assert_eq!(
            ui.form.identity_files,
            [tilde_identity("work"), tilde_identity("id_ed25519")]
        );
        assert!(ui.form.identities_only);
        assert!(
            ui.form
                .unsupported
                .iter()
                .any(|item| item == "proxycommand")
        );
        assert!(ui.form.connection_named("work").is_err());
    }

    #[test]
    fn new_ui_starts_on_connection_form() {
        let ui = DesktopUi::default();
        assert_eq!(ui.screen, Screen::Connection);
    }

    #[test]
    fn refresh_marker_tracks_visible_changes_and_scrolling_not_time() {
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        assert!(ui.note_refresh(&state, false));
        let initial = ui.refresh_tick;
        let animation_started = ui.refresh_started;

        assert!(!ui.note_refresh(&state, false));
        assert_eq!(ui.refresh_tick, initial, "an idle frame is not activity");

        let pane = state
            .view
            .as_ref()
            .and_then(|view| view.panes().keys().next().copied())
            .unwrap();
        state
            .view
            .as_mut()
            .unwrap()
            .apply(tmuxctl::Notification::Output {
                pane,
                bytes: b"changed".to_vec(),
            });
        assert!(ui.note_refresh(&state, false));
        assert_eq!(
            ui.refresh_tick, initial,
            "one activity burst must not advance for every output packet"
        );
        assert_eq!(ui.refresh_started, animation_started);

        assert!(ui.note_refresh(&state, true));
        assert_eq!(ui.refresh_tick, initial);
        assert_eq!(ui.refresh_started, animation_started);

        ui.refresh_started = Some(time::Instant::now() - REFRESH_STEP_INTERVAL);
        assert!(ui.note_refresh(&state, true));
        assert_eq!(ui.refresh_tick, initial + 1);
        assert_ne!(ui.refresh_started, animation_started);
    }

    #[test]
    fn restored_pane_survives_connecting_and_is_selected_from_the_snapshot() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            window: Some(0),
            pane: Some(1),
            ..store::Tab::default()
        });
        ui.open_terminal();

        // Startup paints while SSH is still connecting. With no view to
        // validate against yet, the saved hint must not be discarded.
        ui.rebuild_layout(&desktop::State::default());
        assert_eq!(ui.saved().window, Some(0));
        assert_eq!(ui.saved().pane, Some(1));
        assert_eq!(ui.focused, None);

        let mut connected = desktop::State::interactive_demo().unwrap();
        connected.generation = 1;
        ui.rebuild_layout(&connected);
        assert_eq!(ui.window, Some(tmuxctl::WindowId(0)));
        assert_eq!(ui.selected, Some(tmuxctl::PaneId(1)));
        assert_eq!(ui.focused, Some(tmuxctl::PaneId(1)));
    }

    #[test]
    fn missing_restored_pane_falls_back_to_a_live_pane() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            window: Some(0),
            pane: Some(999),
            ..store::Tab::default()
        });
        ui.open_terminal();

        let mut connected = desktop::State::interactive_demo().unwrap();
        connected.generation = 1;
        ui.rebuild_layout(&connected);
        let selected = ui.selected.expect("a live fallback pane");
        assert!(
            connected
                .view
                .as_ref()
                .unwrap()
                .panes()
                .contains_key(&selected)
        );
        assert_eq!(ui.focused, Some(selected));
        assert_ne!(selected, tmuxctl::PaneId(999));
    }

    #[test]
    fn restored_pane_is_not_followed_into_another_logical_session() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            window: Some(0),
            pane: Some(1),
            ..store::Tab::default()
        });
        ui.open_terminal();

        let mut connected = desktop::State::interactive_demo().unwrap();
        connected.generation = 1;
        let moved = connected
            .view
            .as_mut()
            .unwrap()
            .panes_mut()
            .get_mut(&tmuxctl::PaneId(1))
            .unwrap();
        moved.state.window = tmuxctl::WindowId(7);
        moved.state.left = 0;
        ui.rebuild_layout(&connected);

        assert_eq!(ui.window, Some(tmuxctl::WindowId(0)));
        assert_eq!(ui.selected, Some(tmuxctl::PaneId(0)));
    }

    fn named_windows(windows: &[(u32, u32, &str)]) -> snapshot::View {
        let panes = windows
            .iter()
            .map(|(pane, window, _)| {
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
            })
            .collect();
        let names = windows
            .iter()
            .map(|(_, window, name)| (tmuxctl::WindowId(*window), (*name).to_owned()))
            .collect();
        snapshot::View::new_named(tmuxctl::SessionId(0), panes, names).unwrap()
    }

    #[test]
    fn a_duplicate_name_keeps_each_tab_on_its_own_window() {
        let mut first = DesktopUi::default();
        first.restore(store::Tab {
            session: "work".into(),
            window: Some(1),
            pane: Some(1),
            ..store::Tab::default()
        });
        first.open_terminal();
        let mut second = DesktopUi::default();
        second.restore(store::Tab {
            session: "work".into(),
            window: Some(2),
            pane: Some(2),
            ..store::Tab::default()
        });
        second.open_terminal();

        let mut connected = desktop::State::default();
        connected.phase = desktop::Phase::Watching;
        connected.view = Some(named_windows(&[(1, 1, "work"), (2, 2, "work")]));
        connected.generation = 1;
        first.rebuild_layout(&connected);
        second.rebuild_layout(&connected);
        assert_eq!(first.window, Some(tmuxctl::WindowId(1)));
        assert_eq!(second.window, Some(tmuxctl::WindowId(2)));
        assert!(first.window_available(&connected));
        assert!(second.window_available(&connected));

        connected.view = Some(named_windows(&[(1, 1, "work")]));
        connected.generation = 2;
        first.rebuild_layout(&connected);
        second.rebuild_layout(&connected);
        assert_eq!(first.window, Some(tmuxctl::WindowId(1)));
        assert!(first.window_available(&connected));
        assert_eq!(second.window, Some(tmuxctl::WindowId(2)));
        assert!(
            !second.window_available(&connected),
            "the remaining same-named window belongs to the other tab"
        );
    }

    #[test]
    fn reconnect_rereads_an_unreadable_ssh_config_before_connecting() {
        let mut ui = DesktopUi::with_config(
            sync::Arc::new(ssh_config::Config::default()),
            Some("Could not load SSH config: unterminated quote".into()),
        );
        ui.restore(store::Tab {
            destination: "dev".into(),
            host: "dev".into(),
            user: "alice".into(),
            session: "work".into(),
            port: 22,
            ..store::Tab::default()
        });
        assert!(ui.form.connection().is_err());
        ui.queue_sidebar_recover(RecoverKind::Reconnect);
        assert!(matches!(ui.sidebar_action, Some(Action::ReloadConfig)));
        assert!(ui.recover_after_reload.is_some());

        // The workspace reloaded a good config: the profile resolves again.
        ui.config_load_error = None;
        ui.refresh_profile();
        ui.sidebar_action = None;
        let kind = ui.recover_after_reload.take().unwrap();
        ui.queue_sidebar_recover(kind);
        assert!(matches!(ui.sidebar_action, Some(Action::Connect(_))));
    }

    #[test]
    fn window_ids_are_trusted_only_in_the_tmux_instance_that_made_them() {
        let restored = |window| {
            let mut ui = DesktopUi::default();
            ui.restore(store::Tab {
                session: "build".into(),
                window: Some(window),
                pane: Some(window),
                instance: "100-0-1".into(),
                ..store::Tab::default()
            });
            ui.open_terminal();
            ui
        };
        let attached = |instance: &str, windows: &[(u32, u32, &str)]| {
            let mut state = desktop::State::default();
            state.phase = desktop::Phase::Watching;
            state.view = Some(named_windows(windows));
            state.generation = 1;
            state.instance = Some(instance.to_owned());
            state
        };

        // The same server renamed the window while Starcom was away: the id wins.
        let mut ui = restored(1);
        ui.rebuild_layout(&attached("100-0-1", &[(1, 1, "release"), (2, 2, "build")]));
        assert_eq!(ui.window, Some(tmuxctl::WindowId(1)));
        assert_eq!(ui.saved().instance, "100-0-1");

        // A restarted server reused @1 for another window: follow the name.
        let mut ui = restored(1);
        let restarted = attached("200-0-9", &[(1, 1, "api"), (2, 2, "build")]);
        ui.rebuild_layout(&restarted);
        assert_eq!(ui.window, Some(tmuxctl::WindowId(2)));
        assert_eq!(ui.selected, Some(tmuxctl::PaneId(2)));
        assert_eq!(ui.saved().instance, "200-0-9");

        // A hidden tab is not rebuilt, but its stale id is dropped before the
        // workspace renames tabs after their windows.
        let mut hidden = restored(1);
        hidden.forget_foreign_ids(&restarted);
        assert_eq!(hidden.current_window(), None);
        assert!(hidden.window_available(&restarted), "found by name");

        // Recreate on a restarted server binds the new window by name even
        // though the old id is still remembered and no create is pending.
        let mut ui = restored(5);
        ui.rebuild_layout(&attached("300-0-2", &[(0, 0, "build")]));
        assert_eq!(ui.window, Some(tmuxctl::WindowId(0)));
        assert!(ui.window_available(&attached("300-0-2", &[(0, 0, "build")])));
    }

    #[test]
    fn recreate_binds_a_new_window_with_the_same_name() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            session: "work".into(),
            window: Some(2),
            pane: Some(2),
            ..store::Tab::default()
        });
        ui.open_terminal();

        let mut connected = desktop::State::default();
        connected.phase = desktop::Phase::Watching;
        connected.view = Some(named_windows(&[(1, 1, "build")]));
        connected.generation = 1;
        ui.rebuild_layout(&connected);
        assert_eq!(ui.window, Some(tmuxctl::WindowId(2)));
        assert!(!ui.window_available(&connected));

        ui.creating = Some("work".into());
        connected.view = Some(named_windows(&[(1, 1, "build"), (3, 3, "work")]));
        connected.generation = 2;
        ui.rebuild_layout(&connected);
        assert_eq!(ui.window, Some(tmuxctl::WindowId(3)));
        assert!(ui.window_available(&connected));
        assert!(ui.creating.is_none());
    }

    #[test]
    fn first_attach_follows_a_unique_session_name() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            session: "work".into(),
            window: None,
            ..store::Tab::default()
        });
        ui.open_terminal();

        let mut connected = desktop::State::default();
        connected.phase = desktop::Phase::Watching;
        connected.view = Some(named_windows(&[(1, 1, "build"), (3, 3, "work")]));
        connected.generation = 1;
        ui.rebuild_layout(&connected);
        assert_eq!(ui.window, Some(tmuxctl::WindowId(3)));
        assert!(ui.window_available(&connected));
    }

    #[test]
    fn an_ambiguous_name_stays_unbound_until_a_window_id_is_known() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            session: "work".into(),
            window: None,
            ..store::Tab::default()
        });
        ui.open_terminal();

        let mut connected = desktop::State::default();
        connected.phase = desktop::Phase::Watching;
        connected.view = Some(named_windows(&[(1, 1, "work"), (2, 2, "work")]));
        connected.generation = 1;
        ui.rebuild_layout(&connected);
        assert!(ui.window.is_none());
        assert!(!ui.window_available(&connected));
    }

    #[test]
    fn a_layout_rebuild_keeps_a_scrolled_history_viewport() {
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        let mut connected = desktop::State::interactive_demo().unwrap();
        connected.generation = 1;
        let pane = tmuxctl::PaneId(1);
        {
            let terminal = &mut connected
                .view
                .as_mut()
                .unwrap()
                .panes_mut()
                .get_mut(&pane)
                .unwrap()
                .terminal;
            terminal.scroll_history(10);
            assert!(terminal.history_offset() > 0);
        }
        ui.rebuild_layout(&connected);
        let offset = connected
            .view
            .as_ref()
            .unwrap()
            .panes()
            .get(&pane)
            .unwrap()
            .terminal
            .history_offset();
        ui.pane_ui
            .entry(pane)
            .or_default()
            .keep_history_viewport(offset);

        let mut next = desktop::State::interactive_demo().unwrap();
        next.generation = 2;
        next.view
            .as_mut()
            .unwrap()
            .preserve_history_offsets(connected.view.as_ref().unwrap());
        ui.rebuild_layout(&next);
        assert!(
            !ui.pane_ui.get(&pane).expect("kept pane ui").is_stuck(),
            "a scrolled pane must not snap back to the live tip after zoom"
        );
        assert_eq!(
            next.view
                .as_ref()
                .unwrap()
                .panes()
                .get(&pane)
                .unwrap()
                .terminal
                .history_offset(),
            offset
        );
    }

    #[test]
    fn a_layout_rebuild_keeps_live_tip_tracking() {
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        let mut connected = desktop::State::interactive_demo().unwrap();
        connected.generation = 1;
        let pane = tmuxctl::PaneId(1);
        ui.rebuild_layout(&connected);
        ui.pane_ui.entry(pane).or_default();
        assert!(ui.pane_ui.get(&pane).unwrap().is_stuck());

        connected
            .view
            .as_mut()
            .unwrap()
            .panes_mut()
            .get_mut(&pane)
            .unwrap()
            .terminal
            .scroll_history(10);
        let mut next = desktop::State::interactive_demo().unwrap();
        next.generation = 2;
        next.view
            .as_mut()
            .unwrap()
            .preserve_history_offsets(connected.view.as_ref().unwrap());
        ui.rebuild_layout(&next);
        assert!(
            ui.pane_ui.get(&pane).expect("kept pane ui").is_stuck(),
            "a pane following the live tip must still do so after zoom"
        );
    }

    fn paint(ui: &mut DesktopUi, state: &mut desktop::State) -> Action {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut action = Action::None;
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 720.0),
                )),
                ..Default::default()
            },
            |root| {
                action = ui.show(root, state);
            },
        );
        action
    }

    fn discovered(managed: Vec<crate::sessions::Summary>) -> desktop::Discovery {
        desktop::Discovery::Sessions(crate::sessions::Listing {
            managed,
            ..Default::default()
        })
    }

    #[test]
    fn choosing_a_host_lists_its_sessions() {
        let config = sync::Arc::new(test_config("Host zork\nHostName 10.0.0.2\nUser alice\n"));
        let mut ui = DesktopUi::with_config(config, None);
        ui.form.destination = "zork".to_owned();
        ui.refresh_profile();
        ui.auto_list = true;
        let mut state = desktop::State::default();
        assert!(matches!(
            paint(&mut ui, &mut state),
            Action::ListSessions(_)
        ));
        assert_eq!(ui.listed_destination, "zork");
    }

    #[test]
    fn server_identity_does_not_require_a_managed_session_selection() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.form.session.clear();
        assert_eq!(ui.server_connection().unwrap().options.host, "10.0.0.2");
        assert!(ui.form.connection().is_err());
    }

    #[test]
    fn choosing_a_host_focuses_the_new_session_field() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.profile_source = "zork".to_owned();
        ui.focus_new_session = true;
        let mut state = desktop::State::default();
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let _ = ctx.run_ui(screen_input(), |root| {
            ui.show(root, &mut state);
        });
        assert!(ctx.memory(|memory| { memory.has_focus(egui::Id::new("starcom-new-session")) }));
        assert!(!ui.focus_new_session);
    }

    #[test]
    fn a_session_list_selects_the_first_name() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.listed_destination = "zork".to_owned();
        let mut state = desktop::State::default();
        state.discovery = Some(discovered(vec![
            crate::sessions::Summary {
                id: tmuxctl::WindowId(0),
                name: "0".into(),
                panes: 1,
            },
            crate::sessions::Summary {
                id: tmuxctl::WindowId(1),
                name: "work".into(),
                panes: 2,
            },
        ]));
        paint(&mut ui, &mut state);
        assert_eq!(ui.form.session, "0");
    }

    #[test]
    fn a_listed_last_used_session_stays_selected() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.session = "work".to_owned();
        ui.listed_destination = "zork".to_owned();
        let mut state = desktop::State::default();
        state.discovery = Some(discovered(vec![
            crate::sessions::Summary {
                id: tmuxctl::WindowId(0),
                name: "0".into(),
                panes: 1,
            },
            crate::sessions::Summary {
                id: tmuxctl::WindowId(1),
                name: "work".into(),
                panes: 2,
            },
        ]));
        paint(&mut ui, &mut state);
        assert_eq!(ui.form.session, "work");
    }

    #[test]
    fn locally_open_sessions_are_unavailable() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.session = "attached".to_owned();
        ui.listed_destination = "zork".to_owned();
        ui.unavailable_sessions.insert("attached".to_owned());
        ui.unavailable_sessions.insert("local".to_owned());
        let mut state = desktop::State::default();
        state.discovery = Some(discovered(vec![
            crate::sessions::Summary {
                id: tmuxctl::WindowId(0),
                name: "attached".into(),
                panes: 1,
            },
            crate::sessions::Summary {
                id: tmuxctl::WindowId(1),
                name: "local".into(),
                panes: 1,
            },
            crate::sessions::Summary {
                id: tmuxctl::WindowId(2),
                name: "free".into(),
                panes: 1,
            },
        ]));
        paint(&mut ui, &mut state);
        assert_eq!(ui.form.session, "free");
    }

    #[test]
    fn creating_a_session_connects_once_the_host_confirms() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.start_creating("fresh".to_owned());
        assert_eq!(ui.listed_destination, "zork");
        let mut state = desktop::State::default();
        state.discovery = Some(desktop::Discovery::Created("fresh".into()));
        assert!(matches!(paint(&mut ui, &mut state), Action::Connect(_)));
        assert!(ui.creating.is_none());
        assert_eq!(ui.form.session, "fresh");
    }

    #[test]
    fn migration_selects_and_connects_the_first_managed_window() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.listed_destination = "zork".to_owned();
        let first = crate::sessions::Summary {
            id: tmuxctl::WindowId(7),
            name: "migrated/0".into(),
            panes: 1,
        };
        let listing = crate::sessions::Listing {
            managed: vec![first.clone()],
            ..Default::default()
        };
        ui.migration_completed(&crate::sessions::Migration {
            source: "legacy".into(),
            windows: vec![first],
            listing: listing.clone(),
        });
        let mut state = desktop::State::default();
        state.discovery = Some(desktop::Discovery::Sessions(listing));
        assert!(matches!(paint(&mut ui, &mut state), Action::Connect(_)));
        assert_eq!(ui.form.session, "migrated/0");
        assert!(!ui.connect_after_migration);
    }

    #[test]
    fn a_typed_new_session_name_is_not_replaced_by_the_listing() {
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.listed_destination = "zork".to_owned();
        ui.create_name = "fresh".to_owned();
        let mut state = desktop::State::default();
        state.discovery = Some(discovered(vec![crate::sessions::Summary {
            id: tmuxctl::WindowId(0),
            name: "0".into(),
            panes: 1,
        }]));
        paint(&mut ui, &mut state);
        assert_eq!(ui.create_name, "fresh");
        assert_eq!(ui.form.session, "0");
    }

    #[test]
    fn restored_tabs_do_not_list_on_first_paint() {
        let mut ui = DesktopUi::default();
        ui.restore(store::Tab {
            destination: "zork".into(),
            host: "zork.example".into(),
            user: "alice".into(),
            session: "work".into(),
            port: 22,
            ..store::Tab::default()
        });
        assert!(!ui.auto_list);
        assert_eq!(ui.listed_destination, "zork");
        let mut state = desktop::State::default();
        assert!(matches!(paint(&mut ui, &mut state), Action::None));
    }

    #[test]
    fn a_dropped_connection_keeps_the_last_view_on_screen() {
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        paint(&mut ui, &mut state);
        assert_eq!(ui.screen, Screen::Terminal);
        let painted: usize = ui.pane_ui.values().map(|pane| pane.painted_rows).sum();
        assert!(painted > 0, "demo panes should paint");
        state.phase = desktop::Phase::Reconnecting;
        state.error =
            Some("The connection dropped. SSH Transport: No route to host (os error 113)".into());
        if let Some(ref mut view) = state.view {
            view.disconnect();
        }
        paint(&mut ui, &mut state);
        assert_eq!(ui.screen, Screen::Terminal);
        let painted: usize = ui.pane_ui.values().map(|pane| pane.painted_rows).sum();
        assert!(
            painted > 0,
            "the last view must stay readable while reconnecting"
        );
        let text = state
            .view
            .as_ref()
            .expect("last view")
            .panes()
            .values()
            .next()
            .expect("pane")
            .terminal
            .screen_lines()
            .join("\n");
        assert!(
            text.contains("Starcom") || text.contains("demo"),
            "{text:?}"
        );
    }

    #[test]
    fn a_failed_first_attach_stays_registered_for_reconnect() {
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        let mut state = desktop::State::default();
        state.phase = desktop::Phase::Failed;
        state.error = Some(
            "Authentication failed. Starcom will not retry it. SSH Authentication: no SSH agent is available"
                .into(),
        );
        assert!(!matches!(paint(&mut ui, &mut state), Action::Disconnect));
        assert_eq!(
            ui.screen,
            Screen::Terminal,
            "a registered attachment is removed only by Leave"
        );
    }

    #[test]
    fn sidebar_lifecycle_actions_enter_the_terminal_frame() {
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        paint(&mut ui, &mut state);
        ui.sidebar_action = Some(Action::Disconnect);
        assert!(matches!(paint(&mut ui, &mut state), Action::Disconnect));
        assert!(ui.sidebar_action.is_none());
    }

    #[test]
    fn selected_pane_controls_use_compact_top_right_chrome() {
        let (ctx, ui, _state, pane, _target) = focus_demo_pane();
        let pane_rect = ui.pane_ui[&pane].rect;
        let chrome = ctx
            .memory(|memory| {
                memory.area_rect(terminal::focus_id(ui.generation, pane).with("chrome"))
            })
            .expect("selected pane paints chrome");
        assert!(
            chrome.width() < pane_rect.width(),
            "control chrome should not reserve a full-width cwd bar: {chrome:?} in {pane_rect:?}"
        );
        assert!(
            chrome.right() > pane_rect.right() - 20.0,
            "control chrome should stay at the top right: {chrome:?} in {pane_rect:?}"
        );
    }

    #[test]
    fn a_destroyed_session_keeps_the_frozen_tab() {
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        paint(&mut ui, &mut state);
        assert_eq!(ui.screen, Screen::Terminal);
        state.phase = desktop::Phase::Failed;
        state.failure = Some(reconnect::Failure::MissingSession);
        let action = paint(&mut ui, &mut state);
        assert!(
            !matches!(action, Action::Disconnect),
            "a gone session must not close or move the tab; Leave stays for the user"
        );
        assert_eq!(ui.screen, Screen::Terminal);
        let painted: usize = ui.pane_ui.values().map(|pane| pane.painted_rows).sum();
        assert!(painted > 0, "the last view stays frozen on the tab");
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        paint(&mut ui, &mut state);
        state.phase = desktop::Phase::Failed;
        state.failure = Some(reconnect::Failure::ServerExit);
        state.error = Some(reconnect::Failure::ServerExit.summary().into());
        let action = paint(&mut ui, &mut state);
        assert!(
            !matches!(action, Action::Disconnect),
            "a dead tmux server must not delete the tab; the last view stays"
        );
        assert_eq!(ui.screen, Screen::Terminal);
    }

    #[test]
    fn missing_windows_recreate_but_unreachable_servers_reconnect() {
        let mut state = desktop::State::default();
        state.failure = Some(reconnect::Failure::MissingSession);
        state.discovery = Some(desktop::Discovery::Sessions(
            crate::sessions::Listing::default(),
        ));
        assert!(can_recreate_missing_session(&state, false));

        state.discovery = Some(desktop::Discovery::Failed("unreachable".into()));
        assert!(!can_recreate_missing_session(&state, false));

        state.failure = Some(reconnect::Failure::Transport);
        state.discovery = None;
        assert!(!can_recreate_missing_session(&state, false));
        assert!(can_recreate_missing_session(&state, true));

        state.failure = Some(reconnect::Failure::ServerExit);
        state.discovery = Some(desktop::Discovery::Failed("old lookup".into()));
        assert!(
            can_recreate_missing_session(&state, false),
            "a reachable rebooted server can explicitly recreate remembered windows"
        );

        let mut watching = desktop::State::default();
        watching.phase = desktop::Phase::Watching;
        watching.discovery = Some(desktop::Discovery::Failed("stale lookup".into()));
        assert!(
            can_recreate_missing_session(&watching, true),
            "a live server with a missing window recreates that window"
        );
    }

    #[test]
    fn create_is_blocked_when_the_name_already_exists() {
        let mut unavailable = collections::BTreeSet::new();
        unavailable.insert("open".to_owned());
        let listing = sessions::Listing {
            managed: vec![sessions::Summary {
                id: tmuxctl::WindowId(1),
                name: "work".into(),
                panes: 1,
            }],
            other: Vec::new(),
            ..Default::default()
        };
        assert!(create_name_taken("work", &unavailable, Some(&listing)));
        assert!(create_name_taken("open", &unavailable, Some(&listing)));
        assert!(create_name_taken(" work ", &unavailable, Some(&listing)));
        assert!(!create_name_taken("fresh", &unavailable, Some(&listing)));
        assert!(!create_name_taken("work", &unavailable, None));
    }

    #[test]
    fn a_published_view_replaces_the_form_once() {
        let mut ui = DesktopUi::default();
        let mut state = desktop::State::interactive_demo().unwrap();
        paint(&mut ui, &mut state);
        assert_eq!(ui.screen, Screen::Terminal);
        ui.screen = Screen::Connection;
        paint(&mut ui, &mut state);
        assert_eq!(
            ui.screen,
            Screen::Connection,
            "Connection settings must not be yanked back to the workspace"
        );
    }

    #[test]
    fn enter_in_the_new_session_field_creates_it() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut ui = DesktopUi::default();
        ui.form.destination = "zork".to_owned();
        ui.form.host = "10.0.0.2".to_owned();
        ui.listed_destination = "zork".to_owned();
        ui.create_name = "fresh".to_owned();
        let mut state = desktop::State::default();
        state.discovery = Some(discovered(vec![]));
        let show = |ui: &mut DesktopUi, state: &mut desktop::State, input: egui::RawInput| {
            let mut action = Action::None;
            let _ = ctx.run_ui(input, |root| {
                action = ui.show(root, state);
            });
            action
        };
        let enter = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..screen_input()
        };
        assert!(
            !matches!(show(&mut ui, &mut state, enter()), Action::CreateSession(_)),
            "Enter outside the new-session field must not create"
        );

        let field = egui::Id::new("starcom-new-session");
        ctx.memory_mut(|memory| memory.request_focus(field));
        let _ = show(&mut ui, &mut state, screen_input());
        assert!(
            ctx.memory(|memory| memory.has_focus(field)),
            "the new-session field must hold focus"
        );
        assert!(
            matches!(
                show(&mut ui, &mut state, enter()),
                Action::CreateSession(connection) if connection.window.as_str() == "fresh"
            ),
            "Enter should create the named window"
        );

        ui.create_name.clear();
        ctx.memory_mut(|memory| memory.request_focus(field));
        let _ = show(&mut ui, &mut state, screen_input());
        assert!(
            !matches!(show(&mut ui, &mut state, enter()), Action::CreateSession(_)),
            "an empty name must not create"
        );

        ui.create_name = "work".to_owned();
        state.discovery = Some(discovered(vec![crate::sessions::Summary {
            id: tmuxctl::WindowId(1),
            name: "work".into(),
            panes: 1,
        }]));
        ctx.memory_mut(|memory| memory.request_focus(field));
        let _ = show(&mut ui, &mut state, screen_input());
        assert!(
            !matches!(show(&mut ui, &mut state, enter()), Action::CreateSession(_)),
            "a name that already exists must not create"
        );
    }

    fn screen_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 720.0),
            )),
            ..Default::default()
        }
    }

    /// Lay the demo pane out and hold keyboard focus long enough for egui's
    /// last-frame EventFilter to lock arrows/tab/escape onto it.
    fn focus_demo_pane() -> (
        egui::Context,
        DesktopUi,
        desktop::State,
        tmuxctl::PaneId,
        desktop::Target,
    ) {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut state = desktop::State::interactive_demo().unwrap();
        let pane = tmuxctl::PaneId(0);
        let target = state.target(pane).expect("interactive demo target");
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        // rebuild_layout clears the focused pane on its first pass, so ask
        // again each frame. request_focus resets the event filter, so one
        // extra paint is needed after the last request.
        for _ in 0..4 {
            let _ = ctx.run_ui(screen_input(), |root| {
                ui.show(root, &mut state);
            });
            ui.focused = Some(pane);
            ctx.memory_mut(|memory| {
                memory.request_focus(terminal::focus_id(ui.generation, pane));
            });
        }
        let _ = ctx.run_ui(screen_input(), |root| {
            ui.show(root, &mut state);
        });
        // The client-size debounce is 200ms. On a slow runner that fires on
        // the next frame and would share a Frame with ArrowUp/paste.
        if let Some((size, _)) = ui.pending_client_cells.take() {
            ui.client_cells = Some(size);
        }
        assert!(
            ui.terminal_focused(&ctx),
            "the pane must hold focus or this test proves nothing"
        );
        (ctx, ui, state, pane, target)
    }

    /// Keys typed before a click on another pane, in the frame that moves
    /// focus, belong to the pane that had focus when they were typed.
    #[test]
    fn keys_before_a_click_stay_with_the_pane_they_were_typed_into() {
        let (ctx, mut ui, mut state, _pane, target) = focus_demo_pane();
        let other = tmuxctl::PaneId(1);
        let other_target = state.target(other).expect("second demo pane");
        let center = ui.pane_ui[&other].rect.center();
        let button = |pressed| egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let frame = |events| egui::RawInput {
            events,
            ..screen_input()
        };
        let _ = ctx.run_ui(
            frame(vec![egui::Event::PointerMoved(center), button(true)]),
            |root| {
                ui.show(root, &mut state);
            },
        );
        let mut action = Action::None;
        let _ = ctx.run_ui(
            frame(vec![
                egui::Event::Text("b".into()),
                button(false),
                egui::Event::Text("c".into()),
            ]),
            |root| {
                action = ui.show(root, &mut state);
            },
        );
        assert!(ui.terminal_focused(&ctx));
        assert_eq!(ui.focused, Some(other), "the click moved focus");
        let Action::Frame(steps) = action else {
            panic!("typing produced no frame");
        };
        let typed: Vec<_> = steps
            .iter()
            .filter_map(|step| match *step {
                Step::Send(to, terminal_input::Action::Bytes(ref bytes)) => {
                    Some((to, bytes.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            typed,
            [(target, b"b".to_vec()), (other_target, b"c".to_vec())]
        );
    }

    /// A frame that produces a paste request AND keystrokes must deliver both,
    /// in order. Returning one action per frame used to discard the keystrokes.
    #[test]
    fn a_paste_request_does_not_displace_the_same_frame_keystrokes() {
        let (ctx, mut ui, mut state, _pane, target) = focus_demo_pane();
        let input = egui::RawInput {
            events: vec![
                egui::Event::Key {
                    key: egui::Key::Insert,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::SHIFT,
                },
                egui::Event::Text("ls".to_owned()),
            ],
            modifiers: egui::Modifiers::SHIFT,
            ..screen_input()
        };
        let mut action = Action::None;
        let _ = ctx.run_ui(input, |root| {
            action = ui.show(root, &mut state);
        });
        let Action::Frame(steps) = action else {
            panic!("expected an ordered terminal frame")
        };
        assert!(
            matches!(steps.as_slice(), [Step::RequestPaste(a), Step::Send(b, _)]
                if *a == target && *b == target),
            "the paste request and the keystrokes must both survive, in order"
        );
        assert!(ui.notice.is_none(), "nothing should have been dropped");
    }

    #[test]
    fn arrow_up_stays_with_the_focused_pane() {
        let (ctx, mut ui, mut state, pane, target) = focus_demo_pane();
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::ArrowUp,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..screen_input()
        };
        let mut action = Action::None;
        let _ = ctx.run_ui(input, |root| {
            action = ui.show(root, &mut state);
        });
        let Action::Frame(steps) = action else {
            panic!("expected the arrow to reach the pane");
        };
        // A slow machine can emit ClientSize on the same frame (200ms debounce).
        // That is not focus walking; the arrow still has to be in this frame.
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::Send(
                    sent,
                    terminal_input::Action::Key(terminal_input::Key::Up, modifiers)
                ) if *sent == target && !modifiers.control && !modifiers.alt && !modifiers.shift
            )),
            "ArrowUp must go to the remote application, not another widget ({} steps)",
            steps.len()
        );
        assert_eq!(ui.focused, Some(pane));
        assert!(
            ui.terminal_focused(&ctx),
            "egui must not walk focus to Paste or any other widget"
        );
    }

    #[test]
    fn a_keystroke_jumps_local_history_to_the_live_tip() {
        let (ctx, mut ui, mut state, pane, _target) = focus_demo_pane();
        ui.pane_ui
            .entry(pane)
            .or_default()
            .keep_history_viewport(10);
        assert!(!ui.pane_ui.get(&pane).unwrap().is_stuck());

        let input = egui::RawInput {
            events: vec![egui::Event::Text("x".into())],
            ..screen_input()
        };
        let _ = ctx.run_ui(input, |root| {
            ui.show(root, &mut state);
        });
        assert!(
            ui.pane_ui.get(&pane).expect("pane ui").is_stuck(),
            "typing must follow the live tip"
        );
        assert_eq!(
            state
                .view
                .as_ref()
                .unwrap()
                .panes()
                .get(&pane)
                .unwrap()
                .terminal
                .history_offset(),
            0
        );
    }

    #[test]
    fn losing_keyboard_focus_keeps_the_last_pane_for_restore() {
        let (ctx, mut ui, mut state, pane, _target) = focus_demo_pane();
        ctx.memory_mut(|memory| {
            memory.surrender_focus(terminal::focus_id(ui.generation, pane));
        });
        assert!(
            !ui.terminal_focused(&ctx),
            "surrender must drop logical focus before the next paint"
        );
        let _ = ctx.run_ui(screen_input(), |root| {
            ui.show(root, &mut state);
        });
        assert!(
            ui.focused.is_none(),
            "the white border must not outlive keyboard focus"
        );
        assert_eq!(ui.selected, Some(pane));
        assert_eq!(ui.saved().pane, Some(pane.0));
    }

    #[test]
    fn reconstructed_terminal_does_not_steal_an_inline_editors_focus() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut state = desktop::State::interactive_demo().unwrap();
        let pane = tmuxctl::PaneId(0);
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        ui.focused = Some(pane);
        ui.selected = Some(pane);
        let mut draft = "pane-1".to_owned();
        let mut editor = None;

        let _ = ctx.run_ui(screen_input(), |root| {
            let response = root.text_edit_singleline(&mut draft);
            response.request_focus();
            editor = Some(response.id);
            ui.show_without_terminal_focus(root, &mut state);
        });

        assert!(ctx.memory(|memory| memory.has_focus(editor.unwrap())));
        assert!(!ui.terminal_focused(&ctx));
    }

    #[test]
    fn jump_routes_are_shared_by_listing_connect_and_restore() {
        let config = sync::Arc::new(test_config(
            "Host target\nHostName target.example\nUser alice\nProxyJump relay\n\
             Host relay\nHostName relay.example\nUser bob\nPort 2222\nIdentityFile ~/.ssh/relay\n",
        ));
        let mut ui = DesktopUi::with_config(config, None);
        ui.form.destination = "target".into();
        ui.form.session = "work".into();
        ui.refresh_profile();
        let listed = ui.form.listing().unwrap();
        let attached = ui.form.connection().unwrap();
        assert_eq!(listed.options.jumps.len(), 1);
        assert_eq!(attached.options.jumps[0].host, "relay.example");
        assert_eq!(attached.options.jumps[0].user, "bob");
        assert_eq!(attached.options.jumps[0].port, 2222);
        assert_eq!(
            attached.options.jumps[0].authentication.files,
            [path::PathBuf::from("/home/test/.ssh/relay")]
        );
        let saved = ui.form.saved();
        ui.restore(saved);
        assert_eq!(ui.resume().unwrap().options.jumps[0].host, "relay.example");
    }

    #[test]
    fn unsupported_bastion_blocks_restored_connections() {
        let config = sync::Arc::new(test_config(
            "Host target\nProxyJump relay\nHost relay\nProxyCommand custom-proxy\n",
        ));
        let mut ui = DesktopUi::with_config(config, None);
        ui.restore(store::Tab {
            destination: "target".into(),
            host: "reachable.example".into(),
            user: "alice".into(),
            session: "work".into(),
            port: 22,
            known_hosts: "/tmp/known_hosts".into(),
            ..store::Tab::default()
        });
        assert!(
            ui.form
                .profile_error
                .as_deref()
                .unwrap()
                .contains("proxycommand")
        );
        assert!(ui.resume().is_err());
    }

    #[test]
    fn option_editor_filters_names_and_preserves_value_text() {
        let mut name = " @pro ject/[id]-☃ ".to_owned();
        filter_option_name(&mut name);
        assert_eq!(name, "projectid-");

        let mut value = "free form = $(fine)\nnext".to_owned();
        filter_option_value(&mut value);
        assert_eq!(value, "free form = $(fine)next");
    }

    #[test]
    fn option_editor_keeps_one_empty_row_out_of_remote_data() {
        let remote = core::UserOption::new(
            core::UserOptionName::new("project").unwrap(),
            "starcom".into(),
        )
        .unwrap();
        let rows = vec![OptionDraft::from_remote(&remote, 1), OptionDraft::empty(0)];
        assert_eq!(draft_options(&rows).unwrap(), [remote]);
    }

    #[test]
    fn local_bottom_chrome_does_not_change_the_reported_tmux_size() {
        let full = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let option_height = 68.0;
        let status_height = 36.0;
        let local_height = option_height + status_height;
        let reduced = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(full.width(), full.height() - local_height),
        );
        assert_eq!(
            terminal_client_size(full, 0.0, 8.0, 16.0).unwrap(),
            terminal_client_size(reduced, local_height, 8.0, 16.0).unwrap(),
        );
    }

    #[test]
    fn status_overlay_exists_only_while_there_is_a_message() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut state = desktop::State::interactive_demo().unwrap();
        let mut ui = DesktopUi::default();
        ui.open_terminal();
        let mut root_id = None;
        let mut main_left = 0.0;
        let _ = ctx.run_ui(screen_input(), |root| {
            root_id = Some(root.id());
            egui::Panel::left("test-sidebar")
                .exact_size(180.0)
                .show_inside(root, |_| {});
            main_left = root.available_rect_before_wrap().left();
            ui.show(root, &mut state);
        });
        let status_id = root_id.unwrap().with("status-message");
        assert!(
            egui::containers::AreaState::load(&ctx, status_id).is_none(),
            "an idle terminal must not have a status overlay"
        );

        ui.notice = Some("Something happened".to_owned());
        let _ = ctx.run_ui(screen_input(), |root| {
            egui::Panel::left("test-sidebar")
                .exact_size(180.0)
                .show_inside(root, |_| {});
            main_left = root.available_rect_before_wrap().left();
            ui.show(root, &mut state);
        });
        assert!(
            egui::containers::panel::PanelState::load(&ctx, status_id).is_none(),
            "status must not reserve a bottom panel"
        );
        let overlay = egui::containers::AreaState::load(&ctx, status_id)
            .expect("a notice should create the status overlay");
        assert!((20.0..42.0).contains(&overlay.rect().height()));
        assert!(
            overlay.rect().left() >= main_left,
            "status must stay inside the terminal area"
        );
    }

    #[test]
    fn the_new_option_row_stays_at_the_top() {
        let option = core::UserOption::new(
            core::UserOptionName::new("existing").unwrap(),
            "value".into(),
        )
        .unwrap();
        let mut rows = vec![OptionDraft::from_remote(&option, 7)];
        let mut next = 8;
        ensure_new_option_row(&mut rows, &mut next);
        assert!(rows[0].is_empty());
        assert_eq!(rows[1].name, "existing");
        ensure_new_option_row(&mut rows, &mut next);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn inserting_the_new_option_row_keeps_the_edited_rows_identity() {
        let mut rows = vec![OptionDraft::empty(4)];
        rows[0].name = "project".into();
        rows[0].dirty = true;
        let edited = rows[0].id;
        let mut next = 5;

        ensure_new_option_row(&mut rows, &mut next);

        assert!(rows[0].is_empty());
        assert_eq!(rows[1].id, edited);
        assert_eq!(rows[1].name, "project");
    }
}
