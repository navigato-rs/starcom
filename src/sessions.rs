//! Managed-window discovery, explicit migration, and first-workspace creation.
//!
//! Discovery runs `tmux -N`, so asking what exists can never bring a server
//! into existence. Migration is the only compatibility path: it moves windows
//! from a user-selected non-managed session into Starcom's managed session.

use std::{collections, io, thread, time};

use anyhow::Context;

use crate::{command, core, inspect, saved, ssh};

const MAX_OUTPUT: usize = 64 * 1024;
/// A restore is one remote command line.
const MAX_RESTORE_WIRE: usize = 256 * 1024;
/// How long to wait after EOF for the remote exit status. OpenSSH sends it
/// right after EOF; a server that never sends one falls back to stderr.
const EXIT_GRACE: time::Duration = time::Duration::from_millis(500);
const EXIT_POLL: time::Duration = time::Duration::from_millis(5);
const MAX_WINDOWS: usize = 256;
const MAX_SESSIONS: usize = 256;
pub const MANAGED_SESSION: &str = "starcom";

/// One logical Starcom session: a named window in the managed tmux session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Summary {
    pub id: tmuxctl::WindowId,
    pub name: String,
    pub panes: usize,
}

impl Summary {
    pub fn describe(&self) -> String {
        let panes = if self.panes == 1 { "pane" } else { "panes" };
        format!("{} {panes}", self.panes)
    }
}

/// One window in a non-managed tmux session. Its index is retained so a
/// partially completed migration derives the same destination name on retry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OtherWindow {
    pub id: tmuxctl::WindowId,
    pub index: u32,
    pub name: String,
    pub panes: usize,
}

/// A tmux session Starcom does not own. It is shown as an explicit migration
/// source; discovery alone never changes or attaches to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OtherSession {
    pub id: tmuxctl::SessionId,
    pub name: String,
    pub windows: Vec<OtherWindow>,
    pub attached: usize,
    pub grouped: bool,
}

