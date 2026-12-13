//! Short-lived SFTP uploads on their own SSH connection.
//!
//! File drops use this instead of the tmux control channel: the control worker
//! stays attached, and a refused or slow transfer cannot stall the session.
//! The protocol is Sunset's sans-io SFTP client driven from the same polling
//! loop as exec.

use std::{fs, io, path, time};

use anyhow::Context;

use crate::ssh;

const MAX_FILES: usize = 8;
/// Files larger than this need an explicit Yes in the transient status overlay.
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_NAME: usize = 255;
/// Writes in flight at once. One at a time made throughput one 32 KiB write
/// per round trip (320 KiB/s at 100 ms).
const WRITE_WINDOW: usize = 16;
/// A transfer fails after this long without an acknowledged step, however
/// long the whole upload takes.
const STALL_TIMEOUT: time::Duration = time::Duration::from_secs(60);
/// Removing partial uploads gets its own short deadline: the failure that
/// caused it may have been the stall deadline itself.
const CLEANUP_TIMEOUT: time::Duration = time::Duration::from_secs(10);
/// Replies read ahead while a request waits to be sent. A full write window
/// is 16 short status replies; anything past this is not an SFTP server.
const MAX_READ_AHEAD: usize = 256 * 1024;

/// Bytes written so far for the file currently being uploaded.
pub struct Progress<'a> {
    pub name: &'a str,
    pub done: u64,
    pub total: u64,
}

/// Upload local files into the remote temp directory (`realpath("/tmp")`)
/// under unique `starcom-…` names, and return those absolute paths in the
/// same order. `on_progress` is called as each write lands.
pub fn put_files(
    options: &ssh::Options,
    files: &[path::PathBuf],
    on_progress: impl FnMut(Progress<'_>),
) -> anyhow::Result<Vec<String>> {
    put_files_while(options, files, || true, Some(MAX_FILE_BYTES), on_progress)
}

/// Cancellable form used by the desktop. `keep_going` is checked before any
/// connection and between bounded SFTP writes. `max_bytes` is `None` after the
/// user confirmed an oversize drop.
pub(crate) fn put_files_while(
    options: &ssh::Options,
    files: &[path::PathBuf],
    mut keep_going: impl FnMut() -> bool,
    max_bytes: Option<u64>,
    mut on_progress: impl FnMut(Progress<'_>),
) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(!files.is_empty(), "no files to upload");
    anyhow::ensure!(
        files.len() <= MAX_FILES,
        "drop at most {MAX_FILES} files at a time"
    );
    let stamp = time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros())
        .unwrap_or(0);
    let mut prepared = Vec::new();
    for (index, file) in files.iter().enumerate() {
        ensure_running(&mut keep_going)?;
        let name = remote_file_name(file).with_context(|| format!("{}", file.display()))?;
        let remote_name = unique_remote_name(&name, stamp, index)?;
        let meta = fs::metadata(file).with_context(|| format!("stat {}", file.display()))?;
        anyhow::ensure!(
            meta.is_file(),
            "{name} is not a regular file; drop files only"
        );
        ensure_file_size(meta.len(), max_bytes, &name)?;
        prepared.push((file.clone(), remote_name, name, meta.len()));
    }

    let mut options = options.clone();
    options.timeout = options.timeout.max(time::Duration::from_secs(30));
    ensure_running(&mut keep_going)?;
    // Connecting has its own per-operation timeout; the stall deadline starts
    // with the SFTP session.
    let channel = ssh::Connection::connect(&options)?.subsystem("sftp")?;
    let mut session = Session::new(channel, time::Instant::now() + STALL_TIMEOUT);

    session
        .sftp
        .init()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    session.send(&[])?;
    match session.event()? {
        Event::Version => {}
        other => anyhow::bail!("SFTP handshake: unexpected {other}"),
    }

    session
        .sftp
        .realpath("/tmp")
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    session.send(&[])?;
    let dir = session.realpath()?;
    anyhow::ensure!(
        dir.starts_with('/') && dir.len() <= 1024 && !dir.chars().any(char::is_control),
        "SFTP temp path is unusable"
    );

    let mut remote = Vec::new();
    let upload = (|| -> anyhow::Result<()> {
        for (file, dest_name, name, total) in prepared {
            ensure_running(&mut keep_going)?;
            let dest = join_remote(&dir, &dest_name);
            anyhow::ensure!(
                dest.len() <= 1024,
                "{name}: remote path exceeds SFTP path limit"
            );
            on_progress(Progress {
                name: &name,
                done: 0,
                total,
            });
            session.put(&file, &dest, total, &mut keep_going, |done| {
                on_progress(Progress {
                    name: &name,
                    done,
                    total,
                });
            })?;
            remote.push(dest);
        }
        Ok(())
    })();
    if let Err(error) = upload {
        // The UI pastes an entire batch or none of it. Best-effort removal
        // avoids leaving earlier files behind when a later file fails, while
        // the session can still take a request: after a stall or a request
        // left half sent, the files stay where they are.
        session.deadline = time::Instant::now() + CLEANUP_TIMEOUT;
        for path in remote.iter().rev() {
            if !session.idle() {
                break;
            }
            let _ = session.remove(path);
        }
        return Err(error);
    }
    Ok(remote)
}

