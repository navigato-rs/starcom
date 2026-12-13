# Changelog

## Unreleased

- Sunset is pinned to `navigato-rs/sunset` `17ea6221`. A hop's own ProxyJump
  is expanded into the chain. An unusable known-hosts path is treated as empty.
- The app icon is a square tile. The chevrons are mitered with flat ends,
  lighter at the top, and cast a long shadow down and to the right.
- macOS uses a Liquid Glass icon clipped to Apple's squircle. The chevrons
  and the cursor share one blue and the same light from above. Windows uses
  a Fluent rounded tile in that same blue. Linux keeps the square tile.
- Typing replaces the server ping with input-backlog bars as soon as a key is
  queued, and WAIT if that work stays unacknowledged or the queue is full.
- A click copies an `http(s)` URL that a TUI wrapped inside a box, including
  when the break is at a hyphen and the next row starts with a `│` gutter.
- A click copies only the URL when the next indented row starts with a
  label, such as `exec:` after `https://github.com/login/device`.
- A click copies an absolute path such as `/home/user/out/plot.png`, on one
  row or wrapped, the same as an `http(s)` URL. A link that stops on an
  unfinished `/` or `?` continues on the next row at column zero, including
  a braced filename such as `plot.{png,svg}`. A list of paths or URLs that
  end in `/` stays one link per row.
- A click copies an `http(s)` URL that wraps after `?` or before a Grok
  message clock, joining the continuation on the next indented row.
- An in-flight file drop keeps uploading after you switch sessions. Cancel
  or closing that session stops it.
- The sidebar footer is one row of icon buttons for refresh activity,
  Settings, Notes, and Leave. Recreate and Reconnect reuse the refresh slot.
  Notes inverts while the editor is open and shows the note count as a solid
  badge on the collapsed icon. The buttons stretch across the footer and
  lighten on hover.
- Settings chooses a screen effect: None, Wave, Matrix, or Retro. Wave,
  Matrix, and Retro paint at 60 Hz. Wave bends light around the pointer; a
  red or green line stays that color, and white light fringes. Matrix is a
  green rain mask on light that is already there. Empty and near-black areas
  stay as drawn. Retro draws the frame as a curved CRT with scanlines,
  phosphor glow, flicker, and snow. The glass meets the middle of each edge,
  and the corners past the tube are black. Pointer hits follow the curve.
  The refresh star turns the Settings choice on and off. None leaves that
  star hover-only.
- Dragging a server header moves that server as the pointer crosses another
  server. Closing one session keeps the rest of that server where it was.
- Quiet session rows spread from green to dark blue between the newest and
  oldest quiet tab, on a log scale. Five quiet days and ten sit close
  together when a much newer tab is also quiet.
- Only new output moves a session's quiet color. Adding a session, an
  automatic reconnect, or a resync leaves the other sessions on that server
  at their current age.
- Enter in the new-session field creates that window, the same as clicking
  **Create**.
- Creating a session refuses a name that already exists on that server. Each
  tab stays bound to its tmux window id, including when another window shares
  the name.
- A live server whose named window is gone paints only that tab red and offers
  Recreate. The shared attachment stays up; sibling sessions stay green.
- Automatic transport recovery now pauses after ten retries instead of looping
  forever. The frozen tabs remain available with an explicit Reconnect action;
  when a reachable host reports that tmux exited during a reboot, each remembered
  logical session offers Recreate under its saved window name.
- The terminal-cell safety ceiling is enforced per logical tmux window rather
  than across every window sharing a server connection. Unrelated sessions no
  longer exhaust one another's budget; pane count, individual dimensions,
  history, captures, and each window's split tree remain bounded.
- Session listing, creation, migration, and termination judge the remote
  command by its exit status. A failure after some output is no longer taken
  for success, and a login script's stderr warning no longer fails a command
  that worked.
- A dropped connection is retried even when a login script once printed
  tmux's "no server running" to stderr. Only stderr since the last completed
  command now explains a failure, and a long session no longer fails once
  64 KiB of stderr has accumulated.
- A failed save of the tab list (a full disk, say) is retried on the next
  change and at exit. It used to stop saving until restart.
- Ctrl-Insert copies, matching Shift-Insert's paste. On Windows it used to
  send Ctrl-C to the program, interrupting it.
