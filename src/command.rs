use std::fmt;

use crate::input;

/// Small requests keep the control channel responsive. Paste batching is a
/// separate operation; callers must not silently truncate a larger input.
pub const MAX_INPUT_BYTES: usize = 1024;

/// One complete control-mode command, including its terminating newline.
/// There is intentionally no constructor accepting arbitrary command text.
#[derive(Clone)]
pub struct Command(String);

impl Command {
    /// Encode raw terminal key bytes, not tmux key names or command syntax.
    /// This does not add bracketed-paste markers or implement mouse encoding.
    pub fn send_bytes(pane: tmuxctl::PaneId, bytes: &[u8]) -> Result<Self, InputSizeError> {
        if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
            return Err(InputSizeError);
        }
        let mut line = format!("send-keys -H -t {pane}");
        for byte in bytes {
            line.push(' ');
            line.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
            line.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
        }
        line.push('\n');
        Ok(Self(line))
    }

    pub fn send_key(
        pane: tmuxctl::PaneId,
        key: input::Key,
        modifiers: input::Modifiers,
    ) -> Result<Self, input::Error> {
        Ok(Self(format!(
            "send-keys -t {pane} {}\n",
            key.name(modifiers)?
        )))
    }

    /// Set this control client's size so pane cell counts match the GUI.
    pub fn client_size(size: crate::core::Size) -> Self {
        Self(format!(
            "refresh-client -C {}x{}\n",
            size.columns(),
            size.rows()
        ))
    }

    pub fn split_pane(
        pane: tmuxctl::PaneId,
        axis: input::Axis,
        current_path: &str,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !current_path.is_empty()
                && current_path.len() <= 4096
                && !current_path.chars().any(char::is_control),
            "pane working directory cannot be placed in a tmux command"
        );
        let current_path = tmux_quote(current_path)?;
        Ok(Self(format!(
            "split-window {} -c {current_path} -t {pane}\n",
            match axis {
                input::Axis::Columns => "-h",
                input::Axis::Rows => "-v",
            }
        )))
    }

    pub fn kill_pane(pane: tmuxctl::PaneId) -> Self {
        Self(format!("kill-pane -t {pane}\n"))
    }

    pub fn kill_window(window: tmuxctl::WindowId) -> Self {
        Self(format!("kill-window -t {window}\n"))
    }

    pub fn zoom_pane(pane: tmuxctl::PaneId) -> Self {
        Self(format!("resize-pane -Z -t {pane}\n"))
    }

    pub fn select_pane(pane: tmuxctl::PaneId) -> Self {
        Self(format!("select-pane -t {pane}\n"))
    }

    pub fn swap_pane(src: tmuxctl::PaneId, dst: tmuxctl::PaneId) -> Self {
        Self(format!("swap-pane -s {src} -t {dst}\n"))
    }

    pub fn break_pane(pane: tmuxctl::PaneId, name: &crate::core::SessionName) -> Self {
        let quoted = name_quote(name.as_str()).expect("SessionName is shell-quotable");
        Self(format!(
            "break-pane -d -P -F '#{{window_id}}|#{{q:window_name}}' -n {quoted} -s {pane}\n"
        ))
    }

    pub fn new_window(name: &crate::core::SessionName) -> Self {
        let quoted = name_quote(name.as_str()).expect("SessionName is shell-quotable");
        Self(format!(
            "new-window -d -P -F '#{{window_id}}|#{{q:window_name}}' -n {quoted}\n"
        ))
    }

    pub fn rename_window(window: tmuxctl::WindowId, name: &crate::core::SessionName) -> Self {
        let quoted = name_quote(name.as_str()).expect("SessionName is shell-quotable");
        Self(format!("rename-window -t {window} {quoted}\n"))
    }

    pub fn set_window_option(window: tmuxctl::WindowId, option: &crate::core::UserOption) -> Self {
        let name = tmux_quote(option.name.as_str()).expect("UserOptionName is tmux-quotable");
        let value = tmux_quote(&option.value).expect("UserOption is tmux-quotable");
        Self(format!("set-option -w -t {window} -- {name} {value}\n"))
    }

    pub fn unset_window_option(
        window: tmuxctl::WindowId,
        name: &crate::core::UserOptionName,
    ) -> Self {
        let name = tmux_quote(name.as_str()).expect("UserOptionName is tmux-quotable");
        Self(format!("set-option -wu -t {window} -- {name}\n"))
    }

    /// One axis only. The window's total size comes from `client_size`.
    pub fn resize_axis(pane: tmuxctl::PaneId, resize: input::Resize) -> Result<Self, input::Error> {
        input::Action::Resize(resize).validate()?;
        let axis = match resize.axis {
            input::Axis::Columns => "-x",
            input::Axis::Rows => "-y",
        };
        Ok(Self(format!(
            "resize-pane -t {pane} {axis} {}\n",
            resize.cells
        )))
    }

    /// A single synchronous command list creates a private named buffer, appends
    /// bounded octal-quoted chunks, and pastes/deletes it. Never -w: the remote
    /// clipboard and the user's automatically named paste buffers are untouched.
    pub(crate) fn paste(pane: tmuxctl::PaneId, paste: &input::Paste, buffer: &str) -> Vec<Self> {
        let mut commands = Self::set_buffer(buffer, paste.as_str().as_bytes());
        commands.push(Self(format!("paste-buffer -d -p -b {buffer} -t {pane}\n")));
        commands
    }

    /// Fill a private named buffer with bounded octal-quoted chunks.
    fn set_buffer(buffer: &str, data: &[u8]) -> Vec<Self> {
        assert!(!buffer.is_empty() && buffer.len() <= 128);
        assert!(
            buffer
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        );
        let mut commands = Vec::new();
        for (index, chunk) in data.chunks(768).enumerate() {
            let append = if index == 0 { "" } else { "-a " };
            // `set-buffer` parses option-looking buffer contents even when the
            // argument was quoted. End option parsing before the octal data so
            // a paste beginning with `-` or `--` remains clipboard data.
            let mut line = format!("set-buffer {append}-b {buffer} -- \"");
            for &byte in chunk {
                line.push('\\');
                line.push(char::from(b'0' + (byte >> 6)));
                line.push(char::from(b'0' + (byte >> 3 & 7)));
                line.push(char::from(b'0' + (byte & 7)));
            }
            line.push_str("\"\n");
            commands.push(Self(line));
        }
        commands
    }

    /// Write the saved-sessions record to `~/.local/state/starcom/<file>` on
    /// the server, through tmux: the content goes into a private buffer, and a
    /// background `run-shell` saves it with a nested `tmux` client (which finds
    /// this server through `$TMUX`), replaces the file atomically, and marks
    /// the managed session with `mark` once the file is in place. The script
    /// prints nothing and exits 0, because tmux would put any output or failure
    /// message on the control stream outside a reply. The last save of a
    /// different tmux server is kept once as `<file>.prev`.
    ///
    /// Every interpolated value is checked to be digits, letters, or `-`.
    #[cfg(feature = "gui")]
    pub(crate) fn save_sessions(
        buffer: &str,
        data: &[u8],
        file: &str,
        instance: &str,
        mark: &str,
    ) -> Vec<Self> {
        let plain = |text: &str| {
            !text.is_empty()
                && text.len() <= 128
                && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        assert!(plain(file) && plain(mark));
        assert!(plain(instance) && instance.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
        let mut commands = Self::set_buffer(buffer, data);
        commands.push(Self(format!(
            "run-shell -b 'umask 077; d=\"$HOME/.local/state/starcom\"; f=\"$d/{file}\"; \
             t=\"$f.$$\"; {{ mkdir -p \"$d\" && tmux save-buffer -b {buffer} \"$t\" && \
             {{ [ ! -f \"$f\" ] || grep -qx \"instance {instance}\" \"$f\" || \
             mv -f \"$f\" \"$f.prev\"; }} && mv -f \"$t\" \"$f\" && \
             tmux set-option -t \"=starcom:\" @starcom-saved {mark}; }} >/dev/null 2>&1; \
             rm -f \"$t\" >/dev/null 2>&1; tmux delete-buffer -b {buffer} >/dev/null 2>&1; \
             exit 0'\n"
        )));
        commands
    }

    /// The mark the last completed save left on the managed session.
    #[cfg(feature = "gui")]
    pub(crate) fn saved_mark() -> Self {
        Self("show-options -qv -t =starcom: @starcom-saved\n".to_owned())
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A window, session name, or start directory written by `new-session -s`, `new-window -n`,
/// `break-pane -n`, `rename-window`, or `rename-session`. tmux expands formats
/// in those names, so `#H` would become the host name and `#(…)` would run a
/// command on the server; doubling every `#` keeps the name literal. A `-t`
/// target is not expanded and takes the plain [`shell_quote`]. `-c` expands
/// formats too (`-c '#{pane_current_path}'` is the usual idiom).
pub(crate) fn name_quote(name: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        name.len() <= 4096,
        "value cannot be placed in a remote command"
    );
    shell_quote(&name.replace('#', "##"))
}

/// Quote one value for the remote POSIX shell that runs the exec command.
/// Rejects control characters outright rather than trying to encode them.
pub(crate) fn shell_quote(value: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control),
        "value cannot be placed in a remote command"
    );
    tmux_quote(value)
}

