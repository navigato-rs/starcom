# Desktop client

Starcom has an experimental **interactive** desktop client. It attaches once to
the managed `starcom` tmux session on each server, reconstructs its panes into
Alacritty terminal models, and presents each named tmux window as a logical
session tab through Blade/egui.

The implementation is usable enough for focused testing, but it is not yet a
finished terminal: application mouse drags, broad TUI compatibility, and native
macOS/Windows interaction acceptance remain open.

## Start

```sh
cargo run --release --locked
cargo run --release --locked -- --demo
```

The demo is local synthetic data. It does not open SSH, read credentials, or
attach to a tmux server.

## Session navigation

A registered managed tab owns its logical-window UI state. Tabs on the same
resolved server share one SSH connection, tmux control client, reconstructed
view, input pipeline, and reconnect epoch. The visually distinct
**+ New session** is the first item in the sidebar; Ctrl-Shift-T (Cmd-T on macOS)
opens the same connection form.
Pressing **Connect** promotes that composer to a registered tab
while the attachment starts.

A narrow, independently scrolling left sidebar groups sessions under draggable
full-width server headers. Server and session names share the same left edge;
the header's contrasting band and stronger text provide the hierarchy without
spending width on indentation. Each server header shows that shared control
stream's latency. Long session lists scroll vertically while the selected
session is kept visible. Drag the sidebar divider between 120 and 320 pixels;
its width is restored on the next launch. Drag a server header and the group
moves as the pointer crosses another server. Drag a session row to reorder it
within its server group. The **Settings** footer icon opens a modal with the
icon, version, GitHub URL, total time Starcom has been open, and the workspace
`fps` / `idle` / terminal-font settings.

