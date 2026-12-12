//! The record of a server's managed tmux session that Starcom keeps on that
//! server, so a rebooted host or a killed tmux server can be recreated with its
//! windows, panes, working directories, and notes. Commands that ran in the
//! panes are not restarted. Pure data: no I/O.

use std::{collections, fmt::Write as _};

use crate::core;

const HEADER: &str = "starcom-sessions 1";
/// The whole file, as written and as read back.
pub const MAX_BYTES: usize = 96 * 1024;
const MAX_WINDOWS: usize = 256;
const MAX_PANES: usize = crate::snapshot::MAX_PANES;
const MAX_NOTES: usize = 64;
const MAX_PATH: usize = 4096;
const MAX_INSTANCE: usize = 64;
/// tmux accepts much larger windows; this only rejects nonsense.
const MAX_DIMENSION: usize = 10_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Saved {
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    /// The tmux server and managed session the record came from.
    pub instance: String,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Window {
    pub name: String,
    pub width: usize,
    pub height: usize,
    /// A classic tmux layout with its checksum, for windows with more than
    /// one pane whose splits could be inferred.
    pub layout: Option<String>,
    /// In the layout's leaf order, which is the order panes are recreated.
    pub panes: Vec<Pane>,
    pub notes: Vec<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pane {
    /// Empty when tmux could not tell; such a pane starts at home.
    pub path: String,
    pub active: bool,
}

/// What the + screen shows about a saved record before anything is created.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Summary {
    pub saved_at: u64,
    pub names: Vec<String>,
    pub panes: usize,
}

/// One pane's place in its window, in cells.
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

impl Saved {
    pub fn render(&self) -> String {
        let mut out = format!(
            "{HEADER}\nsaved {}\ninstance {}\n",
            self.saved_at, self.instance
        );
        for window in &self.windows {
            let _ = writeln!(
                out,
                "window {} {}x{} {}",
                escape(&window.name),
                window.width,
                window.height,
                window.layout.as_deref().unwrap_or("-")
            );
            for pane in &window.panes {
                let _ = writeln!(out, "pane {} {}", u8::from(pane.active), escape(&pane.path));
            }
            for (name, value) in &window.notes {
                let _ = writeln!(out, "note {} {}", escape(name), escape(value));
            }
        }
        let _ = writeln!(out, "end {}", self.windows.len());
        out
    }

    /// Identifies the content, not when it was written: an unchanged session
    /// is not written again, and another client can see it was already saved.
    pub fn fingerprint(&self) -> String {
        let unstamped = Self {
            saved_at: 0,
            ..self.clone()
        };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in unstamped.render().bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{hash:016x}")
    }

    pub fn summary(&self) -> Summary {
        Summary {
            saved_at: self.saved_at,
            names: self
                .windows
                .iter()
                .map(|window| window.name.clone())
                .collect(),
            panes: self.windows.iter().map(|window| window.panes.len()).sum(),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.instance.is_empty()
                && self.instance.len() <= MAX_INSTANCE
                && self
                    .instance
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-'),
            "invalid tmux instance"
        );
        anyhow::ensure!(self.windows.len() <= MAX_WINDOWS, "too many windows");
        let mut names = collections::BTreeSet::new();
        let mut panes = 0usize;
        for window in &self.windows {
            core::SessionName::new(window.name.clone())?;
            anyhow::ensure!(names.insert(window.name.as_str()), "duplicate window name");
            anyhow::ensure!(
                (1..=MAX_DIMENSION).contains(&window.width)
                    && (1..=MAX_DIMENSION).contains(&window.height),
                "invalid window size"
            );
            anyhow::ensure!(!window.panes.is_empty(), "a window has no panes");
            panes += window.panes.len();
            anyhow::ensure!(panes <= MAX_PANES, "too many panes");
            anyhow::ensure!(
                window.panes.iter().filter(|pane| pane.active).count() <= 1,
                "more than one active pane"
            );
            // An empty directory (tmux could not read it) restores at home.
            for pane in &window.panes {
                anyhow::ensure!(
                    pane.path.len() <= MAX_PATH && !pane.path.chars().any(char::is_control),
                    "invalid pane directory"
                );
            }
            if let Some(ref layout) = window.layout {
                anyhow::ensure!(valid_layout(layout), "invalid layout");
            }
            anyhow::ensure!(window.notes.len() <= MAX_NOTES, "too many notes");
            for (name, value) in &window.notes {
                core::UserOption::new(core::UserOptionName::new(name.clone())?, value.clone())?;
            }
        }
        Ok(())
    }
}

pub fn parse(text: &str) -> anyhow::Result<Saved> {
    anyhow::ensure!(
        text.len() <= MAX_BYTES,
        "saved sessions exceed the size limit"
    );
    let mut lines = text.lines();
    anyhow::ensure!(lines.next() == Some(HEADER), "not a Starcom sessions file");
    let saved_at = lines
        .next()
        .and_then(|line| line.strip_prefix("saved "))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing save time"))?;
    let instance = lines
        .next()
        .and_then(|line| line.strip_prefix("instance "))
        .ok_or_else(|| anyhow::anyhow!("missing tmux instance"))?
        .to_owned();
    let mut windows: Vec<Window> = Vec::new();
    let mut ended = false;
    for line in lines {
        anyhow::ensure!(!ended, "content after the end of saved sessions");
        let mut fields = line.split(' ');
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some("window"), Some(name), Some(size), Some(layout)) => {
                let (width, height) = size
                    .split_once('x')
                    .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
                    .ok_or_else(|| anyhow::anyhow!("invalid window size"))?;
                windows.push(Window {
                    name: unescape(name)?,
                    width,
                    height,
                    layout: (layout != "-").then(|| layout.to_owned()),
                    panes: Vec::new(),
                    notes: Vec::new(),
                });
            }
            (Some("pane"), Some(active), Some(path), None) => {
                let window = windows
                    .last_mut()
                    .ok_or_else(|| anyhow::anyhow!("a pane outside a window"))?;
                window.panes.push(Pane {
                    path: unescape(path)?,
                    active: match active {
                        "0" => false,
                        "1" => true,
                        _ => anyhow::bail!("invalid active pane flag"),
                    },
                });
            }
            (Some("note"), Some(name), Some(value), None) => {
                let window = windows
                    .last_mut()
                    .ok_or_else(|| anyhow::anyhow!("a note outside a window"))?;
                window.notes.push((unescape(name)?, unescape(value)?));
            }
            (Some("end"), Some(count), None, None) => {
                anyhow::ensure!(
                    count.parse::<usize>().ok() == Some(windows.len()),
                    "saved sessions are incomplete"
                );
                ended = true;
            }
            _ => anyhow::bail!("unrecognized line in saved sessions"),
        }
    }
    anyhow::ensure!(ended, "saved sessions are incomplete");
    let saved = Saved {
        saved_at,
        instance,
        windows,
    };
    saved.validate()?;
    Ok(saved)
}

