//! Logical tabs own independent UI state while tabs on one resolved server
//! share a single SSH/tmux control client and reconstructed managed-session view.

use std::{fs, io, path, sync, time};

use anyhow::Context;

use crate::{core, desktop, dialog, reconnect, ssh_config, store, ui};

const NEW_CONNECTION: &str = "New connection";
type Wake = sync::Arc<dyn Fn() + Send + Sync>;

struct SessionRename {
    id: u64,
    draft: String,
    focus: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenameKey {
    Keep,
    Submit,
    Cancel,
}

/// Enter confirms even when the field also loses focus (egui single-line
/// TextEdit surrenders on Enter). Escape and click-away cancel.
fn rename_key_outcome(enter: bool, escape: bool, lost_focus: bool) -> RenameKey {
    if escape {
        RenameKey::Cancel
    } else if enter {
        RenameKey::Submit
    } else if lost_focus {
        RenameKey::Cancel
    } else {
        RenameKey::Keep
    }
}

struct Tab {
    id: u64,
    label: String,
    client: sync::Arc<desktop::Client>,
    server: Option<desktop::ServerKey>,
    ui: ui::DesktopUi,
    last_seen: Seen,
    last_output: time::Instant,
    last_revision: u64,
}

pub(crate) enum Action {
    None,
    New,
    Select(u64),
    Close(u64),
    Reorder { id: u64, target: u64, after: bool },
    ReorderServer { id: u64, target: u64, after: bool },
    Tab(u64, Box<ui::Action>),
}

pub(crate) struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    /// The "+" form. Not a registered tab until Connect succeeds.
    composer: Tab,
    composer_open: bool,
    next: u64,
    wake: Wake,
    config: sync::Arc<ssh_config::Config>,
    config_error: Option<String>,
    notice: Option<String>,
    /// Where saved tabs live. None disables persistence entirely, which is what
    /// happens with no home directory and in the demo.
    store: Option<path::PathBuf>,
    /// The last save's failure. Saving keeps being retried; only a change
    /// in the failure (or the recovery) is announced.
    save_error: Option<String>,
    fps: u32,
    idle: u32,
    sidebar_width: u16,
    font_size: u16,
    restore_tabs: bool,
    about: bool,
    /// The dialog closed; the terminal takes the keyboard back once egui no
    /// longer treats the layers below it as covered (one frame later).
    refocus_after_dialog: bool,
    about_icon: Option<egui::TextureHandle>,
    /// Seconds this install has been open across launches. Updated on persist.
    open_secs: u64,
    session_started: time::Instant,
    /// After a keystroke, remote paint may run faster until this instant —
    /// one idle refresh interval, not a fixed window. None when idle.
    echo_until: Option<time::Instant>,
    /// Effect chosen in Settings. The refresh star does not change this.
    effect: Option<store::PaintEffect>,
    /// Whether the chosen effect is currently painting. An empty choice ignores this.
    effect_on: bool,
    /// Last pointer, in egui points, so the wave stays put when the cursor
    /// leaves the window.
    effect_pointer: Option<egui::Pos2>,
    /// GUI-side copy of the last event-loop clock, used to notice a machine
    /// sleep while the SSH worker is blocked in poll.
    suspend_clock: reconnect::AliveClock,
    /// A local action was applied after the frame that produced it, so one more
    /// paint is required even if no client worker changed.
    local_dirty: bool,
    /// The winit lifecycle can ask us to shut down through more than one path.
    /// Only the first call may persist and clear the tab list.
    shut_down: bool,
    /// In-place session rename in the sidebar row.
    renaming: Option<SessionRename>,
    /// Survives extra egui layout passes in the same frame. The last `show`
    /// would otherwise overwrite a RenameSession with terminal Enter.
    submitted_rename: Option<(u64, String)>,
}

/// Server grouping is navigation chrome; a session label contains only the
/// user-visible tmux window name.
fn label(tab: &store::Tab) -> String {
    match tab.session.trim() {
        "" => NEW_CONNECTION.to_owned(),
        session => session.to_owned(),
    }
}

fn server_groups(tabs: &[Tab]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, tab) in tabs.iter().enumerate() {
        if let Some(group) = groups
            .iter_mut()
            .find(|group| tabs[group[0]].server == tab.server)
        {
            group.push(index);
        } else {
            groups.push(vec![index]);
        }
    }
    groups
}

/// Where a dragged server lands. `y` is compared with each group's block.
/// The upper half inserts before that server, the lower half after it.
/// Hovering the dragged server's own block leaves the order alone.
fn server_drag_target(spans: &[(u64, egui::Rect)], dragged: u64, y: f32) -> Option<(u64, bool)> {
    if spans.len() < 2 {
        return None;
    }
    let from = spans.iter().position(|(id, _)| *id == dragged)?;
    let (index, after) = if y >= spans.last()?.1.bottom() {
        (spans.len() - 1, true)
    } else {
        let index = spans.iter().position(|(_, rect)| y < rect.bottom())?;
        (index, y >= spans[index].1.center().y)
    };
    if index == from {
        return None;
    }
    let mut desired = if after { index + 1 } else { index };
    if from < desired {
        desired -= 1;
    }
    (desired != from).then_some((spans[index].0, after))
}

fn format_open(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    match (days, hours, minutes, secs) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, _) => format!("{m}m"),
        (0, h, m, _) => format!("{h}h {m}m"),
        (d, h, _, _) => format!("{d}d {h}h"),
    }
}

fn about_icon() -> Option<egui::ColorImage> {
    #[cfg(windows)]
    const PNG: &[u8] = include_bytes!("../etc/windows/icon.png");
    #[cfg(target_os = "macos")]
    const PNG: &[u8] = include_bytes!("../etc/macos/icon.png");
    #[cfg(not(any(windows, target_os = "macos")))]
    const PNG: &[u8] = include_bytes!("../etc/linux/icon.png");
    let mut reader = png::Decoder::new(io::Cursor::new(PNG)).read_info().ok()?;
    let mut pixels = vec![0_u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    pixels.truncate(info.buffer_size());
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [info.width as usize, info.height as usize],
        &pixels,
    ))
}

fn ack_painted(tab: &mut Tab) {
    let state = tab.client.lock();
    tab.last_revision = state.revision();
}

fn submit_frame(
    tab: &mut Tab,
    steps: Vec<ui::Step>,
    clipboard: &mut impl FnMut() -> Option<String>,
) -> anyhow::Result<(bool, bool)> {
    let mut save = false;
    let mut actions = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            ui::Step::Send(target, action) => {
                if matches!(action, crate::input::Action::SelectPane) {
                    save = true;
                }
                actions.push((target, action));
            }
            ui::Step::RequestPaste(target) => {
                if let Some(text) = clipboard()
                    && let Some(action) = tab.ui.clipboard_paste(&tab.client.lock(), target, &text)
                {
                    actions.push((target, action));
                }
            }
        }
    }
    if actions.is_empty() {
        Ok((save, false))
    } else {
        tab.client.submit_batch(actions)?;
        Ok((save, true))
    }
}

fn spawn_tab(
    id: u64,
    wake: Wake,
    config: sync::Arc<ssh_config::Config>,
    config_load_error: Option<String>,
) -> anyhow::Result<Tab> {
    Ok(Tab {
        id,
        label: NEW_CONNECTION.into(),
        client: sync::Arc::new(desktop::Client::new(wake)?),
        server: None,
        ui: ui::DesktopUi::with_config(config, config_load_error),
        last_seen: Seen::NOTHING,
        last_output: time::Instant::now(),
        last_revision: 0,
    })
}

fn busy_phase(phase: desktop::Phase) -> bool {
    matches!(
        phase,
        desktop::Phase::Connecting | desktop::Phase::Reconnecting
    )
}

/// Live, or an attachment in progress that a new tab can wait on.
fn attached_phase(phase: desktop::Phase) -> bool {
    live_phase(phase)
        || matches!(
            phase,
            desktop::Phase::Connecting | desktop::Phase::Reconnecting
        )
}

fn live_phase(phase: desktop::Phase) -> bool {
    matches!(
        phase,
        desktop::Phase::Watching | desktop::Phase::Demo | desktop::Phase::Resynchronizing
    )
}

/// A tab's worker state as the workspace last sampled it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    phase: desktop::Phase,
    /// Anything that repaints the tab's window.
    display: u64,
    /// Pane output only.
    output: u64,
    /// Bumped by every attach and resynchronization.
    generation: u64,
}

impl Seen {
    const NOTHING: Self = Self {
        phase: desktop::Phase::Idle,
        display: 0,
        output: 0,
        generation: 0,
    };

    fn of(tab: &Tab, state: &desktop::State) -> Self {
        let (display, output) = state.view.as_ref().map_or((0, 0), |view| {
            (tab.ui.display_seq(view), tab.ui.output_seq(view))
        });
        Self {
            phase: logical_phase(tab, state),
            display,
            output,
            generation: state.generation,
        }
    }

    /// The remote program printed something since `before`, within one live
    /// view. A reattach, a resynchronization, or a tab following another
    /// window changes the count without new output, even when several phases
    /// pass between two samples and both read Watching.
    fn fresh_output(self, before: Self) -> bool {
        self.output != before.output
            && self.generation == before.generation
            && live_phase(self.phase)
            && live_phase(before.phase)
    }
}

fn logical_phase(tab: &Tab, state: &desktop::State) -> desktop::Phase {
    if state.phase != desktop::Phase::Demo
        && live_phase(state.phase)
        && !tab.ui.window_available(state)
    {
        desktop::Phase::Failed
    } else {
        state.phase
    }
}

fn tab_phase(tab: &Tab) -> desktop::Phase {
    let state = tab.client.lock();
    logical_phase(tab, &state)
}

fn lift(color: egui::Color32, by: u8) -> egui::Color32 {
    egui::Color32::from_rgb(
        color.r().saturating_add(by),
        color.g().saturating_add(by),
        color.b().saturating_add(by),
    )
}

fn mix_rgb(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
    egui::Color32::from_rgb(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
    )
}

/// Place `age` on a log scale from the newest quiet tab (0, green) to the
/// oldest (1, dark blue). Five days and ten days stay close when a much newer
/// tab sets the other end of the scale.
fn quiet_place(age: time::Duration, newest: time::Duration, oldest: time::Duration) -> f32 {
    let newest = newest.as_secs_f32().max(1.0);
    let oldest = oldest.as_secs_f32().max(newest);
    let age = age.as_secs_f32().clamp(newest, oldest);
    if oldest <= newest {
        return 0.0;
    }
    ((age / newest).ln() / (oldest / newest).ln()).clamp(0.0, 1.0)
}

fn quiet_color(
    age: time::Duration,
    newest: time::Duration,
    oldest: time::Duration,
) -> egui::Color32 {
    mix_rgb(
        egui::Color32::from_rgb(28, 122, 96),
        egui::Color32::from_rgb(18, 46, 120),
        quiet_place(age, newest, oldest),
    )
}

fn tab_color(
    phase: desktop::Phase,
    idle: egui::Color32,
    quiet_for: Option<time::Duration>,
    newest: time::Duration,
    oldest: time::Duration,
) -> egui::Color32 {
    match phase {
        desktop::Phase::Watching | desktop::Phase::Demo | desktop::Phase::Resynchronizing
            if let Some(age) = quiet_for =>
        {
            quiet_color(age, newest, oldest)
        }
        desktop::Phase::Watching | desktop::Phase::Demo | desktop::Phase::Resynchronizing => {
            egui::Color32::from_rgb(38, 98, 58)
        }
        desktop::Phase::Connecting | desktop::Phase::Reconnecting => {
            egui::Color32::from_rgb(140, 108, 28)
        }
        desktop::Phase::Failed | desktop::Phase::Disconnected => {
            egui::Color32::from_rgb(148, 40, 40)
        }
        _ => idle,
    }
}

fn paint_tab_fills(ui: &mut egui::Ui, fill: egui::Color32, hover: egui::Color32) {
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.weak_bg_fill = fill;
    widgets.inactive.bg_fill = fill;
    widgets.hovered.weak_bg_fill = hover;
    widgets.hovered.bg_fill = hover;
    widgets.active.weak_bg_fill = hover;
    widgets.active.bg_fill = hover;
    widgets.open.weak_bg_fill = fill;
    widgets.open.bg_fill = fill;
}

fn compact_tab_title(label: &str) -> String {
    const MAX_CHARS: usize = 24;
    let mut chars = label.chars();
    let mut title: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        title.push('…');
    }
    title
}

fn session_row(
    ui: &mut egui::Ui,
    text: egui::RichText,
    selected: bool,
    fill: egui::Color32,
    hover: egui::Color32,
) -> egui::Response {
    let desired = egui::vec2(ui.available_width(), 30.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::CLICK | egui::Sense::DRAG);
    let background = if selected {
        lift(fill, 50)
    } else if response.hovered() || response.highlighted() {
        hover
    } else {
        fill
    };
    ui.painter().rect_filled(rect, 3.0, background);
    if selected {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            3.0,
            egui::Stroke::new(2.0_f32, ui.visuals().selection.stroke.color),
            egui::StrokeKind::Inside,
        );
    }
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (rect.width() - 12.0).max(1.0),
        egui::TextStyle::Button,
    );
    ui.painter().galley(
        egui::pos2(rect.left() + 6.0, rect.center().y - galley.size().y * 0.5),
        galley,
        ui.visuals().text_color(),
    );
    response
}

fn new_session_button(ui: &mut egui::Ui, selected: bool) -> egui::Response {
    let desired = egui::vec2(ui.available_width(), 28.0);
    let response = ui.add(
        egui::Button::new("")
            .selected(selected)
            .stroke(egui::Stroke::new(
                1.0_f32,
                ui.visuals().selection.stroke.color,
            ))
            .corner_radius(6.0)
            .min_size(desired),
    );
    let label = "+ New session";
    let rich = egui::RichText::new(label).size(14.0);
    let text = if response.hovered() || response.is_pointer_button_down_on() {
        rich.strong()
    } else {
        rich
    };
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (response.rect.width() - 12.0).max(1.0),
        egui::TextStyle::Button,
    );
    ui.painter().galley(
        egui::pos2(
            response.rect.center().x - galley.size().x * 0.5,
            response.rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        ui.visuals().selection.stroke.color,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response
}

fn server_header(ui: &mut egui::Ui, server: &str, state: &desktop::State) {
    egui::Frame::new()
        .fill(ui.visuals().code_bg_color)
        .stroke(egui::Stroke::new(
            1.0_f32,
            ui.visuals().widgets.noninteractive.bg_stroke.color,
        ))
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 20.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui::paint_server_latency(ui, state);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(server).strong().size(14.0))
                                .truncate(),
                        );
                    });
                },
            );
        });
}

fn paint_drop_marker(ui: &egui::Ui, rect: egui::Rect, after: bool) {
    let y = if after { rect.bottom() } else { rect.top() };
    ui.painter().hline(
        rect.x_range(),
        y,
        egui::Stroke::new(3.0_f32, ui.visuals().selection.stroke.color),
    );
}