impl OtherSession {
    pub(crate) fn describe_panes(&self) -> String {
        self.windows
            .iter()
            .map(|window| {
                let noun = if window.panes == 1 { "pane" } else { "panes" };
                format!("{} {noun}", window.panes)
            })
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Listing {
    pub managed: Vec<Summary>,
    pub other: Vec<OtherSession>,
    /// Read only while the managed session is missing: what creating it
    /// would restore.
    pub saved: Option<saved::Summary>,
    pub saved_error: Option<String>,
}

/// Whether creating a missing managed session first recreates the windows
/// recorded on the server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Restore {
    Saved,
    Fresh,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Migration {
    pub source: String,
    pub windows: Vec<Summary>,
    pub listing: Listing,
}

/// List every session/window on the selected tmux server. `-N` forbids
/// starting a server, so a host with no tmux reports an empty listing.
pub fn discover(options: &ssh::Options, socket: Option<&str>) -> anyhow::Result<Listing> {
    discover_while(options, socket, &|| true)
}

fn discover_while(
    options: &ssh::Options,
    socket: Option<&str>,
    keep_going: &dyn Fn() -> bool,
) -> anyhow::Result<Listing> {
    let mut wire = tmux(socket, true)?;
    wire.push_str(
        " list-windows -a -F '#{session_id}|#{q:session_name}|#{q:session_group}|\
         #{session_attached}|#{window_index}|#{window_id}|#{q:window_name}|#{window_panes}'",
    );
    let output = match run_limited(options, &wire, MAX_OUTPUT, keep_going) {
        Ok(output) => output,
        Err(error) => {
            let detail = format!("{error:#}").to_ascii_lowercase();
            if detail.contains("no server running") || detail.contains("error connecting to") {
                return Ok(Listing::default());
            }
            return Err(error);
        }
    };
    parse(&output)
}

/// Create a named window, creating the managed session when it does not exist.
/// This may start a tmux server, which is why it exists only behind an explicit
/// action and never runs itself.
/// The host listing for the + screen. When the managed session is missing,
/// the record kept on the server is read too (a second short connection, only
/// in that case), so the screen can say what Create would restore.
///
/// `keep_going` turns false once the user picked another host. A connection
/// cannot be interrupted while it authenticates, but nothing runs on, or
/// connects again to, a host nobody is waiting for.
pub fn list(
    options: &ssh::Options,
    socket: Option<&str>,
    keep_going: &dyn Fn() -> bool,
) -> anyhow::Result<Listing> {
    let mut listing = discover_while(options, socket, keep_going)?;
    if listing.managed.is_empty() {
        match read_saved(options, socket, keep_going) {
            Ok(saved) => listing.saved = saved.map(|saved| saved.summary()),
            Err(error) => listing.saved_error = Some(format!("{error:#}")),
        }
    }
    Ok(listing)
}

pub fn create(
    options: &ssh::Options,
    socket: Option<&str>,
    window: &core::SessionName,
    size: core::Size,
    restore: Restore,
) -> anyhow::Result<()> {
    let existing = discover(options, socket)?.managed;
    anyhow::ensure!(
        !existing
            .iter()
            .any(|summary| summary.name == window.as_str()),
        "a logical session named '{}' already exists",
        window.as_str()
    );
    if existing.is_empty() && restore == Restore::Saved {
        // An unreadable record does not block an explicit create: the user
        // asked for this session, and the + screen already showed the error.
        if let Ok(Some(saved)) = read_saved(options, socket, &|| true) {
            let mut wire = tmux(socket, false)?;
            wire.push(' ');
            wire.push_str(&restore_commands(&saved, window, size)?.join(" \\; "));
            anyhow::ensure!(
                wire.len() <= MAX_RESTORE_WIRE,
                "the saved sessions are too large"
            );
            return run(options, &wire).map(|_| ());
        }
    }
    let mut wire = tmux(socket, false)?;
    if existing.is_empty() {
        wire.push_str(&format!(
            " new-session -d -s {} -n {} -x {} -y {}",
            command::name_quote(MANAGED_SESSION)?,
            command::name_quote(window.as_str())?,
            size.columns(),
            size.rows()
        ));
    } else {
        wire.push_str(&format!(
            " new-window -d -t {} -n {}",
            command::shell_quote(&format!("={MANAGED_SESSION}"))?,
            command::name_quote(window.as_str())?,
        ));
    }
    run(options, &wire).map(|_| ())
}

/// Move every window from a deliberately selected session into the managed
/// session. Linking and verification happen before the source links are
/// removed, so an interrupted first stage leaves the original session usable.
pub fn migrate(
    options: &ssh::Options,
    socket: Option<&str>,
    selected: &OtherSession,
) -> anyhow::Result<Migration> {
    let before = discover(options, socket)?;
    let source = before
        .other
        .iter()
        .find(|session| session.id == selected.id && session.name == selected.name)
        .context("the selected tmux session changed; refresh and try again")?;
    anyhow::ensure!(
        !source.grouped,
        "grouped tmux sessions cannot be migrated safely"
    );
    anyhow::ensure!(
        !source.windows.is_empty(),
        "the selected session has no windows"
    );

    let targets = migration_names(source, &before.managed)?;
    if before.managed.is_empty() {
        // Rename windows first and the session last. If an earlier command
        // fails, the source remains discoverable and the operation is safe to
        // retry; the names are derived from stable source indexes.
        let mut commands = targets
            .iter()
            .map(|(window, name)| rename_window(*window, name))
            .collect::<anyhow::Result<Vec<_>>>()?;
        commands.push(format!(
            "rename-session -t {} {}",
            command::shell_quote(&source.id.to_string())?,
            command::name_quote(MANAGED_SESSION)?
        ));
        run(options, &command_list(socket, &commands)?)?;
    } else {
        let managed_ids: collections::BTreeSet<_> =
            before.managed.iter().map(|window| window.id).collect();
        // Tmux permits duplicate window names, while the managed session does
        // not. Assign the already validated destination names before linking
        // so the temporary shared-link state also satisfies that invariant.
        // This is retryable because names depend on stable source indexes.
        let renames = targets
            .iter()
            .filter(|(id, name)| {
                source
                    .windows
                    .iter()
                    .find(|window| window.id == *id)
                    .is_some_and(|window| window.name != name.as_str())
            })
            .map(|(window, name)| rename_window(*window, name))
            .collect::<anyhow::Result<Vec<_>>>()?;
        if !renames.is_empty() {
            run(options, &command_list(socket, &renames)?)?;
        }
        let links = source
            .windows
            .iter()
            .filter(|window| !managed_ids.contains(&window.id))
            .map(|window| {
                Ok(format!(
                    "link-window -d -s {} -t {}",
                    command::shell_quote(&window.id.to_string())?,
                    command::shell_quote(&format!("={MANAGED_SESSION}:"))?
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        if !links.is_empty() {
            run(options, &command_list(socket, &links)?)?;
        }

        let linked = discover(options, socket)?;
        let linked_ids: collections::BTreeSet<_> =
            linked.managed.iter().map(|window| window.id).collect();
        anyhow::ensure!(
            source
                .windows
                .iter()
                .all(|window| linked_ids.contains(&window.id)),
            "tmux did not link every source window; the original session was left intact"
        );

        let finish = source
            .windows
            .iter()
            .map(|window| {
                let target = format!("{}:{}", source.id, window.id);
                Ok(format!(
                    "unlink-window -t {}",
                    command::shell_quote(&target)?
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        run(options, &command_list(socket, &finish)?)?;
    }

    let listing = discover(options, socket)?;
    let migrated_ids: collections::BTreeSet<_> =
        source.windows.iter().map(|window| window.id).collect();
    anyhow::ensure!(
        !listing.other.iter().any(|session| session.id == source.id),
        "the source session still has windows; refresh and migrate it again"
    );
    let windows: Vec<_> = listing
        .managed
        .iter()
        .filter(|window| migrated_ids.contains(&window.id))
        .cloned()
        .collect();
    anyhow::ensure!(
        windows.len() == migrated_ids.len(),
        "a migrated window is missing from the managed session"
    );
    Ok(Migration {
        source: source.name.clone(),
        windows,
        listing,
    })
}

/// Terminate one deliberately selected non-managed session. Re-discover the
/// source immediately before killing it so a recycled tmux ID or renamed
/// session cannot turn a stale UI click into a different destructive action.
pub fn terminate(
    options: &ssh::Options,
    socket: Option<&str>,
    selected: &OtherSession,
) -> anyhow::Result<Listing> {
    let before = discover(options, socket)?;
    let source = before
        .other
        .iter()
        .find(|session| session.id == selected.id && session.name == selected.name)
        .context("the selected tmux session changed; refresh and try again")?;
    let command = format!(
        "kill-session -t {}",
        command::shell_quote(&source.id.to_string())?
    );
    run(options, &command_list(socket, &[command])?)?;
    let after = discover(options, socket)?;
    anyhow::ensure!(
        !after.other.iter().any(|session| session.id == source.id),
        "the selected tmux session still exists"
    );
    Ok(after)
}

fn migration_names(
    source: &OtherSession,
    managed: &[Summary],
) -> anyhow::Result<Vec<(tmuxctl::WindowId, core::SessionName)>> {
    let managed_by_id: collections::BTreeMap<_, _> = managed
        .iter()
        .map(|window| (window.id, window.name.as_str()))
        .collect();
    let mut used: collections::BTreeSet<String> =
        managed.iter().map(|window| window.name.clone()).collect();
    let many = source.windows.len() > 1;
    let mut targets = Vec::with_capacity(source.windows.len());
    for window in &source.windows {
        if let Some(name) = managed_by_id.get(&window.id) {
            targets.push((window.id, core::SessionName::new((*name).to_owned())?));
            continue;
        }
        let base = if many {
            format!("{}/{}", source.name, window.index)
        } else {
            source.name.clone()
        };
        let mut name = base.clone();
        let mut suffix = 2_u32;
        while used.contains(&name) {
            name = format!("{base} ({suffix})");
            suffix = suffix
                .checked_add(1)
                .context("session-name suffix exhausted")?;
        }
        let name = core::SessionName::new(name)?;
        used.insert(name.as_str().to_owned());
        targets.push((window.id, name));
    }
    Ok(targets)
}

fn rename_window(window: tmuxctl::WindowId, name: &core::SessionName) -> anyhow::Result<String> {
    Ok(format!(
        "rename-window -t {} {}",
        command::shell_quote(&window.to_string())?,
        command::name_quote(name.as_str())?
    ))
}

/// Read `~/.local/state/starcom/<file>` through the user's shell. `sh -c`
/// keeps the expansion POSIX whatever the login shell is; a missing file is
/// simply no record.
fn read_saved(
    options: &ssh::Options,
    socket: Option<&str>,
    keep_going: &dyn Fn() -> bool,
) -> anyhow::Result<Option<saved::Saved>> {
    let wire = format!(
        "exec sh -c 'cat -- \"$HOME/.local/state/starcom/{}\" 2>/dev/null; exit 0'",
        saved::file_name(socket)
    );
    let text = run_limited(options, &wire, saved::MAX_BYTES, keep_going)?;
    if text.is_empty() {
        return Ok(None);
    }
    saved::parse(&text)
        .map(Some)
        .context("the sessions recorded on this server could not be read")
}

/// One tmux command list that recreates the managed session from its record:
/// each window with its directory, then its other panes, its layout, its
/// active pane, and its notes. Commands that were running are not restarted.
/// A list stops at its first failing command, so only checked layouts are
/// applied, and the session itself is created first: if it exists already,
/// nothing is created at all.
fn restore_commands(
    saved: &saved::Saved,
    requested: &core::SessionName,
    size: core::Size,
) -> anyhow::Result<Vec<String>> {
    let extra;
    let mut windows: Vec<&saved::Window> = saved.windows.iter().collect();
    if !windows
        .iter()
        .any(|window| window.name == requested.as_str())
    {
        extra = saved::Window {
            name: requested.as_str().to_owned(),
            width: size.columns(),
            height: size.rows(),
            layout: None,
            panes: vec![saved::Pane {
                path: String::new(),
                active: true,
            }],
            notes: Vec::new(),
        };
        windows.push(&extra);
    }
    // Room for every window's splits before its layout is applied.
    let width = windows
        .iter()
        .map(|window| window.width)
        .chain([size.columns(), 80])
        .max()
        .unwrap_or(80);
    let height = windows
        .iter()
        .map(|window| window.height)
        .chain([size.rows(), 24])
        .max()
        .unwrap_or(24);
    let directory = |path: &str| -> anyhow::Result<String> {
        if path.is_empty() {
            Ok(String::new())
        } else {
            Ok(format!(" -c {}", command::name_quote(path)?))
        }
    };
    let mut commands = Vec::new();
    for (index, window) in windows.iter().enumerate() {
        let first = window
            .panes
            .first()
            .context("a saved window has no panes")?;
        if index == 0 {
            commands.push(format!(
                "new-session -d -s {} -n {}{} -x {width} -y {height}",
                command::name_quote(MANAGED_SESSION)?,
                command::name_quote(&window.name)?,
                directory(&first.path)?
            ));
        } else {
            // Not -d: the new window becomes current, so the commands that
            // follow apply to it.
            commands.push(format!(
                "new-window -t {} -n {}{}",
                command::shell_quote(&format!("={MANAGED_SESSION}:"))?,
                command::name_quote(&window.name)?,
                directory(&first.path)?
            ));
        }
        for pane in &window.panes[1..] {
            // Splitting the newest pane over and over runs out of room;
            // tiling after each split keeps space for the next.
            commands.push(format!("split-window{}", directory(&pane.path)?));
            commands.push("select-layout tiled".to_owned());
        }
        if window.panes.len() > 1
            && let Some(ref layout) = window.layout
        {
            commands.push(format!("select-layout {}", command::shell_quote(layout)?));
        }
        // The newest pane is current; count back to the saved active one.
        if let Some(active) = window.panes.iter().position(|pane| pane.active) {
            let back = window.panes.len() - 1 - active;
            if back != 0 {
                commands.push(format!("select-pane -t .-{back}"));
            }
        }
        for (name, value) in &window.notes {
            let value = if value.is_empty() {
                "''".to_owned()
            } else {
                command::shell_quote(value)?
            };
            commands.push(format!(
                "set-option -w -- {} {value}",
                command::shell_quote(name)?
            ));
        }
    }
    Ok(commands)
}

fn tmux(socket: Option<&str>, no_start: bool) -> anyhow::Result<String> {
    let mut wire = if no_start {
        "exec tmux -N".to_owned()
    } else {
        "exec tmux".to_owned()
    };
    if let Some(socket) = socket {
        wire.push_str(" -S ");
        wire.push_str(&command::shell_quote(socket)?);
    }
    Ok(wire)
}

fn command_list(socket: Option<&str>, commands: &[String]) -> anyhow::Result<String> {
    anyhow::ensure!(!commands.is_empty(), "empty tmux command list");
    let mut wire = tmux(socket, true)?;
    wire.push(' ');
    wire.push_str(&commands.join(" \\; "));
    Ok(wire)
}

/// One bounded, non-PTY command. Separate from the control-mode attachment: it
/// opens its own connection, runs one command, and closes.
fn run(options: &ssh::Options, wire: &str) -> anyhow::Result<String> {
    run_limited(options, wire, MAX_OUTPUT, &|| true)
}

/// `keep_going` is asked before connecting, before the command runs, and
/// while its output is read.
fn run_limited(
    options: &ssh::Options,
    wire: &str,
    limit: usize,
    keep_going: &dyn Fn() -> bool,
) -> anyhow::Result<String> {
    let superseded = || anyhow::anyhow!("superseded by another request");
    anyhow::ensure!(keep_going(), superseded());
    let deadline = time::Instant::now() + options.timeout;
    let connection = ssh::Connection::connect(options)?;
    anyhow::ensure!(keep_going(), superseded());
    let mut channel = connection.exec(wire)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut buffer = [0; 8192];
    while !channel.eof() {
        anyhow::ensure!(
            time::Instant::now() < deadline,
            "remote tmux command exceeded its deadline"
        );
        anyhow::ensure!(keep_going(), superseded());
        let mut progressed = false;
        for target in [Stream::Stdout, Stream::Stderr] {
            let read = match target {
                Stream::Stdout => io::Read::read(&mut channel, &mut buffer),
                Stream::Stderr => channel.read_stderr(&mut buffer),
            };
            match read {
                Ok(0) => {}
                Ok(count) => {
                    progressed = true;
                    let sink = match target {
                        Stream::Stdout => &mut stdout,
                        Stream::Stderr => &mut stderr,
                    };
                    anyhow::ensure!(
                        sink.len() + count <= limit.max(MAX_OUTPUT),
                        "remote output exceeds {} bytes",
                        limit.max(MAX_OUTPUT)
                    );
                    sink.extend_from_slice(&buffer[..count]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error).context("read remote output"),
            }
        }
        if !progressed {
            channel.wait(deadline)?;
        }
    }
    // EOF comes before exit-status on the wire. Reading still drives the
    // connection, so poll briefly for the status instead of guessing.
    let grace = deadline.min(time::Instant::now() + EXIT_GRACE);
    while channel.exit().is_none() && time::Instant::now() < grace {
        match io::Read::read(&mut channel, &mut buffer) {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error).context("read remote exit status"),
        }
        if channel.exit().is_none() {
            thread::sleep(EXIT_POLL);
        }
    }
    finish(channel.exit(), stdout, &stderr)
}

/// A tmux command list stops at its first failing command and exits non-zero,
/// even after an earlier command printed something. Without a status (a
/// server that sends none), stderr with no stdout is the only sign of failure.
fn finish(
    exit: Option<&ssh::ChannelExit>,
    stdout: Vec<u8>,
    stderr: &[u8],
) -> anyhow::Result<String> {
    let detail = || -> String {
        String::from_utf8_lossy(stderr)
            .chars()
            .take(512)
            .collect::<String>()
            .escape_debug()
            .to_string()
    };
    let failed = match exit {
        None => stdout.is_empty() && !stderr.is_empty(),
        Some(exit) => match *exit {
            ssh::ChannelExit::Status(0) => false,
            _ if !stderr.is_empty() => true,
            ssh::ChannelExit::Status(code) => anyhow::bail!("tmux exited with status {code}"),
            ssh::ChannelExit::Signal(ref signal) => {
                anyhow::bail!("tmux was killed by signal {}", signal.escape_debug())
            }
        },
    };
    anyhow::ensure!(!failed, "tmux reported: {}", detail());
    String::from_utf8(stdout).context("remote output is not UTF-8")
}

enum Stream {
    Stdout,
    Stderr,
}

fn parse(output: &str) -> anyhow::Result<Listing> {
    let mut managed = Vec::new();
    let mut other = collections::BTreeMap::<u32, OtherSession>::new();
    let mut managed_ids = collections::BTreeSet::new();
    let mut rows = 0_usize;
    for line in output.lines() {
        if line.is_empty() {
            continue;
        }
        rows += 1;
        anyhow::ensure!(
            rows <= MAX_WINDOWS,
            "tmux reports more than {MAX_WINDOWS} windows"
        );
        let mut fields = inspect::split_tmux_fields(line).into_iter();
        let (
            Some(session_id),
            Some(session_name),
            Some(session_group),
            Some(attached),
            Some(index),
            Some(window_id),
            Some(window_name),
            Some(panes),
            None,
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            anyhow::bail!("unexpected tmux session listing");
        };
        let session_name = inspect::unescape_tmux_argument(session_name)
            .context("invalid escaped tmux session name")?;
        let session_group = inspect::unescape_tmux_argument(session_group)
            .context("invalid escaped tmux session group")?;
        let window_name = inspect::unescape_tmux_argument(window_name)
            .context("invalid escaped tmux window name")?;
        let (Ok(session_name), Ok(window_name)) = (
            core::SessionName::new(session_name),
            core::SessionName::new(window_name),
        ) else {
            // A control character in a name must not split the table or block
            // unrelated valid Starcom windows. It is not safe to offer such a
            // window as a logical session or migration source.
            continue;
        };
        let session = session_id
            .strip_prefix('$')
            .context("invalid tmux session id")?
            .parse::<u32>()
            .context("invalid tmux session id")?;
        let window = tmuxctl::WindowId(
            window_id
                .strip_prefix('@')
                .context("invalid tmux window id")?
                .parse()?,
        );
        let index = index.parse().context("invalid tmux window index")?;
        let panes = panes.parse().context("invalid pane count")?;
        let attached = attached.parse().context("invalid attached-client count")?;
        if session_name.as_str() == MANAGED_SESSION {
            anyhow::ensure!(managed_ids.insert(window), "duplicate managed window id");
            managed.push(Summary {
                id: window,
                name: window_name.as_str().to_owned(),
                panes,
            });
        } else {
            let entry = other.entry(session).or_insert_with(|| OtherSession {
                id: tmuxctl::SessionId(session),
                name: session_name.as_str().to_owned(),
                windows: Vec::new(),
                attached,
                grouped: !session_group.is_empty(),
            });
            anyhow::ensure!(
                entry.name == session_name.as_str()
                    && entry.attached == attached
                    && entry.grouped != session_group.is_empty(),
                "inconsistent tmux session listing"
            );
            anyhow::ensure!(
                !entry.windows.iter().any(|existing| existing.id == window),
                "duplicate window in tmux session"
            );
            entry.windows.push(OtherWindow {
                id: window,
                index,
                name: window_name.as_str().to_owned(),
                panes,
            });
        }
    }
    anyhow::ensure!(
        other.len() <= MAX_SESSIONS,
        "tmux reports more than {MAX_SESSIONS} sessions"
    );
    Ok(Listing {
        managed,
        other: other.into_values().collect(),
        ..Listing::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_superseded_listing_never_connects() {
        // Nothing listens on the discard port: a connection attempt would
        // fail differently.
        let options = ssh::Options {
            host: "127.0.0.1".to_owned(),
            port: 9,
            user: "nobody".to_owned(),
            known_hosts: std::path::PathBuf::from("/nonexistent/known_hosts"),
            authentication: ssh::Authentication::identity(std::path::PathBuf::from(
                "/nonexistent/id_ed25519",
            )),
            host_key_alias: None,
            strict_host_key_checking: ssh::StrictHostKeyChecking::Yes,
            timeout: time::Duration::from_secs(1),
            jumps: Vec::new(),
        };
        let error = list(&options, None, &|| false).unwrap_err();
        assert!(format!("{error:#}").contains("superseded"), "{error:#}");
    }

    const LISTING: &str = "$0|starcom||1|0|@3|work|2\n\
                           $1|zork/0||0|0|@4|bash|1\n\
                           $1|zork/0||0|2|@5|logs|1\n";

    #[test]
    fn all_sessions_are_parsed_and_partitioned() {
        let listing = parse(LISTING).unwrap();
        assert_eq!(
            listing.managed,
            [Summary {
                id: tmuxctl::WindowId(3),
                name: "work".into(),
                panes: 2,
            }]
        );
        assert_eq!(listing.managed[0].describe(), "2 panes");
        assert_eq!(listing.other.len(), 1);
        assert_eq!(listing.other[0].name, "zork/0");
        assert_eq!(listing.other[0].windows.len(), 2);
        assert_eq!(listing.other[0].windows[1].index, 2);
        assert_eq!(listing.other[0].describe_panes(), "1 pane + 1 pane");
        assert_eq!(parse("").unwrap(), Listing::default());
    }

    #[test]
    fn a_restore_recreates_every_recorded_window_in_one_list() {
        let rect = |left, top, width, height| saved::Rect {
            left,
            top,
            width,
            height,
        };
        let (layout, _) = saved::arrange(&[
            rect(0, 0, 60, 40),
            rect(61, 0, 59, 20),
            rect(61, 21, 59, 19),
        ])
        .unwrap();
        let pane = |path: &str, active| saved::Pane {
            path: path.into(),
            active,
        };
        let record = saved::Saved {
            saved_at: 1,
            instance: "1-0-1".into(),
            windows: vec![
                saved::Window {
                    name: "fix #Hotfix".into(),
                    width: 120,
                    height: 40,
                    layout: Some(layout.clone()),
                    panes: vec![
                        pane("/usr", true),
                        pane("/tmp/a b", false),
                        pane("/etc", false),
                    ],
                    notes: vec![
                        ("@ticket".into(), "--force; $(id)".into()),
                        ("@empty".into(), String::new()),
                    ],
                },
                saved::Window {
                    name: "logs".into(),
                    width: 80,
                    height: 24,
                    layout: None,
                    panes: vec![pane("", true)],
                    notes: Vec::new(),
                },
            ],
        };
        let requested = core::SessionName::new("new one").unwrap();
        let commands =
            restore_commands(&record, &requested, core::Size::new(100, 30).unwrap()).unwrap();
        if let Ok(path) = std::env::var("STARCOM_DUMP_RESTORE") {
            std::fs::write(path, commands.join(" \\; ")).unwrap();
        }
        assert_eq!(
            commands,
            [
                "new-session -d -s 'starcom' -n 'fix ##Hotfix' -c '/usr' -x 120 -y 40".to_owned(),
                "split-window -c '/tmp/a b'".to_owned(),
                "select-layout tiled".to_owned(),
                "split-window -c '/etc'".to_owned(),
                "select-layout tiled".to_owned(),
                format!("select-layout '{layout}'"),
                "select-pane -t .-2".to_owned(),
                "set-option -w -- '@ticket' '--force; $(id)'".to_owned(),
                "set-option -w -- '@empty' ''".to_owned(),
                "new-window -t '=starcom:' -n 'logs'".to_owned(),
                // Not in the record: created as asked, after the others.
                "new-window -t '=starcom:' -n 'new one'".to_owned(),
            ]
        );
        // Asking for a recorded window does not add a second one.
        let logs = core::SessionName::new("logs").unwrap();
        let again = restore_commands(&record, &logs, core::Size::default()).unwrap();
        assert_eq!(
            again
                .iter()
                .filter(|line| line.contains("-n 'logs'"))
                .count(),
            1
        );
    }

    #[test]
    fn the_exit_status_decides_failure_when_the_server_sends_one() {
        let ok = |exit: Option<ssh::ChannelExit>, stdout: &str, stderr: &str| {
            finish(exit.as_ref(), stdout.as_bytes().to_vec(), stderr.as_bytes()).is_ok()
        };
        // A command list printed a listing, then a later command failed.
        assert!(!ok(
            Some(ssh::ChannelExit::Status(1)),
            "$0|work\n",
            "can't find window: 7\n"
        ));
        assert!(!ok(Some(ssh::ChannelExit::Status(127)), "", ""));
        assert!(!ok(Some(ssh::ChannelExit::Signal("KILL".into())), "", ""));
        // A login script's warning does not fail a command that succeeded.
        assert!(ok(
            Some(ssh::ChannelExit::Status(0)),
            "",
            "bash: warning: setlocale: LC_ALL\n"
        ));
        // No status: only stderr without stdout is a failure, as before.
        assert!(!ok(
            None,
            "",
            "no server running on /tmp/tmux-1000/default\n"
        ));
        assert!(ok(None, "$0|work\n", "noise\n"));
        let error = finish(
            Some(&ssh::ChannelExit::Status(1)),
            Vec::new(),
            b"no server running on /tmp/tmux-1000/default\n",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("no server running"));
    }

    #[test]
    fn migration_names_are_stable_and_non_conflicting() {
        let listing = parse(LISTING).unwrap();
        let mut single = listing.other[0].clone();
        single.windows.truncate(1);
        assert_eq!(
            migration_names(&single, &[]).unwrap()[0].1.as_str(),
            "zork/0"
        );
        let targets = migration_names(
            &listing.other[0],
            &[
                Summary {
                    id: tmuxctl::WindowId(9),
                    name: "zork/0/0".into(),
                    panes: 1,
                },
                Summary {
                    id: tmuxctl::WindowId(5),
                    name: "already linked".into(),
                    panes: 1,
                },
            ],
        )
        .unwrap();
        assert_eq!(targets[0].1.as_str(), "zork/0/0 (2)");
        assert_eq!(targets[1].1.as_str(), "already linked");
    }

    #[test]
    fn hostile_or_ambiguous_listings_are_rejected() {
        for line in [
            "$0|starcom||0|0|@1|work\u{1b}]0;x\u{7}|1",
            "$0|starcom||0|0|@1|work",
            "$0|starcom||0|0|@1|work|1|extra",
            "$0|starcom||0|0|@1|work|not-a-number",
            "$0|starcom||0|0|@1|work|1\n$0|starcom||0|1|@1|build|1",
        ] {
            assert!(parse(line).is_err(), "accepted {line:?}");
        }
    }

    #[test]
    fn invalid_names_are_quarantined_without_hiding_valid_windows() {
        let listing = parse(
            "$0|starcom||0|0|@1|work|1\n\
             $0|starcom||0|1|@2|bad\\nname|1\n\
             $0|starcom||0|2|@3||1",
        )
        .unwrap();
        assert_eq!(listing.managed.len(), 1);
        assert_eq!(listing.managed[0].name, "work");
    }

    #[test]
    fn duplicate_managed_names_remain_listed() {
        let listing = parse("$0|starcom||0|0|@1|work|1\n$0|starcom||0|1|@2|work|1").unwrap();
        assert_eq!(
            listing.managed,
            [
                Summary {
                    id: tmuxctl::WindowId(1),
                    name: "work".into(),
                    panes: 1,
                },
                Summary {
                    id: tmuxctl::WindowId(2),
                    name: "work".into(),
                    panes: 1,
                },
            ]
        );
    }
}