/// The file kept on the server, under `~/.local/state/starcom/`. An explicit
/// tmux socket (the test fixtures use one) gets its own file, so a fixture
/// never replaces the record of the user's default server.
pub fn file_name(socket: Option<&str>) -> String {
    match socket {
        None => "sessions".to_owned(),
        Some(socket) => {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for byte in socket.bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            format!("sessions-{hash:016x}")
        }
    }
}

/// The split tree of one window as a classic tmux layout, plus the order in
/// which its panes fill the layout's leaves. `None` for a single pane, and for
/// geometry this cannot express exactly (a zoomed window, for one): a wrong
/// layout would abort the rest of a restore, while no layout leaves tmux's
/// even tiling.
pub fn arrange(rects: &[Rect]) -> Option<(String, Vec<usize>)> {
    if rects.len() < 2 || rects.len() > MAX_PANES {
        return None;
    }
    let members: Vec<_> = (0..rects.len()).collect();
    let mut body = String::new();
    let mut order = Vec::new();
    cell(rects, &members, &mut body, &mut order)?;
    Some((format!("{:04x},{body}", checksum(&body)), order))
}

#[derive(Clone, Copy)]
enum Axis {
    Columns,
    Rows,
}

fn cell(rects: &[Rect], members: &[usize], out: &mut String, order: &mut Vec<usize>) -> Option<()> {
    let outer = bounds(rects, members)?;
    let _ = write!(
        out,
        "{}x{},{},{}",
        outer.width, outer.height, outer.left, outer.top
    );
    if let [only] = *members {
        let _ = write!(out, ",{}", order.len());
        order.push(only);
        return Some(());
    }
    for axis in [Axis::Columns, Axis::Rows] {
        let start = |index: usize| match axis {
            Axis::Columns => rects[index].left,
            Axis::Rows => rects[index].top,
        };
        let end = |index: usize| match axis {
            Axis::Columns => rects[index].left + rects[index].width,
            Axis::Rows => rects[index].top + rects[index].height,
        };
        let mut sorted = members.to_vec();
        sorted.sort_by_key(|&index| (start(index), rects[index].left + rects[index].top));
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        let mut reach = 0;
        let mut regular = true;
        for index in sorted {
            if !current.is_empty() && start(index) >= reach {
                // tmux puts exactly one separator cell between siblings.
                if start(index) != reach + 1 {
                    regular = false;
                    break;
                }
                groups.push(std::mem::take(&mut current));
            }
            reach = reach.max(end(index));
            current.push(index);
        }
        if !regular {
            continue;
        }
        groups.push(current);
        if groups.len() < 2 {
            continue;
        }
        // Each child spans the whole cell across the split, or tmux rejects
        // the layout.
        for group in &groups {
            let child = bounds(rects, group)?;
            let spans = match axis {
                Axis::Columns => child.top == outer.top && child.height == outer.height,
                Axis::Rows => child.left == outer.left && child.width == outer.width,
            };
            if !spans {
                return None;
            }
        }
        let (open, close) = match axis {
            Axis::Columns => ('{', '}'),
            Axis::Rows => ('[', ']'),
        };
        out.push(open);
        for (index, group) in groups.iter().enumerate() {
            if index != 0 {
                out.push(',');
            }
            cell(rects, group, out, order)?;
        }
        out.push(close);
        return Some(());
    }
    None
}