impl Workspace {
    pub fn new(wake: Wake, startup: desktop::Startup) -> anyhow::Result<Self> {
        Self::try_new(wake, startup, |_, _| dialog::BrokenStore::Exit)?
            .ok_or_else(|| anyhow::anyhow!("saved tabs were unreadable"))
    }

    /// Open a workspace, asking with a system dialog if saved tabs cannot be
    /// read. `None` means the user chose to exit before the window opened.
    pub(crate) fn launch(wake: Wake, startup: desktop::Startup) -> anyhow::Result<Option<Self>> {
        Self::try_new(wake, startup, dialog::ask_clear_or_exit)
    }

    fn try_new(
        wake: Wake,
        startup: desktop::Startup,
        on_broken: impl Fn(&path::Path, &anyhow::Error) -> dialog::BrokenStore,
    ) -> anyhow::Result<Option<Self>> {
        let wake_composer = sync::Arc::clone(&wake);
        let mut workspace = Self {
            tabs: Vec::new(),
            active: 0,
            composer: spawn_tab(
                1,
                wake_composer,
                sync::Arc::new(ssh_config::Config::default()),
                None,
            )?,
            composer_open: true,
            next: 2,
            wake,
            config: sync::Arc::new(ssh_config::Config::default()),
            config_error: None,
            notice: None,
            // The demo must not read or overwrite a real saved workspace.
            store: (startup != desktop::Startup::Demo)
                .then(desktop::home_path)
                .flatten()
                .map(|home| store::path(&home)),
            save_error: None,
            fps: store::DEFAULT_FPS,
            idle: store::DEFAULT_IDLE,
            sidebar_width: store::DEFAULT_SIDEBAR_WIDTH,
            font_size: store::DEFAULT_FONT_SIZE,
            restore_tabs: true,
            about: false,
            refocus_after_dialog: false,
            about_icon: None,
            open_secs: 0,
            session_started: time::Instant::now(),
            echo_until: None,
            effect: None,
            effect_on: false,
            effect_pointer: None,
            suspend_clock: reconnect::AliveClock::now(),
            local_dirty: false,
            shut_down: false,
            renaming: None,
            submitted_rename: None,
        };
        if startup != desktop::Startup::Demo {
            workspace.reload_config();
            if !workspace.restore(on_broken)? {
                return Ok(None);
            }
        }
        if startup == desktop::Startup::Demo {
            workspace.push_idle_tab()?;
            workspace.composer_open = false;
            workspace.tabs[0].client.demo()?;
            workspace.tabs[0].label = "Demo".into();
            workspace.tabs[0].ui.open_terminal();
        } else {
            workspace.composer_open = workspace.tabs.is_empty();
        }
        Ok(Some(workspace))
    }

    /// Reopen saved tabs and reconnect each complete saved host/session. A tab
    /// with invalid or incomplete saved settings stays on its connection form.
    /// `Ok(false)` means the user chose to exit and the file was left alone.
    fn restore(
        &mut self,
        on_broken: impl Fn(&path::Path, &anyhow::Error) -> dialog::BrokenStore,
    ) -> anyhow::Result<bool> {
        self.restore_with(on_broken, |client, connection| client.connect(connection))
    }