- A high-resolution wheel scrolls a full-screen program smoothly. Fractional
  line steps were rounded one at a time, so quarter lines never scrolled and
  half lines scrolled a whole line.
- Copying a pane with nothing selected copies the rows on display. Scrolled
  back into history, it used to copy the live screen instead.
- Output arriving during a long drag-selection is no longer cut off after
  1 MiB, which left the pane wrong until its next refresh. Past that, the
  drag sees live output.
- On Wayland, copying files in a file manager no longer shows the drop
  overlay, and a clipboard change during a drag no longer replaces the
  dragged files. Clipboard offers were taken for drags.
- The Settings dialog takes the keyboard from the terminal and gives it back
  when it closes, and pane controls and status messages no longer draw over
  it or take clicks through it. A reconnect while it was open refocused the
  terminal, so Escape closing the dialog also reached the remote program.
- Keys typed just before clicking another pane reach the pane they were
  typed into. When the click and the keys landed in one frame, all of them
  went to the clicked pane.
- A narrow pane shows the controls that fit, maximize first, instead of
  laying the rest over its neighbour, where they also took its clicks.
- Errors use a lighter red that is easier to read on the dark panels, and
  the error line in the sidebar footer is no longer in the smallest font.
  The pane's A and M letters are grey when off instead of an alarming red,
  and the K letter, which was always green, is gone: the controls only
  show on the pane that takes keys.
- A pane holding a selection no longer copies the selected text every frame
  to learn that a selection exists (0.4 ms per frame for a 130 KB selection
  in a release build), and the link under the pointer is looked up only when
  a click or drag starts, not on every pane every frame.
- Choosing another host on **+** stops the previous host's lookup before it
  runs anything there. It used to finish in the background, including on a
  host still connecting after you moved on.
- A pane line that reads `%end` or `%error: …` no longer breaks the control
  stream when tmux sends that pane's history.
- A reconnect attempt that fails before it attaches no longer treats a
  one-pane session as closed and removes its tab.
- After the tmux server restarts, a tab follows its window name instead of a
  saved window id, which the new server may have given to another window.
  The saved workspace records which server and session its ids came from.
  Recreate on a restarted server binds the new window.
- When `~/.ssh/config` cannot be read at startup, saved tabs come back red
  with that error instead of connecting without their ProxyJump, alias, and
  policy. They stay in the saved workspace. Reconnect re-reads the config
  and connects only once it loads.
- A `#` in a session name stays literal. tmux expands formats in window and
  session names, so `fix #Hotfix` became the host name and `#(…)` ran a
  command on the server.
- Closing a session's last pane while its server was resynchronizing closes
  the tab, instead of turning it red as a missing window.
- When a Starcom command ended the attached tmux session and tmux's exit
  arrived together with the command's reply, the exit is reported instead of
  being taken for a dropped connection and retried.
- A server shows up to 64 panes across all its logical sessions, up from
  32. Each snapshot covers the whole managed tmux session, so the old limit
  failed every tab on a host with, say, nine four-pane sessions; a 32-pane
  snapshot also exceeded the 128-command queue and failed at 32 itself. The
  error over the limit names the pane count.
- Connecting from **+** to a server whose tabs are reconnecting or red joins
  that server's one attachment (restarting it if stopped) instead of opening
  a second one. So does Reconnect on a tab restored while the SSH config
  could not be read. Creating a session on a server whose attachment must
  be upgraded (read-only, or a larger History) waits for the restarted
  attachment instead of failing; if that attempt fails, the server's error
  says the session was not created.
- A session name that ends in `;` keeps it. On the tmux command line that
  Create and migration use, `build;` became `build`, and with a start
  directory after it the command failed.
- Clicking a pane divider without dragging no longer resizes tmux by a
  column. A divider converts its place to cells from the split's own cell
  count, so pane padding, the gap, and an open Notes editor do not shift it.
- File uploads keep 16 writes in flight instead of waiting for each 32 KiB
  write's reply. With 50 ms added each way in front of a loopback sshd, a
  1.2 MB upload through a jump host took 4.3 s instead of 11.5 s. An upload
  now fails after a minute without progress rather than five minutes in
  total, so a large confirmed upload on a slow link can finish. A cancelled
  upload still removes the files it wrote; one that stalled leaves them in
  the remote temp directory.