fn ensure_running(keep_going: &mut impl FnMut() -> bool) -> anyhow::Result<()> {
    anyhow::ensure!(keep_going(), "SFTP upload cancelled");
    Ok(())
}

fn ensure_file_size(len: u64, max_bytes: Option<u64>, name: &str) -> anyhow::Result<()> {
    if let Some(max) = max_bytes {
        anyhow::ensure!(
            len <= max,
            "{name} is larger than {} MiB",
            max / (1024 * 1024)
        );
    }
    Ok(())
}

/// Status-overlay copy when at least one dropped file is over `MAX_FILE_BYTES`.
pub(crate) fn oversize_notice(files: &[(String, u64)]) -> Option<String> {
    if !files.iter().any(|(_, n)| *n > MAX_FILE_BYTES) {
        return None;
    }
    let limit = MAX_FILE_BYTES / (1024 * 1024);
    if files.len() == 1 {
        let (name, bytes) = &files[0];
        Some(format!(
            "{name} is {:.0} MiB (limit {limit} MiB). Upload anyway?",
            *bytes as f64 / (1024.0 * 1024.0)
        ))
    } else {
        let total: u64 = files.iter().map(|(_, n)| *n).sum();
        Some(format!(
            "{} files, {:.0} MiB total (limit {limit} MiB each). Upload anyway?",
            files.len(),
            total as f64 / (1024.0 * 1024.0)
        ))
    }
}

/// File name used on the host. Rejects path separators so a drop cannot
/// choose a remote directory.
pub(crate) fn remote_file_name(path: &path::Path) -> anyhow::Result<String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("file name is missing or not UTF-8")?;
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= MAX_NAME
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.contains('\\')
            && !name.chars().any(char::is_control),
        "file name {name:?} cannot be uploaded"
    );
    Ok(name.to_owned())
}

fn unique_remote_name(name: &str, stamp: u128, index: usize) -> anyhow::Result<String> {
    let prefix = format!("starcom-{stamp}-{index}-");
    anyhow::ensure!(
        prefix.len() < MAX_NAME,
        "file name {name:?} cannot be uploaded"
    );
    let mut rest = name.to_owned();
    while prefix.len() + rest.len() > MAX_NAME {
        rest.pop();
    }
    anyhow::ensure!(!rest.is_empty(), "file name {name:?} cannot be uploaded");
    Ok(format!("{prefix}{rest}"))
}

fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn blocked(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Writes sent and not yet answered. A server may answer them out of order,
/// so each reply is matched by its request id.
#[derive(Default)]
struct Writes {
    in_flight: Vec<(u32, u64)>,
    acknowledged: u64,
}

impl Writes {
    fn sent(&mut self, id: u32, len: u64) {
        self.in_flight.push((id, len));
    }

    fn len(&self) -> usize {
        self.in_flight.len()
    }

    fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    fn acknowledge(&mut self, event: Event, remote: &str) -> anyhow::Result<()> {
        let id = match event {
            Event::Status(sunset_sftp::protocol::StatusCode::SSH_FX_OK, id) => id,
            Event::Status(code, _) => anyhow::bail!("SFTP write {remote}: {code}"),
            other => anyhow::bail!("SFTP write {remote}: unexpected {other}"),
        };
        let index = self
            .in_flight
            .iter()
            .position(|&(sent, _)| sent == id)
            .context("SFTP answered a write that was not sent")?;
        self.acknowledged += self.in_flight.swap_remove(index).1;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Block,
    Poll,
}

enum Event {
    Version,
    Handle(Vec<u8>),
    /// The status and the id of the request it answers.
    Status(sunset_sftp::protocol::StatusCode, u32),
    NameStart(u32),
    Name(Vec<u8>),
    NameEnd,
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version => f.write_str("version"),
            Self::Handle(_) => f.write_str("handle"),
            Self::Status(code, _) => write!(f, "status {code}"),
            Self::NameStart(_) => f.write_str("name-start"),
            Self::Name(_) => f.write_str("name"),
            Self::NameEnd => f.write_str("name-end"),
        }
    }
}