    fn restore_with(
        &mut self,
        on_broken: impl Fn(&path::Path, &anyhow::Error) -> dialog::BrokenStore,
        mut resume: impl FnMut(&desktop::Client, desktop::Connection) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let Some(file) = self.store.clone() else {
            return Ok(true);
        };
        let saved = match store::load(&file) {
            Ok(Some(saved)) => saved,
            Ok(None) => return Ok(true),
            Err(error) => match on_broken(&file, &error) {
                dialog::BrokenStore::Exit => {
                    // Disable saving so a later persist cannot overwrite a file
                    // we refused to clear.
                    self.store = None;
                    return Ok(false);
                }
                dialog::BrokenStore::Clear => {
                    match fs::remove_file(&file) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).context(format!("clear {}", file.display()));
                        }
                    }
                    return Ok(true);
                }
            },
        };
        self.restore_tabs = saved.restore_tabs;
        self.sidebar_width = store::clamp_sidebar_width(saved.sidebar_width);
        self.font_size = store::clamp_font_size(saved.font_size);
        let saved_active = saved.active;
        let mut active_restored = false;
        let mut active_failure = false;
        if self.restore_tabs {
            for (saved_index, tab) in saved.tabs.into_iter().enumerate() {
                if tab.legacy {
                    // V0.3 saved one record per remote tmux session. Runtime
                    // discovery now treats every non-managed session equally,
                    // so these stale local compatibility records carry no
                    // selection or lifecycle authority.
                    continue;
                }
                let id = self.alloc_id();
                let mut restored = spawn_tab(
                    id,
                    sync::Arc::clone(&self.wake),
                    sync::Arc::clone(&self.config),
                    self.config_error.clone(),
                )?;
                restored.label = label(&tab);
                restored.ui.restore(tab);
                if let Some(ref error) = self.config_error {
                    // Without the SSH config there is no route, jump, or
                    // policy to resolve, and connecting with defaults could
                    // bypass a ProxyJump. Keep the tab, red and unconnected,
                    // so the saved workspace still has it once the config
                    // loads again.
                    restored.ui.open_terminal();
                    restored.client.disconnect();
                    restored.client.lock().error = Some(format!(
                        "{error}. Saved tabs were not reconnected; fix the file, then Reconnect."
                    ));
                    if saved_index == saved_active {
                        self.active = self.tabs.len();
                        active_restored = true;
                    }
                    self.tabs.push(restored);
                    continue;
                }
                let result = restored.ui.resume().and_then(|connection| {
                    let key = connection.server_key();
                    if let Some(existing) = self
                        .tabs
                        .iter()
                        .find(|tab| tab.server.as_ref() == Some(&key))
                    {
                        existing.client.ensure_policy(connection)?;
                        restored.client = sync::Arc::clone(&existing.client);
                    } else {
                        resume(&restored.client, connection)?;
                    }
                    restored.server = Some(key);
                    Ok(())
                });
                match result {
                    Ok(()) => {
                        if saved_index == saved_active {
                            self.active = self.tabs.len();
                            active_restored = true;
                        }
                        self.tabs.push(restored);
                    }
                    Err(error) => {
                        let message = format!("Could not resume {}: {error}", restored.label);
                        restored.client.disconnect();
                        restored.client.lock().error = Some(message.clone());
                        restored.ui.return_to_form();
                        if saved_index == saved_active {
                            // Keep the failed destination available for repair,
                            // but only on `+`, never as an empty registered tab.
                            self.composer = restored;
                            active_failure = true;
                        } else {
                            self.notice = Some(message);
                        }
                    }
                }
            }
        }
        if !active_restored {
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
        }
        self.composer_open = active_failure || self.tabs.is_empty();
        self.fps = store::clamp_fps(saved.fps);
        self.idle = saved.idle.min(store::MAX_IDLE);
        self.effect = saved.effect;
        self.effect_on = saved.effect.is_some();
        self.open_secs = saved.open_secs.min(store::MAX_OPEN_SECS);
        Ok(true)
    }

    pub(crate) fn repaint_interval(&self) -> time::Duration {
        time::Duration::from_secs_f64(1.0 / f64::from(store::clamp_fps(self.fps)))
    }

    /// Idle remote paint uses `fps` from the saved workspace. After a key, the
    /// next idle slot may run at up to 20 fps so echo is not a full cycle late.
    /// Wave, Matrix, and Retro override both and paint at 60 Hz.
    pub(crate) fn paint_interval(&self) -> time::Duration {
        let idle = self.repaint_interval();
        let paced = if self
            .echo_until
            .is_some_and(|until| time::Instant::now() < until)
        {
            idle.min(time::Duration::from_millis(50))
        } else {
            idle
        };
        if self.playing_effect().is_some() {
            paced.min(time::Duration::from_secs_f64(1.0 / 60.0))
        } else {
            paced
        }
    }

    /// The effect actually painting this frame. Settings picks which one; the
    /// refresh star only turns that choice on or off.
    pub(crate) fn playing_effect(&self) -> Option<store::PaintEffect> {
        self.effect.filter(|_| self.effect_on)
    }

    /// Post effect for this frame. None keeps the ordinary single-pass paint.
    pub(crate) fn effect_sample(
        &self,
        pixels_per_point: f32,
        time: f64,
        screen_px: [f32; 2],
    ) -> Option<ui::bend::Sample> {
        let effect = self.playing_effect()?;
        let pointer_px = self
            .effect_pointer
            .map(|point| [point.x * pixels_per_point, point.y * pixels_per_point])
            .unwrap_or([screen_px[0] * 0.5, screen_px[1] * 0.5]);
        Some(ui::bend::Sample {
            pointer_px,
            time: time as f32,
            effect,
        })
    }

    fn arm_echo(&mut self) {
        self.echo_until = Some(time::Instant::now() + self.repaint_interval());
    }

    /// `apply` queued work after this frame was painted. The next frame draws
    /// the updated header immediately.
    pub(crate) fn wants_followup_paint(&self) -> bool {
        self.local_dirty
    }

    /// Report whether anything currently visible changed. Worker revisions for
    /// the selected terminal stay pending until `show` paints it; consuming
    /// them here made a later coalesced wake look like a duplicate and skip
    /// the real frame. Hidden-tab output still does not repaint the selected
    /// terminal.
    pub(crate) fn remote_changed(&mut self) -> bool {
        let mut repaint = self.local_dirty;
        let mut echo = false;
        let now = time::Instant::now();
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let state = tab.client.lock();
            let revision = state.revision();
            if revision == tab.last_revision {
                continue;
            }
            let seen = Seen::of(tab, &state);
            drop(state);

            let before = tab.last_seen;
            let phase_changed = seen.phase != before.phase;
            let display_changed = seen.display != before.display;
            let fresh_output = seen.fresh_output(before);
            let was_quiet = self.idle > 0
                && live_phase(before.phase)
                && now.saturating_duration_since(tab.last_output)
                    >= time::Duration::from_secs(u64::from(self.idle));
            let visible = !self.composer_open && index == self.active;
            let row_changed = phase_changed || (fresh_output && was_quiet);
            if visible || row_changed {
                repaint = true;
            }
            if visible && display_changed {
                echo = true;
            }
            if !visible {
                tab.last_revision = revision;
                if fresh_output {
                    tab.last_output = now;
                }
                tab.last_seen = seen;
            }
        }

        let state = self.composer.client.lock();
        let revision = state.revision();
        if revision != self.composer.last_revision {
            if self.composer_open {
                repaint = true;
            } else {
                self.composer.last_revision = revision;
            }
        }
        drop(state);
        if echo {
            self.arm_echo();
        }
        repaint
    }

    fn show_about(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(time::Duration::from_secs(1));
        let mut fps = self.fps;
        let mut idle = self.idle;
        let mut font_size = self.font_size;
        let mut restore_tabs = self.restore_tabs;
        let mut effect = self.effect;
        let mut close = false;
        let open_for = format_open(self.open_secs_now());
        if self.about_icon.is_none()
            && let Some(icon) = about_icon()
        {
            self.about_icon =
                Some(ctx.load_texture("starcom-about-icon", icon, egui::TextureOptions::LINEAR));
        }
        let icon = self.about_icon.clone();
        let id = egui::Id::new("starcom-about");
        // First-frame Area size is 0 unless we name one; that clips the
        // contents and flashes egui's debug overflow (red) edges.
        let response = egui::Modal::new(id)
            .area(egui::Modal::default_area(id).default_size([400.0, 340.0]))
            .show(ctx, |ui| {
                ui.set_min_size(egui::vec2(380.0, 300.0));
                ui.set_width(380.0);
                egui::ScrollArea::vertical()
                    .max_height((ctx.content_rect().height() - 100.0).max(180.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if let Some(ref icon) = icon {
                                ui.add(egui::Image::new((icon.id(), egui::vec2(72.0, 72.0))));
                            }
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Starcom {}",
                                        env!("CARGO_PKG_VERSION")
                                    ))
                                    .heading(),
                                );
                                ui.hyperlink_to(
                                    "github.com/navigato-rs/starcom",
                                    "https://github.com/navigato-rs/starcom",
                                );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label("by");
                                    ui.label(egui::RichText::new("Dzmitry Malyshau").italics());
                                    ui.label("aka");
                                    ui.hyperlink_to("@kvark", "https://github.com/kvark");
                                });
                            });
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.label("Idle paint rate");
                            ui.add(
                                egui::DragValue::new(&mut fps)
                                    .range(1..=store::MAX_FPS)
                                    .suffix(" fps"),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("Shade a quiet tab after");
                            ui.add(
                                egui::DragValue::new(&mut idle)
                                    .range(0..=store::MAX_IDLE)
                                    .suffix(" seconds"),
                            );
                        });
                        ui.weak("0 seconds keeps a connected tab green.");
                        ui.horizontal(|ui| {
                            ui.label("Terminal font size");
                            ui.add(
                                egui::DragValue::new(&mut font_size)
                                    .range(store::MIN_FONT_SIZE..=store::MAX_FONT_SIZE)
                                    .suffix(" pt"),
                            );
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Screen effect");
                            for value in [None].into_iter().chain(
                                store::PaintEffect::ALL.into_iter().map(Some),
                            ) {
                                if ui
                                    .selectable_label(effect == value, store::effect_name(value))
                                    .clicked()
                                {
                                    effect = value;
                                }
                            }
                        });
                        ui.weak(
                            "Wave bends light around the pointer. Matrix is a green rain mask on lit pixels. Retro draws a curved CRT. The refresh star turns the chosen effect on and off.",
                        );
                        ui.add_space(6.0);
                        ui.checkbox(&mut restore_tabs, "Resume open tabs on startup");
                        ui.weak("Reconnects each saved host and tmux session automatically.");
                        ui.add_space(10.0);
                        ui.label(format!("Open for {open_for} in total"));
                        navigato_support::show(ui, crate::SUPPORT);
                        ui.add_space(8.0);
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
            });
        if close || response.should_close() {
            self.about = false;
            self.refocus_after_dialog = true;
        }
        if store::clamp_fps(fps) != self.fps
            || idle.min(store::MAX_IDLE) != self.idle
            || store::clamp_font_size(font_size) != self.font_size
            || restore_tabs != self.restore_tabs
            || effect != self.effect
        {
            self.fps = store::clamp_fps(fps);
            self.idle = idle.min(store::MAX_IDLE);
            self.font_size = store::clamp_font_size(font_size);
            self.restore_tabs = restore_tabs;
            self.effect = effect;
            self.effect_on = effect.is_some();
            self.persist();
        }
    }

    fn fold_open_time(&mut self) {
        let elapsed = self.session_started.elapsed().as_secs();
        self.open_secs = self
            .open_secs
            .saturating_add(elapsed)
            .min(store::MAX_OPEN_SECS);
        self.session_started = time::Instant::now();
    }

    fn open_secs_now(&self) -> u64 {
        self.open_secs
            .saturating_add(self.session_started.elapsed().as_secs())
            .min(store::MAX_OPEN_SECS)
    }

    /// Persist after a change to which tabs exist or where they point. A
    /// failure is reported once per distinct error and retried on the next
    /// change.
    fn persist(&mut self) {
        let Some(file) = self.store.clone() else {
            return;
        };
        self.fold_open_time();
        let tabs: Vec<_> = self.tabs.iter().map(|tab| tab.ui.saved()).collect();
        let saved = store::Workspace {
            tabs,
            active: self.active,
            restore_tabs: self.restore_tabs,
            fps: store::clamp_fps(self.fps),
            idle: self.idle.min(store::MAX_IDLE),
            sidebar_width: store::clamp_sidebar_width(self.sidebar_width),
            font_size: store::clamp_font_size(self.font_size),
            open_secs: self.open_secs.min(store::MAX_OPEN_SECS),
            effect: self.effect,
        };
        // A full disk or a briefly unwritable directory is retried on the
        // next change and at shutdown, rather than ending persistence.
        match store::save(&file, &saved) {
            Ok(()) => {
                if self.save_error.take().is_some() {
                    self.notice = Some("Tabs are saved again.".to_owned());
                }
            }
            Err(error) => {
                let error = format!("{error:#}");
                if self.save_error.as_deref() != Some(error.as_str()) {
                    self.notice = Some(format!("Could not save tabs: {error}"));
                }
                self.save_error = Some(error);
            }
        }
    }

    fn reorder_within_server(&mut self, id: u64, target: u64, after: bool) {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let Some(from) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let Some(target_index) = self.tabs.iter().position(|tab| tab.id == target) else {
            return;
        };
        if id == target || self.tabs[from].server != self.tabs[target_index].server {
            return;
        }
        let positions: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.server == self.tabs[from].server)
            .map(|(index, _)| index)
            .collect();
        let Some(from_group) = positions.iter().position(|&index| index == from) else {
            return;
        };
        let Some(target_group) = positions.iter().position(|&index| index == target_index) else {
            return;
        };
        let mut destination = target_group + usize::from(after);
        if from_group < destination {
            destination -= 1;
        }
        if from_group < destination {
            for index in from_group..destination {
                self.tabs.swap(positions[index], positions[index + 1]);
            }
        } else {
            for index in (destination..from_group).rev() {
                self.tabs.swap(positions[index], positions[index + 1]);
            }
        }
        if let Some(active_id) = active_id {
            self.active = self
                .tabs
                .iter()
                .position(|tab| tab.id == active_id)
                .unwrap_or(0);
        }
    }

    /// Gather each server's sessions into one block, in the sidebar's current
    /// order. A new session of an existing server is stored at the end of the
    /// tab list, and packing puts it back with that server before a close.
    fn pack_server_groups(&mut self) {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let order: Vec<_> = server_groups(&self.tabs)
            .into_iter()
            .map(|group| self.tabs[group[0]].server.clone())
            .collect();
        let before: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
        self.tabs.sort_by_key(|tab| {
            order
                .iter()
                .position(|server| server == &tab.server)
                .unwrap_or(usize::MAX)
        });
        if self
            .tabs
            .iter()
            .map(|tab| tab.id)
            .eq(before.iter().copied())
        {
            return;
        }
        if let Some(active_id) = active_id {
            self.active = self
                .tabs
                .iter()
                .position(|tab| tab.id == active_id)
                .unwrap_or(0);
        }
    }

    fn reorder_server(&mut self, id: u64, target: u64, after: bool) -> bool {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let Some(source) = self.tabs.iter().find(|tab| tab.id == id) else {
            return false;
        };
        let Some(target) = self.tabs.iter().find(|tab| tab.id == target) else {
            return false;
        };
        if source.server == target.server {
            return false;
        }
        let source_server = source.server.clone();
        let target_server = target.server.clone();
        let mut order: Vec<_> = server_groups(&self.tabs)
            .into_iter()
            .map(|group| self.tabs[group[0]].server.clone())
            .collect();
        let Some(source_index) = order.iter().position(|server| *server == source_server) else {
            return false;
        };
        let moved = order.remove(source_index);
        let Some(target_index) = order.iter().position(|server| *server == target_server) else {
            return false;
        };
        order.insert(target_index + usize::from(after), moved);
        let unchanged = server_groups(&self.tabs)
            .into_iter()
            .map(|group| self.tabs[group[0]].server.clone())
            .eq(order.iter().cloned());
        if unchanged {
            return false;
        }
        self.tabs.sort_by_key(|tab| {
            order
                .iter()
                .position(|server| *server == tab.server)
                .expect("every tab server came from the group order")
        });
        if let Some(active_id) = active_id {
            self.active = self
                .tabs
                .iter()
                .position(|tab| tab.id == active_id)
                .unwrap_or(0);
        }
        true
    }

    fn open_composer(&mut self) {
        self.cancel_transient();
        // Re-read ~/.ssh/config for this form only. Open sessions keep the
        // endpoint they already resolved.
        self.read_ssh_config();
        self.composer.ui.config = sync::Arc::clone(&self.config);
        self.composer.ui.config_load_error = self.config_error.clone();
        self.composer.ui.refresh_profile();
        self.composer_open = true;
    }

    fn push_idle_tab(&mut self) -> anyhow::Result<()> {
        let tab = spawn_tab(
            self.alloc_id(),
            sync::Arc::clone(&self.wake),
            sync::Arc::clone(&self.config),
            self.config_error.clone(),
        )?;
        self.tabs.push(tab);
        self.composer_open = false;
        self.active = self.tabs.len() - 1;
        Ok(())
    }

    fn promote_composer(&mut self) -> anyhow::Result<()> {
        let replacement = spawn_tab(
            self.alloc_id(),
            sync::Arc::clone(&self.wake),
            sync::Arc::clone(&self.config),
            self.config_error.clone(),
        )?;
        let tab = std::mem::replace(&mut self.composer, replacement);
        self.tabs.push(tab);
        self.composer_open = false;
        self.active = self.tabs.len() - 1;
        Ok(())
    }

    fn finish_tab_removal(&mut self, index: usize) {
        if index < self.active {
            self.active -= 1;
        }
        if self.tabs.is_empty() {
            self.active = 0;
            self.composer_open = true;
        } else {
            self.active = self.active.min(self.tabs.len() - 1);
        }
    }

    fn remove_tab(&mut self, index: usize) {
        let Some(id) = self.tabs.get(index).map(|tab| tab.id) else {
            return;
        };
        self.pack_server_groups();
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        self.cancel_transient();
        // The shared client drops only with its final logical tab; that drop
        // invalidates tokens and wakes the one server worker.
        self.tabs.remove(index);
        self.finish_tab_removal(index);
    }

    /// Undo a composer promotion when starting the request itself failed. Once
    /// a worker accepted an attachment, its registered tab remains until Exit.
    fn return_tab_to_composer(&mut self, index: usize) {
        self.cancel_transient();
        let mut tab = self.tabs.remove(index);
        let error = tab.client.error();
        tab.client.disconnect();
        if let Some(error) = error {
            tab.client.lock().error = Some(error);
        }
        tab.ui.return_to_form();
        self.finish_tab_removal(index);
        self.composer = tab;
        self.composer_open = true;
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next;
        self.next = self.next.checked_add(1).expect("tab identity exhausted");
        id
    }

    fn read_ssh_config(&mut self) {
        match desktop::home_path().map_or_else(
            || Err(anyhow::anyhow!("home directory is unavailable")),
            |home| ssh_config::Config::load(&home),
        ) {
            Ok(config) => {
                self.config = sync::Arc::new(config);
                self.config_error = None;
            }
            Err(error) => {
                self.config_error = Some(format!("Could not load SSH config: {error:#}"));
            }
        }
    }

    fn reload_config(&mut self) {
        self.read_ssh_config();
        for tab in self
            .tabs
            .iter_mut()
            .chain(std::iter::once(&mut self.composer))
        {
            tab.ui.config = sync::Arc::clone(&self.config);
            tab.ui.config_load_error = self.config_error.clone();
            tab.ui.refresh_profile();
        }
    }

    fn cancel_transient(&mut self) {
        for tab in &mut self.tabs {
            tab.ui.cancel_transient();
        }
        self.composer.ui.cancel_transient();
        self.renaming = None;
        self.submitted_rename = None;
    }

    pub fn terminal_focused(&self, ctx: &egui::Context) -> bool {
        !self.composer_open
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| tab.ui.terminal_focused(ctx))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }

    fn close_shortcut_action(&self) -> Action {
        let Some(tab) = self.tabs.get(self.active) else {
            return Action::None;
        };
        if self.composer_open {
            Action::Select(tab.id)
        } else {
            Action::Close(tab.id)
        }
    }

    fn apply_renamed_session(&mut self) {
        let mut events = Vec::new();
        for index in 0..self.tabs.len() {
            if self.tabs[..index]
                .iter()
                .any(|tab| sync::Arc::ptr_eq(&tab.client, &self.tabs[index].client))
            {
                continue;
            }
            if let Some((window, name)) = self.tabs[index]
                .client
                .take_renamed()
                .or_else(|| self.tabs[index].client.take_rename_revert())
            {
                events.push((sync::Arc::clone(&self.tabs[index].client), window, name));
            }
        }
        let mut changed = false;
        for (client, window, name) in events {
            if let Some(tab) = self.tabs.iter_mut().find(|tab| {
                sync::Arc::ptr_eq(&tab.client, &client) && tab.ui.current_window() == Some(window)
            }) && name != tab.ui.session_name()
            {
                tab.ui.set_session_name(name);
                tab.label = label(&tab.ui.saved());
                changed = true;
            }
        }
        if changed {
            self.persist();
        }
    }

    fn apply_remote_window_names(&mut self) {
        let mut changed = false;
        for tab in &mut self.tabs {
            let Some(window) = tab.ui.current_window() else {
                continue;
            };
            let name = {
                let state = tab.client.lock();
                state
                    .view
                    .as_ref()
                    .and_then(|view| view.window_name(window))
                    .map(str::to_owned)
            };
            if let Some(name) = name
                && name != tab.ui.session_name()
            {
                tab.ui.set_session_name(name);
                tab.label = label(&tab.ui.saved());
                changed = true;
            }
        }
        if changed {
            self.persist();
        }
    }

    fn apply_remote_closures(&mut self) {
        let mut events = Vec::new();
        for index in 0..self.tabs.len() {
            if self.tabs[..index]
                .iter()
                .any(|tab| sync::Arc::ptr_eq(&tab.client, &self.tabs[index].client))
            {
                continue;
            }
            let client = sync::Arc::clone(&self.tabs[index].client);
            let session = client.take_session_closed();
            let windows = client.take_closed_windows();
            if session || !windows.is_empty() {
                events.push((client, session, windows));
            }
        }
        if events.is_empty() {
            return;
        }
        let mut remove = Vec::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            if events.iter().any(|(client, session, windows)| {
                sync::Arc::ptr_eq(&tab.client, client)
                    && (*session
                        || tab.ui.current_window().map_or_else(
                            || {
                                tab.ui
                                    .saved()
                                    .window
                                    .map(tmuxctl::WindowId)
                                    .is_some_and(|window| windows.contains(&window))
                            },
                            |window| windows.contains(&window),
                        ))
            }) {
                remove.push(index);
            }
        }
        if remove.is_empty() {
            return;
        }
        let ids: Vec<_> = remove.iter().map(|&index| self.tabs[index].id).collect();
        for id in ids {
            if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                self.remove_tab(index);
            }
        }
        self.persist();
    }

    fn apply_moved_session(&mut self) -> anyhow::Result<()> {
        let moved = self.tabs.iter().find_map(|tab| {
            tab.client
                .take_moved_session()
                .map(|moved| (sync::Arc::clone(&tab.client), moved))
        });
        let Some((client, moved)) = moved else {
            return Ok(());
        };
        let source = self
            .tabs
            .iter()
            .position(|tab| {
                sync::Arc::ptr_eq(&tab.client, &client)
                    && tab.ui.current_window() == Some(moved.source)
            })
            .context("the source logical session disappeared during its pane move")?;
        let mut saved = self.tabs[source].ui.saved();
        saved.session.clone_from(&moved.name);
        saved.window = Some(moved.window.0);
        saved.pane = None;
        let mut tab = spawn_tab(
            self.alloc_id(),
            sync::Arc::clone(&self.wake),
            sync::Arc::clone(&self.config),
            self.config_error.clone(),
        )?;
        tab.label = label(&saved);
        tab.ui.restore(saved);
        tab.client = client;
        tab.server = self.tabs[source].server.clone();

        let insert_at = source + 1;
        self.tabs.insert(insert_at, tab);
        self.active = insert_at;
        self.composer_open = false;
        self.renaming = Some(SessionRename {
            id: self.tabs[self.active].id,
            draft: self.tabs[self.active].ui.session_name().to_owned(),
            focus: true,
        });
        self.persist();
        Ok(())
    }

    pub fn show(&mut self, root: &mut egui::Ui) -> Action {
        // Ids from another tmux server go first: a restarted server reuses
        // window ids, so its closures must not match a tab bound before it.
        for tab in &mut self.tabs {
            let state = tab.client.lock();
            tab.ui.forget_foreign_ids(&state);
        }
        self.apply_remote_closures();
        if let Err(error) = self.apply_moved_session() {
            self.notice = Some(error.to_string());
        }
        if let Some(migration) = self.composer.client.take_migrated() {
            self.composer.ui.migration_completed(&migration);
        }
        for tab in self
            .tabs
            .iter_mut()
            .chain(std::iter::once(&mut self.composer))
        {
            tab.ui.set_font_size(self.font_size);
        }
        self.local_dirty = false;
        self.apply_renamed_session();
        self.apply_remote_window_names();
        let mut navigation = Action::None;
        let mut reorder = None;
        let mut rename_to: Option<(u64, String)> = None;
        let composer_server = self
            .composer
            .ui
            .server_connection()
            .ok()
            .map(|connection| connection.server_key());
        let connected_servers = self
            .tabs
            .iter()
            .filter(|tab| live_phase(tab.client.phase()))
            .map(|tab| tab.ui.server_name().trim().to_owned())
            .filter(|server| !server.is_empty())
            .collect();
        self.composer.ui.set_connected_servers(connected_servers);
        let unavailable = self
            .tabs
            .iter()
            .filter(|tab| {
                composer_server
                    .as_ref()
                    .is_some_and(|server| tab.server.as_ref() == Some(server))
            })
            .map(|tab| tab.ui.session_name().to_owned())
            .filter(|session| !session.is_empty())
            .collect();
        self.composer.ui.set_unavailable_sessions(unavailable);
        let new = egui::KeyboardShortcut::new(
            if cfg!(target_os = "macos") {
                egui::Modifiers::MAC_CMD
            } else {
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT
            },
            egui::Key::T,
        );
        let close = egui::KeyboardShortcut::new(new.modifiers, egui::Key::W);
        if root.input_mut(|input| input.consume_shortcut(&new)) {
            navigation = Action::New;
        }
        if root.input_mut(|input| input.consume_shortcut(&close)) {
            navigation = self.close_shortcut_action();
        }
        let mut toggle_effect = false;
        let effect = self.effect;
        let effect_on = self.effect_on;
        let sidebar = egui::Panel::left("session-sidebar")
            .resizable(true)
            .default_size(f32::from(self.sidebar_width))
            .size_range(
                f32::from(store::MIN_SIDEBAR_WIDTH)..=f32::from(store::MAX_SIDEBAR_WIDTH),
            )
            .frame(
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 6,
                        right: 6,
                        top: 4,
                        bottom: 4,
                    })
                    .fill(root.visuals().panel_fill),
            )
            .show_inside(root, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
                let idle_fill = ui.visuals().widgets.inactive.weak_bg_fill;
                let idle_hover = lift(idle_fill, 32);
                let idle_after = time::Duration::from_secs(u64::from(self.idle));
                let now = time::Instant::now();
                for tab in &mut self.tabs {
                    let state = tab.client.lock();
                    let seen = Seen::of(tab, &state);
                    drop(state);
                    if seen.fresh_output(tab.last_seen) {
                        tab.last_output = now;
                    }
                    tab.last_seen = seen;
                }

                let add = new_session_button(ui, self.composer_open)
                    .on_hover_text("New connection");
                if add.clicked() {
                    navigation = Action::New;
                }
                paint_tab_fills(ui, idle_fill, idle_hover);

                let (newest_quiet, oldest_quiet) = if self.idle == 0 {
                    (time::Duration::ZERO, time::Duration::ZERO)
                } else {
                    let ages = self.tabs.iter().filter_map(|tab| {
                        let since = now.saturating_duration_since(tab.last_output);
                        (live_phase(tab_phase(tab)) && since >= idle_after).then_some(since)
                    });
                    ages.fold(
                        (time::Duration::MAX, time::Duration::ZERO),
                        |(newest, oldest), age| (newest.min(age), oldest.max(age)),
                    )
                };
                let footer_height = 34.0 + if self.notice.is_some() { 26.0 } else { 0.0 };
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - footer_height).max(1.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let mut server_reorder = None;
                        let mut dragging_server = None;
                        let mut server_spans = Vec::new();
                        let groups = server_groups(&self.tabs);
                        for group in groups {
                            let first = group[0];
                            let first_id = self.tabs[first].id;
                            let server = self.tabs[first].ui.server_name().trim();
                            let server = if server.is_empty() { "Demo" } else { server };
                            let drag_id = ui.id().with(("server-drag", first_id));
                            let header = ui
                                .dnd_drag_source(drag_id, (), |ui| {
                                    let state = self.tabs[first].client.lock();
                                    server_header(ui, server, &state);
                                })
                                .response
                                .on_hover_text("Drag to reorder servers");
                            let group_top = header.rect.top();
                            let group_left = header.rect.left();
                            let group_right = header.rect.right();
                            if ui.ctx().is_being_dragged(drag_id) {
                                dragging_server = Some(first_id);
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                                ui.ctx().request_repaint();
                            }

                            for index in group {
                                let id = self.tabs[index].id;
                                let phase = tab_phase(&self.tabs[index]);
                                let option_names = {
                                    let state = self.tabs[index].client.lock();
                                    self.tabs[index].ui.option_names(&state)
                                };
                                ui.push_id(id, |ui| {
                                    if self.renaming.as_ref().is_some_and(|rename| rename.id == id)
                                    {
                                        let rename = self.renaming.as_mut().expect("checked");
                                        let edit = egui::TextEdit::singleline(&mut rename.draft)
                                            .desired_width(ui.available_width())
                                            .font(egui::TextStyle::Button)
                                            .hint_text("session name");
                                        let mut output = edit.show(ui);
                                        let response = &output.response;
                                        if rename.focus {
                                            response.request_focus();
                                            output.state.cursor.set_char_range(Some(
                                                egui::text::CCursorRange::two(
                                                    egui::text::CCursor::new(0),
                                                    egui::text::CCursor::new(
                                                        rename.draft.chars().count(),
                                                    ),
                                                ),
                                            ));
                                            output.state.store(ui.ctx(), response.id);
                                            rename.focus = false;
                                        }
                                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
                                        match rename_key_outcome(
                                            enter,
                                            escape,
                                            response.lost_focus(),
                                        ) {
                                            RenameKey::Submit => {
                                                let draft = self
                                                    .renaming
                                                    .as_ref()
                                                    .expect("checked")
                                                    .draft
                                                    .trim()
                                                    .to_owned();
                                                rename_to = Some((id, draft));
                                                self.renaming = None;
                                            }
                                            RenameKey::Cancel => self.renaming = None,
                                            RenameKey::Keep => {}
                                        }
                                        return;
                                    }

                                    let selected = !self.composer_open && index == self.active;
                                    let since = now.saturating_duration_since(
                                        self.tabs[index].last_output,
                                    );
                                    let quiet = self.idle > 0 && live_phase(phase) && since >= idle_after;
                                    if self.idle > 0 && live_phase(phase) {
                                        let wait = if quiet {
                                            time::Duration::from_secs(60)
                                        } else {
                                            idle_after.saturating_sub(since)
                                        };
                                        ui.ctx().request_repaint_after(wait);
                                    }
                                    let color = tab_color(
                                        phase,
                                        idle_fill,
                                        quiet.then_some(since),
                                        newest_quiet,
                                        oldest_quiet,
                                    );
                                    let text = egui::RichText::new(compact_tab_title(
                                        &self.tabs[index].label,
                                    ))
                                    .size(16.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(250, 250, 250));
                                    let response =
                                        session_row(ui, text, selected, color, lift(color, 32))
                                            .on_hover_ui(|ui| {
                                                if !option_names.is_empty() {
                                                    ui.weak(if option_names.len() == 1 {
                                                        "1 note".to_owned()
                                                    } else {
                                                        format!("{} notes", option_names.len())
                                                    });
                                                    for name in &option_names {
                                                        ui.label(name);
                                                    }
                                                    ui.separator();
                                                }
                                                ui.weak(if phase == desktop::Phase::Watching {
                                                    "Click to switch · double-click to rename · drag to reorder"
                                                } else {
                                                    "Click to switch · drag to reorder"
                                                });
                                            });
                                    response.dnd_set_drag_payload(id);
                                    if response.dragged() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                                        ui.ctx().request_repaint();
                                    }
                                    if let Some(dragged) = response.dnd_hover_payload::<u64>()
                                        && *dragged != id
                                        && self
                                            .tabs
                                            .iter()
                                            .find(|tab| tab.id == *dragged)
                                            .is_some_and(|tab| {
                                                tab.server == self.tabs[index].server
                                            })
                                    {
                                        let after = ui
                                            .input(|input| input.pointer.interact_pos())
                                            .is_some_and(|pointer| {
                                                pointer.y >= response.rect.center().y
                                            });
                                        paint_drop_marker(ui, response.rect, after);
                                        if let Some(dragged) =
                                            response.dnd_release_payload::<u64>()
                                        {
                                            reorder = Some((*dragged, id, after));
                                        }
                                    }
                                    if busy_phase(phase) {
                                        let indicator = egui::Rect::from_center_size(
                                            egui::pos2(
                                                response.rect.right() - 10.0,
                                                response.rect.center().y,
                                            ),
                                            egui::vec2(14.0, 14.0),
                                        );
                                        ui::paint_activity_indicator(
                                            ui,
                                            indicator,
                                            ui.ctx().time(),
                                        );
                                        ui.ctx()
                                            .request_repaint_after(time::Duration::from_millis(50));
                                    }
                                    if response.double_clicked()
                                        && phase == desktop::Phase::Watching
                                        && self.tabs[index].ui.saved().interactive
                                    {
                                        self.notice = None;
                                        ui.ctx().memory_mut(|memory| {
                                            if let Some(focused) = memory.focused() {
                                                memory.surrender_focus(focused);
                                            }
                                        });
                                        self.renaming = Some(SessionRename {
                                            id,
                                            draft: self.tabs[index].ui.session_name().to_owned(),
                                            focus: true,
                                        });
                                        ui.ctx().request_repaint();
                                    } else if response.clicked() || response.double_clicked() {
                                        navigation = Action::Select(id);
                                        self.renaming = None;
                                    }
                                });
                            }
                            ui.add_space(4.0);
                            server_spans.push((
                                first_id,
                                egui::Rect::from_min_max(
                                    egui::pos2(group_left, group_top),
                                    egui::pos2(group_right, ui.cursor().min.y),
                                ),
                            ));
                        }
                        if let Some(dragged) = dragging_server
                            && let Some(pointer) = ui.input(|input| input.pointer.interact_pos())
                            && let Some((target, after)) =
                                server_drag_target(&server_spans, dragged, pointer.y)
                        {
                            server_reorder = Some((dragged, target, after));
                        }
                        if let Some((id, target, after)) = server_reorder {
                            navigation = Action::ReorderServer { id, target, after };
                        }
                    });

                if let Some(ref notice) = self.notice {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(notice.as_str()).color(ui.visuals().error_fg_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(notice);
                }
                if !self.composer_open
                    && let Some(tab) = self.tabs.get_mut(self.active)
                {
                    let client = sync::Arc::clone(&tab.client);
                    let state = client.lock();
                    if tab.ui
                        .show_sidebar_controls(ui, &state, effect, effect_on, &mut toggle_effect)
                    {
                        self.about = true;
                    }
                } else if ui::DesktopUi::show_sidebar_settings(ui) {
                    self.about = true;
                }
            });
        if toggle_effect && self.effect.is_some() {
            self.effect_on = !self.effect_on;
        }
        if self.playing_effect().is_some() {
            if let Some(pointer) = root.ctx().input(|input| input.pointer.latest_pos()) {
                self.effect_pointer = Some(pointer);
            }
            root.ctx()
                .request_repaint_after(time::Duration::from_secs_f64(1.0 / 60.0));
        }
        let resize_id = egui::Id::new("session-sidebar").with("__resize");
        if let Some(response) = root.ctx().read_response(resize_id)
            && (response.dragged() || response.drag_stopped())
        {
            self.sidebar_width =
                store::clamp_sidebar_width(sidebar.response.rect.width().round() as u16);
            if response.drag_stopped() {
                self.persist();
            }
        }
        if self.about {
            self.show_about(root.ctx());
        }
        if root.input(|input| !input.raw.hovered_files.is_empty()) {
            root.ctx().set_cursor_icon(egui::CursorIcon::Copy);
        }
        if self.composer_open {
            self.composer
                .ui
                .take_dropped_files(root.ctx(), &self.composer.client.lock());
        } else if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.ui.take_dropped_files(root.ctx(), &tab.client.lock());
        }
        if let Some((id, target, after)) = reorder {
            navigation = Action::Reorder { id, target, after };
        }
        if let Some((id, name)) = rename_to {
            self.submitted_rename = Some((id, name));
        }
        if let Some((id, name)) = self.submitted_rename.clone() {
            return Action::Tab(id, Box::new(ui::Action::RenameSession(name)));
        }
        if matches!(
            navigation,
            Action::New | Action::Select(_) | Action::Close(_)
        ) {
            // Switching tabs consumes the whole navigation frame. Keyboard and
            // clipboard events collected for the old tab cannot hit the new one.
            self.pump_hidden_uploads(root.ctx(), None);
            return navigation;
        }
        let (id, action) = if self.composer_open || self.tabs.is_empty() {
            self.composer_open = true;
            let action = root
                .push_id(self.composer.id, |root| {
                    self.composer
                        .ui
                        .show(root, &mut self.composer.client.lock())
                })
                .inner;
            ack_painted(&mut self.composer);
            (self.composer.id, action)
        } else {
            let tab = &mut self.tabs[self.active];
            let renaming = self
                .renaming
                .as_ref()
                .is_some_and(|rename| rename.id == tab.id);
            if self.about {
                tab.ui.yield_terminal_focus(root.ctx());
            } else if self.refocus_after_dialog {
                if root
                    .ctx()
                    .memory(|memory| memory.top_modal_layer().is_none())
                {
                    self.refocus_after_dialog = false;
                    tab.ui.arm_focus_restore();
                } else {
                    root.ctx().request_repaint();
                }
            }
            let action = root
                .push_id(tab.id, |root| {
                    if renaming || self.about {
                        tab.ui
                            .show_without_terminal_focus(root, &mut tab.client.lock())
                    } else {
                        tab.ui.show(root, &mut tab.client.lock())
                    }
                })
                .inner;
            ack_painted(tab);
            (tab.id, action)
        };
        self.pump_hidden_uploads(root.ctx(), Some(id));
        if !matches!(navigation, Action::None) {
            // The selected tab was still painted this frame, keeping its egui
            // ids alive until the navigation action is applied.
            return navigation;
        }
        Action::Tab(id, Box::new(action))
    }

    /// Finish SFTP uploads on tabs that are off-screen this frame so a
    /// session switch still completes the transfer.
    fn pump_hidden_uploads(&mut self, ctx: &egui::Context, skip: Option<u64>) {
        let mut finished = Vec::new();
        for tab in self
            .tabs
            .iter_mut()
            .chain(std::iter::once(&mut self.composer))
        {
            if Some(tab.id) == skip {
                continue;
            }
            if let Some((target, paths)) = tab.ui.poll_upload(ctx) {
                finished.push((tab.id, target, paths));
            }
        }
        for (id, target, paths) in finished {
            let tab = if self.composer.id == id {
                &mut self.composer
            } else if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                &mut self.tabs[index]
            } else {
                continue;
            };
            let steps = tab.ui.complete_upload(&tab.client.lock(), target, &paths);
            // A full input queue or a reconnect must not lose the paths after
            // "Uploaded" was announced: say where the files went instead.
            if let Err(error) = submit_frame(tab, steps, &mut || None) {
                tab.ui.upload_not_pasted(&paths, &format!("{error:#}"));
            }
        }
    }

    /// Apply once, after egui finished its potentially repeated layout passes.
    pub fn apply(&mut self, action: Action, mut clipboard: impl FnMut() -> Option<String>) {
        let nothing_to_do = match &action {
            Action::None => true,
            Action::Tab(_, tab_action) => matches!(**tab_action, ui::Action::None),
            _ => false,
        };
        if nothing_to_do {
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            match action {
                Action::None => {}
                Action::New => {
                    self.open_composer();
                }
                Action::Select(id) => {
                    if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                        self.cancel_transient();
                        self.composer_open = false;
                        self.active = index;
                        self.tabs[index].ui.arm_focus_restore();
                        self.persist();
                    }
                }
                Action::Reorder { id, target, after } => {
                    self.reorder_within_server(id, target, after);
                    self.persist();
                }
                Action::ReorderServer { id, target, after } => {
                    if self.reorder_server(id, target, after) {
                        self.persist();
                    }
                }
                Action::Close(id) => {
                    if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                        self.remove_tab(index);
                        self.persist();
                    }
                }
                Action::Tab(id, action) => {
                    let mut save = false;
                    let mut follow_input = false;
                    let mut close_after_exit = None;
                    let mut return_to_composer = false;
                    let mut promoted_composer = false;
                    let composer_connect = self.composer_open
                        && id == self.composer.id
                        && matches!(action.as_ref(), ui::Action::Connect(_));
                    let composer_create = self.composer_open
                        && id == self.composer.id
                        && matches!(action.as_ref(), ui::Action::CreateSession(_));
                    let session_create = matches!(action.as_ref(), ui::Action::CreateSession(_));
                    // A tab restored while the SSH config was unreadable has no
                    // server yet; its Reconnect joins one another tab attached.
                    let unbound_connect = matches!(action.as_ref(), ui::Action::Connect(_))
                        && self
                            .tabs
                            .iter()
                            .any(|tab| tab.id == id && tab.server.is_none());
                    // One server, one client. Connect joins it in any phase,
                    // restarting it if it stopped; a second client would split
                    // the server's tabs across two attachments and two
                    // reconnect schedules. Create needs it live or starting;
                    // a stopped or reconnecting server goes through the
                    // one-shot create, whose Connect then joins here.
                    let reusable = if composer_connect || session_create || unbound_connect {
                        match action.as_ref() {
                            ui::Action::Connect(connection) => {
                                let key = connection.server_key();
                                self.tabs
                                    .iter()
                                    .find(|tab| tab.id != id && tab.server.as_ref() == Some(&key))
                                    .map(|tab| sync::Arc::clone(&tab.client))
                            }
                            ui::Action::CreateSession(connection) => {
                                let key = connection.server_key();
                                self.tabs
                                    .iter()
                                    .find(|tab| {
                                        tab.server.as_ref() == Some(&key)
                                            && (live_phase(tab.client.phase())
                                                || tab.client.phase() == desktop::Phase::Connecting)
                                    })
                                    .map(|tab| sync::Arc::clone(&tab.client))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let promote = composer_connect || (composer_create && reusable.is_some());
                    {
                        if promote {
                            self.promote_composer()?;
                            promoted_composer = true;
                        }
                        let tab = if self.composer_open && id == self.composer.id {
                            &mut self.composer
                        } else {
                            let Some(tab) =
                                self.tabs.get_mut(self.active).filter(|tab| tab.id == id)
                            else {
                                return Ok(());
                            };
                            tab
                        };
                        let result = match *action {
                            ui::Action::None => Ok(()),
                            ui::Action::Connect(connection) => {
                                let key = connection.server_key();
                                let started = if let Some(client) = reusable {
                                    if attached_phase(client.phase()) {
                                        client.ensure_policy(connection.clone())
                                    } else {
                                        client.reconnect(connection.clone())
                                    }
                                    .map(|()| tab.client = client)
                                } else if tab.server.is_some() {
                                    tab.client.reconnect(connection)
                                } else {
                                    tab.client.connect(connection)
                                }
                                .map(|()| {
                                    tab.server = Some(key);
                                    tab.label = label(&tab.ui.saved());
                                    tab.ui.reset_client_size();
                                    tab.ui.open_terminal();
                                });
                                // Remember where a successful connection pointed, so
                                // the next start reopens the same form.
                                save = started.is_ok();
                                return_to_composer = promoted_composer && started.is_err();
                                started
                            }
                            ui::Action::ListSessions(connection) => {
                                tab.client.list_sessions(connection)
                            }
                            ui::Action::MigrateSession(connection, source) => {
                                tab.client.migrate_session(connection, source)
                            }
                            ui::Action::TerminateSession(connection, source) => {
                                tab.client.terminate_session(connection, source)
                            }
                            ui::Action::CancelDiscovery => {
                                tab.client.cancel_discovery();
                                Ok(())
                            }
                            ui::Action::CreateSession(connection) => {
                                if let Some(client) = reusable {
                                    let key = connection.server_key();
                                    let name = connection.window.clone();
                                    let mut policy = connection;
                                    policy.access = crate::session::Access::Interactive;
                                    let started = client
                                        .ensure_policy(policy)
                                        .and_then(|()| client.create_window(name))
                                        .map(|()| {
                                            tab.client = client;
                                            tab.server = Some(key);
                                            tab.label = label(&tab.ui.saved());
                                            tab.ui.reset_client_size();
                                            tab.ui.open_terminal();
                                        });
                                    save = started.is_ok();
                                    return_to_composer = promoted_composer && started.is_err();
                                    started
                                } else {
                                    // The first window deliberately starts the managed
                                    // session through a bounded one-shot connection.
                                    tab.client
                                        .create_session(connection, crate::core::Size::default())
                                }
                            }
                            ui::Action::RenameSession(name) => {
                                self.submitted_rename = None;
                                anyhow::ensure!(
                                    tab.ui.saved().interactive,
                                    "read-only sessions cannot be renamed"
                                );
                                let parsed = core::SessionName::new(name)?;
                                let previous = tab.ui.session_name().to_owned();
                                if parsed.as_str() == previous {
                                    Ok(())
                                } else {
                                    let window = tab.ui.current_window().ok_or_else(|| {
                                        anyhow::anyhow!("logical session window is unavailable")
                                    })?;
                                    tab.client.rename_window(window, parsed, previous)
                                }
                            }
                            ui::Action::EditWindowOption { edit, steps } => {
                                let edit = match edit {
                                    ui::WindowOptionEdit::Set {
                                        window,
                                        previous,
                                        option,
                                    } => tab.client.set_window_option(window, previous, option),
                                    ui::WindowOptionEdit::Delete { window, name } => {
                                        tab.client.delete_window_option(window, name)
                                    }
                                };
                                let frame = if steps.is_empty() {
                                    Ok((false, false))
                                } else {
                                    submit_frame(tab, steps, &mut clipboard)
                                };
                                if let Ok((frame_save, frame_follow)) = &frame {
                                    save |= *frame_save;
                                    follow_input |= *frame_follow;
                                }
                                edit.and(frame.map(|_| ()))
                            }
                            ui::Action::Disconnect => {
                                // Explicit local exit removes a live or failed
                                // tab. An orderly remote final-pane exit is the
                                // other removal path.
                                close_after_exit = Some(id);
                                Ok(())
                            }
                            // Resolve clipboard reads in place so the whole frame
                            // still reaches the worker as one ordered, atomic batch.
                            ui::Action::Frame(steps) => {
                                let (frame_save, frame_follow) =
                                    submit_frame(tab, steps, &mut clipboard)?;
                                save |= frame_save;
                                follow_input |= frame_follow;
                                Ok(())
                            }
                            ui::Action::ReloadConfig => {
                                self.reload_config();
                                return Ok(());
                            }
                        };
                        if let Err(error) = result {
                            tab.client.lock().error = Some(error.to_string());
                            if session_create {
                                tab.ui.cancel_transient();
                            }
                        }
                    }
                    if follow_input {
                        self.arm_echo();
                    }
                    if save {
                        self.persist();
                    }
                    if return_to_composer
                        && let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
                    {
                        self.return_tab_to_composer(index);
                        self.persist();
                    }
                    if let Some(id) = close_after_exit
                        && let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
                    {
                        self.remove_tab(index);
                        self.persist();
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.notice = Some(error.to_string());
        }
        self.local_dirty = true;
        (self.wake)();
    }

    /// If wall time jumped while this process's monotonic clock did not, the
    /// machine slept. Wake SSH workers so they can treat the control stream as
    /// lost instead of sitting on "Connected" until the next keystroke.
    pub(crate) fn notice_suspend(&mut self) {
        if !self.suspend_clock.suspended() {
            return;
        }
        self.suspend_clock = reconnect::AliveClock::now();
        for tab in &self.tabs {
            tab.client.nudge();
        }
    }

    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.cancel_transient();
        // Save before dropping the tabs: the forms are the thing being saved.
        self.persist();
        self.tabs.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_server(host: &str) -> desktop::ServerKey {
        desktop::Connection {
            options: crate::ssh::Options {
                host: host.into(),
                port: 22,
                user: "tester".into(),
                known_hosts: path::PathBuf::from("known_hosts"),
                authentication: crate::ssh::Authentication::agent(),
                host_key_alias: None,
                strict_host_key_checking: crate::ssh::StrictHostKeyChecking::Yes,
                timeout: time::Duration::from_secs(1),
                jumps: Vec::new(),
            },
            session: core::SessionName::new("starcom").unwrap(),
            window: core::SessionName::new("window").unwrap(),
            socket: None,
            history: 1,
            access: crate::session::Access::Interactive,
            reconnect: true,
        }
        .server_key()
    }

    #[test]
    fn enter_confirms_rename_even_when_the_field_also_loses_focus() {
        assert_eq!(rename_key_outcome(true, false, true), RenameKey::Submit);
        assert_eq!(rename_key_outcome(true, false, false), RenameKey::Submit);
        assert_eq!(rename_key_outcome(false, true, true), RenameKey::Cancel);
        assert_eq!(rename_key_outcome(false, false, true), RenameKey::Cancel);
        assert_eq!(rename_key_outcome(false, false, false), RenameKey::Keep);
    }

    #[test]
    fn a_restarted_servers_closure_spares_a_tab_bound_on_the_old_server() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let screen = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run_ui(screen(), |root| {
            workspace.show(root);
        });
        let tabs = workspace.tabs.len();
        let window = workspace.tabs[0].ui.current_window().unwrap();
        {
            // The server restarted, and its own window with the same id closed.
            let mut state = workspace.tabs[0].client.lock();
            state.instance = Some("200-0-5".into());
            state
                .view
                .as_mut()
                .unwrap()
                .apply(tmuxctl::Notification::WindowClose(window));
        }
        let _ = ctx.run_ui(screen(), |root| {
            workspace.show(root);
        });
        assert_eq!(workspace.tabs.len(), tabs, "the closure was another window");
    }

    #[test]
    fn the_settings_dialog_keeps_keys_from_the_terminal() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let screen = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            events,
            ..Default::default()
        };
        let run = |workspace: &mut Workspace, events| {
            let mut action = Action::None;
            let _ = ctx.run_ui(screen(events), |root| {
                action = workspace.show(root);
            });
            action
        };
        // The bytes a frame sends to its terminal. A frame can also carry
        // other steps, such as the client size Starcom reports once the pane
        // has kept one size for 200 ms, which a slow run reaches mid-test.
        let sent = |action: &Action| -> Vec<u8> {
            let Action::Tab(_, ref inner) = *action else {
                return Vec::new();
            };
            let ui::Action::Frame(ref steps) = **inner else {
                return Vec::new();
            };
            steps
                .iter()
                .flat_map(|step| match *step {
                    ui::Step::Send(_, crate::input::Action::Bytes(ref bytes)) => bytes.clone(),
                    _ => Vec::new(),
                })
                .collect()
        };
        {
            let mut state = workspace.tabs[0].client.lock();
            state.phase = desktop::Phase::Watching;
            state.access = crate::session::Access::Interactive;
        }
        run(&mut workspace, vec![]);
        run(&mut workspace, vec![]);
        assert!(workspace.tabs[0].ui.terminal_focused(&ctx));
        let typed = run(&mut workspace, vec![egui::Event::Text("x".into())]);
        assert_eq!(
            sent(&typed),
            b"x",
            "the focused terminal takes typing, or this test proves nothing"
        );

        workspace.about = true;
        run(&mut workspace, vec![]);
        assert!(!workspace.tabs[0].ui.terminal_focused(&ctx));
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let action = run(&mut workspace, vec![escape]);
        assert_eq!(
            sent(&action),
            b"",
            "Escape closing the dialog reached the terminal"
        );
        assert!(!workspace.about, "Escape closes the dialog");
        run(&mut workspace, vec![]);
        run(&mut workspace, vec![]);
        assert!(
            workspace.tabs[0].ui.terminal_focused(&ctx),
            "closing the dialog gives the keyboard back to the terminal"
        );
    }

    #[test]
    fn a_hidden_tabs_upload_names_its_paths_when_input_is_refused() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let tab = &mut workspace.tabs[0];
        *tab.client.lock() = desktop::State::interactive_demo().unwrap();
        let pane = *tab
            .client
            .lock()
            .view
            .as_ref()
            .unwrap()
            .panes()
            .keys()
            .next()
            .unwrap();
        let target = tab.client.target(pane).unwrap();
        // The input queue is full, so the paste of the paths is refused.
        let mut refused = false;
        for _ in 0..100_000 {
            if tab
                .client
                .submit(target, crate::input::Action::Bytes(b"x".to_vec()))
                .is_err()
            {
                refused = true;
                break;
            }
        }
        assert!(refused);
        tab.ui
            .upload_finished(target, vec!["/tmp/starcom-1-0-notes.txt".to_owned()]);
        workspace.pump_hidden_uploads(&egui::Context::default(), None);
        let notice = workspace.tabs[0].ui.notice_text().unwrap();
        assert!(
            notice.contains("/tmp/starcom-1-0-notes.txt") && notice.contains("not pasted"),
            "{notice}"
        );
    }

    #[test]
    fn enter_in_the_real_tab_editor_submits_the_rename() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let id = workspace.tabs[0].id;
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let screen = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            ..Default::default()
        };
        // Let the terminal consume its one-time generation focus request before
        // the tab editor asks for focus, matching a real already-open tab.
        let _ = ctx.run_ui(screen(), |root| {
            workspace.show(root);
        });
        workspace.renaming = Some(SessionRename {
            id,
            draft: "Demo".into(),
            focus: true,
        });
        let _ = ctx.run_ui(screen(), |root| {
            workspace.show(root);
        });
        let _ = ctx.run_ui(screen(), |root| {
            workspace.show(root);
        });
        let input = egui::RawInput {
            events: vec![egui::Event::Text("replacement".into())],
            ..screen()
        };
        let _ = ctx.run_ui(input, |root| {
            workspace.show(root);
        });
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..screen()
        };
        let mut action = Action::None;
        let _ = ctx.run_ui(input, |root| {
            action = workspace.show(root);
        });
        assert!(
            matches!(&action, Action::Tab(tab, inner) if *tab == id && matches!(**inner, ui::Action::RenameSession(ref name) if name == "replacement")),
            "the first typing must replace the selected generated name; draft={:?}, submitted={:?}",
            workspace
                .renaming
                .as_ref()
                .map(|rename| rename.draft.as_str()),
            workspace.submitted_rename,
        );
    }

    #[test]
    fn a_submitted_rename_survives_a_second_show_pass() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let id = workspace.tabs[0].id;
        workspace.submitted_rename = Some((id, "renamed".into()));
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            ..Default::default()
        };
        let mut action = Action::None;
        let _ = ctx.run_ui(input.clone(), |root| {
            action = workspace.show(root);
        });
        assert!(
            matches!(action, Action::Tab(tab, ref inner) if tab == id && matches!(**inner, ui::Action::RenameSession(ref name) if name == "renamed")),
            "first pass keeps the submitted rename"
        );
        let mut action = Action::None;
        let _ = ctx.run_ui(input, |root| {
            action = workspace.show(root);
        });
        assert!(
            matches!(action, Action::Tab(tab, ref inner) if tab == id && matches!(**inner, ui::Action::RenameSession(ref name) if name == "renamed")),
            "a later layout pass must not drop the rename for terminal Enter"
        );
    }

    #[test]
    fn a_quiet_connected_tab_turns_blue() {
        let idle = egui::Color32::from_rgb(40, 40, 40);
        let recent = time::Duration::from_secs(30);
        let old_age = time::Duration::from_secs(10 * 24 * 3600);
        let live = tab_color(desktop::Phase::Watching, idle, None, recent, old_age);
        let fresh = tab_color(
            desktop::Phase::Watching,
            idle,
            Some(recent),
            recent,
            old_age,
        );
        let old = tab_color(
            desktop::Phase::Watching,
            idle,
            Some(old_age),
            recent,
            old_age,
        );
        assert_ne!(live, fresh);
        assert!(fresh.g() > old.g(), "the newest quiet tab stays greener");
        assert!(
            old.b() > fresh.b(),
            "the oldest quiet tab moves toward blue"
        );
        let five_days = time::Duration::from_secs(5 * 24 * 3600);
        let ten_days = old_age;
        let five = quiet_color(five_days, recent, ten_days);
        let ten = quiet_color(ten_days, recent, ten_days);
        let channel = |color: egui::Color32| {
            i32::from(color.r()) + i32::from(color.g()) + i32::from(color.b())
        };
        let span = (channel(fresh) - channel(old)).abs();
        let decade = (channel(five) - channel(ten)).abs();
        assert!(
            decade * 3 < span,
            "five quiet days and ten stay close on the log scale: {decade} vs {span}"
        );
        assert_ne!(
            tab_color(desktop::Phase::Failed, idle, None, recent, old_age),
            tab_color(desktop::Phase::Reconnecting, idle, None, recent, old_age),
            "a broken tab is red, not the reconnecting yellow"
        );
        assert_eq!(
            tab_color(desktop::Phase::Failed, idle, Some(recent), recent, old_age),
            tab_color(desktop::Phase::Disconnected, idle, None, recent, old_age),
        );
        assert_eq!(
            tab_color(desktop::Phase::Resynchronizing, idle, None, recent, old_age),
            live,
            "a layout rebuild is not a yellow reconnect"
        );
        assert!(!busy_phase(desktop::Phase::Resynchronizing));
    }

    #[test]
    fn open_time_formats_compactly() {
        assert_eq!(format_open(8), "8s");
        assert_eq!(format_open(90), "1m");
        assert_eq!(format_open(3720), "1h 2m");
        assert_eq!(format_open(86_400 * 2 + 3_600), "2d 1h");
    }

    #[test]
    fn switching_sessions_keeps_an_in_flight_upload() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        let first = workspace.tabs[0].id;
        let second = workspace.tabs[1].id;
        workspace.apply(Action::Select(first), || None);
        let cancel = workspace.tabs[0].ui.arm_dummy_upload();
        workspace.apply(Action::Select(second), || None);
        assert_eq!(workspace.active, 1);
        assert!(
            !cancel.load(sync::atomic::Ordering::Acquire),
            "switching sessions must keep the upload running"
        );
        assert!(
            workspace
                .tabs
                .iter()
                .find(|tab| tab.id == first)
                .expect("source tab")
                .ui
                .has_in_flight_upload()
        );

        workspace.apply(Action::New, || None);
        assert!(
            !cancel.load(sync::atomic::Ordering::Acquire),
            "opening + must keep the upload running"
        );

        workspace.apply(Action::Close(first), || None);
        assert!(
            cancel.load(sync::atomic::Ordering::Acquire),
            "closing the uploading session stops the transfer"
        );
    }

    #[test]
    fn plus_opens_the_composer_without_a_new_tab() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        assert_eq!(workspace.tabs.len(), 1);
        workspace.apply(Action::New, || None);
        assert_eq!(workspace.tabs.len(), 1);
        assert!(workspace.composer_open);
        assert!(workspace.composer.ui.showing_form());
    }

    #[test]
    fn closing_the_composer_does_not_close_the_hidden_session() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let live = workspace.tabs[0].id;
        workspace.open_composer();
        assert!(matches!(
            workspace.close_shortcut_action(),
            Action::Select(id) if id == live
        ));
        workspace.composer_open = false;
        assert!(matches!(
            workspace.close_shortcut_action(),
            Action::Close(id) if id == live
        ));
    }

    #[test]
    fn connecting_from_the_composer_registers_a_tab() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.open_composer();
        let composer = workspace.composer.id;
        workspace.promote_composer().unwrap();
        assert_eq!(workspace.tabs.len(), 2);
        assert!(!workspace.composer_open);
        assert_eq!(workspace.tabs[1].id, composer);
        assert_ne!(workspace.composer.id, composer);
    }

    #[test]
    fn exit_removes_every_registered_tab() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        let first = workspace.tabs[0].id;
        workspace.apply(Action::Select(first), || None);
        workspace.apply(Action::Tab(first, Box::new(ui::Action::Disconnect)), || {
            None
        });
        assert_eq!(workspace.tabs.len(), 1);
        assert_ne!(workspace.tabs[0].id, first);

        workspace.tabs[0].ui.restore(store::Tab {
            destination: "dev".into(),
            host: "10.0.0.2".into(),
            session: "work".into(),
            ..store::Tab::default()
        });
        workspace.tabs[0].label = label(&workspace.tabs[0].ui.saved());
        let id = workspace.tabs[0].id;
        workspace.apply(Action::Tab(id, Box::new(ui::Action::Disconnect)), || None);
        assert!(workspace.tabs.is_empty());
        assert!(workspace.composer_open);
    }

    #[test]
    fn a_failed_empty_tab_stays_registered() {
        let workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let failed_id = workspace.tabs[0].id;
        {
            let mut state = workspace.tabs[0].client.lock();
            state.view = None;
            state.phase = desktop::Phase::Failed;
            state.error = Some("authentication failed".into());
        }

        assert_eq!(workspace.tabs.len(), 1);
        assert_eq!(workspace.tabs[0].id, failed_id);
        assert!(!workspace.composer_open);
    }

    #[test]
    fn a_remote_last_pane_exit_removes_its_logical_tab() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        paint(&mut workspace);
        assert_eq!(
            workspace.tabs[0].ui.current_window(),
            Some(tmuxctl::WindowId(0))
        );
        workspace.tabs[0]
            .client
            .lock()
            .view
            .as_mut()
            .unwrap()
            .apply(tmuxctl::Notification::UnlinkedWindowClose(
                tmuxctl::WindowId(0),
            ));

        workspace.apply_remote_closures();

        assert!(workspace.tabs.is_empty());
        assert!(workspace.composer_open);
    }

    fn named_windows(windows: &[(u32, u32, &str)]) -> crate::snapshot::View {
        let panes = windows
            .iter()
            .map(|(pane, window, _)| {
                let state = crate::snapshot::State::parse(&format!(
                    "%{pane}|@{window}|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|0|0|0|0|0|1|"
                ))
                .unwrap();
                crate::snapshot::Pane::restore(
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
        crate::snapshot::View::new_named(tmuxctl::SessionId(0), panes, names).unwrap()
    }

    #[test]
    fn a_missing_window_does_not_fail_its_siblings() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.tabs[1].client = sync::Arc::clone(&workspace.tabs[0].client);
        workspace.tabs[0].ui.restore(store::Tab {
            session: "work".into(),
            window: Some(1),
            pane: Some(1),
            ..store::Tab::default()
        });
        workspace.tabs[0].ui.open_terminal();
        workspace.tabs[1].ui.restore(store::Tab {
            session: "build".into(),
            window: Some(2),
            pane: Some(2),
            ..store::Tab::default()
        });
        workspace.tabs[1].ui.open_terminal();
        {
            let mut state = workspace.tabs[0].client.lock();
            state.phase = desktop::Phase::Watching;
            state.view = Some(named_windows(&[(1, 1, "work"), (2, 2, "build")]));
            state.generation = 1;
        }

        paint(&mut workspace);
        assert_eq!(tab_phase(&workspace.tabs[0]), desktop::Phase::Watching);
        assert_eq!(tab_phase(&workspace.tabs[1]), desktop::Phase::Watching);

        {
            let mut state = workspace.tabs[0].client.lock();
            state.view = Some(named_windows(&[(1, 1, "work")]));
            state.generation = 2;
            state.phase = desktop::Phase::Watching;
            state.failure = None;
            state.error = None;
        }
        paint(&mut workspace);
        assert_eq!(tab_phase(&workspace.tabs[0]), desktop::Phase::Watching);
        assert_eq!(tab_phase(&workspace.tabs[1]), desktop::Phase::Failed);
        assert_eq!(
            workspace.tabs[0].client.phase(),
            desktop::Phase::Watching,
            "the shared server stays attached"
        );
    }

    #[test]
    fn a_missing_duplicate_named_window_does_not_fail_its_siblings() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.tabs[1].client = sync::Arc::clone(&workspace.tabs[0].client);
        workspace.tabs[0].ui.restore(store::Tab {
            session: "work".into(),
            window: Some(1),
            pane: Some(1),
            ..store::Tab::default()
        });
        workspace.tabs[0].ui.open_terminal();
        workspace.tabs[1].ui.restore(store::Tab {
            session: "work".into(),
            window: Some(2),
            pane: Some(2),
            ..store::Tab::default()
        });
        workspace.tabs[1].ui.open_terminal();
        {
            let mut state = workspace.tabs[0].client.lock();
            state.phase = desktop::Phase::Watching;
            state.view = Some(named_windows(&[(1, 1, "work"), (2, 2, "work")]));
            state.generation = 1;
        }

        paint(&mut workspace);
        assert_eq!(tab_phase(&workspace.tabs[0]), desktop::Phase::Watching);
        assert_eq!(tab_phase(&workspace.tabs[1]), desktop::Phase::Watching);

        {
            let mut state = workspace.tabs[0].client.lock();
            state.view = Some(named_windows(&[(1, 1, "work")]));
            state.generation = 2;
            state.phase = desktop::Phase::Watching;
            state.failure = None;
            state.error = None;
        }
        paint(&mut workspace);
        assert_eq!(tab_phase(&workspace.tabs[0]), desktop::Phase::Watching);
        assert_eq!(tab_phase(&workspace.tabs[1]), desktop::Phase::Failed);
        assert_eq!(
            workspace.tabs[0].ui.current_window(),
            Some(tmuxctl::WindowId(1))
        );
        assert_eq!(
            workspace.tabs[1].ui.current_window(),
            Some(tmuxctl::WindowId(2))
        );
        assert_eq!(
            workspace.tabs[0].client.phase(),
            desktop::Phase::Watching,
            "the shared server stays attached"
        );
    }

    #[test]
    fn long_tab_names_are_compact_without_splitting_unicode() {
        let label = "abcdefghijklmnopqrstuvw界yz";
        let title = compact_tab_title(label);
        assert!(title.ends_with('…'));
        assert_eq!(title.chars().count(), 25);
    }

    #[test]
    fn a_background_failed_tab_is_not_closed_from_under_you() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.active = 0;
        workspace.composer_open = false;
        let background = workspace.tabs[1].id;
        {
            let mut state = workspace.tabs[1].client.lock();
            state.view = None;
            state.phase = desktop::Phase::Failed;
            state.error = Some("The remote tmux server exited.".into());
        }

        assert!(
            workspace.tabs.iter().any(|tab| tab.id == background),
            "a failed background tab stays so it is not deleted from saved state"
        );
        assert!(workspace.notice.is_none());
        assert!(!workspace.composer_open);
    }

    #[test]
    fn tabs_are_labelled_by_session_only() {
        assert_eq!(
            label(&store::Tab {
                host: "build.example.test".into(),
                session: "ci".into(),
                ..store::Tab::default()
            }),
            "ci"
        );
        assert_eq!(
            label(&store::Tab {
                destination: "dev".into(),
                host: "10.0.0.2".into(),
                session: "work".into(),
                ..store::Tab::default()
            }),
            "work"
        );
        assert_eq!(label(&store::Tab::default()), NEW_CONNECTION);
    }

    #[test]
    fn vertical_reordering_keeps_the_active_session() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let first = workspace.tabs[0].id;
        workspace.push_idle_tab().unwrap();
        let second = workspace.tabs[1].id;
        workspace.active = 0;
        workspace.apply(
            Action::Reorder {
                id: second,
                target: first,
                after: false,
            },
            || None,
        );
        assert_eq!(workspace.tabs[0].id, second);
        assert_eq!(workspace.tabs[1].id, first);
        assert_eq!(workspace.tabs[workspace.active].id, first);
    }

    #[test]
    fn server_reordering_moves_the_whole_group_and_keeps_the_active_session() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.push_idle_tab().unwrap();
        let first_a = workspace.tabs[0].id;
        let only_b = workspace.tabs[1].id;
        let second_a = workspace.tabs[2].id;
        workspace.tabs[0].server = Some(test_server("a.example.test"));
        workspace.tabs[1].server = Some(test_server("b.example.test"));
        workspace.tabs[2].server = Some(test_server("a.example.test"));
        workspace.active = 2;

        workspace.apply(
            Action::ReorderServer {
                id: first_a,
                target: only_b,
                after: true,
            },
            || None,
        );

        assert_eq!(
            workspace.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            vec![only_b, first_a, second_a]
        );
        assert_eq!(workspace.tabs[workspace.active].id, second_a);
    }

    #[test]
    fn closing_one_session_keeps_its_server_in_place() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.push_idle_tab().unwrap();
        let first_a = workspace.tabs[0].id;
        let only_b = workspace.tabs[1].id;
        let second_a = workspace.tabs[2].id;
        workspace.tabs[0].server = Some(test_server("a.example.test"));
        workspace.tabs[1].server = Some(test_server("b.example.test"));
        workspace.tabs[2].server = Some(test_server("a.example.test"));

        workspace.apply(Action::Close(first_a), || None);

        assert_eq!(
            workspace.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            vec![second_a, only_b]
        );
    }

    #[test]
    fn server_drag_moves_when_the_pointer_crosses_another_group() {
        let spans = [
            (
                1,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 40.0)),
            ),
            (
                2,
                egui::Rect::from_min_max(egui::pos2(0.0, 40.0), egui::pos2(100.0, 80.0)),
            ),
            (
                3,
                egui::Rect::from_min_max(egui::pos2(0.0, 80.0), egui::pos2(100.0, 120.0)),
            ),
        ];
        assert_eq!(server_drag_target(&spans, 1, 50.0), None);
        assert_eq!(server_drag_target(&spans, 1, 70.0), Some((2, true)));
        assert_eq!(server_drag_target(&spans, 1, 90.0), Some((3, false)));
        assert_eq!(server_drag_target(&spans, 1, 130.0), Some((3, true)));
        assert_eq!(server_drag_target(&spans, 2, 60.0), None);
    }

    #[test]
    fn new_tab_preserves_existing_session_and_close_only_detaches_its_client() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let original = workspace.tabs[0].id;
        workspace.push_idle_tab().unwrap();
        assert_eq!(workspace.tabs.len(), 2);
        assert_eq!(workspace.tabs[0].client.phase(), desktop::Phase::Demo);
        assert_eq!(workspace.tabs[1].client.phase(), desktop::Phase::Idle);
        workspace.apply(Action::Close(workspace.tabs[1].id), || None);
        assert_eq!(workspace.tabs.len(), 1);
        assert_eq!(workspace.tabs[0].id, original);
        assert_eq!(workspace.tabs[0].client.phase(), desktop::Phase::Demo);
        workspace.shutdown();
        workspace.shutdown();
        assert!(workspace.tabs.is_empty());
    }
    #[test]
    fn stale_tab_actions_do_not_modify_the_current_tab() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let original = workspace.tabs[0].id;
        workspace.push_idle_tab().unwrap();
        workspace.apply(
            Action::Tab(original, Box::new(ui::Action::Disconnect)),
            || None,
        );
        assert_eq!(workspace.tabs[0].client.phase(), desktop::Phase::Demo);
        assert_eq!(workspace.tabs[1].client.phase(), desktop::Phase::Idle);
    }

    #[test]
    fn a_failed_save_is_retried_on_the_next_change() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-save-retry-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        std::fs::create_dir_all(&directory).unwrap();
        // A file where the store's directory belongs makes every write fail.
        let blocked = directory.join("starcom");
        std::fs::write(&blocked, b"").unwrap();
        let file = blocked.join("workspace.conf");

        let mut workspace = idle_workspace(Some(file.clone()));
        workspace.persist();
        assert!(workspace.save_error.is_some());
        assert!(
            workspace
                .notice
                .take()
                .unwrap()
                .starts_with("Could not save tabs")
        );
        workspace.persist();
        assert!(
            workspace.notice.is_none(),
            "the same failure is announced once"
        );

        std::fs::remove_file(&blocked).unwrap();
        workspace.font_size = 17;
        workspace.persist();
        assert!(workspace.save_error.is_none());
        assert_eq!(
            workspace.notice.take().as_deref(),
            Some("Tabs are saved again.")
        );
        assert_eq!(store::load(&file).unwrap().unwrap().font_size, 17);
    }

    #[test]
    fn tabs_restored_without_their_ssh_config_share_one_attachment() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-config-share-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        // Nothing listens on the discard port, so connecting fails at once.
        let tab = |session: &str| store::Tab {
            destination: "127.0.0.1".into(),
            host: "127.0.0.1".into(),
            user: "alice".into(),
            session: session.into(),
            port: 9,
            interactive: true,
            reconnect: false,
            ..store::Tab::default()
        };
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![tab("work"), tab("logs")],
                active: 0,
                restore_tabs: true,
                fps: store::DEFAULT_FPS,
                idle: store::DEFAULT_IDLE,
                sidebar_width: store::DEFAULT_SIDEBAR_WIDTH,
                font_size: store::DEFAULT_FONT_SIZE,
                open_secs: 0,
                effect: None,
            },
        )
        .unwrap();
        let mut workspace = idle_workspace(Some(file));
        workspace.config_error = Some("Could not load SSH config: unterminated quote".into());
        assert!(
            workspace
                .restore_with(|_, _| dialog::BrokenStore::Exit, |_, _| Ok(()))
                .unwrap()
        );
        assert!(!sync::Arc::ptr_eq(
            &workspace.tabs[0].client,
            &workspace.tabs[1].client
        ));

        // The file is fixed; each red tab's Reconnect.
        workspace.config_error = None;
        for tab in &mut workspace.tabs {
            tab.ui.config_load_error = None;
            tab.ui.refresh_profile();
        }
        for index in 0..2 {
            workspace.active = index;
            let id = workspace.tabs[index].id;
            let connection = workspace.tabs[index].ui.form_connection().unwrap();
            workspace.apply(
                Action::Tab(id, Box::new(ui::Action::Connect(connection))),
                || None,
            );
        }
        assert!(
            sync::Arc::ptr_eq(&workspace.tabs[0].client, &workspace.tabs[1].client),
            "one server, one attachment"
        );
        workspace.tabs[0].client.disconnect();
    }

    #[test]
    fn an_unreadable_ssh_config_keeps_saved_tabs_without_connecting() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-config-error-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        let tab = |destination: &str, session: &str| store::Tab {
            destination: destination.into(),
            host: destination.into(),
            user: "alice".into(),
            session: session.into(),
            port: 22,
            interactive: true,
            reconnect: true,
            ..store::Tab::default()
        };
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![tab("bastioned", "work"), tab("bastioned", "logs")],
                active: 1,
                restore_tabs: true,
                fps: store::DEFAULT_FPS,
                idle: store::DEFAULT_IDLE,
                sidebar_width: store::DEFAULT_SIDEBAR_WIDTH,
                font_size: store::DEFAULT_FONT_SIZE,
                open_secs: 0,
                effect: None,
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file.clone()));
        workspace.config_error = Some("Could not load SSH config: unterminated quote".into());
        let mut resumed = 0;
        assert!(
            workspace
                .restore_with(
                    |_, _| dialog::BrokenStore::Exit,
                    |_, _| {
                        resumed += 1;
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert_eq!(resumed, 0, "no saved tab connects without its SSH config");
        assert_eq!(workspace.tabs.len(), 2);
        assert_eq!(workspace.active, 1);
        for tab in &workspace.tabs {
            let state = tab.client.lock();
            assert_eq!(
                state.phase,
                desktop::Phase::Disconnected,
                "red, offering Reconnect"
            );
            assert!(
                state
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("unterminated quote")
            );
            drop(state);
            assert!(
                tab.ui.form_connection().is_err(),
                "the form refuses to resolve a route without the config"
            );
        }
        workspace.persist();
        let reloaded = store::load(&file).unwrap().unwrap();
        assert_eq!(reloaded.tabs.len(), 2, "the saved tabs survive");
        assert_eq!(reloaded.tabs[1].session, "logs");
    }

    #[test]
    fn saved_tabs_resume_their_saved_host_and_session_automatically() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![
                    store::Tab {
                        destination: "dev".into(),
                        host: "10.0.0.2".into(),
                        user: "alice".into(),
                        session: "work".into(),
                        port: 2222,
                        known_hosts: "/tmp/known_hosts".into(),
                        history: 300,
                        interactive: true,
                        reconnect: true,
                        ..store::Tab::default()
                    },
                    store::Tab {
                        host: "build.example.test".into(),
                        user: "bob".into(),
                        session: "ci".into(),
                        port: 22,
                        known_hosts: "/tmp/known_hosts".into(),
                        history: 200,
                        ..store::Tab::default()
                    },
                ],
                active: 1,
                restore_tabs: true,
                fps: store::DEFAULT_FPS,
                idle: store::DEFAULT_IDLE,
                sidebar_width: store::DEFAULT_SIDEBAR_WIDTH,
                font_size: store::DEFAULT_FONT_SIZE,
                open_secs: 0,
                effect: None,
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file.clone()));
        let mut resumed = Vec::new();
        assert!(
            workspace
                .restore_with(
                    |_, _| dialog::BrokenStore::Exit,
                    |_, connection| {
                        resumed.push((
                            connection.options.host,
                            connection.session.as_str().to_owned(),
                            connection.window.as_str().to_owned(),
                        ));
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert!(workspace.restore_tabs);
        assert_eq!(workspace.tabs.len(), 2);
        assert_eq!(workspace.active, 1);
        assert_eq!(
            resumed,
            [
                ("10.0.0.2".into(), "starcom".into(), "work".into()),
                ("build.example.test".into(), "starcom".into(), "ci".into())
            ]
        );
        // The injected connector keeps this test off the network. Opening the
        // terminal here proves production startup will show connection progress
        // and then the restored tmux view, not the server chooser.
        for tab in &workspace.tabs {
            assert!(!tab.ui.showing_form());
        }
        assert_eq!(workspace.tabs[0].label, "work");
        assert_eq!(workspace.tabs[1].label, "ci");
        assert!(!workspace.composer_open);
        workspace.persist();
        let reloaded = store::load(&file).unwrap().unwrap();
        assert_eq!(reloaded.tabs.len(), 2);
        assert_eq!(reloaded.tabs[0].host, "10.0.0.2");
        assert_eq!(reloaded.tabs[0].port, 2222);
        assert_eq!(reloaded.tabs[0].session, "work");
        assert_eq!(reloaded.tabs[1].session, "ci");
        assert_eq!(reloaded.active, 1);

        // The native lifecycle can request shutdown more than once. A later
        // call must not replace the first call's saved tabs with the cleared
        // in-memory list.
        workspace.shutdown();
        workspace.shutdown();
        assert_eq!(store::load(&file).unwrap().unwrap().tabs.len(), 2);

        let mut reopened = idle_workspace(Some(file));
        let mut resumed_again = 0;
        assert!(
            reopened
                .restore_with(
                    |_, _| dialog::BrokenStore::Exit,
                    |_, _| {
                        resumed_again += 1;
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert_eq!(reopened.tabs.len(), 2);
        assert_eq!(resumed_again, 2);
        assert_eq!(reopened.active, 1);
        assert!(!reopened.composer_open);
    }

    #[test]
    fn one_open_tab_survives_shutdown_and_the_next_startup() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-one-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");

        let mut closing = idle_workspace(Some(file.clone()));
        closing.push_idle_tab().unwrap();
        let saved = store::Tab {
            destination: "dev".into(),
            host: "dev.example.test".into(),
            user: "alice".into(),
            session: "work".into(),
            window: Some(0),
            pane: Some(1),
            port: 22,
            known_hosts: "/tmp/known_hosts".into(),
            history: store::DEFAULT_HISTORY,
            interactive: true,
            reconnect: true,
            ..store::Tab::default()
        };
        closing.tabs[0].label = label(&saved);
        closing.tabs[0].ui.restore(saved);
        closing.shutdown();
        closing.shutdown();

        let on_disk = store::load(&file).unwrap().unwrap();
        assert!(on_disk.restore_tabs);
        assert_eq!(on_disk.tabs.len(), 1);
        assert_eq!(on_disk.tabs[0].destination, "dev");
        assert_eq!(on_disk.tabs[0].window, Some(0));
        assert_eq!(on_disk.tabs[0].pane, Some(1));

        let mut started = idle_workspace(Some(file));
        let mut resumed = None;
        assert!(
            started
                .restore_with(
                    |_, _| dialog::BrokenStore::Exit,
                    |_, connection| {
                        resumed = Some((
                            connection.options.host,
                            connection.session.as_str().to_owned(),
                            connection.window.as_str().to_owned(),
                        ));
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert_eq!(started.tabs.len(), 1);
        assert_eq!(started.tabs[0].ui.saved().window, Some(0));
        assert_eq!(started.tabs[0].ui.saved().pane, Some(1));
        assert_eq!(started.tabs[0].label, "work");
        assert_eq!(
            resumed,
            Some(("dev.example.test".into(), "starcom".into(), "work".into()))
        );
        assert!(!started.tabs[0].ui.showing_form());
        assert!(!started.composer_open);
    }

    #[test]
    fn legacy_saves_do_not_preselect_or_start_a_client() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-legacy-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![store::Tab {
                    host: "zork.example.test".into(),
                    user: "alice".into(),
                    session: "zork/0".into(),
                    legacy: true,
                    known_hosts: "/tmp/known_hosts".into(),
                    history: store::DEFAULT_HISTORY,
                    interactive: true,
                    reconnect: true,
                    ..store::Tab::default()
                }],
                ..store::Workspace::default()
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file.clone()));
        let mut resumed = 0;
        workspace
            .restore_with(
                |_, _| dialog::BrokenStore::Exit,
                |_, _| {
                    resumed += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(resumed, 0, "a legacy attachment started a runtime client");
        assert!(workspace.tabs.is_empty());
        assert!(workspace.composer_open);
        assert!(workspace.composer.ui.form.destination().is_empty());
        assert!(workspace.composer.ui.session_name().is_empty());

        workspace.persist();
        let saved = store::load(&file).unwrap().unwrap();
        assert!(saved.tabs.is_empty());
    }

    #[test]
    fn an_incomplete_active_saved_tab_moves_to_the_composer() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-incomplete-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![store::Tab {
                    destination: "dev".into(),
                    host: "dev.example.test".into(),
                    known_hosts: "/tmp/known_hosts".into(),
                    ..store::Tab::default()
                }],
                ..store::Workspace::default()
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file));
        let mut attempts = 0;
        assert!(
            workspace
                .restore_with(
                    |_, _| dialog::BrokenStore::Exit,
                    |_, _| {
                        attempts += 1;
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert_eq!(attempts, 0);
        assert!(workspace.tabs.is_empty());
        assert!(workspace.composer_open);
        assert!(workspace.composer.ui.showing_form());
        assert!(
            workspace
                .composer
                .client
                .error()
                .is_some_and(|error| error.contains("choose a session"))
        );
    }

    #[test]
    fn disabled_tab_restore_starts_with_an_empty_workspace() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-no-restore-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![store::Tab {
                    destination: "dev".into(),
                    host: "dev.example.test".into(),
                    ..store::Tab::default()
                }],
                restore_tabs: false,
                ..store::Workspace::default()
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file));
        assert!(workspace.restore(|_, _| dialog::BrokenStore::Exit).unwrap());
        assert!(!workspace.restore_tabs);
        assert!(workspace.tabs.is_empty());
        assert!(workspace.composer_open);
    }

    fn idle_workspace(store: Option<path::PathBuf>) -> Workspace {
        let wake: Wake = sync::Arc::new(|| {});
        Workspace {
            tabs: Vec::new(),
            active: 0,
            composer: spawn_tab(
                1,
                sync::Arc::clone(&wake),
                sync::Arc::new(ssh_config::Config::default()),
                None,
            )
            .unwrap(),
            composer_open: true,
            next: 2,
            wake,
            config: sync::Arc::new(ssh_config::Config::default()),
            config_error: None,
            notice: None,
            store,
            save_error: None,
            fps: store::DEFAULT_FPS,
            idle: store::DEFAULT_IDLE,
            sidebar_width: store::DEFAULT_SIDEBAR_WIDTH,
            font_size: store::DEFAULT_FONT_SIZE,
            restore_tabs: true,
            about: false,
            refocus_after_dialog: false,
            about_icon: None,
            open_secs: 0,
            session_started: time::Instant::now(),
            echo_until: None,
            effect: None,
            effect_on: false,
            effect_pointer: None,
            suspend_clock: reconnect::AliveClock::now(),
            local_dirty: false,
            shut_down: false,
            renaming: None,
            submitted_rename: None,
        }
    }

    #[test]
    fn restored_windows_on_one_server_share_one_client_and_resume() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-shared-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("workspace.conf");
        let tab = |session: &str| store::Tab {
            host: "zork.example.test".into(),
            user: "alice".into(),
            session: session.into(),
            known_hosts: "/tmp/known_hosts".into(),
            port: 22,
            history: store::DEFAULT_HISTORY,
            interactive: true,
            reconnect: true,
            ..store::Tab::default()
        };
        store::save(
            &file,
            &store::Workspace {
                tabs: vec![tab("work"), tab("build")],
                ..store::Workspace::default()
            },
        )
        .unwrap();

        let mut workspace = idle_workspace(Some(file));
        let mut resumed = Vec::new();
        workspace
            .restore_with(
                |_, _| dialog::BrokenStore::Exit,
                |_, connection| {
                    resumed.push(connection.window.as_str().to_owned());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(resumed, ["work"]);
        assert_eq!(workspace.tabs.len(), 2);
        assert!(sync::Arc::ptr_eq(
            &workspace.tabs[0].client,
            &workspace.tabs[1].client
        ));
        assert_eq!(workspace.tabs[0].server, workspace.tabs[1].server);
    }

    fn broken_workspace(file: path::PathBuf) -> Workspace {
        idle_workspace(Some(file))
    }

    #[test]
    fn an_unreadable_saved_workspace_is_left_alone_when_the_user_exits() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-bad-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("workspace.conf");
        let original = "[tab]\nport not-a-number\n";
        std::fs::write(&file, original).unwrap();
        let mut workspace = broken_workspace(file.clone());
        assert!(!workspace.restore(|_, _| dialog::BrokenStore::Exit).unwrap());
        assert!(workspace.tabs.is_empty());
        workspace.open_composer();
        workspace.persist();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn clearing_an_unreadable_saved_workspace_deletes_the_file() {
        let directory = std::env::temp_dir().join(format!(
            "starcom-workspace-clear-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("workspace.conf");
        std::fs::write(&file, "[tab]\nport not-a-number\n").unwrap();
        let mut workspace = broken_workspace(file.clone());
        assert!(
            workspace
                .restore(|_, _| dialog::BrokenStore::Clear)
                .unwrap()
        );
        assert!(workspace.tabs.is_empty());
        assert!(!file.exists(), "Clear must delete the unreadable file");
        workspace.push_idle_tab().unwrap();
        workspace.persist();
        assert!(store::load(&file).unwrap().is_some());
    }

    #[test]
    fn more_than_sixteen_tabs_are_allowed() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        for _ in 1..32 {
            workspace.push_idle_tab().unwrap();
        }
        assert_eq!(workspace.tabs.len(), 32);
    }
    #[test]
    fn native_smoke_geometry() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 760.0),
                )),
                time: Some(pass as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |root| {
                workspace.show(root);
            });
        }
        assert!(
            egui::containers::panel::PanelState::load(&ctx, egui::Id::new("status-message"))
                .is_none(),
            "an idle terminal must not reserve a status row"
        );
        let (start, end) = workspace.tabs[0].ui.smoke_selection(&ctx);
        assert!(start.x > 0.0 && start.x < end.x);
        if let Some(path) = std::env::var_os("STARCOM_SMOKE_GEOMETRY") {
            std::fs::write(
                path,
                format!(
                    "{{\"start\":[{},{}],\"end\":[{},{}]}}",
                    start.x, start.y, end.x, end.y
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn many_sessions_keep_the_sidebar_narrow() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        for _ in 1..32 {
            workspace.push_idle_tab().unwrap();
        }
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                time: Some(pass as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |root| {
                workspace.show(root);
            });
        }
        let sidebar_width =
            egui::containers::panel::PanelState::load(&ctx, egui::Id::new("session-sidebar"))
                .map(|state| state.rect.width())
                .unwrap_or(0.0);
        assert!(
            (170.0..200.0).contains(&sidebar_width),
            "session navigation must stay narrow, width was {sidebar_width}"
        );
    }

    #[test]
    fn sidebar_session_controls_share_one_icon_row() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 760.0),
                )),
                time: Some(pass as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |root| {
                workspace.show(root);
            });
        }
        let ids = [
            "sidebar-refresh",
            "sidebar-settings",
            "sidebar-notes",
            "sidebar-leave",
        ];
        let rects: Vec<_> = ids
            .iter()
            .map(|id| {
                ctx.read_response(egui::Id::new(*id))
                    .unwrap_or_else(|| panic!("{id} missing from the sidebar footer"))
                    .rect
            })
            .collect();
        let y = rects[0].min.y;
        for (id, rect) in ids.iter().zip(&rects) {
            assert!(
                (rect.min.y - y).abs() < 0.5,
                "{id} left the footer row: {rects:?}"
            );
            assert!(
                (24.0..=28.0).contains(&rect.height()),
                "{id} should keep the footer height, was {rect:?}"
            );
            assert!(
                rect.width() > 30.0,
                "{id} should stretch across its footer slot, was {rect:?}"
            );
        }
        assert!(rects[0].max.x <= rects[1].min.x);
        assert!(rects[1].max.x <= rects[2].min.x);
        assert!(rects[2].max.x <= rects[3].min.x);
        let sidebar =
            egui::containers::panel::PanelState::load(&ctx, egui::Id::new("session-sidebar"))
                .expect("session sidebar")
                .rect;
        assert!(
            (rects[0].left() - sidebar.left()).abs() < 12.0,
            "footer buttons should start at the sidebar edge: {rects:?} in {sidebar:?}"
        );
        assert!(
            (sidebar.right() - rects[3].right()).abs() < 12.0,
            "footer buttons should reach the sidebar edge: {rects:?} in {sidebar:?}"
        );

        workspace.tabs[0].client.lock().phase = desktop::Phase::Failed;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |root| {
            workspace.show(root);
        });
        let recover = ctx
            .read_response(egui::Id::new("sidebar-refresh"))
            .expect("Reconnect replaces the refresh slot")
            .rect;
        assert!(
            (recover.min.y - y).abs() < 0.5,
            "Reconnect must stay on the footer row: {recover:?} vs {y}"
        );
    }

    #[test]
    fn clicking_the_refresh_star_bends_light_at_sixty_hertz() {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 760.0));
        for pass in 0..3 {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(pass as f64 / 60.0),
                    ..Default::default()
                },
                |root| {
                    workspace.show(root);
                },
            );
        }
        assert_eq!(workspace.effect, None);
        assert!(!workspace.effect_on);
        let rect = ctx
            .read_response(egui::Id::new("sidebar-refresh"))
            .expect("refresh star")
            .rect;
        let click = |pressed: bool, time: f64| egui::RawInput {
            screen_rect: Some(screen),
            time: Some(time),
            events: vec![
                egui::Event::PointerMoved(rect.center()),
                egui::Event::PointerButton {
                    pos: rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let mut stamp = 0.10;
        let mut press = |workspace: &mut Workspace| {
            let _ = ctx.run_ui(click(true, stamp), |root| {
                workspace.show(root);
            });
            stamp += 0.02;
            let _ = ctx.run_ui(click(false, stamp), |root| {
                workspace.show(root);
            });
            stamp += 0.08;
        };
        press(&mut workspace);
        assert_eq!(workspace.effect, None);
        assert!(!workspace.effect_on);
        assert!(workspace.paint_interval() >= time::Duration::from_millis(100));

        workspace.effect = Some(store::PaintEffect::Wave);
        workspace.effect_on = true;
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(0.5),
                events: vec![egui::Event::PointerMoved(rect.center())],
                ..Default::default()
            },
            |root| {
                workspace.show(root);
            },
        );
        press(&mut workspace);
        assert_eq!(
            workspace.effect,
            Some(store::PaintEffect::Wave),
            "the star must not switch effects"
        );
        assert!(!workspace.effect_on);
        assert!(workspace.paint_interval() >= time::Duration::from_millis(100));

        press(&mut workspace);
        assert_eq!(workspace.effect, Some(store::PaintEffect::Wave));
        assert!(workspace.effect_on);
        let fast = workspace.paint_interval().as_nanos();
        assert!(
            (16_000_000..=17_000_000).contains(&fast),
            "the chosen effect paints at 60 Hz, interval was {fast} ns"
        );
        assert!(workspace.effect_pointer.is_some());
    }

    #[test]
    fn sending_input_raises_the_remote_paint_rate() {
        let workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        let idle = workspace.repaint_interval();
        assert_eq!(workspace.paint_interval(), idle);
        let mut workspace = workspace;
        workspace.arm_echo();
        assert_eq!(
            workspace.paint_interval(),
            idle.min(time::Duration::from_millis(50))
        );
        workspace.echo_until = Some(time::Instant::now() - time::Duration::from_millis(1));
        assert_eq!(workspace.paint_interval(), idle);
    }

    fn paint(workspace: &mut Workspace) {
        let ctx = egui::Context::default();
        crate::window::configure(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |root| {
            workspace.show(root);
        });
    }

    #[test]
    fn hidden_terminal_updates_do_not_repaint_the_selected_terminal() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        assert!(workspace.remote_changed());
        assert!(
            workspace.remote_changed(),
            "pending work stays pending until the terminal is painted"
        );
        paint(&mut workspace);
        assert!(
            !workspace.remote_changed(),
            "duplicate wakes are discarded after paint"
        );

        workspace.push_idle_tab().unwrap();
        workspace.active = 0;
        workspace.tabs[1].client.demo().unwrap();
        assert!(
            workspace.remote_changed(),
            "a hidden tab's phase change updates its visible row"
        );
        assert!(!workspace.remote_changed());

        workspace.tabs[1].client.demo().unwrap();
        assert!(
            !workspace.remote_changed(),
            "new hidden terminal contents do not repaint the selected terminal"
        );
        workspace.tabs[0].client.demo().unwrap();
        assert!(
            workspace.remote_changed(),
            "new selected terminal contents do repaint"
        );
        paint(&mut workspace);
        assert!(
            !workspace.remote_changed(),
            "selected contents stay pending only until show paints"
        );
    }

    #[test]
    fn only_output_within_one_live_view_is_fresh() {
        let live = Seen {
            phase: desktop::Phase::Watching,
            display: 4,
            output: 2,
            generation: 7,
        };
        let printed = Seen {
            display: 5,
            output: 3,
            ..live
        };
        assert!(printed.fresh_output(live));
        let repainted = Seen { display: 5, ..live };
        assert!(!repainted.fresh_output(live), "a repaint is not output");
        let reattached = Seen {
            generation: 8,
            ..printed
        };
        assert!(
            !reattached.fresh_output(live),
            "a reattach between two samples is not output, even when both are Watching"
        );
        let reconnecting = Seen {
            phase: desktop::Phase::Reconnecting,
            ..live
        };
        assert!(!printed.fresh_output(reconnecting));
    }

    #[test]
    fn a_reattach_or_a_resize_leaves_a_quiet_tab_quiet() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        workspace.push_idle_tab().unwrap();
        workspace.active = 0;
        workspace.tabs[1].ui.set_session_name("build".to_owned());
        let window = tmuxctl::WindowId(2);
        let view = || {
            let state = crate::snapshot::State::parse(
                "%1|@2|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|0|0|0|0|0|1|",
            )
            .unwrap();
            let pane = crate::snapshot::Pane::restore(
                state,
                &[String::new(), String::new(), String::new()],
                &[],
                &[],
                0,
            )
            .unwrap();
            crate::snapshot::View::new_named(
                tmuxctl::SessionId(0),
                vec![pane],
                std::collections::BTreeMap::from([(window, "build".to_owned())]),
            )
            .unwrap()
        };
        let output = |bytes: &[u8]| tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: bytes.to_vec(),
        };
        {
            let mut state = workspace.tabs[1].client.lock();
            state.phase = desktop::Phase::Watching;
            state.view = Some(view());
            state.generation = 1;
        }
        paint(&mut workspace);
        let quiet_since = time::Instant::now() - time::Duration::from_secs(3600);
        workspace.tabs[1].last_output = quiet_since;

        // Reattach: Reconnecting and Connecting both pass between two frames,
        // and the rebuilt view saw a byte while attaching.
        {
            let mut state = workspace.tabs[1].client.lock();
            let previous = state.view.take().unwrap();
            let mut rebuilt = view();
            rebuilt.apply(output(b"$ "));
            rebuilt.preserve_history_offsets(&previous);
            state.view = Some(rebuilt);
            state.generation = 2;
        }
        paint(&mut workspace);
        assert_eq!(workspace.tabs[1].last_output, quiet_since, "a reattach");

        // The client size reported after the reattach redraws and resyncs.
        {
            let mut state = workspace.tabs[1].client.lock();
            let view = state.view.as_mut().unwrap();
            view.apply_redraw(output(b"\x1b[H$ "));
            view.invalidate();
            state.phase = desktop::Phase::Resynchronizing;
        }
        paint(&mut workspace);
        {
            let mut state = workspace.tabs[1].client.lock();
            let previous = state.view.take().unwrap();
            let mut rebuilt = view();
            rebuilt.preserve_history_offsets(&previous);
            state.view = Some(rebuilt);
            state.generation = 3;
            state.phase = desktop::Phase::Watching;
        }
        paint(&mut workspace);
        assert_eq!(workspace.tabs[1].last_output, quiet_since, "a resize");

        workspace.tabs[1]
            .client
            .lock()
            .view
            .as_mut()
            .unwrap()
            .apply(output(b"done"));
        paint(&mut workspace);
        assert!(
            workspace.tabs[1].last_output > quiet_since,
            "new output from the remote program turns the row green"
        );
    }

    #[test]
    fn only_pane_output_moves_a_sessions_age() {
        let mut workspace = Workspace::new(sync::Arc::new(|| {}), desktop::Startup::Demo).unwrap();
        paint(&mut workspace);
        let created = workspace.tabs[0].last_output;
        {
            let mut state = workspace.tabs[0].client.lock();
            let view = state.view.as_mut().expect("demo view");
            view.apply(tmuxctl::Notification::Unknown("%message hello".to_owned()));
            view.disconnect();
        }
        paint(&mut workspace);
        assert_eq!(
            workspace.tabs[0].last_output, created,
            "a resync and a disconnect repaint without aging the session"
        );

        workspace.tabs[0].client.demo().unwrap();
        paint(&mut workspace);
        let rebuilt = workspace.tabs[0].last_output;
        {
            let mut state = workspace.tabs[0].client.lock();
            let view = state.view.as_mut().expect("demo view");
            view.apply(tmuxctl::Notification::Output {
                pane: tmuxctl::PaneId(0),
                bytes: b"new output".to_vec(),
            });
        }
        paint(&mut workspace);
        assert!(
            workspace.tabs[0].last_output > rebuilt,
            "pane output refreshes the session's age"
        );
    }

    #[test]
    fn idle_frames_do_not_request_another_repaint() {
        let count = sync::Arc::new(sync::atomic::AtomicUsize::new(0));
        let wake = sync::Arc::clone(&count);
        let mut workspace = Workspace::new(
            sync::Arc::new(move || {
                wake.fetch_add(1, sync::atomic::Ordering::Relaxed);
            }),
            desktop::Startup::Demo,
        )
        .unwrap();
        let before = count.load(sync::atomic::Ordering::Relaxed);
        workspace.apply(
            Action::Tab(workspace.tabs[0].id, Box::new(ui::Action::None)),
            || None,
        );
        assert_eq!(count.load(sync::atomic::Ordering::Relaxed), before);
    }
}