- When an upload's paths cannot be pasted, the session says where the files
  went until something replaces the message. A session in the background
  used to announce "Uploaded" and drop the paste if its input queue was full
  or reconnecting; a changed pane said the paths were not pasted, without
  them, for five seconds.
- A wrapped link stops before a list item or a row that steps back out of
  its indentation, so a URL that ends near the margin of a narrow pane no
  longer copies with the next bullet's `-` or `2`.
- A click copies an `http(s)` URL that stops on `/` beside a sidebar, such as
  a cost panel printed to the right of a transcript, joining the path on the
  next row. A path, or a row laid out as a table, keeps to itself.
- A reattach no longer turns a quiet session green when its snapshot saw
  output while attaching, and neither does the redraw a program prints after
  Starcom resizes the client or a pane, splits, zooms, or swaps panes.
- With Notes open, the terminal hides whole rows at its top instead of
  cutting its top row in half. Without Notes, the last row stays on the
  bottom edge as before.
- A long non-ASCII file name no longer crashes the upload progress label.

## v0.3.1

Shared server workspaces, window-based sessions, a vertical session sidebar,
faster terminal rendering, and more responsive input after `v0.3.0`.

### Sessions and navigation

- Starcom now keeps one SSH connection and tmux control client per resolved
  server. Each user-visible session is a named window in that server's managed
  `starcom` tmux session, so many projects no longer create many SSH clients or
  tmux servers. Saved workspaces reopen those windows through the shared server
  connection.
- The resizable vertical sidebar groups sessions under full-width server
  headers, making ownership visible without taking terminal height. Servers can
  be reordered by dragging; the selected session is not forced back into view
  after deliberate scrolling, and the old 16-session limit is gone.
- Connected sessions and servers are green. The host picker includes live
  destinations absent from SSH config, refreshes discovery for a typed host,
  and distinguishes managed windows from yellow non-managed tmux sessions.
  Those sessions can be explicitly migrated into the managed session, moving
  their windows and entering the first one.
- New session, Settings, Notes, refresh/recovery, and Leave controls fit into two
  compact sidebar rows instead of covering terminal contents. Server headers
  normally show latency, replace it with blue input-backlog bars when useful,
  and show a red `WAIT` when an acknowledgment exceeds
  `max(5 × last RTT, 50 ms)`.

### Session management and recovery

- A pane can move into a collision-free new session on the same server. The new
  session opens immediately with its generated name selected for replacement;
  the action is hidden when it would move a session's only pane.
- Rename now stays on the shared control connection, queues correctly behind a
  pane move, and is persisted only after tmux accepts it. Lost rename replies
  reconnect toward the optimistically saved name without sending the command
  twice, and successful replies no longer deadlock the UI mutex.
- Closing the final pane removes its logical session immediately. Other failures
  keep a red saved session until Leave: a reachable server with a missing window
  offers Recreate, while an unreachable server offers Reconnect. Creating the
  first window enters it even if host discovery has not finished.
- Tmux metadata now uses printable quoted names and escape-aware delimiters for
  compatibility with tmux 3.2. Large escaped output notifications have a 4 MiB
  safety bound, avoiding disconnects during large synchronized TUI redraws.

### Responsiveness and terminal UX

- Ordinary key input uses a bounded pipeline of guarded tmux transactions rather
  than waiting for every earlier acknowledgment. Paste, resize, layout, pane
  move, and rename remain ordering barriers, and uncertain input is still never
  retried. Latency hover text breaks slow input down into local queueing, tmux
  acknowledgment, output, and flow-control time.
- Terminal cells now use one small Blade batch per pane rather than many egui
  text meshes and draw calls. In the demo workspace this reduced tessellation
  from 175 primitives and 6,668 vertices to 10 primitives and 972 vertices, and
  the measured UI-plus-tessellation time from about 235 µs to 190 µs per frame
  on x86-64 Linux in a release build.
- Pane chrome no longer polls or displays working directories, while splits
  still inherit the correct source pane directory. Layout reconstruction
  preserves deliberate history position without carrying stale pixel momentum,
  and successful resynchronization clears its warning.
- Per-window Notes provide bounded key/value metadata backed by tmux user
  options. Editing, insertion, and periodic refresh preserve focus, and terminal
  clicks can safely finish a note edit without dropping the same frame's input.