struct Session {
    channel: ssh::Channel,
    sftp: sunset_sftp::client::SftpRunner<
        { sunset_sftp::client::DEFAULT_CLIENT_BUF },
        { sunset_sftp::client::DEFAULT_CLIENT_BUF },
    >,
    leftover: Vec<u8>,
    leftover_at: usize,
    deadline: time::Instant,
}

impl Session {
    fn new(channel: ssh::Channel, deadline: time::Instant) -> Self {
        Self {
            channel,
            sftp: sunset_sftp::client::SftpRunner::new(),
            leftover: Vec::new(),
            leftover_at: 0,
            deadline,
        }
    }

    fn remaining(&self) -> anyhow::Result<time::Duration> {
        self.deadline
            .checked_duration_since(time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| anyhow::anyhow!("SFTP transfer exceeded its deadline"))
    }

    fn send(&mut self, mut data: &[u8]) -> anyhow::Result<()> {
        loop {
            self.remaining()?;
            let mut progressed = false;
            while !self.sftp.output_buf().is_empty() {
                match io::Write::write(&mut self.channel, self.sftp.output_buf()) {
                    Ok(0) => anyhow::bail!("SFTP channel closed during write"),
                    Ok(count) => {
                        self.sftp.consume_output(count);
                        progressed = true;
                    }
                    Err(error) if blocked(&error) => break,
                    Err(error) => return Err(error).context("write SFTP request"),
                }
            }
            if let Some(len) = self.sftp.send_data() {
                anyhow::ensure!(
                    data.len() >= len,
                    "SFTP write payload is shorter than the request"
                );
                match io::Write::write(&mut self.channel, &data[..len]) {
                    Ok(0) => anyhow::bail!("SFTP channel closed during write"),
                    Ok(count) => {
                        self.sftp.data_sent(count);
                        data = &data[count..];
                        progressed = true;
                    }
                    Err(error) if blocked(&error) => {}
                    Err(error) => return Err(error).context("write SFTP payload"),
                }
            }
            if self.sftp.output_done() {
                match io::Write::flush(&mut self.channel) {
                    Ok(()) => return Ok(()),
                    Err(error) if blocked(&error) => {}
                    Err(error) => return Err(error).context("flush SFTP"),
                }
            }
            if !progressed {
                self.read_ahead()?;
                self.channel
                    .wait(self.deadline)
                    .context("wait to send SFTP")?;
            }
        }
    }

    /// Nothing half sent and every request answered: another can follow.
    fn idle(&self) -> bool {
        self.sftp.output_done() && self.sftp.outstanding() == 0
    }