fn bounds(rects: &[Rect], members: &[usize]) -> Option<Rect> {
    let left = members.iter().map(|&index| rects[index].left).min()?;
    let top = members.iter().map(|&index| rects[index].top).min()?;
    let right = members
        .iter()
        .map(|&index| rects[index].left + rects[index].width)
        .max()?;
    let bottom = members
        .iter()
        .map(|&index| rects[index].top + rects[index].height)
        .max()?;
    Some(Rect {
        left,
        top,
        width: right - left,
        height: bottom - top,
    })
}

/// tmux's `layout_checksum`: a 16-bit rotate-and-add over the layout body.
fn checksum(body: &str) -> u16 {
    let mut sum: u16 = 0;
    for byte in body.bytes() {
        sum = (sum >> 1) | ((sum & 1) << 15);
        sum = sum.wrapping_add(u16::from(byte));
    }
    sum
}

/// Only what [`arrange`] produces: a correct checksum over digits, `x`, `,`,
/// and brackets. A bad checksum would abort the whole restore command list.
fn valid_layout(layout: &str) -> bool {
    let Some((sum, body)) = layout.split_once(',') else {
        return false;
    };
    layout.len() <= 64 * 1024
        && sum.len() == 4
        && u16::from_str_radix(sum, 16).ok() == Some(checksum(body))
        && body.bytes().all(|byte| {
            byte.is_ascii_digit() || matches!(byte, b'x' | b',' | b'{' | b'}' | b'[' | b']')
        })
}