- Hard-wrapped and indented web links copy as one URL, including links split
  immediately after `https://`. Transient copy and status messages remain in the
  terminal area's overlay line instead of moving content or crossing the
  sidebar.

## v0.3.0

Working-folder chrome, mouse and wheel, and reconnect after `v0.2.0`.

- **Working folder.** The selected pane's top bar shows
  `#{pane_current_path}` on the left and split/move/zoom/close on the
  right. Shown on the primary screen while mouse reporting is off.
  Hover for the full path; it updates after `cd`. Splits start in that
  directory.
- **Wheel and mouse.** The wheel sends CSI mouse-wheel bytes when the
  pane reports mouse, and scrolls local history otherwise. Clicks follow
  live DECSET. Status **A** / **K** / **M** mark alternate screen,
  keyboard input, and mouse reporting.
- **Tabs.** A broken connection keeps the frozen view, a red tab, and
  **Exit**. Only **Exit** (or closing the chip) removes a tab. Maximize
  hides on a single pane. Rename confirms on Enter. Opening **+**
  re-reads `~/.ssh/config`.
- **Reconnect and resize.** Immediate after laptop suspend. Snapshot
  waits for the SIGWINCH redraw so wrapped lines stay whole.
- **Input.** Ctrl+Backspace is `C-h`. A wrapped `http(s)` URL copies as
  one destination. DECSET 2026 applies atomically; output holds during
  drag-select.
- **SSH.** Shared Sunset client for configuration, trust, and ProxyJump.
  Pinned for agent-held security keys and OpenSSH RSA host signatures.

Prebuilt Linux, macOS, and Windows artifacts are attached below. Linux and
Windows builds are unsigned; macOS builds are ad-hoc codesigned, not notarized.

Known limitations: MFA, host and user certificates, `ProxyCommand`,
`sk-ecdsa` and file-based SK keys, and reusing one SSH connection across
tabs are not supported. Remote hosts are Linux with stock OpenSSH and
tmux. No performance baselines are published yet.

## v0.2.0

Tabs, mouse, paste, session create, SFTP drops, and an About panel after
`v0.1.2`.

- **Quiet tabs.** A healthy connected tab with no view change for `idle`
  seconds (default 30, 0 off) turns blue. Failed tabs keep the yellow
  reconnecting chip and use light-red title text.
- **Copy.** Finishing a drag, double-click, or triple-click copies immediately,
  clears the highlight, and shows **Copied!** on the status bar for a second.
  The Copy button copies the whole pane. Right-click does not copy.
- **Paste.** Clipboard paste is sent as soon as it is requested. Control
  characters other than tabs and line endings are still rejected.
- **Create.** The typed session name appears in the list at once, and Starcom
  attaches when the host confirms it. The last-used session is saved as a form
  target so startup can resume it.
- **Mouse.** Unmodified left clicks are forwarded when the pane asked for mouse
  reports. Drags, modified clicks, and double/triple clicks stay local
  selection. The wheel already went to the application in that case.
- **File drop.** Up to eight files dropped with a connected pane focused upload
  over SFTP into the remote temp directory, then the remote paths are pasted. A
  status-bar progress bar tracks large files, with a Cancel button. Non-regular
  files are rejected. A file larger than 32 MiB asks Yes/No on the status bar
  instead of being discarded. The upload is a separate, cancellable SSH
  connection, so it cannot stall the tmux control channel. Delayed completion
  remains bound to the original pane generation. Wayland binds `wl_data_device`
  itself and reads bounded URI data off the event thread so the compositor stays
  responsive.
- **About.** The tab strip has an About button on the right. It opens a modal
  with the icon, version, GitHub URL, author, total time Starcom has been
  open, and the workspace `fps` / `idle` settings.
- **Composer.** **+** shows the connection form on the plus chip. A tab is
  registered when you press Connect, so an unused New connection chip cannot
  stick in the strip.
- **Startup workspace.** Saved tabs reconnect to their previous hosts and tmux
  sessions automatically by default; **About** has an opt-out for starting
  fresh. The last selected pane and window are restored when they still exist;
  missing or moved panes fall back to a valid visible view. Repeated native
  shutdown callbacks no longer overwrite the saved workspace with the
  already-cleared in-memory tab list.