    /// Take everything the channel already holds. `wait` returns at once
    /// while output is unread, so without this a send blocked behind write
    /// replies spun until its deadline. Replies are kept for `next_event`;
    /// the server's stderr is diagnostics nobody reads here.
    fn read_ahead(&mut self) -> anyhow::Result<()> {
        let mut incoming = [0; 8192];
        loop {
            match io::Read::read(&mut self.channel, &mut incoming) {
                Ok(0) => anyhow::bail!("SFTP channel ended"),
                Ok(count) => {
                    anyhow::ensure!(
                        self.leftover.len() - self.leftover_at + count <= MAX_READ_AHEAD,
                        "SFTP server sent more than its replies"
                    );
                    self.leftover.extend_from_slice(&incoming[..count]);
                }
                Err(error) if blocked(&error) => break,
                Err(error) => return Err(error).context("read SFTP"),
            }
        }
        loop {
            match self.channel.read_stderr(&mut incoming) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if blocked(&error) => break,
                Err(error) => return Err(error).context("read SFTP stderr"),
            }
        }
        Ok(())
    }

    /// An acknowledged step: the stall deadline starts over.
    fn progressed(&mut self) {
        self.deadline = time::Instant::now() + STALL_TIMEOUT;
    }

    fn event(&mut self) -> anyhow::Result<Event> {
        self.next_event(Wait::Block)?
            .ok_or_else(|| anyhow::anyhow!("SFTP event disappeared"))
    }

    /// `Wait::Poll` returns `None` instead of waiting for the network.
    fn next_event(&mut self, wait: Wait) -> anyhow::Result<Option<Event>> {
        let mut incoming = [0; 8192];
        while !self.sftp.has_event() {
            self.remaining()?;
            if self.leftover_at < self.leftover.len() {
                let used = self
                    .sftp
                    .input(&self.leftover[self.leftover_at..])
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                self.leftover_at += used;
                if self.leftover_at == self.leftover.len() {
                    self.leftover.clear();
                    self.leftover_at = 0;
                }
                if used == 0 {
                    anyhow::bail!("SFTP parser stalled on leftover input");
                }
                continue;
            }
            match io::Read::read(&mut self.channel, &mut incoming) {
                Ok(0) => anyhow::bail!("SFTP channel ended"),
                Ok(count) => {
                    let mut used = 0;
                    while used < count && !self.sftp.has_event() {
                        let step = self
                            .sftp
                            .input(&incoming[used..count])
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        if step == 0 {
                            break;
                        }
                        used += step;
                    }
                    if used < count {
                        self.leftover.extend_from_slice(&incoming[used..count]);
                    }
                }
                Err(error) if blocked(&error) => {
                    if wait == Wait::Poll {
                        return Ok(None);
                    }
                    // Unread stderr would also end the wait at once.
                    self.read_ahead()?;
                    if self.leftover_at < self.leftover.len() {
                        continue;
                    }
                    self.channel
                        .wait(self.deadline)
                        .context("wait to read SFTP")?;
                }
                Err(error) => return Err(error).context("read SFTP"),
            }
        }
        Ok(Some(
            match self
                .sftp
                .event()
                .ok_or_else(|| anyhow::anyhow!("SFTP event disappeared"))?
            {
                sunset_sftp::client::SftpEvent::Version { .. } => Event::Version,
                sunset_sftp::client::SftpEvent::Handle { handle, .. } => {
                    Event::Handle(handle.to_vec())
                }
                sunset_sftp::client::SftpEvent::Status { id, code, .. } => {
                    Event::Status(code, id.0)
                }
                sunset_sftp::client::SftpEvent::NameStart { count, .. } => Event::NameStart(count),
                sunset_sftp::client::SftpEvent::Name { filename, .. } => {
                    Event::Name(filename.to_vec())
                }
                sunset_sftp::client::SftpEvent::NameEnd { .. } => Event::NameEnd,
                other => anyhow::bail!("unexpected SFTP event {other:?}"),
            },
        ))
    }

    fn realpath(&mut self) -> anyhow::Result<String> {
        match self.event()? {
            Event::NameStart(count) if count >= 1 => {}
            Event::Status(code, _) => anyhow::bail!("SFTP realpath failed: {code}"),
            other => anyhow::bail!("SFTP realpath: unexpected {other}"),
        }
        let name = match self.event()? {
            Event::Name(bytes) => String::from_utf8(bytes).context("SFTP realpath is not UTF-8")?,
            other => anyhow::bail!("SFTP realpath: unexpected {other}"),
        };
        match self.event()? {
            Event::NameEnd => Ok(name),
            other => anyhow::bail!("SFTP realpath: unexpected {other}"),
        }
    }

    fn put(
        &mut self,
        local: &path::Path,
        remote: &str,
        expected: u64,
        keep_going: &mut impl FnMut() -> bool,
        mut on_progress: impl FnMut(u64),
    ) -> anyhow::Result<()> {
        use sunset_sftp::client::pflags;
        use sunset_sftp::protocol::Attrs;

        self.sftp
            .open(
                remote,
                // EXCL makes the timestamped name fail safely in the unlikely
                // event of a collision instead of overwriting a remote file.
                pflags::WRITE | pflags::CREAT | pflags::EXCL,
                &Attrs::default(),
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.send(&[])?;
        let handle = match self.event()? {
            Event::Handle(handle) => handle,
            Event::Status(code, _) => anyhow::bail!("SFTP open {remote}: {code}"),
            other => anyhow::bail!("SFTP open {remote}: unexpected {other}"),
        };

        self.progressed();
        let result = (|| {
            let mut file =
                fs::File::open(local).with_context(|| format!("open {}", local.display()))?;
            let mut buffer = vec![0; sunset_sftp::client::MAX_WRITE_LEN as usize];
            let mut offset = 0u64;
            let mut writes = Writes::default();
            let mut finished = false;
            loop {
                ensure_running(keep_going)?;
                // Take replies that already arrived, so a full window never
                // waits behind input nobody read.
                while !writes.is_empty()
                    && let Some(event) = self.next_event(Wait::Poll)?
                {
                    writes.acknowledge(event, remote)?;
                    self.progressed();
                    on_progress(writes.acknowledged);
                }
                if finished || writes.len() >= WRITE_WINDOW {
                    if writes.is_empty() {
                        break;
                    }
                    let event = self.event()?;
                    writes.acknowledge(event, remote)?;
                    self.progressed();
                    on_progress(writes.acknowledged);
                    continue;
                }
                let count = io::Read::read(&mut file, &mut buffer)
                    .with_context(|| format!("read {}", local.display()))?;
                if count == 0 {
                    finished = true;
                    continue;
                }
                anyhow::ensure!(
                    offset.saturating_add(count as u64) <= expected,
                    "{} changed size while it was being uploaded",
                    local.display()
                );
                let id = self
                    .sftp
                    .write(&handle, offset, count)
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                self.send(&buffer[..count])?;
                offset += count as u64;
                writes.sent(id.0, count as u64);
            }
            anyhow::ensure!(
                offset == expected && writes.acknowledged == expected,
                "{} changed size while it was being uploaded",
                local.display()
            );
            self.sftp
                .close(&handle)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            self.send(&[])?;
            match self.event()? {
                Event::Status(sunset_sftp::protocol::StatusCode::SSH_FX_OK, _) => Ok(()),
                Event::Status(code, _) => anyhow::bail!("SFTP close {remote}: {code}"),
                other => anyhow::bail!("SFTP close {remote}: unexpected {other}"),
            }
        })();
        if result.is_err() {
            self.deadline = time::Instant::now() + CLEANUP_TIMEOUT;
            // Replies to writes still in flight come before the removal's.
            // A request left half sent cannot be followed by another one, and
            // a server that stopped answering will not answer a removal:
            // then the partial file stays in place.
            if self.sftp.output_done() {
                for _ in 0..self.sftp.outstanding() {
                    if self.event().is_err() {
                        break;
                    }
                }
            }
            if self.idle() {
                let _ = self.remove(remote);
            }
        }
        result
    }

    fn remove(&mut self, remote: &str) -> anyhow::Result<()> {
        self.sftp
            .remove(remote)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.send(&[])?;
        match self.event()? {
            Event::Status(sunset_sftp::protocol::StatusCode::SSH_FX_OK, _) => Ok(()),
            Event::Status(code, _) => anyhow::bail!("SFTP remove {remote}: {code}"),
            other => anyhow::bail!("SFTP remove {remote}: unexpected {other}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A batch cancelled in its second file, with writes in flight, removes
    /// both files. Run by `scripts/test-ssh.sh` against its loopback sshd.
    #[test]
    #[ignore = "requires the isolated SSH/tmux fixture"]
    fn a_cancelled_upload_removes_what_it_wrote() {
        let root = path::PathBuf::from(std::env::var("STARCOM_TEST_DIR").unwrap());
        let options = ssh::Options {
            host: "127.0.0.1".to_owned(),
            port: fs::read_to_string(root.join("port"))
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
            user: std::env::var("STARCOM_TEST_USER").unwrap(),
            known_hosts: root.join("known_hosts"),
            authentication: ssh::Authentication::identity(root.join("id_ed25519")),
            host_key_alias: None,
            strict_host_key_checking: ssh::StrictHostKeyChecking::Yes,
            timeout: time::Duration::from_secs(5),
            jumps: Vec::new(),
        };
        let tag = format!("cancel{}", std::process::id());
        let small = root.join(format!("{tag}-a.txt"));
        let large = root.join(format!("{tag}-b.bin"));
        fs::write(&small, b"first file\n").unwrap();
        fs::write(&large, vec![7; 2 * 1024 * 1024]).unwrap();
        let written = std::cell::Cell::new(0);
        let error = put_files_while(
            &options,
            &[small, large],
            || written.get() < 256 * 1024,
            Some(MAX_FILE_BYTES),
            |step| {
                if step.total > 1024 {
                    written.set(step.done);
                }
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");

        let mut channel = ssh::Connection::connect(&options)
            .unwrap()
            .exec("exec ls -a /tmp")
            .unwrap();
        let deadline = time::Instant::now() + time::Duration::from_secs(10);
        let mut listing = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            match io::Read::read(&mut channel, &mut buffer) {
                Ok(0) => break,
                Ok(count) => listing.extend_from_slice(&buffer[..count]),
                Err(error) if blocked(&error) => channel.wait(deadline).unwrap(),
                Err(error) => panic!("ls: {error}"),
            }
        }
        let listing = String::from_utf8_lossy(&listing);
        assert!(listing.contains(".."), "ls printed nothing: {listing:?}");
        assert!(
            !listing.contains(&tag),
            "a cancelled upload left files behind: {listing}"
        );
    }

    #[test]
    fn remote_names_reject_path_separators_and_controls() {
        assert_eq!(
            remote_file_name(path::Path::new("/tmp/notes.txt")).unwrap(),
            "notes.txt"
        );
        assert_eq!(
            remote_file_name(path::Path::new("notes.txt")).unwrap(),
            "notes.txt"
        );
        assert!(remote_file_name(path::Path::new(".")).is_err());
        assert!(remote_file_name(path::Path::new("..")).is_err());
        assert!(remote_file_name(path::Path::new("")).is_err());
    }

    #[test]
    fn write_replies_match_by_request_id_in_any_order() {
        use sunset_sftp::protocol::StatusCode;
        let mut writes = Writes::default();
        writes.sent(7, 32);
        writes.sent(8, 32);
        writes.sent(9, 5);
        writes
            .acknowledge(Event::Status(StatusCode::SSH_FX_OK, 9), "f")
            .unwrap();
        assert_eq!((writes.len(), writes.acknowledged), (2, 5));
        writes
            .acknowledge(Event::Status(StatusCode::SSH_FX_OK, 7), "f")
            .unwrap();
        assert!(
            writes
                .acknowledge(Event::Status(StatusCode::SSH_FX_OK, 7), "f")
                .is_err()
        );
        assert!(
            writes
                .acknowledge(Event::Status(StatusCode::SSH_FX_FAILURE, 8), "f")
                .is_err()
        );
        assert_eq!(writes.acknowledged, 37);
    }

    #[test]
    fn remote_join_does_not_double_a_trailing_slash() {
        assert_eq!(join_remote("/home/alice", "f"), "/home/alice/f");
        assert_eq!(join_remote("/home/alice/", "f"), "/home/alice/f");
        assert_eq!(join_remote("/tmp", "f"), "/tmp/f");
    }

    #[test]
    fn unique_names_keep_the_original_and_stay_short() {
        let name = unique_remote_name("notes.txt", 1_700_000_000_000_000, 0).unwrap();
        assert_eq!(name, "starcom-1700000000000000-0-notes.txt");
        let long = unique_remote_name(&"a".repeat(MAX_NAME), 0, 0).unwrap();
        assert!(long.len() <= MAX_NAME);
        assert!(long.starts_with("starcom-0-0-"));
        assert!(long.ends_with('a'));
    }

    #[test]
    fn oversize_files_are_named_in_the_confirmation() {
        assert!(oversize_notice(&[("notes.txt".into(), 1024)]).is_none());
        assert_eq!(
            oversize_notice(&[("notes.pdf".into(), 80 * 1024 * 1024)]).as_deref(),
            Some("notes.pdf is 80 MiB (limit 32 MiB). Upload anyway?")
        );
        assert_eq!(
            oversize_notice(&[
                ("a.bin".into(), 40 * 1024 * 1024),
                ("b.bin".into(), 10 * 1024 * 1024)
            ])
            .as_deref(),
            Some("2 files, 50 MiB total (limit 32 MiB each). Upload anyway?")
        );
        assert!(ensure_file_size(MAX_FILE_BYTES, Some(MAX_FILE_BYTES), "a").is_ok());
        assert!(ensure_file_size(MAX_FILE_BYTES + 1, Some(MAX_FILE_BYTES), "a").is_err());
        assert!(ensure_file_size(MAX_FILE_BYTES + 1, None, "a").is_ok());
    }
}
