# Host workspaces and logical sessions

Status: implemented after v0.3. Isolated-fixture coverage for every sizing and
ordinary-client edge case remains open.

## Decision

Starcom should present a **session** as its own named, persistent workspace while
implementing that session as one tmux window. All Starcom sessions on one server
belong to one managed tmux session, named `starcom` by default, and use one SSH
connection and one tmux control client while any of them are open locally.

```text
Starcom server workspace
  one resolved SSH route and authenticated transport
    one `tmux -N -C attach-session -t =starcom` control client
      tmux window "api"       -> Starcom tab "api"
      tmux window "frontend"  -> Starcom tab "frontend"
      tmux window "release"   -> Starcom tab "release"
```

The managed tmux session is an implementation detail, but not a secret. Errors,
advanced configuration, and fallback instructions may name it. A user must still
be able to run `tmux attach-session -t =starcom` from an ordinary terminal.

The default belongs on the user's normal tmux server rather than a dedicated
socket. A dedicated socket would isolate Starcom but would also start another
tmux server process and make fallback/discovery less obvious. The advanced socket
setting remains supported. A configurable managed-session name can follow when a
real collision or multi-workspace use case requires it; changing it is not needed
to establish the ownership model.

## Why this is preferable

The v0.3 model owns one SSH connection and one remote tmux **client** process per
Starcom tab. Those clients normally attach to different sessions on the same
existing tmux server; Starcom does not normally create one tmux server process per
tab. Ten tabs can therefore mean ten SSH connections, ten sshd children, and ten
tmux control clients even though they are one conceptual server workspace.

A single control client already receives pane output for every window in its
attached session. The target model removes the redundant persistent transports
and remote clients, shares one coherent reconnect epoch per server, and matches
the UI: the user manages named workspaces, not SSH or tmux attachment objects.

Pooling several independent control channels onto one Sunset connection is not
the primary solution. It would remove TCP connections but retain a remote tmux
client per tab, duplicate snapshots, and give one transport a host-wide failure
blast radius without giving Starcom a host-wide owner. Sunset currently consumes
a connection into one exec/subsystem channel. It need not change for the first
host-workspace implementation.

## Ownership and identity

A server workspace is keyed by the fully resolved route, not only by the label in
the tab or by a hostname. The key includes destination host, user, port, jump
route, host-key policy, authentication policy, and tmux socket. Connections with
different security or routing semantics must never be merged merely because they
end at the same address.

The server workspace owns:

- the SSH/control worker, cancellation wake, reconnect schedule, and connection
  epoch;
- the tmux server/session identity and the single reconstructed view containing
  all managed windows;
- the set of logical tabs currently open in Starcom;
- shared client geometry and remote-resize consent.

A logical tab owns:

- a unique tmux window name plus the last observed window ID;
- selected pane, local history position, selection, and transient UI state;
- its activity/quiet marker and ordering in the local server group.

Window IDs are authoritative within a live tmux server. The saved name is the
resume target. On reconnect, Starcom validates the saved ID and name against a
fresh snapshot. A different server/session identity is a replacement: the
saved window and pane ids are dropped, because a restarted server numbers
windows from `@0` again, and the tab follows its unique name. The identity is
saved with the ids, so this also holds across a Starcom restart. Recreate,
or a first attach with no saved window id, follows a unique name onto a new
window id. A tab that already has a window id keeps it after that window
disappears; Recreate is then the path onto a new window with that name. Tmux
permits duplicate window names; Starcom refuses to create or rename into a
collision. A duplicate that already exists on the host stays addressable by
window ID so the rest of the workspace keeps its attachment.

## Lifecycle

Selecting a server follows one of three paths:

1. If its server workspace is already live, list windows from its current view;
   no SSH operation is needed.
2. If the managed tmux session exists, attach one control client and list its
   windows through that client.
3. If it does not exist, show an empty list and what Starcom recorded on that
   server. Only an explicit **Create** action may create the managed tmux
   session and its first window, by default restoring the recorded windows
   with it, after which Starcom attaches normally.

Further **Create** actions issue `new-window` through the existing control client.
Rename issues `rename-window`. Closing a Starcom tab removes only that local view;
it does not kill the tmux window or its jobs. Closing the last local tab detaches
the host control client. A separate, confirmed action may eventually delete a
remote session/window; the local leave action must not acquire that meaning.

The composer lists all managed windows and marks names already open in this local
workspace green and unavailable, preventing duplicate logical tabs. An ordinary
tmux client may still attach to the managed session as a fallback; its presence
does not make every window unavailable.

Existing arbitrary tmux sessions do not silently disappear. Workspace format v3
marks new tabs as managed windows; obsolete v1/v2 records are ignored rather
than restored as independent runtime attachments or used to preselect a host.
Discovery lists every live non-managed session uniformly. **Migrate** assigns
deterministic unique names, links its windows into the managed session, verifies the stable
window IDs, and only then unlinks the source. This makes an interrupted link
stage retryable without risking the panes. The final unlink closes the now-empty
source session. Grouped sessions are refused, and session-level options or
environment are explicitly outside the window migration.

## Correctness implications

- A transport loss freezes and reconnects every tab on that server together.
  The UI should report one server-level failure rather than N independent retry
  countdowns.
- Every input action remains bound to the host epoch, reconstructed generation,
  window, and pane. No action captured in one logical tab may be redirected to
  another window after a rename, move, reconnect, or replacement.
- One control client size applies to the managed workspace. This matches one
  visible application viewport, but switching tabs and remote-resize consent
  need explicit tests with ordinary tmux clients attached.
- History depth becomes a server-workspace policy. The first implementation may
  use the maximum requested depth across its tabs, within the existing bounds.
- Snapshot and pane budgets currently apply per attached tmux session. They will
  become per server workspace and must be measured against 5–10 windows before
  defaults are changed.
- SFTP uploads may continue to use short-lived SSH connections. They are bounded
  and transient; sharing them is a later Sunset channel-multiplexing improvement,
  not a prerequisite for eliminating persistent per-tab connections.

## Implementation order

1. Add window names and stable window identity to snapshots and reconnect tests.
2. Introduce a server-workspace owner and make multiple logical tabs share one
   in-memory view without sharing mutable per-tab selection state.
3. Change discovery/create/rename from tmux sessions to windows under the managed
   session, keeping creation explicit and exact-targeted.
4. Group saved tabs by resolved server key during restore and reconnect once per
   group. Migrate or explicitly reject ambiguous non-managed sessions.
5. Add isolated SSH/tmux fixtures for duplicate names, window replacement,
   last-tab detach, multi-window output, transport loss, sizing, and fallback.
6. Only then consider reusable Sunset connections for transient SFTP or other
   independent channels.