- **Move pane.** Arrow buttons swap the focused pane with its neighbor.
- **Rename session.** Double-click a connected tab to rename the tmux session.
  The new name is saved immediately so a restart reconnects to it. A rename
  does not rebuild every pane. A rejected name restores the previous one.
- **Zoom scroll.** Maximizing or restoring a pane keeps the local history
  viewport, including when you were following the live tip. A copied offset
  no longer overscrolls or unsticks the tip. Typing and paste jump local
  history back to the live tip. Clicking an OSC 8 hyperlink copies its target
  to the clipboard, since the URL is a cell attribute and not selectable text.
- **OpenTUI frames.** Remote output stays pending until the terminal is
  painted, and a deferred remote wake is forced once the fps interval
  elapses, so an erase-then-redraw (OpenCode and similar) cannot leave a
  blank middle on screen.
- **Terminal polish.** Zoomed panes show a distinct restore icon. Activity uses
  a fixed-size three-dot pulse instead of spinning or shape-shifting glyphs.
  Shift-Enter and Shift-Backspace fall back to Enter and BSpace instead of
  allowing `S-Enter` or `S-BSpace` to appear as literal input. The wheel is
  never a tmux key name (`WheelUp` was typed as text). Shift+wheel always
  scrolls local history. Alternate-screen mouse apps get CSI wheel bytes;
  other application panes get tmux Up/Down; otherwise local history. One
  mouse notch is one remote tick. Dragging pane contents selects; the
  scrollbar still scrolls. The status pulse advances only when the
  selected terminal changes or scrolls; hidden-tab output no longer repaints
  an unchanged selected terminal. Move arrows account for tmux's separator
  cell. Typing `exit` in the last pane closes the tab instead of leaving a
  gray frozen view.
- **History.** The default local history depth is 1000 lines, matching the
  snapshot cap.
- **Sunset.** Pinned to `navigato-rs/sunset` `c245252`, which includes the
  sans-io SFTP client used for drops.

Prebuilt Linux, macOS, and Windows artifacts are attached below. Linux and
Windows builds are unsigned; macOS builds are ad-hoc codesigned, not notarized.

Known limitations: MFA, host and user certificates, `ProxyJump`, `ProxyCommand`,
`sk-ecdsa` and file-based SK keys, and reusing one SSH connection across tabs
are not supported. Remote hosts are Linux with stock OpenSSH and tmux. No
performance baselines are published yet.

## v0.1.2

Terminal viewport and tab chrome after `v0.1.1`.

- **History stays where you left it.** Scrolling up no longer follows new
  output. The live tip is the last screen of the buffer, not past it, so a
  new attach is not a blank pane. A dropped connection keeps that last view
  on screen (dimmed) while it retries.
- **Tabs.** Hover lightens a chip without changing the strip height. Color
  still tracks connected, connecting, and failed.
- **Status.** The focused pane's size sits next to Exit. A copy notice
  replaces the hint for a moment. Idle polls do not wake the GUI unless the
  screen changed.

Prebuilt Linux, macOS, and Windows artifacts are attached below. Linux and
Windows builds are unsigned; macOS builds are ad-hoc codesigned, not notarized.

Known limitations: MFA, host and user certificates, `ProxyJump`, `ProxyCommand`,
`sk-ecdsa` and file-based SK keys, and reusing one SSH connection across tabs
are not supported. Remote hosts are Linux with stock OpenSSH and tmux. No
performance baselines are published yet.

## v0.1.1

Identities, hardware keys, install, and the terminal workspace after `v0.1.0`.

- **Identities, then the agent.** Files from the profile (or OpenSSH's default
  `id_ed25519` / `id_ecdsa` / `id_rsa` when none are set) are offered in order,
  then the local agent unless `IdentitiesOnly` is set. There is no
  agent-versus-key radio. A missing `User` is the local account. `HostKeyAlias`
  is the known-hosts lookup name; TCP still uses `HostName`. Encrypted files and
  unsupported agent algorithms are named in the error (`the SSH agent holds 3
  keys, 1 unsupported (sk-ecdsa-…)`).
- **Agent-held `sk-ssh-ed25519`.** Hardware keys in the local agent are offered;
  signing stays in the authenticator. `sk-ecdsa` and file-based SK keys are not.