/// Fields are separated by single spaces, so a space, `%`, and control
/// characters are percent-encoded. An empty field is `%-`.
fn escape(text: &str) -> String {
    if text.is_empty() {
        return "%-".to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '%' || ch == ' ' || ch.is_control() {
            let mut bytes = [0; 4];
            for byte in ch.encode_utf8(&mut bytes).bytes() {
                let _ = write!(out, "%{byte:02X}");
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape(text: &str) -> anyhow::Result<String> {
    if text == "%-" {
        return Ok(String::new());
    }
    anyhow::ensure!(!text.is_empty(), "empty field in saved sessions");
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| anyhow::anyhow!("invalid escape in saved sessions"))?;
            out.push(hex);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: usize, top: usize, width: usize, height: usize) -> Rect {
        Rect {
            left,
            top,
            width,
            height,
        }
    }

    #[test]
    fn layouts_match_what_tmux_accepts() {
        // tmux 3.8 applied exactly this string (checksum included) to a
        // three-pane window and produced these pane rectangles.
        let rects = [
            rect(0, 0, 60, 40),
            rect(61, 0, 59, 20),
            rect(61, 21, 59, 19),
        ];
        let (layout, order) = arrange(&rects).unwrap();
        assert_eq!(
            layout,
            "95e4,120x40,0,0{60x40,0,0,0,59x40,61,0[59x20,61,0,1,59x19,61,21,2]}"
        );
        assert_eq!(order, [0, 1, 2]);
        assert!(valid_layout(&layout));
        assert!(!valid_layout(&layout.replace("95e4", "95e5")));
    }

    #[test]
    fn panes_fill_leaves_in_tree_order_not_list_order() {
        // Listed right column first; the layout still reads left to right.
        let rects = [rect(41, 0, 39, 24), rect(0, 0, 40, 12), rect(0, 13, 40, 11)];
        let (layout, order) = arrange(&rects).unwrap();
        assert!(layout.ends_with(",80x24,0,0{40x24,0,0[40x12,0,0,0,40x11,0,13,1],39x24,41,0,2}"));
        assert_eq!(order, [1, 2, 0]);
        // Three side by side is one node with three children.
        let rects = [rect(0, 0, 26, 24), rect(27, 0, 26, 24), rect(54, 0, 26, 24)];
        assert!(
            arrange(&rects)
                .unwrap()
                .0
                .contains("{26x24,0,0,0,26x24,27,0,1,26x24,54,0,2}")
        );
    }

    #[test]
    fn inexpressible_geometry_has_no_layout() {
        // A zoomed window lists overlapping panes.
        assert!(arrange(&[rect(0, 0, 80, 24), rect(0, 0, 80, 24)]).is_none());
        // Siblings without tmux's single separator cell.
        assert!(arrange(&[rect(0, 0, 40, 24), rect(40, 0, 40, 24)]).is_none());
        assert!(arrange(&[rect(0, 0, 80, 24)]).is_none());
    }

    fn sample() -> Saved {
        Saved {
            saved_at: 1_765_400_000,
            instance: "4242-0-1765300000".into(),
            windows: vec![
                Window {
                    name: "fix #Hotfix 100%".into(),
                    width: 120,
                    height: 40,
                    layout: arrange(&[rect(0, 0, 60, 40), rect(61, 0, 59, 40)]).map(|(l, _)| l),
                    panes: vec![
                        Pane {
                            path: "/home/me/my project".into(),
                            active: false,
                        },
                        Pane {
                            path: "/tmp/ünï".into(),
                            active: true,
                        },
                    ],
                    notes: vec![
                        ("@ticket".into(), "ABC-12 needs review".into()),
                        ("@empty".into(), String::new()),
                    ],
                },
                Window {
                    name: "logs".into(),
                    width: 80,
                    height: 24,
                    layout: None,
                    panes: vec![Pane {
                        path: "/var/log".into(),
                        active: true,
                    }],
                    notes: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn a_record_survives_a_round_trip() {
        let saved = sample();
        let text = saved.render();
        assert!(text.contains("window fix%20#Hotfix%20100%25 120x40 "));
        assert!(text.contains("note @empty %-\n"));
        assert_eq!(parse(&text).unwrap(), saved);
        let summary = saved.summary();
        assert_eq!(summary.names, ["fix #Hotfix 100%", "logs"]);
        assert_eq!(summary.panes, 3);
    }

    #[test]
    fn the_fingerprint_ignores_only_the_save_time() {
        let saved = sample();
        let later = Saved {
            saved_at: saved.saved_at + 300,
            ..saved.clone()
        };
        assert_eq!(saved.fingerprint(), later.fingerprint());
        let mut moved = saved.clone();
        moved.windows[1].panes[0].path = "/srv".into();
        assert_ne!(saved.fingerprint(), moved.fingerprint());
    }

    #[test]
    fn damaged_or_hostile_records_are_rejected() {
        let text = sample().render();
        // Truncated by a full disk: no end line.
        let cut = &text[..text.rfind("end ").unwrap()];
        assert!(parse(cut).is_err());
        assert!(parse(&text.replace("end 2", "end 3")).is_err());
        assert!(parse(&format!("{text}window x 80x24 -\n")).is_err());
        assert!(parse(&text.replace("starcom-sessions 1", "starcom-sessions 2")).is_err());
        // A control character smuggled through an escape.
        assert!(parse(&text.replace("/var/log", "/var%0Alog")).is_err());
        // A layout whose checksum does not match would abort tmux's list.
        let layout = sample().windows[0].layout.clone().unwrap();
        let (sum, body) = layout.split_once(',').unwrap();
        let wrong = format!("{sum},{}", body.replacen("60x40", "61x40", 1));
        assert!(parse(&text.replace(&layout, &wrong)).is_err());
        assert!(parse(&text.replace("4242-0-1765300000", "4242;rm")).is_err());
        assert!(parse(&"x".repeat(MAX_BYTES + 1)).is_err());
    }

    #[test]
    fn each_tmux_socket_has_its_own_file() {
        assert_eq!(file_name(None), "sessions");
        let fixture = file_name(Some("/tmp/starcom-ssh.1/tmux.sock"));
        assert!(fixture.starts_with("sessions-") && fixture.len() == 25);
        assert!(fixture[9..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(fixture, file_name(Some("/tmp/other.sock")));
    }
}