Session rows show only the tmux window name. A session row shows connection
progress and then the terminal workspace. A failed attachment remains registered
and turns red. The sidebar footer is one row of icon buttons: refresh activity,
**Settings**, **Notes**, and **Leave**. The buttons stretch across the footer
width and lighten on hover. An unreachable server offers **Reconnect** in the
refresh slot. A reachable server whose named window is missing offers
**Recreate**, which creates an empty managed window with that same name and
attaches to it. If the server is already attached and only this window is gone,
Recreate runs on that live client and sibling sessions stay green. Recreate
stays disabled while that name still exists on the server. When the whole
managed session is gone (the server rebooted, or tmux was stopped), Recreate
also brings back every session Starcom recorded on that server; see
[Recorded sessions](#recorded-sessions). Selecting either
action never deletes the tab. Leave or Ctrl-Shift-W/Cmd-W closes the registered
tab; the shared control client detaches only after its last local tab closes.
The tmux server, windows, and remote jobs continue running. Tabs are green
while connected, including while a pane layout is rebuilt, and yellow while
connecting or reconnecting.

A Starcom tab is one uniquely named window in the managed tmux session.
**Create** is disabled when that name is already a managed window or an open
tab. Each tab keeps its tmux window id, so close and input stay on that window
when another client reuses the name. The id is trusted only on the tmux
server and session that issued it: after a server restart, which numbers
windows from `@0` again, a tab follows its unique name instead.
Double-click a connected tab to rename that tmux window. Enter confirms, Escape
or clicking away cancels. The new
name is written to the saved workspace after tmux accepts it, so a restart
reconnects to the real remote name. A name already in use is reported without
dropping the attachment, and
the previous name is restored. A temporary bottom overlay shows **Renaming…** while the
existing control attachment waits for tmux's reply, for at most five seconds.
If tmux applies the rename but its completion reply is lost, Starcom discards
that stream and reconnects once without retrying the non-idempotent command.

The **Notes** icon in the sidebar footer exposes key/value notes attached to
the selected tmux window. Opening it inverts the notebook. A nonzero count is
shown as a solid badge on the corner of the collapsed icon; an empty session
shows no badge.
The editor grows upward from the bottom by exactly the rows it needs, up to
the space needed to keep the terminal usable; larger sets scroll. This local
editor leaves the remote tmux client size and pane layout unchanged, so the
terminal above it hides whole rows at its top (scroll up to see them) rather
than cutting a row in half. Each row
has a name, value, and delete button; the first empty row creates another note.
The `@` prefix is implicit. Starcom accepts a nonempty name of up to 64 ASCII
letters, digits, dots, underscores, and hyphens; spaces and other characters
are dropped while typing. Values are single-line, control-free text up to 4096
bytes, including the empty string. The collapsed icon retains the note count,
and hovering a tab lists that window's note names.

Notes are stored as server-side tmux user options, not in the saved Starcom
workspace. Starcom refreshes its copy on attachment and periodically while
idle. It does not version or merge concurrent edits: another tmux client may
overwrite a value, and the next refresh adopts the server's current value.
Unsupported or ambiguous pre-existing option names and multiline values are
left untouched and are not shown as editable rows.

Workspace v3 records whether a tab is a managed window. Obsolete v0.3 session
records do not start clients or preselect a host. Live non-managed tmux sessions
are discovered uniformly, whether Starcom or another tool created them. Only an
explicit **Migrate** or **Terminate** action changes one. See
[SESSION-MODEL.md](SESSION-MODEL.md).

## SSH configuration

The form's main choice is the host. Live destinations are listed first in green,
including direct hosts not present in SSH config. Literal `Host` aliases from
`~/.ssh/config` follow for one-click selection; the field after those buttons
accepts a hostname, address, or alias that is not in that list. Selecting a known host
resolves the supported
profile and lists the named windows in that host's managed `starcom` session,
selecting the first available one so
**Connect** is available immediately. A window already open locally is green and unavailable,
which also prevents opening a duplicate local tab. Keyboard focus moves to the
**new session** field after choosing a host, so choosing and typing can be one
continuous action. A literal Host button is green while this workspace has a
live connection to that destination. Startup groups saved managed tabs by their
fully resolved route and attaches once per group without listing first, using
the current SSH configuration. Enter in the custom host field refreshes the
managed-window list; an already-live server supplies it from the shared view.
Non-managed tmux sessions use yellow text and show the pane count of each source
window before their explicit **Migrate** and **Terminate** actions.

Currently supported:

- `Host` patterns and negation, with OpenSSH-style first-value-wins ordering;
- `HostName`, `User` (or the local account if omitted), `Port`, and
  `HostKeyAlias` (known-hosts lookup name; the TCP target is still `HostName`);
- every `IdentityFile` in order, plus `IdentitiesOnly`; if none are set, every
  existing `~/.ssh/id_ed25519` / `id_ecdsa` / `id_rsa`;
- one `UserKnownHostsFile`;
- bounded `Include` files and `*`/`?` include globs;
- up to four flat `ProxyJump` hops, each with its own identity and host-key checks.

Wildcard `Host` entries apply defaults but are not shown as literal suggestions.
The parser never executes configuration commands. `Match`, nested jump routes,
`ProxyCommand`, certificates, custom agents, algorithm overrides, and other
routing/security policy are displayed as blockers. Starcom does not silently
bypass them by connecting directly or choosing another key. Hardware-backed
`sk-ecdsa-*` keys are skipped at authentication with a named algorithm, not
treated as a config blocker. Agent-held `sk-ssh-ed25519` is offered.

**+** re-reads the file when it opens a connection, so a host added since
startup is listed without a restart. **Reload config** re-reads it while the
form is already open and applies it to every form. While the file cannot be
read, no form resolves a destination: an empty config would connect directly,
without its ProxyJump or policy. Saved tabs then start red with the error, and
their **Reconnect** re-reads the file first. Unknown or changed host
keys fail instead of being accepted automatically. See [SSH.md](SSH.md) for the
exact trust and authentication policy.

## Saved tabs

Open tabs are saved to `~/.config/starcom/workspace.conf` (`%APPDATA%\starcom\`
on Windows, or `$XDG_CONFIG_HOME` where it is set) and reopened next time.

What is saved is where a tab points and how it should connect: destination alias,
host, user, port, tmux socket, last-used session name, selected window and pane
with the tmux server and session they belong to (pid, session id, and creation
time),
history depth, whether it is interactive, whether it reconnects, an extra
identity path if you typed one, the global redraw cap (`fps`, default 5), the
sidebar width (`sidebar-width`, default 184), terminal font size (`font-size`,
default 14), the screen effect (`effect`, `none`, `wave`, `matrix`, or
`retro`), and how long a quiet connected tab waits before its row leaves the
active green (`idle`, default 30 seconds, 0 off; see
`etc/workspace.conf.example`). Quiet rows then spread from green toward dark
blue between the newest and oldest quiet tab, on a log scale. Only output
from the remote program turns a row green again. Adding a session, an
automatic reconnect, a resynchronization, and the redraw after a resize leave
those quiet colors where they were, and output printed during an outage
arrives in the reconnect snapshot without counting as new. The redraw, font,
effect, and idle settings are also on the **Settings** panel. The last-used
session is the target used to resume that tab on startup.
Nothing that would let a reader of that file connect is written: no keys, no
passphrases, no host-key material, and no terminal contents. An identity entry
is the path you already chose, never the key behind it.

Saved tabs resume automatically by default: each reconnects to its previous host
and existing tmux session, and the active tab shows connection progress until
its terminal view is rebuilt. Disable **Resume open tabs on startup** in
**Settings** to begin future launches with an empty workspace instead. Identity
files, `IdentitiesOnly`, and unsupported-policy blockers are re-read from
`~/.ssh/config`, and normal host-key and authentication checks still apply. If
the active saved tab is incomplete or no longer allowed, its populated form and
error move to **+**; an invalid background tab is skipped and reported. Starcom
never silently creates a replacement session. A
saved pane is used only if it still exists in the fresh tmux snapshot. If it
was closed, Starcom selects a visible pane in the saved window, or the first
available window if that window also disappeared. A pane moved to another
window is followed there. A saved file that cannot be read is a system dialog
before the window opens: it names the file and the parse error, and asks whether
to clear the file or exit.
Exit is the default and leaves the file unchanged. Clearing deletes it and
starts fresh.

The demo neither reads nor writes this file.

## Finding and creating sessions

Selecting a known host lists its managed windows and other tmux sessions
automatically. **Refresh** asks again. Superseded host lookups cannot publish a
late result or delay the replacement lookup.
The query runs `tmux -N`, so it can never bring a tmux server into existence: a
host with no tmux running says so. Locally open windows are shown in red and cannot
be selected. The last session this tab attached to is selected when it is still
available on the host; otherwise the first available name in the list. Choosing
another only fills the field, and double-clicking attaches.

Starcom also asks on its own when a connection fails because the managed session does
not exist. You have already asked to connect and already authenticated, and the
list is exactly the missing information. No other failure triggers it —
authentication and host-key failures could not list anyway, and the others
already say what happened.

The **new session** field beside the list, then **Create**, makes a named window
and opens its tab. Enter in that field does the same thing when **Create** is
enabled. The first creation may start tmux and the managed `starcom`
session; later creations issue `new-window` through the live control client. No
failure path creates either one implicitly.

Managed windows and non-managed tmux sessions appear in one vertical list. A
managed selection offers **Connect**. A non-managed selection offers
**Migrate** and **Terminate**; one-window sources omit the redundant window
count. **Migrate** assigns deterministic non-conflicting logical names, links
and verifies every source window in the managed session, unlinks them from the
source, and connects to the first migrated window. Removing the final link
closes the old tmux session without killing its panes or programs. Grouped
sessions are shown but cannot be migrated. **Terminate** revalidates the selected
session identity before killing it. Attached ordinary tmux clients are called
out because either action may disrupt them. Per-session tmux options and
environment are not transferred; they are not window state.

Listing and migration use bounded short-lived connections even when the managed
workspace is already attached, because discovery also needs the server's other
sessions. Later creation stays on the existing control stream.

### Recorded sessions

An interactive attachment records its server's managed session on that server,
in `~/.local/state/starcom/sessions` (mode 0600): every window's name, size,
and pane layout, each pane's working directory, the active pane, and the
window's notes. Pane contents, scrollback, and the programs that were running
are not recorded. The first record is written 30 seconds after attaching, then
every 5 minutes if anything changed. Read-only attachments never write it.

The write goes through the existing control connection, not a new SSH login:
the record is placed in a private tmux buffer, and a background `run-shell`
saves it with a nested `tmux` client, replaces the file atomically, and marks
the managed session once the file is in place. Starcom reads that mark back to
confirm the write and reports a failure once in the status line. The last
record of a different tmux server is kept as `sessions.prev`, so creating a
fresh session after a reboot cannot overwrite the record a restore needs. A tab
that uses an explicit tmux socket has its own file, named after the socket.

When the managed session is missing, the + screen reads the record (a second
short connection, only in that case) and shows how many sessions it holds and
how old it is. **Create** then recreates all of them first, in one tmux command
list, and adds the new one if the record lacks it. Uncheck **Restore them with
the next new session** for a fresh start. A red tab's **Recreate** on such a
server always restores. Programs are not restarted: each pane starts a shell
in its recorded directory, or the home directory if that is gone. An existing
`starcom` session makes the restore fail before anything is created.

## Terminal input

Enable **Allow terminal input** before connecting for an interactive attachment.
A read-only attachment remains available for inspection.

Selecting a Host alias offers its `IdentityFile` entries in order, then the
local SSH agent. `IdentitiesOnly` restricts agent offers to configured keys; it
does not prevent the agent from signing for them. If the profile names no files,
Starcom offers every existing default it can sign (`~/.ssh/id_ed25519`,
`id_ecdsa`, `id_rsa`) before the agent. There is no agent-versus-key radio; an
extra identity path lives under Advanced. If no agent is reachable and no
identity files exist, the form says so before you connect. A desktop session
often does not inherit `SSH_AUTH_SOCK` from a shell, so an agent that works in
your terminal may be invisible here; start an agent in the session that launches
Starcom, or add `IdentityFile` to `~/.ssh/config`. The warning clears on its own
once an agent appears; there is no need to restart Starcom.

Click a pane to focus it. Text and committed IME input are encoded as UTF-8.
Enter, arrows, Home/End, Page Up/Down, Insert/Delete, Tab, Escape, Backspace, and
F1-F20 are sent through tmux's key handling. Plain terminal control combinations
such as Ctrl-C, Ctrl-X, Ctrl-V, and Ctrl-Z remain application input.
Traditional terminal input has no portable distinct Shift-Enter encoding, so
Starcom sends it as Enter instead of letting an extended `S-Enter` key name
surface as literal text. Ctrl+Backspace is sent as `C-h` for the same reason
(`C-BSpace` is not a key applications bind).

Local clipboard shortcuts are:

- Ctrl-Shift-C / Ctrl-Shift-V on Linux and Windows;
- Ctrl-Insert / Shift-Insert on every platform;
- Cmd-C / Cmd-V on macOS;
- finishing a drag, double-click, or triple-click selection, which copies
  immediately, clears the highlight, and shows **Copied!** in the bottom overlay
  for a second.

Paste is sent as soon as it is requested. It still rejects escape/C1 and other
control characters except tabs and line endings; deliberate control input must
come from key handling, not clipboard text. Leading hyphens remain paste data
and cannot be interpreted as tmux command options.

Input is bound to the exact connection epoch, reconstructed-view generation, and
pane identity in which it originated. Layout changes, reconnects, tab changes, or
cancellation invalidate stale actions. Starcom does not queue input while offline
and never automatically retries a request whose delivery is uncertain.

Ordinary text and key input uses a bounded pipeline on the control stream. Each
transaction still carries the exact server-side pane and layout guard, but a
later key does not wait for the acknowledgment of an earlier key before being
written. Clipboard paste, resize and layout actions, pane moves, and session
rename are ordering barriers: input already written is acknowledged before one
of those operations starts. At most eight transactions are in flight, within
the control protocol's pending-command and transfer budgets.

The latency label continues to show the most recent control acknowledgment.
Hover it after typing to see the last input's local queue time, control time,
intervening output volume, and maximum tmux `%extended-output` lag. Input that
crosses 100 ms in any latency component is logged without recording the input
or remote output itself.

As soon as a key is queued, narrow full-height strokes replace the server
header's latency label. Each stroke is one coalesced terminal action: dim
strokes are still in Starcom's local queue and bright strokes have been
dispatched to the control stream but not acknowledged by tmux. Space for four
strokes is reserved inside the ping slot; larger backlogs grow to a 40-point
cap. Hover it for exact counts. When the terminal echoes, the bars clear and
ping returns.

The latency field changes to red **WAIT** when the oldest queued or dispatched
input has not been acknowledged within the greater of five times the last
observed round trip and 50 ms, or when the local queue cannot accept more
input. Hover **WAIT** for its age and threshold, or for the full-queue counts.
This detects a stalled control request without adding a periodic network probe;
an otherwise idle connection has no request whose latency can be measured.

`send-keys` can broadcast when a tmux window has `synchronize-panes` enabled.
Starcom detects that state in the server-side action guard and blocks the action
rather than changing the user's option or risking broadcast.

## Scrolling, selection, and copying

Wheel handling follows the pane, not a global shortcut. Shift+wheel always
scrolls local history. An application that enabled mouse reporting receives
CSI mouse-wheel bytes on either screen. Starcom never turns the wheel into
keys (`Up`/`Down`, Page Up/Down, or tmux `WheelUp`). Everything else scrolls
local history. Discrete mouse notches are one remote tick each. Typing, paste,
and other keyboard input jump local history back to the live tip; the wheel
does not. The scrollbar is always local history navigation, including when a
TUI owns wheel events; its gutter cannot start selection or send mouse input
remotely.

A click on a link copies its destination to the local clipboard: OSC 8 if the
cell has one, otherwise an `http(s)` URL or absolute path covering the cell
(including when the link is split across soft-wrapped rows, hard-wrapped
inside a TUI box, hard-wrapped after `?` or a Grok message clock onto the
next indented row, or hard-wrapped at column zero after an unfinished `/` or
`?`; a link that stops on `/` beside a sidebar's text joins its next row too,
while a list bullet or a step back out of the indentation ends it),
or — for a short underlined "click here to copy" affordance whose OSC 8 tmux
has stripped — a URL on the same or an adjacent line. A long underlined run is
treated as content, not a link. Hover shows the destination. A tiny pointer
move is not treated as a drag. Keyboard Space and Enter are not pointer
clicks. When the live pane still has mouse reporting enabled and the
click was not a link, an unmodified tap with no selected text is sent as
a paired press and release so the application still sees the click; a
drag that produced a selection copies on release. Snapshot mouse flags
are applied at restore and then follow live DECSET/DECRST, so a tap in
the shell after a TUI exits is not injected as SGR CSI. Shift/Ctrl/Alt/Cmd
clicks, double-clicks, and triple-clicks stay local. Drag to select,
double-click for a word, and triple-click for a line. Selection anchors
live in the terminal model, so they follow incoming scrolls. Remote
output is held during a drag-select so a live
pane cannot rewrite the grid under the highlight. Copying handles wide cells,
combining characters, and soft wraps, with a 1 MiB output limit.

Focus a connected pane, then drop up to eight files onto the window to upload
them over SFTP into the remote temp directory (`/tmp`), under unique
`starcom-…` names. The remote paths are then pasted into the focused pane. A
temporary bottom row shows a progress bar while a large file is in flight, with a
**Cancel** button. Non-regular files are rejected. A file larger than 32 MiB
asks **Yes** / **No** in that row instead of being discarded. Switching
sessions keeps the upload running; Cancel or closing that session stops it.
Delayed completion never pastes into a replacement pane after a reconnect or
layout change. The upload uses its own SSH connection, so it cannot stall the
tmux control channel. It keeps up to 16 writes of 32 KiB in flight, and fails
only after a minute in which the server acknowledged nothing, however long the
whole transfer takes. A failed or cancelled batch removes the files it already
wrote. On Wayland, Starcom binds `wl_data_device` itself because
winit 0.30 does not; the bounded URI-list read runs off the event thread.

The renderer paints only visible history rows. The workspace-wide terminal font
size in **Settings** changes the cell metrics used both to paint and to tell tmux
this client's size, so the remote grid matches the glyphs on screen.

The footer refresh icon briefly sends a bright comet around its star when the
selected terminal refreshes or the user scrolls it, then stays still while idle.
**Settings** chooses None, Wave, Matrix, or Retro, and that choice is remembered.
The refresh star turns the chosen effect on and off. None leaves the star as a
hover-only activity mark. Wave, Matrix, and Retro paint at 60 Hz while the
star is on.
Wave bends light around the pointer: a saturated color such as red or green
text stays that color, and white or gray light spreads into colored fringes.
Matrix is a green rain mask on light that is already there. Outside a trail
a lit pixel sits at about half its color. Inside a trail its green channel
is lifted and red and blue stay lower. Empty and near-black areas are left
as drawn. Retro curves the glass and lays scanlines, phosphor glow, a little
flicker, and snow over the existing picture. The tube meets the middle of each
edge, and the corners outside it are black. Pointer hits follow that curve.
The star fills while an effect is on.
The selected pane shows its dimensions and compact A/M alternate-screen and
mouse-reporting state directly beneath its split controls, green when on and
grey when off. The controls appear only on the pane that takes keys.
A fixed-size activity mark appears in a yellow connecting session row without
changing its dimensions. When a recent small tmux command has finished, its
round-trip time is shown in the corresponding server header. That is not a
probe: nothing extra is sent to measure it.

Remote pane output is redrawn at most 5 times per second by default (`fps` in
`workspace.conf`; `etc/workspace.conf.example` is the documented file). Wave,
Matrix, and Retro override that pace and paint at 60 Hz until the effect is
None. Buttons, hover, typing, and other local UI stay immediate. After keys or
wheel are sent, the next idle refresh slot may run at up to 20 fps so the echo
is not a full cycle late. Output in a hidden tab keeps that tab's
activity/quiet state accurate but does not repaint an unchanged selected
terminal. A remote wake
stays pending until the selected terminal is actually painted, and a deferred
remote redraw is forced once the fps interval elapses, so an application that
erases then redraws (OpenCode and other OpenTUI apps) cannot leave the empty
erase on screen.

## Pane controls

The selected pane shows its window-style controls in a compact bar at the top
right. Working directories are not repeated in pane chrome; session names are
the persistent workspace labels.

The buttons:

- move this pane to a new logical session/window on the same server. Starcom chooses the first
  available `pane-N` name, moves the pane with a guarded tmux transaction, and
  selects a new tab sharing the same server attachment. The resulting tab immediately enters its
  inline rename editor so a descriptive name can be typed without another
  click. This button is hidden when the session has only one pane.
- split right (`split-window -h`)
- split below (`split-window -v`)
  Both start in the source pane's working directory (`#{pane_current_path}`).
- move left / right / up / down (`swap-pane` with the neighbor that shares
  that edge). Hidden when there is no neighbor on that side.
- maximize / restore (`resize-pane -Z`); the icon changes to overlapping
  rectangles while the pane is maximized. Hidden when the window has only
  one pane.
- close the pane (`kill-pane`), hidden when it is the last pane in the
  window

Maximize is tmux zoom. Zoomed tmux still lists every pane, overlapping; Starcom
shows the filling pane and keeps focus until you restore. The local history
viewport is kept across maximize and restore, so scrolling up to read and then
zooming does not jump back to the live tip.

Click a pane to focus it (`select-pane`). These are the same tmux operations an
ordinary client would use, so other attached clients see them.

## Pane dividers

Dragging a divider previews the split locally; a press that moves less than
half a cell is not a drag. On release, the divider's place as a fraction of
the split's cells (not its pixels, which include pane padding and the gap)
becomes the new size, and only a change is sent: an interactive
connection sends `resize-pane` to tmux — the same shared layout change a normal
tmux client would make — waits for the pane to redraw, then reconstructs from
the server's geometry. Cells stay at the real font size; they are not scaled.
A window or font-size change reports `refresh-client -C` the same way: the
TUI's SIGWINCH redraw is allowed to finish before capture, so a snapshot
cannot freeze a half-drawn table.

Nested or unusual layouts that cannot be mapped to a safe tmux boundary stay
local-only.

Starcom never changes tmux's global sizing options. Zoomed windows, stale geometry,
panes in modes, dead/input-disabled panes, and changed session/window identities
block the resize transaction.

## Disconnect and exit behavior

The red leave button is the only way a session tab is removed: it drops the local
tab and detaches only when it was the server workspace's final tab; remote jobs
keep running. To connect somewhere else, use **+**, which is the only connection
form. Failed sessions stay in the sidebar when selected.
If the managed tmux session ends, the shared connection fails and its tabs keep
their last frozen view. If one managed window disappears, only its logical tab
becomes unavailable. In both cases the affected row stays red so you can still
copy from it. A missing window or a reachable server whose tmux server exited
offers **Recreate** under the remembered window name; an inaccessible server
offers **Reconnect**; and the leave button remains the only action that removes
the tab.

**Reconnect automatically after connection loss** is on by default in the
connection form. Only transport loss is retried. That includes a TCP drop, a
tmux write/reply deadline (a black-holed stream), and this machine sleeping
(wall time running ahead of the monotonic clock). Authentication failures, host-key
failures, a missing or destroyed session, a tmux server that exited, and an
explicit detach all stop and wait for you, because retrying any of them would
either loop on a security decision or quietly attach somewhere else. While a
retry is waiting, the last view stays on screen in gray so it reads as frozen,
not live, and the tab is yellow with an animated three-dot pulse.

Each retry waits a little longer, up to 30 seconds, with jitter so several tabs
that drop together do not reconnect in lockstep. A temporary bottom overlay shows
the attempt number and remaining wait. A successful attachment resets the
schedule. After ten failed retries Starcom pauses and exposes **Reconnect**; the
saved tabs and their frozen contents remain until the user leaves them.

While disconnected, the last view stays readable and copyable, but no input token
is issued: nothing typed during an outage is queued for later delivery, and a
write whose delivery was uncertain is never repeated. Each attempt reattaches
under a new connection epoch and rebuilds every pane model from a fresh snapshot.

Because attaching resolves the session by name, a restarted tmux server can hand
back a different session that merely shares that name. Starcom compares the
session identity across the reconnect and says so when it changed. A pane on
its alternate screen, or tmux retaining more history than the History setting,
is not a warning: those are how full-screen programs and the history cap work.

Window closure disables repaint callbacks, invalidates and wakes all workers, and
releases Blade surface/painter/encoder resources while the winit event loop and
native display handles are still alive. The Linux/X11 smoke test closes through
`WM_DELETE_WINDOW` and requires a zero exit status. This verifies the tested X11
path; native Wayland, macOS, and Windows close-path acceptance is still needed.

## Rendering and terminal limits

The GUI uses Blade, blade-egui, egui 0.34, egui-winit 0.34, and winit 0.30. It does
not use eframe, GPUI, a web view, Alacritty's renderer, or a local PTY.

Initial rendering uses egui's bundled fonts. Platform font discovery, complex
shaping, bidi text, accessibility, and broad IME testing remain future work.
Starcom's snapshot is also not a complete tmux terminal checkpoint; see
[SYNCHRONIZATION.md](SYNCHRONIZATION.md) for unexported parser/pen state and
history limitations.

A full-screen application's conversation history is not necessarily terminal
scrollback. Both tmux and Starcom retain bounded history and cannot recover data
that the server discarded.

## Desktop integration

`make install` builds a release binary and copies it to `$(PREFIX)/bin`
(`~/.local` by default, or `/usr` for a system package). Parent directories are
created with `mkdir -p` so BSD `install` on macOS works; GNU `install -D` is not
assumed.

On Linux it also installs `etc/starcom.desktop` and `etc/starcom.svg`.
`StartupWMClass=starcom` matches the X11/Wayland class the window sets. The same
files are packed into the `.deb` and `.rpm` release artifacts.

On macOS Launchpad does not read `.desktop` files. `scripts/macos-app.sh` builds
`Starcom.app` from the release binary, `etc/macos/Info.plist`, and the PNG icon
family (`iconutil` + ad-hoc `codesign`, no cargo-bundle). The bundle goes to
`~/Applications` when `PREFIX` is under `$HOME`, and `/Applications` otherwise.

Linux menus use `etc/starcom.svg`. The X11 window icon is `etc/linux/icon.png`.
macOS Launchpad uses the Liquid Glass family in `etc/macos/`, clipped to
Apple's squircle (`icon.png` is also the about-dialog preview). The chevrons
and the cursor share one blue and the same light from above, on that icon
and on the Windows tile. The Windows PE resource and window icon use
`etc/windows/icon.ico` and `etc/windows/icon.png`. Regenerate them from
`scripts/generate-icons.py` if the mark geometry changes. macOS `.app` / `.dmg`
and the Linux AppImage come from
`cargo-bundle` metadata in `Cargo.toml`. GitHub Release jobs run on `v*` tags;
those builds are not notarized or Authenticode-signed.

## Build and validation

The default features include desktop and embedded SSH:

```sh
cargo fmt --check
python scripts/check-dependencies.py
cargo build --locked --all-features --all-targets
cargo test --locked --all-features --all-targets
cargo clippy --locked --all-features --all-targets -- -D warnings
```

The headless paths remain available:

```sh
cargo test --locked --no-default-features --all-targets
cargo run --locked --no-default-features -- --replay tests/data/two-panes.tmux
cargo run --locked --no-default-features --features ssh --bin starcom-inspect -- --help
```

Linux CI runs a disposable loopback sshd and isolated tmux server. It exercises
real interactive input, paste-once behavior, pane resizing/resynchronization,
`synchronize-panes` blocking, process preservation, snapshot continuity,
automatic reconnection after an abrupt transport loss, refusal to reattach to a
destroyed session, and timeouts. The fixture asserts how many tests actually ran,
so a renamed or cfg-excluded test fails instead of passing silently. A native X11/Xvfb test covers rendering, selection, the system clipboard,
window resize, and normal-window clean close. Windows CI tests its OpenSSH-agent
named pipe. macOS and Windows compile/test the full desktop but do not yet have
native GUI automation.

Generate the real application-rendered demo image without SSH or a display server:

```sh
cargo run --locked -- --demo --snapshot target/test-artifacts/desktop.png
```