- **Saved workspace.** Restored tabs re-read identity policy and blockers from
  `~/.ssh/config`. An unreadable `workspace.conf` is a system dialog before the
  window opens: clear the file, or exit and leave it. Tmux session names are
  not persisted; the host is listed when you pick it.
- **Desktop.** Maximize is tmux zoom and keeps focus. Exit, or typing `exit` in
  the last shell, returns to the form and names the tab **New connection**.
  Tabs are smaller and color-coded: green connected, yellow connecting or
  reconnecting, red failed. Drag a tab to reorder without dropping the pane's
  keyboard focus; switching tabs restores it. Connect shows **Connecting…**
  with a spinner. A reconnecting session paints the last view slightly dimmed.
  Create a session in a field beside the session list, not a dialog. Right-click
  copies the selection or the whole pane. Divider drags always resize tmux.
  After keys or wheel, remote echo runs at 20 fps for a short time. The idle
  paint rate is `fps` in `workspace.conf` (`etc/workspace.conf.example`);
  polls that do not change the screen do not wake the GUI. Hovering a tab
  lightens it without changing the strip height. Scrolling up in history stays
  on those lines while new output arrives; the live tip still follows. The
  status line shows the focused pane's size, and a copy notice replaces the
  hint for a moment. The selected pane is the widget with keyboard focus;
  arrows, Tab, and Escape stay with that field or pane instead of walking to
  other buttons.
- **Install.** `make install` does not assume GNU `install -D`. On macOS it
  writes `~/Applications/Starcom.app`. macOS/Windows icons use a full PNG
  family for `cargo-bundle --bin`.

Prebuilt Linux, macOS, and Windows artifacts are attached below. Linux and
Windows builds are unsigned; macOS builds are ad-hoc codesigned, not notarized.

Known limitations: MFA, host and user certificates, `ProxyJump`, `ProxyCommand`,
`sk-ecdsa` and file-based SK keys, and reusing one SSH connection across tabs
are not supported. Remote hosts are Linux with stock OpenSSH and tmux. No
performance baselines are published yet.

## v0.1.0

First release. Starcom attaches to existing remote tmux sessions over its own
embedded SSH client and draws them in a native window.

- **Attach, don't replace.** Uses tmux control mode (`tmux -N -C`) against a
  stock remote tmux. Starcom never starts a tmux server implicitly, never
  modifies global tmux settings, and leaves the ordinary `tmux` client usable
  as a fallback. Closing a tab or the window detaches; remote jobs keep running.
- **Embedded SSH.** Sunset plus RustCrypto — no OpenSSL, libssh2, ring, AWS-LC,
  or `ssh` subprocess. Strict known-hosts verification with exact,
  port-qualified, and hashed entries; unknown or changed keys always fail.
  Ed25519, RSA/SHA-256, and ECDSA P-256 keys, and Unix and Windows OpenSSH
  agents. Hardware-backed `sk-*` keys are not offered.
- **`~/.ssh/config` reading, without executing anything.** `Host` patterns,
  `HostName`, `User`, `Port`, `IdentityFile`, `IdentitiesOnly`,
  `UserKnownHostsFile`, and bounded `Include`. Directives that cannot be
  honoured exactly are shown as blockers rather than bypassed. Multiple
  `IdentityFile` entries are a blocker in this release.
- **Authentication.** The form chooses an SSH agent or a key file. Encrypted
  files need `ssh-add`.
- **Automatic reconnection, for transport loss only.** Authentication,
  host-key, missing-session, server-exit, and detach failures stop and wait.
  Nothing typed while offline is queued, and no uncertain input is replayed.
  A sleeping laptop or a black-holed control stream is treated as transport
  loss, not as a protocol fault.
- **Session discovery and creation.** Listing uses `tmux -N` and cannot bring a
  server into existence. Creating a session is only reachable from an explicit
  confirmation.
- **Saved tabs.** Destinations and preferences persist; credentials, host-key
  material, and terminal contents never do. Restoring a workspace opens forms,
  not connections.
- **Desktop client.** Blade/egui rendering of Alacritty's terminal model, panes
  and tabs, mouse selection, scrollback, paste confirmation, and draggable pane
  dividers. Remote resizing is opt-in.

Prebuilt Linux, macOS, and Windows artifacts were attached to the GitHub
Release. Linux and Windows builds are unsigned; macOS builds are ad-hoc
codesigned, not notarized.
