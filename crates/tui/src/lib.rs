pub mod geometry;
mod graphics;
mod input;
mod layout;
mod notifications;
mod tool;
pub use rimuru_protocol::BuiltinView as Tool;
pub use tool::{ToolOptions, run_tool};
mod view;

use std::{
    collections::{HashMap, HashSet},
    future::poll_fn,
    io::{self, Write},
    path::Path,
    pin::Pin,
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{
    QueueableCommand,
    cursor::{SetCursorStyle, Show},
    event::{
        self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use futures_util::{Stream, StreamExt};
use graphics::{Graphics, Metrics};
use layout::{Divider, tab_roots};
use notifications::Notifications;
use ratatui::{Terminal, backend::CrosstermBackend};
use rimuru_protocol::{
    ArchivedSpaceInfo, BuiltinPane, BuiltinView, CursorStyle, FrameQuery, FrameUpdate, LayoutDoc,
    PaneFrame, Reply, Request, Revisions, Size, SpaceInfo, TabHistory, call, read_frame,
    remember_recent, write_frame,
};
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
    time::Instant,
};
use view::Scene;

pub async fn run(socket: &Path, initial_space: Option<&str>) -> Result<()> {
    run_client(socket, initial_space, None).await
}

/// Report live drawing geometry when the client renders an active tab.
pub async fn run_with_geometry(
    socket: &Path,
    initial_space: Option<&str>,
    mut observer: impl FnMut(&geometry::TabGeometry<'_>) + Send,
) -> Result<()> {
    run_client(socket, initial_space, Some(&mut observer)).await
}

type GeometryObserver<'a> = &'a mut (dyn FnMut(&geometry::TabGeometry<'_>) + Send);

const NOTICE_DURATION: Duration = Duration::from_secs(4);

async fn run_client(
    socket: &Path,
    initial_space: Option<&str>,
    mut geometry_observer: Option<GeometryObserver<'_>>,
) -> Result<()> {
    let mut rpc = UnixStream::connect(socket).await?;
    let mut subscription = UnixStream::connect(socket).await?;
    write_frame(&mut subscription, &Request::SubscribeUpdates).await?;
    let (updates, mut updated) = watch::channel(Revisions::default());
    let stream_task = tokio::spawn(async move {
        while let Ok(Some(Reply::Updated(rev))) = read_frame(&mut subscription).await {
            if updates.send(rev).is_err() {
                break;
            }
        }
    });
    let _stream_task = AbortOnDrop(stream_task);
    let (pane_notices, mut pane_notifications) = mpsc::channel(32);
    let mut notice_stream = UnixStream::connect(socket).await?;
    let notice_task = tokio::spawn(async move {
        if write_frame(&mut notice_stream, &Request::SubscribeNotifications)
            .await
            .is_err()
            || !matches!(read_frame(&mut notice_stream).await, Ok(Some(Reply::Ok)))
        {
            return;
        }
        while let Ok(Some(
            notice @ (Reply::Notification(_)
            | Reply::AgentBlocked(_)
            | Reply::ClipboardWrite { .. }
            | Reply::Select { .. }),
        )) = read_frame(&mut notice_stream).await
        {
            if pane_notices.send(notice).await.is_err() {
                break;
            }
        }
    });
    let _notice_task = AbortOnDrop(notice_task);
    let mut app = App::default();
    tokio::time::timeout(Duration::from_secs(5), async {
        let Reply::RecentSpaces(recent) = call(&mut rpc, &Request::RecentSpaces).await? else {
            bail!("unexpected Space history reply");
        };
        app.space_id = recent.first().cloned();
        app.remembered_space.clone_from(&app.space_id);
        app.recent_spaces = recent;
        app.sync(&mut rpc).await?;
        if app.spaces.is_empty() {
            let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
            call(&mut rpc, &Request::SpaceNew { cwd, name: None }).await?;
            app.sync(&mut rpc).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Rimuru daemon did not respond during startup")??;
    if let Some(id) = initial_space {
        anyhow::ensure!(
            app.spaces.iter().any(|item| item.id == id),
            "unknown Space {id:?}"
        );
        app.select_space(id);
    }
    let mut notifications = Notifications::new(&app);
    let mut signals = Signals::new()?;
    let mut term = Host::enter()?;
    let mut lens_graphics = HashMap::<String, rimuru_lens::Graphics>::new();
    let mut terminal = Terminal::new(CrosstermBackend::new(Vec::with_capacity(8192)))?;
    let mut input = event::EventStream::new();
    let pane_graphics_enabled =
        host_graphics_hint() || std::env::var_os("RIMURU_CELL_PIXELS").is_some();
    // SSH can omit terminal identity hints while still carrying Kitty graphics.
    let lens_image_cells =
        std::env::var_os("RIMURU_LENS_IMAGE_CELLS").as_deref() == Some(std::ffi::OsStr::new("1"));
    let mut pacing = FramePacing::new(Instant::now());
    let mut metadata = None;
    let mut dirty = true;
    let mut chrome_dirty = true;
    let mut spinner_dirty = false;
    let mut next_spinner = None;
    let mut host_size = None;
    let mut previous_focus = None;
    let mut receive_pane_notifications = true;

    loop {
        let notice_expiry = app.notice.as_ref().map(|notice| notice.expires_at);
        let first_event = tokio::select! {
            _ = signals.recv() => break,
            _ = tokio::time::sleep_until(notice_expiry.unwrap_or_else(Instant::now)), if notice_expiry.is_some() => {
                app.notice = None;
                dirty = true;
                chrome_dirty = true;
                None
            }

            result = async { (&mut app.worktree.as_mut().expect("worktree is pending").0).await }, if app.worktree.is_some() => {
                app.worktree = None;
                match result {
                    Ok(Ok(_)) => {},
                    Ok(Err(error)) => app.show_notice(error.to_string()),
                    Err(error) => app.show_notice(format!("Worktree task stopped: {error}")),
                }
                dirty = true;
                chrome_dirty = true;
                None
            }
            notification = pane_notifications.recv(), if receive_pane_notifications => {
                let message = match notification {
                    Some(Reply::ClipboardWrite { pane, text }) => {
                        if app.host_focused && previous_focus.as_deref() == Some(pane.as_str()) && app.input_pane() == Some(pane.as_str()) {
                            app.last_yank = Some(text.clone());
                            let mut output = io::stdout().lock();
                            write_clipboard(&mut output, &text)?;
                            output.flush()?;
                        }
                        None
                    }
                    Some(Reply::Notification(notification)) => Some(notifications::forward(notification)),
                    Some(Reply::Select { space, tab, pane }) => {
                        app.sync(&mut rpc).await?;
                        if app.spaces.iter().any(|item| item.id == space) {
                            app.sidebar = false;
                            app.tab_switcher = None;
                            app.zoom = None;
                            if !pane.as_deref().is_some_and(|pane| app.focus_pane(pane)) {
                                app.activate_space(Some(&space));
                                if let Some(tab) = tab {
                                    app.select_tab(&tab);
                                } else {
                                    app.reconcile();
                                }
                            }
                            chrome_dirty = true;
                            dirty = true;
                        }
                        None
                    }
                    Some(Reply::AgentBlocked(report)) => {
                        let message = notifications::blocked(&app, &report);
                        if message.is_some() {
                            message
                        } else {
                            app.sync(&mut rpc).await?;
                            dirty = true;
                            chrome_dirty = true;
                            notifications::blocked(&app, &report)
                        }
                    }
                    _ => {
                        receive_pane_notifications = false;
                        None
                    }
                };
                if let Some(message) = message.filter(|message| !message.is_empty()) {
                    let mut output = io::stdout().lock();
                    output.write_all(message.as_bytes())?;
                    output.flush()?;
                }
                None
            }
            result = updated.changed() => {
                result.context("daemon subscription disconnected")?;
                let revisions = *updated.borrow_and_update();
                if metadata != Some(revisions.metadata) {
                    app.sync(&mut rpc).await?;
                    metadata = Some(revisions.metadata);
                    chrome_dirty = true;
                }
                dirty = true;
                None
            }
            event = input.next() => Some(event.context("terminal input closed")??),
            _ = tokio::time::sleep_until(app.archives_refresh_at), if app.archives.is_some() => {
                app.archives_refresh_at = Instant::now() + Duration::from_secs(5);
                if let Err(error) = app.refresh_archives(&mut rpc).await {
                    app.show_notice(error.to_string());
                }
                dirty = true;
                chrome_dirty = true;
                None
            }
            _ = tokio::time::sleep_until(pacing.next_draw(Instant::now())), if dirty || spinner_dirty => None,
            _ = tokio::time::sleep_until(next_spinner.unwrap_or_else(Instant::now)), if next_spinner.is_some() => {
                app.status_phase = app.status_phase.wrapping_add(1);
                spinner_dirty = true;
                next_spinner = None;
                None
            }
        };
        let area = terminal.size()?;
        let first_layout = host_size.is_none();
        if host_size != Some(area) {
            for graphics in lens_graphics.values_mut() {
                graphics.resize()?;
            }
            host_size = Some(area);
            app.drag = None;
            app.metrics = Metrics::query();
            term.graphics.clear(&mut io::stdout());
            dirty = true;
            chrome_dirty = true;
        }
        let mut rect = ratatui::layout::Rect::new(0, 0, area.width, area.height);
        let mut scene = Scene::new(&app, rect);
        if first_layout
            && let Some(pane) = scene.visible_focus(app.focus.as_deref()).map(str::to_owned)
            && app.focus.as_deref() != Some(&pane)
            && app.focus_pane(&pane)
        {
            scene = Scene::new(&app, rect);
        }
        let mut pending = first_event;
        for _ in 0..32 {
            let event = match pending.take() {
                Some(event) => event,
                None => {
                    // Keep the frontend task's waker registered even when
                    // this opportunistic drain finds no immediately ready input.
                    let next = poll_fn(|cx| {
                        Poll::Ready(match Pin::new(&mut input).poll_next(cx) {
                            Poll::Ready(event) => Some(event),
                            Poll::Pending => None,
                        })
                    })
                    .await;
                    match next {
                        Some(event) => event.context("terminal input closed")??,
                        None => break,
                    }
                }
            };
            if matches!(event, event::Event::Resize(..)) {
                for graphics in lens_graphics.values_mut() {
                    graphics.resize()?;
                }
                let area = terminal.size()?;
                host_size = Some(area);
                rect = ratatui::layout::Rect::new(0, 0, area.width, area.height);
                app.metrics = Metrics::query();
                term.graphics.clear(&mut io::stdout());
            }
            let prefix_armed = app.shortcuts.armed;
            match app.event(event, &scene, &mut rpc).await {
                Ok(input::Outcome::Quit) => {
                    app.remember_selection(&mut rpc).await?;
                    return Ok(());
                }
                Ok(input::Outcome::Change) => {
                    app.sync(&mut rpc).await?;
                    scene = Scene::new(&app, rect);
                    dirty = true;
                    chrome_dirty = true;
                }
                Ok(input::Outcome::PaneInput) => pacing.input_at = Some(Instant::now()),
                Ok(input::Outcome::Redraw) => {
                    scene = Scene::new(&app, rect);
                    chrome_dirty = true;
                    dirty = true;
                }
                Ok(input::Outcome::None) => {}
                Err(error) => {
                    app.show_notice(error.to_string());
                    scene = Scene::new(&app, rect);
                    dirty = true;
                    chrome_dirty = true;
                }
            }
            if prefix_armed != app.shortcuts.armed {
                dirty = true;
                chrome_dirty = true;
            }
        }
        app.remember_selection(&mut rpc).await?;
        if chrome_dirty {
            let messages = notifications.collect(&app);
            if !messages.is_empty() {
                let mut output = io::stdout().lock();
                output.write_all(&messages)?;
                output.flush()?;
            }
        }
        if term.mouse_capture != app.mouse_capture {
            let mut output = io::stdout();
            if app.mouse_capture {
                execute!(output, EnableMouseCapture)?;
            } else {
                execute!(output, DisableMouseCapture)?;
            }
            term.mouse_capture = app.mouse_capture;
        }
        let focus = app.input_pane().map(str::to_owned).filter(|_| {
            app.host_focused
                && app.prompt.is_none()
                && app.help.is_none()
                && app.archives.is_none()
                && !app.sidebar
                && !app.resize_mode
                && app
                    .active_copy_mode()
                    .is_none_or(|copy| copy.frozen.is_none())
                && app.menu.is_none()
                && app.tab_switcher.is_none()
        });
        if focus != previous_focus {
            for (pane, focused) in [(previous_focus.as_ref(), false), (focus.as_ref(), true)] {
                if let Some(pane) = pane {
                    let _ = call(
                        &mut rpc,
                        &Request::Focus {
                            pane: pane.clone(),
                            focused,
                        },
                    )
                    .await;
                }
            }
            previous_focus.clone_from(&focus);
        }
        let now = Instant::now();
        let animate = scene.has_visible_spinner() && app.host_focused && app.help.is_none();
        if animate {
            next_spinner.get_or_insert(now + view::AGENT_SPINNER_INTERVAL);
        } else {
            next_spinner = None;
            spinner_dirty = false;
        }
        if (dirty || spinner_dirty) && now >= pacing.next_draw(now) {
            let refresh = std::mem::take(&mut dirty);
            let spinner_changed = std::mem::take(&mut spinner_dirty);
            let mut chrome_changed = std::mem::take(&mut chrome_dirty);
            if focus.is_some() && app.mark_visible_agent_completions_seen(&scene) {
                scene = Scene::new(&app, rect);
                chrome_changed = true;
            }
            let changed = if refresh || chrome_changed {
                app.refresh(&scene, chrome_changed, &mut rpc).await?
            } else {
                false
            };
            if !changed && !chrome_changed && !spinner_changed {
                continue;
            }
            pacing.drawn(now);
            terminal.backend_mut().queue(BeginSynchronizedUpdate)?;
            let mut resized_on_draw = false;
            let mut lens_images = Vec::new();
            let mut cursor_style = None;
            terminal.draw(|frame| {
                (resized_on_draw, lens_images, cursor_style) =
                    view::draw(&mut app, &scene, frame, lens_image_cells);
            })?;
            term.update_cursor_style(terminal.backend_mut(), cursor_style)?;
            if resized_on_draw {
                // Reconcile PTY sizes and graphics with the new viewport on the next pass.
                dirty = true;
                chrome_dirty = true;
            }
            let visible = scene.views.iter().filter_map(|view| {
                let (frame, frozen) = app.display_frame(&view.pane)?;
                let enabled = pane_graphics_enabled
                    || app
                        .pane_info(&view.pane)
                        .is_some_and(|pane| pane.presentation.kitty_graphics);
                (enabled && !view.rect.is_empty() && app.help.is_none())
                    .then_some((frame, view.rect, frozen))
            });
            if !resized_on_draw && (refresh || chrome_changed) {
                term.graphics
                    .update(
                        &mut rpc,
                        terminal.backend_mut(),
                        app.metrics,
                        &scene.overlays(&app),
                        visible,
                    )
                    .await?;
            }
            terminal.backend_mut().queue(EndSynchronizedUpdate)?;
            let frame = terminal.backend_mut().writer_mut();
            if let Some(text) = app.clipboard.take() {
                write_clipboard(frame, &text)?;
            }
            let mut output = io::stdout().lock();
            output.write_all(frame)?;
            output.flush()?;
            frame.clear();
            drop(output);
            if !resized_on_draw
                && let Some(observer) = geometry_observer.as_mut()
                && let Some(geometry) = scene.measure(&app)
            {
                observer(&geometry);
            }
            lens_graphics.retain(|pane, _| lens_images.iter().any(|(id, _)| id == pane));
            for (pane, area) in lens_images {
                if let Some(lens) = app.tool_panes.get(&pane) {
                    lens_graphics
                        .entry(pane)
                        .or_default()
                        .show(lens, Some(area))?;
                }
            }
        }
    }
    Ok(())
}

fn write_clipboard(output: &mut impl Write, text: impl AsRef<[u8]>) -> io::Result<()> {
    write!(output, "\x1b]52;c;{}\x1b\\", STANDARD.encode(text))
}

const FRAME_INTERVAL: Duration = Duration::from_millis(8);
const INPUT_WINDOW: Duration = Duration::from_millis(32);
const MAX_EARLY_FRAMES: u8 = 8;

struct FramePacing {
    background_at: Instant,
    input_at: Option<Instant>,
    early_frames: u8,
}

impl FramePacing {
    fn new(now: Instant) -> Self {
        Self {
            background_at: now,
            input_at: None,
            early_frames: 0,
        }
    }

    fn next_draw(&self, now: Instant) -> Instant {
        // Let terminal echo and syntax highlighting reach the screen promptly.
        // The early-frame budget still bounds bursts of background output.
        if self.early_frames < MAX_EARLY_FRAMES
            && self
                .input_at
                .is_some_and(|input| now - input < INPUT_WINDOW)
        {
            now
        } else {
            self.background_at
        }
    }

    fn drawn(&mut self, now: Instant) {
        if now >= self.background_at {
            self.background_at = now + FRAME_INTERVAL;
            self.early_frames = 0;
        } else {
            self.early_frames += 1;
        }
    }
}

fn host_graphics_hint() -> bool {
    std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("WEZTERM_PANE").is_some()
        || std::env::var("TERM_PROGRAM")
            .is_ok_and(|name| matches!(name.as_str(), "ghostty" | "WezTerm" | "kitty"))
        || std::env::var("TERM")
            .is_ok_and(|name| name.contains("kitty") || name.contains("ghostty"))
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Signals {
    term: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
            int: signal(SignalKind::interrupt())?,
        })
    }
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.hup.recv() => {}
            _ = self.quit.recv() => {}
            _ = self.int.recv() => {}
        }
    }
}

struct Host {
    keyboard: bool,
    mouse_capture: bool,
    title_saved: bool,
    graphics: Graphics,
    cursor_style: Option<CursorStyle>,
}

impl Host {
    fn enter() -> Result<Self> {
        Self::open(true)
    }

    fn open(probe_keyboard: bool) -> Result<Self> {
        // Query before entering the alternate screen. Terminals without Kitty
        // keyboard support continue to deliver normal escape sequences.
        enable_raw_mode()?;
        let mut guard = Self {
            keyboard: false,
            mouse_capture: true,
            title_saved: false,
            graphics: Graphics::new(),
            cursor_style: None,
        };
        let keyboard =
            probe_keyboard && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        let mut output = io::stdout();
        execute!(
            output,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        if keyboard {
            guard.keyboard = true;
            execute!(
                output,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            )?;
        }
        output.write_all(b"\x1b[22;2t")?;
        guard.title_saved = true;
        output.write_all(b"\x1b]2;Rimuru\x07")?;
        output.flush()?;
        Ok(guard)
    }

    fn update_cursor_style(
        &mut self,
        output: &mut impl Write,
        style: Option<CursorStyle>,
    ) -> io::Result<()> {
        if self.cursor_style != style {
            output.queue(match style {
                None => SetCursorStyle::DefaultUserShape,
                Some(CursorStyle::BlinkingBlock) => SetCursorStyle::BlinkingBlock,
                Some(CursorStyle::SteadyBlock) => SetCursorStyle::SteadyBlock,
                Some(CursorStyle::BlinkingUnderline) => SetCursorStyle::BlinkingUnderScore,
                Some(CursorStyle::SteadyUnderline) => SetCursorStyle::SteadyUnderScore,
                Some(CursorStyle::BlinkingBar) => SetCursorStyle::BlinkingBar,
                Some(CursorStyle::SteadyBar) => SetCursorStyle::SteadyBar,
            })?;
            self.cursor_style = style;
        }
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let mut output = io::stdout();
        let _ = execute!(output, EndSynchronizedUpdate);
        self.graphics.clear(&mut output);
        if self.keyboard {
            let _ = execute!(output, PopKeyboardEnhancementFlags);
        }
        let _ = self.update_cursor_style(&mut output, None);
        let _ = execute!(
            output,
            DisableMouseCapture,
            DisableBracketedPaste,
            DisableFocusChange,
            LeaveAlternateScreen,
            Show
        );
        if self.title_saved {
            let _ = output.write_all(b"\x1b[23;2t");
        }
        let _ = output.flush();
        let _ = disable_raw_mode();
    }
}

struct App {
    spaces: Vec<SpaceInfo>,
    space_id: Option<String>,
    remembered_space: Option<String>,
    recent_spaces: Vec<String>,
    tab_history: HashMap<String, TabHistory>,
    dirty_tabs: HashSet<String>,
    seen_agent_completions: HashMap<String, u64>,
    status_phase: usize,
    tab_switcher: Option<String>,
    tab_switcher_offset: usize,
    child_view: Option<(String, bool)>,
    focus: Option<String>,
    tree_selection: Option<String>,
    sidebar: bool,
    sidebar_offset: usize,
    sidebar_width: u16,
    sidebar_docked: bool,
    sidebar_hidden: bool,
    sidebar_resize: bool,
    pub(crate) resize_mode: bool,
    pub(crate) zoom: Option<String>,
    frames: HashMap<String, PaneFrame>,
    sizes: HashMap<String, Size>,
    metrics: Metrics,
    drag: Option<Box<SplitDrag>>,
    prompt: Option<input::Prompt>,
    notice: Option<Notice>,
    worktree: Option<AbortOnDrop<Result<String>>>,
    host_focused: bool,
    mouse_pane: Option<String>,
    mouse_capture: bool,
    shortcuts: input::Shortcuts,
    help: Option<usize>,
    help_search: Option<String>,
    archives: Option<ArchiveBrowser>,
    archives_refresh_at: Instant,
    menu: Option<input::Menu>,
    copy_modes: HashMap<String, input::CopyMode>,
    tool_panes: HashMap<String, rimuru_lens::Lens>,
    clipboard: Option<Vec<u8>>,
    last_yank: Option<String>,
}

struct Notice {
    text: String,
    expires_at: Instant,
}

#[derive(Default)]
struct ArchiveBrowser {
    spaces: Vec<ArchivedSpaceInfo>,
    selected: usize,
    offset: usize,
    confirm_delete: Option<(String, String)>,
}

impl ArchiveBrowser {
    fn request_delete(&mut self) -> bool {
        let Some(entry) = self
            .spaces
            .get(self.selected)
            .filter(|entry| !entry.purging)
        else {
            return false;
        };
        self.confirm_delete = Some((entry.id.clone(), entry.name.clone()));
        true
    }

    fn offset(&self, rows: u16) -> usize {
        let rows = usize::from(rows.max(1));
        self.offset
            .min(self.selected)
            .max(self.selected.saturating_sub(rows - 1))
            .min(self.spaces.len().saturating_sub(rows))
    }

    fn move_by(&mut self, delta: isize, rows: u16) {
        self.offset = self.offset(rows);
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.spaces.len().saturating_sub(1));
        self.offset = self.offset(rows);
    }
}

struct SplitDrag {
    space: String,
    tab: String,
    divider: Divider,
    doc: LayoutDoc,
    preview: LayoutDoc,
    percentages: Option<Vec<u16>>,
    rev: u64,
    start: u16,
}

impl Default for App {
    fn default() -> Self {
        Self {
            spaces: vec![],
            space_id: None,
            remembered_space: None,
            recent_spaces: Vec::new(),
            tab_history: HashMap::new(),
            dirty_tabs: HashSet::new(),
            seen_agent_completions: HashMap::new(),
            status_phase: 0,
            tab_switcher: None,
            tab_switcher_offset: 0,
            child_view: None,
            focus: None,
            tree_selection: None,
            sidebar: false,
            sidebar_offset: 0,
            sidebar_width: 34,
            sidebar_docked: true,
            sidebar_hidden: false,
            sidebar_resize: false,
            resize_mode: false,
            zoom: None,
            frames: HashMap::new(),
            sizes: HashMap::new(),
            metrics: Metrics::query(),
            drag: None,
            prompt: None,
            notice: None,
            worktree: None,
            host_focused: true,
            mouse_pane: None,
            mouse_capture: true,
            shortcuts: input::Shortcuts::default(),
            help: None,
            help_search: None,
            archives: None,
            archives_refresh_at: Instant::now(),
            menu: None,
            copy_modes: HashMap::new(),
            tool_panes: HashMap::new(),
            clipboard: None,
            last_yank: None,
        }
    }
}

impl App {
    fn show_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            expires_at: Instant::now() + NOTICE_DURATION,
        });
    }

    fn notice_text(&self) -> Option<&str> {
        self.notice.as_ref().map(|notice| notice.text.as_str())
    }

    fn pane_info(&self, id: &str) -> Option<&rimuru_protocol::PaneInfo> {
        self.space()?.panes.iter().find(|pane| pane.id == id)
    }

    fn builtin(&self, id: &str) -> Option<&BuiltinPane> {
        self.pane_info(id)?.builtin.as_ref()
    }

    fn tool_content(&mut self, id: &str) -> Option<&mut rimuru_lens::Lens> {
        if !self.tool_panes.contains_key(id) {
            let info = self.pane_info(id)?;
            let tool = info.builtin.as_ref()?;
            let mut lens = rimuru_lens::Lens::new(info.cwd.clone().into());
            lens.select_tab(match tool.view {
                BuiltinView::Git => rimuru_lens::Tab::Git,
                BuiltinView::Files => rimuru_lens::Tab::Files,
            });
            self.tool_panes.insert(id.into(), lens);
        }
        self.tool_panes.get_mut(id)
    }

    async fn refresh_archives(&mut self, rpc: &mut UnixStream) -> Result<()> {
        let Reply::ArchivedSpaces(spaces) = call(rpc, &Request::SpaceArchives).await? else {
            bail!("unexpected archive list reply");
        };
        if let Some(browser) = &mut self.archives {
            browser.selected = browser
                .spaces
                .get(browser.selected)
                .and_then(|selected| spaces.iter().position(|space| space.id == selected.id))
                .unwrap_or_else(|| browser.selected.min(spaces.len().saturating_sub(1)));
            browser.spaces = spaces;
        }
        Ok(())
    }

    fn active_copy_mode(&self) -> Option<&input::CopyMode> {
        self.copy_modes.get(self.viewed_pane()?)
    }

    fn display_frame(&self, pane: &str) -> Option<(&PaneFrame, bool)> {
        if let Some(frame) = self
            .copy_modes
            .get(pane)
            .and_then(|copy| copy.frozen.as_ref())
        {
            Some((frame, true))
        } else {
            self.frames.get(pane).map(|frame| (frame, false))
        }
    }

    fn space(&self) -> Option<&SpaceInfo> {
        self.spaces
            .iter()
            .find(|space| Some(&space.id) == self.space_id.as_ref())
    }

    fn layout_doc(&self) -> Option<&LayoutDoc> {
        let active = self.space()?;
        if let Some(drag) = &self.drag
            && drag.space == active.id
        {
            return Some(&drag.preview);
        }
        Some(&active.layout)
    }

    fn mark_visible_agent_completions_seen(&mut self, scene: &Scene) -> bool {
        let Some(space) = self
            .spaces
            .iter()
            .find(|space| Some(&space.id) == self.space_id.as_ref())
        else {
            return false;
        };
        let mut changed = false;
        for pane in &space.panes {
            if pane.agent_completion != 0
                && matches!(
                    pane.agent_status,
                    Some(rimuru_protocol::Status::Idle | rimuru_protocol::Status::Done)
                )
                && scene.views.iter().any(|view| view.pane == pane.id)
                && self.seen_agent_completions.get(&pane.id) != Some(&pane.agent_completion)
            {
                self.seen_agent_completions
                    .insert(pane.id.clone(), pane.agent_completion);
                changed = true;
            }
        }
        changed
    }

    fn viewed_pane(&self) -> Option<&str> {
        self.child_view
            .as_ref()
            .map(|(id, _)| id.as_str())
            .or(self.focus.as_deref())
    }

    fn is_agent_pane(&self, id: &str) -> bool {
        self.space().is_some_and(|space| {
            space
                .panes
                .iter()
                .any(|pane| pane.id == id && pane.agent_status.is_some())
                || space
                    .agents
                    .iter()
                    .any(|agent| agent.id == id && !agent.exited && agent.status.is_some())
        })
    }

    fn input_pane(&self) -> Option<&str> {
        match &self.child_view {
            Some((id, true)) => Some(id),
            Some((_, false)) => None,
            None => self
                .focus
                .as_deref()
                .filter(|pane| self.builtin(pane).is_none()),
        }
    }

    fn current_tab(&self) -> Option<&str> {
        Some(
            self.tab_history
                .get(self.space_id.as_ref()?)?
                .active
                .as_str(),
        )
    }

    fn reconcile(&mut self) {
        if self.space().is_none() {
            let next = self
                .recent_spaces
                .iter()
                .find(|id| self.spaces.iter().any(|space| &space.id == *id))
                .or_else(|| self.spaces.first().map(|space| &space.id))
                .cloned();
            self.activate_space(next.as_deref());
        }
        let Some(space) = self.space() else {
            return;
        };
        let space_id = space.id.clone();
        let focused_tab = self
            .focus
            .as_deref()
            .and_then(|pane| space.layout.tab_for_pane(pane));
        let selected = focused_tab.or_else(|| self.current_tab());
        let roots = tab_roots(&space.layout);
        let Some(&(tab, _, root)) = roots
            .iter()
            .find(|(id, _, _)| Some(*id) == selected)
            .or_else(|| roots.first())
        else {
            self.tab_history.remove(&space_id);
            self.tab_switcher = None;
            self.focus = None;
            return;
        };
        let mut panes = Vec::new();
        root.pane_ids(&mut panes);
        let focus = self
            .focus
            .as_deref()
            .filter(|pane| panes.contains(pane))
            .or_else(|| {
                self.tab_history
                    .get(&space_id)?
                    .focused_panes
                    .get(tab)
                    .map(String::as_str)
                    .filter(|pane| panes.contains(pane))
            })
            .or_else(|| panes.first().copied());
        let tab = tab.to_owned();
        self.focus = focus.map(str::to_owned);
        let history = self.tab_history.entry(space_id.clone()).or_default();
        let tab_changed = history.select_tab(&tab);
        let pane_changed = self
            .focus
            .as_deref()
            .is_some_and(|pane| history.focus_pane(&tab, pane));
        if tab_changed || pane_changed {
            self.dirty_tabs.insert(space_id);
        }
    }

    fn activate_space(&mut self, id: Option<&str>) {
        self.child_view = None;
        if self.space_id.as_deref() != id {
            self.zoom = None;
            self.space_id = id.map(str::to_owned);
            self.tab_switcher = None;
            self.focus = None;
        }
        if let Some(id) = id {
            remember_recent(&mut self.recent_spaces, id);
        }
        self.tree_selection.clone_from(&self.space_id);
    }

    fn select_space(&mut self, id: &str) {
        self.activate_space(Some(id));
        self.reconcile();
    }

    fn select_tab(&mut self, tab: &str) {
        self.child_view = None;
        if let Some(space) = self.space_id.clone() {
            let history = self.tab_history.entry(space.clone()).or_default();
            if history.select_tab(tab) {
                self.zoom = None;
                self.focus = None;
                self.dirty_tabs.insert(space.clone());
            }
            self.tab_switcher = None;
            self.reconcile();
            self.tree_selection = Some(space);
        }
    }

    fn focus_pane(&mut self, id: &str) -> bool {
        let Some((space, tab)) = self
            .spaces
            .iter()
            .find_map(|space| Some((&space.id, space.layout.tab_for_pane(id)?)))
        else {
            return false;
        };
        if self.current_tab() != Some(tab) {
            self.zoom = None;
        }
        let space = space.clone();
        self.activate_space(Some(&space));
        self.tab_switcher = None;
        self.focus = Some(id.into());
        self.reconcile();
        true
    }

    async fn sync(&mut self, rpc: &mut UnixStream) -> Result<()> {
        let Reply::Spaces(spaces) = call(rpc, &Request::Spaces).await? else {
            bail!("unexpected Spaces reply")
        };
        let referrer = self.focus.as_deref().and_then(|pane| {
            let tab = self.current_tab()?;
            let space = spaces
                .iter()
                .find(|space| Some(&space.id) == self.space_id.as_ref())?;
            let source = self.pane_info(pane)?.referrer_pane.as_deref()?;
            (space.layout.tab_for_pane(pane).is_none()
                && space.layout.tab_for_pane(source) == Some(tab))
            .then(|| source.to_owned())
        });
        self.seen_agent_completions.retain(|pane, _| {
            spaces
                .iter()
                .any(|space| space.panes.iter().any(|item| &item.id == pane))
        });
        self.spaces = spaces;
        self.tool_panes.retain(|id, _| {
            self.spaces.iter().any(|space| {
                space
                    .panes
                    .iter()
                    .any(|pane| &pane.id == id && pane.builtin.is_some())
            })
        });
        self.recent_spaces
            .retain(|id| self.spaces.iter().any(|space| &space.id == id));
        self.tab_history
            .retain(|id, _| self.spaces.iter().any(|space| &space.id == id));
        for space in &self.spaces {
            let history = match self.tab_history.entry(space.id.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let Some(history) = &space.tab_history else {
                        continue;
                    };
                    entry.insert(history.clone())
                }
            };
            history.prune(&space.layout);
        }
        // Returning to a tool's source is a fallback when no pane in the current
        // tab remains in the user's focus history.
        if let Some(referrer) = referrer
            && !self
                .space_id
                .as_ref()
                .and_then(|space| self.tab_history.get(space))
                .is_some_and(|history| history.focused_panes.contains_key(&history.active))
        {
            self.focus = Some(referrer);
        }
        if let Some(drag) = &self.drag
            && !self
                .spaces
                .iter()
                .any(|item| item.id == drag.space && item.layout_rev == drag.rev)
        {
            self.drag = None;
            self.show_notice("Layout changed in another client");
        }
        self.reconcile();
        if let Some((id, unlocked)) = self.child_view.take()
            && let Some(agent) = self
                .space()
                .and_then(|space| space.agents.iter().find(|agent| agent.id == id))
        {
            self.child_view = Some((id, unlocked && !agent.exited));
        }
        let closed: Vec<_> = self
            .copy_modes
            .keys()
            .filter(|id| {
                !self.spaces.iter().any(|space| {
                    space.panes.iter().any(|pane| &pane.id == *id)
                        || space.agents.iter().any(|agent| &agent.id == *id)
                })
            })
            .cloned()
            .collect();
        for pane in closed {
            self.end_copy(&pane, rpc).await?;
        }
        if self.zoom.is_some() && self.zoom != self.focus {
            self.zoom = None;
        }
        Ok(())
    }

    async fn remember_selection(&mut self, rpc: &mut UnixStream) -> Result<()> {
        if let Some(space) = &self.space_id
            && self.remembered_space.as_ref() != Some(space)
        {
            call(
                rpc,
                &Request::RememberSpace {
                    space: space.clone(),
                },
            )
            .await?;
        }
        self.remembered_space.clone_from(&self.space_id);
        for space in self.dirty_tabs.drain() {
            let Some(history) = self.tab_history.get(&space).cloned() else {
                continue;
            };
            call(rpc, &Request::RememberTabs { space, history }).await?;
        }
        Ok(())
    }

    async fn refresh(
        &mut self,
        scene: &Scene,
        geometry_changed: bool,
        rpc: &mut UnixStream,
    ) -> Result<bool> {
        let visible: Vec<_> = scene
            .views
            .iter()
            .filter(|view| self.builtin(&view.pane).is_none())
            .collect();
        self.frames
            .retain(|id, _| visible.iter().any(|view| &view.pane == id));
        let mut queries = Vec::new();
        for view in &visible {
            let size = self.metrics.for_rect(view.rect);
            let known = self.frames.get(&view.pane).map_or(0, |frame| frame.rev);
            let size = (known == 0 || self.sizes.get(&view.pane) != Some(&size)).then_some(size);
            if let Some(copy) = self.copy_modes.get_mut(&view.pane)
                && copy.frozen.is_some()
            {
                copy.resize(self.metrics.for_rect(view.rect), rpc).await?;
                if size.is_none() {
                    continue;
                }
            }
            queries.push(FrameQuery {
                pane: view.pane.clone(),
                size,
                known,
            });
        }
        if geometry_changed {
            // Size the whole Space from the same canvas. Only the active Tab
            // needs continuous screen snapshots.
            let mut desired = HashMap::new();
            if let Some(doc) = self.layout_doc() {
                desired.extend(
                    visible
                        .iter()
                        .map(|view| (view.pane.clone(), self.metrics.for_rect(view.rect))),
                );
                for (tab, _, node) in tab_roots(doc) {
                    if self.child_view.is_none() && self.current_tab() == Some(tab) {
                        continue;
                    }
                    let panes = self.space().map_or(&[][..], |space| space.panes.as_slice());
                    let (views, _) = layout::views(node, scene.canvas, panes);
                    desired.extend(
                        views
                            .into_iter()
                            .filter(|view| self.builtin(&view.pane).is_none())
                            .map(|view| (view.pane, self.metrics.for_rect(view.rect))),
                    );
                }
            }
            self.sizes.retain(|id, _| desired.contains_key(id));
            for (pane, size) in desired {
                if self.sizes.get(&pane) != Some(&size)
                    && !visible.iter().any(|view| view.pane == pane)
                {
                    queries.push(FrameQuery {
                        pane,
                        size: Some(size),
                        known: 0,
                    });
                }
            }
        }

        let mut changed = false;
        // Keep frame payloads bounded even for layouts with many background tabs.
        let mut queries = queries.into_iter();
        loop {
            let panes: Vec<_> = queries.by_ref().take(16).collect();
            if panes.is_empty() {
                break;
            }
            let Reply::Frames(updates) = call(rpc, &Request::Frames { panes }).await? else {
                bail!("unexpected pane frame batch");
            };
            for update in updates {
                match update {
                    FrameUpdate::Full(frame) => {
                        self.sizes.insert(frame.id.clone(), frame.size);
                        if let Some(view) = visible.iter().find(|view| view.pane == frame.id) {
                            if frame.size == self.metrics.for_rect(view.rect) {
                                self.frames.insert(frame.id.clone(), frame);
                            } else {
                                // Another client can change the PTY size between our requests.
                                self.frames.remove(&frame.id);
                            }
                            changed = true;
                        }
                    }
                    FrameUpdate::Patch(patch) => {
                        self.frames
                            .get_mut(&patch.id)
                            .context("missing base pane frame")?
                            .apply_patch(patch)?;
                        changed = true;
                    }
                    FrameUpdate::Missing(id) => {
                        changed |= self.frames.remove(&id).is_some();
                        self.sizes.remove(&id);
                    }
                    FrameUpdate::Unavailable { pane, error } => {
                        if let Some(view) = visible.iter().find(|view| view.pane == pane)
                            && self
                                .frames
                                .get(&pane)
                                .is_some_and(|frame| frame.size != self.metrics.for_rect(view.rect))
                        {
                            self.frames.remove(&pane);
                        }
                        self.show_notice(format!("{pane}: {error}"));
                        changed = true;
                    }
                }
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recently_typed_input_can_present_promptly_with_a_bounded_budget() {
        let start = Instant::now();
        let mut pacing = FramePacing::new(start);
        pacing.drawn(start);
        let input = start + Duration::from_millis(1);
        assert_eq!(pacing.next_draw(input), start + FRAME_INTERVAL);

        pacing.input_at = Some(input);
        assert_eq!(pacing.next_draw(input), input);
        for index in 0..MAX_EARLY_FRAMES {
            let response = input + Duration::from_micros(u64::from(index) * 100);
            assert_eq!(pacing.next_draw(response), response);
            pacing.drawn(response);
        }
        assert_eq!(
            pacing.next_draw(input + Duration::from_millis(2)),
            start + FRAME_INTERVAL
        );

        let background = start + INPUT_WINDOW + Duration::from_millis(4);
        pacing.drawn(background);
        assert_eq!(pacing.next_draw(background), background + FRAME_INTERVAL);
    }
}