fn tmux_quote(value: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        value.len() <= crate::core::MAX_USER_OPTION_VALUE && !value.chars().any(char::is_control),
        "value cannot be placed in a tmux command"
    );
    Ok(format!("'{}'", value.replace('\'', "'\"'\"'")))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSizeError;

impl fmt::Display for InputSizeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "input must contain 1..={MAX_INPUT_BYTES} bytes")
    }
}

impl std::error::Error for InputSizeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_hex_not_command_syntax() {
        let command = Command::send_bytes(tmuxctl::PaneId(7), b"a;\n\x00\xff").unwrap();
        assert_eq!(command.as_str(), "send-keys -H -t %7 61 3b 0a 00 ff\n");
        assert_eq!(
            Command::client_size(crate::core::Size::new(120, 40).unwrap()).as_str(),
            "refresh-client -C 120x40\n"
        );
        assert_eq!(
            Command::split_pane(tmuxctl::PaneId(3), input::Axis::Columns, "/work/it's")
                .unwrap()
                .as_str(),
            "split-window -h -c '/work/it'\"'\"'s' -t %3\n"
        );
        assert_eq!(
            Command::split_pane(tmuxctl::PaneId(3), input::Axis::Rows, "/work")
                .unwrap()
                .as_str(),
            "split-window -v -c '/work' -t %3\n"
        );
        assert_eq!(
            Command::kill_pane(tmuxctl::PaneId(3)).as_str(),
            "kill-pane -t %3\n"
        );
        assert_eq!(
            Command::zoom_pane(tmuxctl::PaneId(3)).as_str(),
            "resize-pane -Z -t %3\n"
        );
        assert_eq!(
            Command::select_pane(tmuxctl::PaneId(3)).as_str(),
            "select-pane -t %3\n"
        );
        assert_eq!(
            Command::swap_pane(tmuxctl::PaneId(3), tmuxctl::PaneId(5)).as_str(),
            "swap-pane -s %3 -t %5\n"
        );
        let option = crate::core::UserOption::new(
            crate::core::UserOptionName::new("project").unwrap(),
            "it's active; $(false)".into(),
        )
        .unwrap();
        assert_eq!(
            Command::set_window_option(tmuxctl::WindowId(5), &option).as_str(),
            "set-option -w -t @5 -- '@project' 'it'\"'\"'s active; $(false)'\n"
        );
        assert_eq!(
            Command::unset_window_option(tmuxctl::WindowId(5), &option.name).as_str(),
            "set-option -wu -t @5 -- '@project'\n"
        );
        assert_eq!(
            command.as_bytes().iter().filter(|&&b| b == b'\n').count(),
            1
        );
    }

    #[test]
    fn shell_quoting_neutralizes_metacharacters_and_rejects_controls() {
        assert_eq!(
            shell_quote("work's; $(id)").unwrap(),
            "'work'\"'\"'s; $(id)'"
        );
        assert_eq!(shell_quote("/tmp/a b").unwrap(), "'/tmp/a b'");
        for bad in ["", "a\nb", "a\0b", "a\u{1b}b"] {
            assert!(shell_quote(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn names_stay_literal_where_tmux_expands_formats() {
        // tmux 3.8 turned `-n 'fix #Hotfix'` into the host name plus "otfix",
        // dropped a lone trailing `#`, and runs `#(…)`.
        let name = crate::core::SessionName::new("fix #Hotfix #(id) #").unwrap();
        assert_eq!(
            Command::new_window(&name).as_str(),
            "new-window -d -P -F '#{window_id}|#{q:window_name}' -n 'fix ##Hotfix ##(id) ##'\n"
        );
        assert_eq!(
            Command::rename_window(tmuxctl::WindowId(3), &name).as_str(),
            "rename-window -t @3 'fix ##Hotfix ##(id) ##'\n"
        );
        assert!(
            Command::break_pane(tmuxctl::PaneId(1), &name)
                .as_str()
                .contains("-n 'fix ##Hotfix ##(id) ##'")
        );
    }

    #[test]
    #[cfg(feature = "gui")]
    fn a_save_is_one_silent_background_script() {
        let commands = Command::save_sessions(
            "starcom-abc-save",
            "starcom-sessions 1\n".repeat(60).as_bytes(),
            "sessions",
            "4242-0-1765400000",
            "00ff00ff00ff00ff",
        );
        assert_eq!(commands.len(), 3, "two 768-byte chunks and the script");
        assert!(
            commands[0]
                .as_str()
                .starts_with("set-buffer -b starcom-abc-save -- \"")
        );
        assert!(
            commands[1]
                .as_str()
                .starts_with("set-buffer -a -b starcom-abc-save -- \"")
        );
        let script = commands[2].as_str();
        if let Ok(path) = std::env::var("STARCOM_DUMP_SAVE_SCRIPT") {
            let all: String = commands.iter().map(Command::as_str).collect();
            std::fs::write(path, all).unwrap();
        }
        assert!(script.starts_with("run-shell -b '") && script.ends_with("exit 0'\n"));
        // One control line inside tmux's single quotes, with nothing that tmux
        // format expansion would touch.
        assert_eq!(script.matches('\n').count(), 1);
        assert_eq!(script.matches('\'').count(), 2);
        assert!(!script.contains('#'));
        assert!(script.len() < 4096);
        assert!(script.contains("@starcom-saved 00ff00ff00ff00ff;"));
    }

    #[test]
    fn input_is_never_silently_truncated() {
        assert!(Command::send_bytes(tmuxctl::PaneId(0), &[]).is_err());
        assert!(Command::send_bytes(tmuxctl::PaneId(0), &[0; MAX_INPUT_BYTES + 1]).is_err());
        assert!(Command::send_bytes(tmuxctl::PaneId(0), &[0; MAX_INPUT_BYTES]).is_ok());
    }

    #[test]
    fn option_looking_paste_is_data_not_set_buffer_flags() {
        let paste = input::Paste::new("--no-version-check --store-token").unwrap();
        let commands = Command::paste(tmuxctl::PaneId(7), &paste, "starcom-test-1");
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands[0].as_str(),
            "set-buffer -b starcom-test-1 -- \"\\055\\055\\156\\157\\055\\166\\145\\162\\163\\151\\157\\156\\055\\143\\150\\145\\143\\153\\040\\055\\055\\163\\164\\157\\162\\145\\055\\164\\157\\153\\145\\156\"\n"
        );
        assert_eq!(
            commands[1].as_str(),
            "paste-buffer -d -p -b starcom-test-1 -t %7\n"
        );
    }
}
