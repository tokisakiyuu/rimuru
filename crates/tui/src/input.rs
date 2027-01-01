use std::{
    path::{Component, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use rimuru_protocol::{
    Action, Direction, Key, Mouse, MouseAction, PaneFrame, Reply, Request, SendMode, attr, call,
    mods,
};
use tokio::net::UnixStream;

use crate::{
    App, ArchiveBrowser, SplitDrag, layout,
    view::{Scene, hit},
};

pub enum Outcome {
    None,
    PaneInput,
    Redraw,
    Change,
    Quit,
}

pub enum Prompt {
    RenameTab { tab: String, value: String },
    CloseTab { tab: String },
    ClosePane { pane: String },
    Rename { space: String, value: String },
    Close { space: String, name: String },
    Archive { space: String, name: String },
}

impl Prompt {
    pub fn rename_input(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::RenameTab { value, .. } => Some(("Tab name › ", value)),
            Self::Rename { value, .. } => Some(("Space name › ", value)),
            _ => None,
        }
    }

    pub fn confirmation(&self) -> Option<String> {
        match self {
            Self::CloseTab { .. } => Some("Close tab and its panes?".into()),
            Self::ClosePane { .. } => Some("Close pane?".into()),
            Self::Archive { name, .. } => Some(format!("Archive {name} for 30 days?")),
            Self::Close { name, .. } => Some(format!("Close {name} and its panes?")),
            _ => None,
        }
    }

    fn text(&mut self) -> Option<&mut String> {
        match self {
            Self::RenameTab { value, .. } | Self::Rename { value, .. } => Some(value),
            Self::Close { .. }
            | Self::Archive { .. }
            | Self::CloseTab { .. }
            | Self::ClosePane { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Command {
    Help,
    Sidebar,
    Navigate,
    TabSwitcher,
    ToggleChildInput,
    NewSpace,
    NewWorktree,
    RenameSpace,
    CloseSpace,
    ArchiveSpace,
    BrowseArchives,
    NewTab,
    RenameTab,
    CloseTab,
    Tab(bool),
    LastTab,
    LastSpace,
    SwapTab(bool),
    TabIndex(usize),
    Split(Direction),
    ClosePane,
    Focus(KeyCode),
    NextPane,
    SwapPane(bool),
    Zoom,
    Resize,
    ResizePane(KeyCode, i32),
    CopyMode(bool),
    ToolPane(crate::Tool),
    Paste,
    Mouse,
    Scroll(i32),
    Detach,
}

pub struct CopyMode {
    pub pane: String,
    pub cursor: (u16, u16),
    anchor: Option<(u16, u32)>,
    shape: SelectionShape,
    pub mouse_drag: bool,
    pub frozen: Option<PaneFrame>,
    references: Vec<rimuru_lens::ReferenceSpan>,
    cwd: PathBuf,
    pub notice: Option<String>,
}

#[derive(Clone, Copy)]
enum SelectionShape {
    Character,
    Line,
    Rectangle,
}

#[derive(Clone, Copy)]
enum ScrollCursor {
    KeepRow,
    SetRow(u16),
    MoveRemainder,
}

impl CopyMode {
    pub(crate) fn frozen(inspection: rimuru_protocol::PaneInspection) -> Self {
        let references = rimuru_lens::references(&inspection);
        let frame = inspection.frame;
        Self {
            pane: frame.id.clone(),
            cursor: frame.cursor.unwrap_or_default(),
            anchor: None,
            shape: SelectionShape::Character,
            mouse_drag: false,
            frozen: Some(frame),
            references,
            cwd: inspection.cwd.into(),
            notice: None,
        }
    }

    pub fn current_reference(&self) -> Option<&rimuru_lens::ReferenceSpan> {
        self.references.iter().find(|reference| {
            reference.row == self.cursor.1 && reference.columns.contains(&self.cursor.0)
        })
    }

    pub fn reference_label(&self, target: &rimuru_lens::Target) -> String {
        let rimuru_lens::Target::File { path, location } = target else {
            return target.to_string();
        };
        let absolute = self.cwd.join(path);
        if !absolute.is_absolute() {
            return target.to_string();
        }
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::ParentDir => {
                    normalized.pop();
                }
                Component::CurDir => {}
                _ => normalized.push(component.as_os_str()),
            }
        }
        format!("{}{location}", normalized.display())
    }

    pub fn highlighted_reference_spans(&self) -> impl Iterator<Item = &rimuru_lens::ReferenceSpan> {
        let occurrence = self
            .current_reference()
            .map(|reference| reference.occurrence);
        self.references
            .iter()
            .filter(move |span| Some(span.occurrence) == occurrence)
    }

    pub(crate) async fn resize(
        &mut self,
        size: rimuru_protocol::Size,
        rpc: &mut UnixStream,
    ) -> Result<()> {
        if self.frozen.as_ref().is_some_and(|frame| frame.size == size) {
            return Ok(());
        }
        let Reply::PaneInspection(inspection) = call(
            rpc,
            &Request::InspectPane {
                pane: self.pane.clone(),
                scroll: 0,
                size: Some(size),
            },
        )
        .await?
        else {
            bail!("unexpected resized copy-mode reply");
        };
        // Anchors use coordinates in the original reflowed history.
        self.anchor = None;
        self.mouse_drag = false;
        self.cursor.0 = self.cursor.0.min(size.cols.saturating_sub(1));
        self.cursor.1 = self.cursor.1.min(size.rows.saturating_sub(1));
        self.references = rimuru_lens::references(&inspection);
        self.frozen = Some(inspection.frame);
        Ok(())
    }

    fn position(&self, frame: &PaneFrame) -> (u16, u32) {
        (self.cursor.0, frame.viewport_row + u32::from(self.cursor.1))
    }

    fn range(&self, frame: &PaneFrame) -> ((u16, u32), (u16, u32)) {
        let end = self.position(frame);
        let start = self.anchor.unwrap_or(end);
        match self.shape {
            SelectionShape::Character => {
                if (start.1, start.0) <= (end.1, end.0) {
                    (start, end)
                } else {
                    (end, start)
                }
            }
            SelectionShape::Line => (
                (0, start.1.min(end.1)),
                (frame.size.cols.saturating_sub(1), start.1.max(end.1)),
            ),
            SelectionShape::Rectangle => (
                (start.0.min(end.0), start.1.min(end.1)),
                (start.0.max(end.0), start.1.max(end.1)),
            ),
        }
    }

    pub fn contains(&self, frame: &PaneFrame, x: u16, y: u16) -> bool {
        if self.anchor.is_none() || (self.mouse_drag && self.anchor == Some(self.position(frame))) {
            return false;
        }
        let (start, end) = self.range(frame);
        let y = frame.viewport_row + u32::from(y);
        if matches!(self.shape, SelectionShape::Rectangle) {
            (start.0..=end.0).contains(&x) && (start.1..=end.1).contains(&y)
        } else {
            ((start.1, start.0)..=(end.1, end.0)).contains(&(y, x))
        }
    }
}

pub struct Menu {
    pub at: (u16, u16),
    pub selected: usize,
    pub target: MenuTarget,
}

pub enum MenuTarget {
    Pane(String),
    Tab(String),
    Space(String),
}

impl MenuTarget {
    pub fn labels(&self) -> &[&str] {
        match self {
            Self::Pane(_) => &["Split right", "Split down", "Zoom pane", "Close pane"],
            Self::Tab(_) => &["Rename tab", "Close tab"],
            Self::Space(_) => &["Rename Space", "Archive Space", "Close Space"],
        }
    }
}

pub struct Binding {
    key: KeyCode,
    modifiers: KeyModifiers,
    repeat: bool,
    visible: bool,
    pub label: &'static str,
    pub description: &'static str,
    command: Command,
}

pub const BINDINGS: &[Binding] = &[
    Binding::new('?', "?", "Show keyboard shortcuts", Command::Help),
    Binding::new('s', "s / w", "Navigate Spaces", Command::Navigate),
    Binding::new('w', "", "", Command::Navigate).alias(),
    Binding::new('c', "Ctrl+C", "New Space", Command::NewSpace).control(),
    Binding::new('n', "", "", Command::NewSpace)
        .shifted()
        .alias(),
    Binding::new('$', "$", "Rename Space", Command::RenameSpace),
    Binding::new('w', "", "", Command::RenameSpace)
        .shifted()
        .alias(),
    Binding::new('a', "Shift+A", "Archive Space", Command::ArchiveSpace).shifted(),
    Binding::new('a', "a", "Browse Archived Spaces", Command::BrowseArchives),
    Binding::new('d', "Shift+D", "Close Space", Command::CloseSpace).shifted(),
    Binding::special(
        KeyCode::BackTab,
        "Shift+Tab",
        "Last Space",
        Command::LastSpace,
    ),
    Binding::new(
        'c',
        "c",
        "New tab in the current directory",
        Command::NewTab,
    ),
    Binding::new(
        't',
        "t",
        "Open the tab and agent switcher",
        Command::TabSwitcher,
    ),
    Binding::new(
        'u',
        "u",
        "Unlock or lock child agent input",
        Command::ToggleChildInput,
    ),
    Binding::new(',', ",", "Rename tab", Command::RenameTab),
    Binding::new('t', "", "", Command::RenameTab)
        .shifted()
        .alias(),
    Binding::new('&', "&", "Close tab", Command::CloseTab),
    Binding::new('x', "", "", Command::CloseTab)
        .shifted()
        .alias(),
    Binding::new('h', "Ctrl+H", "Previous tab", Command::Tab(false))
        .control()
        .repeating(),
    Binding::special(KeyCode::Backspace, "", "", Command::Tab(false))
        .repeating()
        .alias(),
    Binding::new('l', "Ctrl+L", "Next tab", Command::Tab(true))
        .control()
        .repeating(),
    Binding::new('n', "", "", Command::Tab(true)).alias(),
    Binding::special(KeyCode::Tab, "Tab", "Last tab", Command::LastTab),
    Binding::new(
        '{',
        "{ / Ctrl+Shift+H",
        "Move tab left",
        Command::SwapTab(false),
    )
    .repeating(),
    Binding::new(
        '}',
        "} / Ctrl+Shift+L",
        "Move tab right",
        Command::SwapTab(true),
    )
    .repeating(),
    Binding::new('h', "", "", Command::SwapTab(false))
        .control()
        .shifted()
        .repeating()
        .alias(),
    Binding::new('l', "", "", Command::SwapTab(true))
        .control()
        .shifted()
        .repeating()
        .alias(),
    Binding::new('1', "1–9 / 0", "Jump to tab 1–10", Command::TabIndex(0)),
    Binding::new(
        '_',
        "_ / %",
        "Split right",
        Command::Split(Direction::Horizontal),
    ),
    Binding::new('%', "", "", Command::Split(Direction::Horizontal)).alias(),
    Binding::new('v', "", "", Command::Split(Direction::Horizontal)).alias(),
    Binding::new(
        '-',
        "- / \"",
        "Split down",
        Command::Split(Direction::Vertical),
    ),
    Binding::new('"', "", "", Command::Split(Direction::Vertical)).alias(),
    Binding::new('x', "x", "Close pane", Command::ClosePane),
    Binding::new(
        'h',
        "h / Left",
        "Focus pane left",
        Command::Focus(KeyCode::Left),
    ),
    Binding::new(
        'j',
        "j / Down",
        "Focus pane down",
        Command::Focus(KeyCode::Down),
    ),
    Binding::new('k', "k / Up", "Focus pane up", Command::Focus(KeyCode::Up)),
    Binding::new(
        'l',
        "l / Right",
        "Focus pane right",
        Command::Focus(KeyCode::Right),
    ),
    Binding::special(KeyCode::Left, "", "", Command::Focus(KeyCode::Left)).alias(),
    Binding::special(KeyCode::Down, "", "", Command::Focus(KeyCode::Down)).alias(),
    Binding::special(KeyCode::Up, "", "", Command::Focus(KeyCode::Up)).alias(),
    Binding::special(KeyCode::Right, "", "", Command::Focus(KeyCode::Right)).alias(),
    Binding::new('o', "o", "Focus next pane", Command::NextPane),
    Binding::new(
        '<',
        "<",
        "Swap with previous pane",
        Command::SwapPane(false),
    ),
    Binding::new('>', ">", "Swap with next pane", Command::SwapPane(true)),
    Binding::new(
        'h',
        "Shift+H",
        "Resize pane left",
        Command::ResizePane(KeyCode::Left, 2),
    )
    .shifted()
    .repeating(),
    Binding::new(
        'j',
        "Shift+J",
        "Resize pane down",
        Command::ResizePane(KeyCode::Down, 2),
    )
    .shifted()
    .repeating(),
    Binding::new(
        'k',
        "Shift+K",
        "Resize pane up",
        Command::ResizePane(KeyCode::Up, 2),
    )
    .shifted()
    .repeating(),
    Binding::new(
        'l',
        "Shift+L",
        "Resize pane right",
        Command::ResizePane(KeyCode::Right, 2),
    )
    .shifted()
    .repeating(),
    Binding::resize_arrow(KeyCode::Left, KeyModifiers::CONTROL, 1),
    Binding::resize_arrow(KeyCode::Down, KeyModifiers::CONTROL, 1),
    Binding::resize_arrow(KeyCode::Up, KeyModifiers::CONTROL, 1),
    Binding::resize_arrow(KeyCode::Right, KeyModifiers::CONTROL, 1),
    Binding::resize_arrow(KeyCode::Left, KeyModifiers::ALT, 5),
    Binding::resize_arrow(KeyCode::Down, KeyModifiers::ALT, 5),
    Binding::resize_arrow(KeyCode::Up, KeyModifiers::ALT, 5),
    Binding::resize_arrow(KeyCode::Right, KeyModifiers::ALT, 5),
    Binding::new('z', "z / +", "Toggle pane zoom", Command::Zoom),
    Binding::new('+', "", "", Command::Zoom).alias(),
    Binding::special(
        KeyCode::Enter,
        "Enter / [",
        "Copy mode",
        Command::CopyMode(false),
    ),
    Binding::new('[', "", "", Command::CopyMode(false)).alias(),
    Binding::special(
        KeyCode::PageUp,
        "PageUp",
        "Copy mode, one page up",
        Command::CopyMode(true),
    ),
    Binding::special(
        KeyCode::PageDown,
        "PageDown",
        "Scroll pane history down",
        Command::Scroll(12),
    ),
    Binding::new(
        'g',
        "g",
        "Open Git or return to its change list",
        Command::ToolPane(crate::Tool::Git),
    ),
    Binding::new(
        'g',
        "Shift+G",
        "Create a detached worktree Space",
        Command::NewWorktree,
    )
    .shifted(),
    Binding::new(
        'f',
        "f",
        "Open Files or return to its file tree",
        Command::ToolPane(crate::Tool::Files),
    ),
    Binding::new('p', "p / ]", "Paste last copy", Command::Paste),
    Binding::new(']', "", "", Command::Paste).alias(),
    Binding::new('m', "m", "Toggle mouse capture", Command::Mouse),
    Binding::new('b', "b", "Toggle sidebar", Command::Sidebar),
    Binding::new('r', "Shift+R", "Resize mode", Command::Resize).shifted(),
    Binding::new('d', "d", "Detach", Command::Detach),
    Binding::new('q', "", "", Command::Detach).alias(),
];

impl Binding {
    const fn special(
        key: KeyCode,
        label: &'static str,
        description: &'static str,
        command: Command,
    ) -> Self {
        Self {
            key,
            modifiers: KeyModifiers::NONE,
            repeat: false,
            visible: true,
            label,
            description,
            command,
        }
    }

    const fn new(
        key: char,
        label: &'static str,
        description: &'static str,
        command: Command,
    ) -> Self {
        Self::special(KeyCode::Char(key), label, description, command)
    }

    const fn resize_arrow(direction: KeyCode, modifiers: KeyModifiers, columns: i32) -> Self {
        let mut binding = Self::special(direction, "", "", Command::ResizePane(direction, columns));
        binding.modifiers = modifiers;
        binding.repeating().alias()
    }

    const fn shifted(mut self) -> Self {
        self.modifiers = self.modifiers.union(KeyModifiers::SHIFT);
        self
    }

    const fn control(mut self) -> Self {
        self.modifiers = self.modifiers.union(KeyModifiers::CONTROL);
        self
    }

    const fn repeating(mut self) -> Self {
        self.repeat = true;
        self
    }

    const fn alias(mut self) -> Self {
        self.visible = false;
        self
    }

    pub const fn visible(&self) -> bool {
        self.visible
    }
}

#[derive(Default)]
pub struct Shortcuts {
    pub armed: bool,
    repeat_until: Option<Instant>,
    consumed: std::collections::HashSet<KeyCode>,
}

enum Route {
    Pane,
    Ignore,
    Prefix,
    Cancel,
    LiteralPrefix,
    Command(Command),
    Unknown,
}

impl Shortcuts {
    fn route(&mut self, key: KeyEvent, modal: bool) -> Route {
        let (code, modifiers) = binding_key(key);
        // With enhanced keyboard reporting, a consumed shortcut must hide its
        // release too, even when that shortcut closed the modal that handled it.
        if key.kind == KeyEventKind::Release {
            return if self.consumed.remove(&code) || modal {
                Route::Ignore
            } else {
                Route::Pane
            };
        }
        if key.kind == KeyEventKind::Press {
            self.consumed.remove(&code);
        }
        if modal {
            self.repeat_until = None;
            if key.kind == KeyEventKind::Press {
                self.consumed.insert(code);
            }
            return if key.kind == KeyEventKind::Repeat && self.consumed.contains(&code) {
                Route::Ignore
            } else {
                Route::Pane
            };
        }

        let now = Instant::now();
        let repeating = self.repeat_until.is_some_and(|until| now < until);
        let prefix = code == KeyCode::Char('b') && modifiers == KeyModifiers::CONTROL;
        let binding = BINDINGS
            .iter()
            .find(|binding| binding.key == code && binding.modifiers == modifiers);
        if key.kind == KeyEventKind::Repeat
            && !(repeating && binding.is_some_and(|binding| binding.repeat))
        {
            return if self.consumed.contains(&code) || self.armed {
                Route::Ignore
            } else {
                Route::Pane
            };
        }

        if !std::mem::take(&mut self.armed) {
            if prefix {
                self.repeat_until = None;
                self.armed = true;
                self.consumed.insert(code);
                return Route::Prefix;
            }
            if !(repeating && binding.is_some_and(|binding| binding.repeat)) {
                self.repeat_until = None;
                return Route::Pane;
            }
        }
        self.consumed.insert(code);
        self.repeat_until = None;
        if prefix {
            return Route::LiteralPrefix;
        }
        if code == KeyCode::Esc {
            return Route::Cancel;
        }
        if modifiers.is_empty()
            && let KeyCode::Char(number @ '0'..='9') = code
        {
            let position = if number == '0' {
                9
            } else {
                (number as u8 - b'1') as usize
            };
            return Route::Command(Command::TabIndex(position));
        }
        if let Some(binding) = binding {
            if binding.repeat {
                self.repeat_until = Some(now + Duration::from_millis(600));
            }
            return Route::Command(binding.command);
        }
        Route::Unknown
    }
}

fn binding_key(key: KeyEvent) -> (KeyCode, KeyModifiers) {
    let mut modifiers = key.modifiers;
    let code = match key.code {
        KeyCode::Char(c) if c.is_ascii_alphabetic() => {
            if c.is_ascii_uppercase() {
                modifiers.insert(KeyModifiers::SHIFT);
            }
            KeyCode::Char(c.to_ascii_lowercase())
        }
        // Split shortcuts distinguish the reported hyphen from the underscore.
        KeyCode::Char(c) if modifiers.contains(KeyModifiers::SHIFT) => {
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::Char(match c {
                '=' => '+',
                '[' => '{',
                ']' => '}',
                ',' => '<',
                '.' => '>',
                '\'' => '"',
                '/' => '?',
                '4' => '$',
                '5' => '%',
                '7' => '&',
                _ => c,
            })
        }
        KeyCode::BackTab | KeyCode::Tab if modifiers.contains(KeyModifiers::SHIFT) => {
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        code => code,
    };
    (code, modifiers)
}

fn navigation_key(key: KeyEvent) -> KeyCode {
    match (key.code, key.modifiers) {
        (KeyCode::Char('n'), KeyModifiers::CONTROL) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            KeyCode::Down
        }
        (KeyCode::Char('p'), KeyModifiers::CONTROL) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            KeyCode::Up
        }
        (KeyCode::Char('h'), KeyModifiers::NONE) => KeyCode::Left,
        (KeyCode::Char('l'), KeyModifiers::NONE) => KeyCode::Right,
        (code, _) => code,
    }
}

impl App {
    pub async fn event(
        &mut self,
        event: Event,
        scene: &Scene,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        if let Event::Mouse(mouse) = event {
            let point = (mouse.column, mouse.row);
            if let Some(copy) = self.copy_modes.values().find(|copy| copy.mouse_drag)
                && matches!(
                    mouse.kind,
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                )
                && let Some(view) = scene.views.iter().find(|view| view.pane == copy.pane)
            {
                let pane = view.pane.clone();
                return self.copy_mouse_at(&pane, mouse, view.rect, rpc).await;
            }
            if self.mouse_pane.is_none()
                && self.drag.is_none()
                && !self.sidebar_resize
                && !self.sidebar
                && self.prompt.is_none()
                && self.menu.is_none()
                && self.help.is_none()
                && self.archives.is_none()
                && self.tab_switcher.is_none()
                && !self.resize_mode
            {
                if !hit(scene.sidebar, point.0, point.1)
                    && let Some(view) = scene.pane_at(point.0, point.1)
                    && self.copy_modes.contains_key(&view.pane)
                    && !matches!(
                        mouse.kind,
                        MouseEventKind::Down(MouseButton::Right) | MouseEventKind::Moved
                    )
                {
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                        && self.child_view.is_none()
                    {
                        self.focus_pane(&view.pane);
                    }
                    return self.copy_mouse_at(&view.pane, mouse, view.rect, rpc).await;
                }

                if let Some(pane) = self.focus.as_deref()
                    && self
                        .tool_panes
                        .get(pane)
                        .is_some_and(|lens| lens.help_area(scene.area()).is_some())
                {
                    let pane = pane.to_owned();
                    return self.tool_event(&pane, event, rpc).await;
                }
                if !matches!(
                    mouse.kind,
                    MouseEventKind::Down(MouseButton::Right) | MouseEventKind::Moved
                ) && !hit(scene.sidebar, point.0, point.1)
                    && let Some(pane) = scene.tool_at(self, point.0, point.1)
                {
                    let pane = pane.to_owned();
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                        self.focus_pane(&pane);
                    }
                    return self.tool_event(&pane, event, rpc).await;
                }
            }
        }
        match event {
            Event::Key(key) => self.key(key, scene, rpc).await,
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && hit(scene.sidebar_open, mouse.column, mouse.row)
                    && self.prompt.is_none()
                    && self.menu.is_none()
                    && self.help.is_none()
                    && self.archives.is_none()
                    && self.mouse_pane.is_none() =>
            {
                self.tab_switcher = None;
                self.command(Command::Sidebar, scene, rpc).await
            }
            Event::Mouse(mouse) if self.archives.is_some() => Ok(self.archives_mouse(mouse, scene)),
            Event::Mouse(mouse) if self.menu.is_some() => {
                let menu = self.menu.as_ref().expect("menu is open");
                let rect = scene.menu_area(menu);
                let inner = ratatui::layout::Rect::new(
                    rect.x.saturating_add(1),
                    rect.y.saturating_add(1),
                    rect.width.saturating_sub(2),
                    rect.height.saturating_sub(2),
                );
                if hit(inner, mouse.column, mouse.row) {
                    let index = usize::from(mouse.row - inner.y);
                    if let Some(menu) = &mut self.menu {
                        menu.selected = index;
                    }
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                        return self.choose_menu(scene, rpc).await;
                    }
                    return Ok(Outcome::Change);
                }
                if matches!(mouse.kind, MouseEventKind::Down(_)) {
                    self.menu = None;
                    return Ok(Outcome::Change);
                }
                Ok(Outcome::None)
            }
            Event::Mouse(mouse) if self.help.is_some() => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => self.scroll_help(-3, scene),
                    MouseEventKind::ScrollDown => self.scroll_help(3, scene),
                    MouseEventKind::Down(MouseButton::Left)
                        if !hit(scene.help_area(), mouse.column, mouse.row) =>
                    {
                        self.help = None;
                    }
                    _ => return Ok(Outcome::None),
                }
                Ok(Outcome::Change)
            }
            Event::Mouse(mouse)
                if self.tab_switcher.is_some()
                    || (scene.switcher_enabled
                        && self.mouse_pane.is_none()
                        && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                        && hit(scene.switcher_bar, mouse.column, mouse.row)) =>
            {
                Ok(self.switcher_mouse(mouse, scene))
            }
            Event::Mouse(mouse)
                if self.prompt.is_none()
                    && mouse.kind == MouseEventKind::Down(MouseButton::Right)
                    && mouse.modifiers.is_empty() =>
            {
                let (x, y) = (mouse.column, mouse.row);
                let target = if hit(scene.sidebar, x, y) {
                    scene
                        .tree
                        .iter()
                        .find(|row| scene.row_rect(row).is_some_and(|rect| hit(rect, x, y)))
                        .map(|row| MenuTarget::Space(row.space.clone()))
                } else if self.child_view.is_none() {
                    scene
                        .pane_at(x, y)
                        .map(|view| MenuTarget::Pane(view.pane.clone()))
                } else {
                    return self.mouse(mouse, scene, rpc).await;
                };
                if let Some(target) = target {
                    self.menu = Some(Menu {
                        at: (x, y),
                        selected: 0,
                        target,
                    });
                    return Ok(Outcome::Change);
                }
                Ok(Outcome::None)
            }
            Event::Mouse(mouse)
                if self.prompt.is_none()
                    && (self.sidebar
                        || self.sidebar_resize
                        || (self.mouse_pane.is_none()
                            && hit(scene.sidebar, mouse.column, mouse.row))) =>
            {
                Ok(self.navigator_mouse(mouse, scene))
            }
            Event::Mouse(mouse) if self.prompt.is_none() => {
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    self.shortcuts.armed = false;
                }
                self.mouse(mouse, scene, rpc).await
            }
            Event::Paste(text) => {
                if self.help.is_some()
                    || self.sidebar
                    || self.active_copy_mode().is_some()
                    || self
                        .focus
                        .as_deref()
                        .is_some_and(|pane| self.builtin(pane).is_some())
                    || self.tab_switcher.is_some()
                    || self.menu.is_some()
                    || self.archives.is_some()
                {
                    return Ok(Outcome::None);
                }
                self.shortcuts.armed = false;
                if let Some(prompt) = &mut self.prompt {
                    if let Some(value) = prompt.text() {
                        value.extend(
                            text.chars()
                                .filter(|c| !c.is_control())
                                .take(4096usize.saturating_sub(value.len())),
                        );
                    }
                    return Ok(Outcome::Change);
                }
                if let Some(pane) = self.input_pane() {
                    call(
                        rpc,
                        &Request::Paste {
                            pane: pane.into(),
                            text,
                        },
                    )
                    .await?;
                }
                Ok(Outcome::None)
            }
            Event::Resize(..) => {
                self.drag = None;
                self.sidebar_resize = false;
                Ok(Outcome::Change)
            }
            Event::FocusGained | Event::FocusLost => {
                self.host_focused = matches!(event, Event::FocusGained);
                if !self.host_focused {
                    self.shortcuts.armed = false;
                }
                Ok(Outcome::Change)
            }
            _ => Ok(Outcome::None),
        }
    }

    fn toggle_switcher(&mut self) {
        if self.tab_switcher.take().is_none() {
            self.tab_switcher = self
                .child_view
                .as_ref()
                .map(|(id, _)| id.clone())
                .or_else(|| self.current_tab().map(str::to_owned));
            self.tab_switcher_offset = 0;
            self.shortcuts.armed = false;
            self.drag = None;
        }
    }

    fn switcher_move(&mut self, scene: &Scene, index: usize) {
        if let Some(row) = scene.switcher_rows.get(index) {
            self.tab_switcher = Some(row.id.clone());
            self.tab_switcher_offset = scene.switcher_offset;
        }
    }

    fn switcher_choose(&mut self, scene: &Scene, index: usize) {
        let Some(row) = scene.switcher_rows.get(index) else {
            return;
        };
        if row.tab {
            self.select_tab(&row.id);
        } else {
            self.select_tab(&row.tab_id);
            self.child_view = Some((row.id.clone(), false));
        }
        self.mouse_pane = None;
    }

    fn switcher_key(&mut self, key: KeyEvent, scene: &Scene) -> Outcome {
        let selected = scene.switcher_selected;
        let last = scene.switcher_rows.len().saturating_sub(1);
        match navigation_key(key) {
            KeyCode::Esc => self.tab_switcher = None,
            KeyCode::Up | KeyCode::Left => self.switcher_move(scene, selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Right => self.switcher_move(scene, (selected + 1).min(last)),
            KeyCode::Home => self.switcher_move(scene, 0),
            KeyCode::End => self.switcher_move(scene, last),
            KeyCode::Enter => {
                self.switcher_choose(scene, selected);
            }
            _ => return Outcome::None,
        }
        Outcome::Change
    }

    fn switcher_mouse(&mut self, mouse: MouseEvent, scene: &Scene) -> Outcome {
        let (x, y) = (mouse.column, mouse.row);
        let inside = hit(scene.switcher_area, x, y);
        let index = scene.switcher_row_at(x, y);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if hit(scene.switcher_bar, x, y) => {
                self.toggle_switcher();
            }
            MouseEventKind::Down(MouseButton::Left) if inside => {
                if let Some(index) = index {
                    self.switcher_choose(scene, index);
                }
            }
            MouseEventKind::Down(MouseButton::Right) if inside => {
                if let Some(row) = index
                    .map(|index| &scene.switcher_rows[index])
                    .filter(|row| row.tab)
                {
                    self.tab_switcher = None;
                    self.menu = Some(Menu {
                        at: (x, y),
                        selected: 0,
                        target: MenuTarget::Tab(row.id.clone()),
                    });
                }
            }
            MouseEventKind::Down(_) => self.tab_switcher = None,
            MouseEventKind::ScrollUp if inside => {
                self.switcher_move(scene, scene.switcher_selected.saturating_sub(3));
            }
            MouseEventKind::ScrollDown if inside => {
                let last = scene.switcher_rows.len().saturating_sub(1);
                self.switcher_move(scene, (scene.switcher_selected + 3).min(last));
            }
            _ => return Outcome::None,
        }
        Outcome::Change
    }

    async fn key(&mut self, key: KeyEvent, scene: &Scene, rpc: &mut UnixStream) -> Result<Outcome> {
        let route = self.shortcuts.route(
            key,
            self.prompt.is_some()
                || self.help.is_some()
                || self.sidebar
                || self.resize_mode
                || self.tab_switcher.is_some()
                || self.menu.is_some()
                || self.archives.is_some()
                || (self.active_copy_mode().is_none()
                    && self
                        .viewed_pane()
                        .and_then(|pane| self.pane_info(pane))
                        .is_some_and(|pane| pane.presentation.prefix_passthrough)),
        );
        match route {
            Route::Ignore => return Ok(Outcome::None),
            Route::Prefix => return Ok(Outcome::None),
            Route::Cancel | Route::Unknown => return Ok(Outcome::None),
            Route::LiteralPrefix => {
                if let Some(copy) = self.active_copy_mode() {
                    let pane = copy.pane.clone();
                    return self.copy_key(&pane, key, rpc).await;
                }
                if let Some(pane) = self.input_pane() {
                    call(
                        rpc,
                        &Request::Send {
                            pane: pane.into(),
                            text: "\x02".into(),
                            enter: false,
                            mode: SendMode::Raw,
                            require_agent: false,
                        },
                    )
                    .await?;
                }
                return Ok(Outcome::Change);
            }
            Route::Command(command) => return self.command(command, scene, rpc).await,
            Route::Pane => {}
        }
        if self.archives.is_some() {
            return self.archives_key(key, scene, rpc).await;
        }
        if self.help.is_some() {
            if key.code == KeyCode::Char('/') && self.help_search.is_none() {
                self.help_search = Some(String::new());
                self.help = Some(0);
                return Ok(Outcome::Change);
            }
            if let Some(filter) = &mut self.help_search {
                match key.code {
                    KeyCode::Esc => self.help_search = None,
                    KeyCode::Backspace => {
                        filter.pop();
                    }
                    KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => filter.clear(),
                    KeyCode::Char(c)
                        if !key.modifiers.intersects(
                            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                        ) && !c.is_control() =>
                    {
                        filter.push(c)
                    }
                    _ => {
                        match navigation_key(key) {
                            KeyCode::Up => self.scroll_help(-1, scene),
                            KeyCode::Down => self.scroll_help(1, scene),
                            _ => return Ok(Outcome::None),
                        }
                        return Ok(Outcome::Change);
                    }
                }
                self.help = Some(0);
                return Ok(Outcome::Change);
            }
            match navigation_key(key) {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?') => self.help = None,
                KeyCode::Up => self.scroll_help(-1, scene),
                KeyCode::Down => self.scroll_help(1, scene),
                KeyCode::PageUp | KeyCode::Left => {
                    self.scroll_help(-(scene.help_rows() as isize), scene)
                }
                KeyCode::PageDown | KeyCode::Right => {
                    self.scroll_help(scene.help_rows() as isize, scene)
                }
                KeyCode::Home => self.help = Some(0),
                KeyCode::End => self.help = Some(scene.help_max_offset()),
                _ => return Ok(Outcome::None),
            }
            return Ok(Outcome::Change);
        }
        if self.prompt.is_some() {
            self.prompt_key(key, rpc).await?;
            return Ok(Outcome::Change);
        }
        if let Some(menu) = &mut self.menu {
            match navigation_key(key) {
                KeyCode::Esc => self.menu = None,
                KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
                KeyCode::Down => {
                    menu.selected = (menu.selected + 1).min(menu.target.labels().len() - 1)
                }
                KeyCode::Enter => return self.choose_menu(scene, rpc).await,
                _ => return Ok(Outcome::None),
            }
            return Ok(Outcome::Change);
        }
        if self.resize_mode {
            match navigation_key(key) {
                KeyCode::Esc | KeyCode::Enter => self.resize_mode = false,
                direction @ (KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down) => {
                    self.resize_focused(scene, direction, 2, rpc).await?;
                }
                _ => return Ok(Outcome::None),
            }
            return Ok(Outcome::Change);
        }
        if self.tab_switcher.is_some() {
            return Ok(self.switcher_key(key, scene));
        }
        if self.sidebar {
            if key.code == KeyCode::Char('a') && key.modifiers.is_empty() {
                return self.command(Command::BrowseArchives, scene, rpc).await;
            }
            return Ok(self.navigator_key(key, scene));
        }
        if let Some(copy) = self.active_copy_mode() {
            let pane = copy.pane.clone();
            return self.copy_key(&pane, key, rpc).await;
        }
        if let Some(pane) = self
            .viewed_pane()
            .filter(|pane| self.builtin(pane).is_some())
        {
            let pane = pane.to_owned();
            return self.tool_event(&pane, Event::Key(key), rpc).await;
        }
        if key.code == KeyCode::Esc
            && self
                .child_view
                .as_ref()
                .is_some_and(|(_, unlocked)| !unlocked)
        {
            self.child_view = None;
            return Ok(Outcome::Change);
        }
        if let Some(pane) = self.input_pane()
            && let Some(key) = pane_key(key)
        {
            call(
                rpc,
                &Request::Key {
                    pane: pane.into(),
                    key,
                },
            )
            .await?;
            return Ok(Outcome::PaneInput);
        }
        Ok(Outcome::None)
    }

    async fn archives_key(
        &mut self,
        key: KeyEvent,
        scene: &Scene,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        let Some(browser) = self.archives.as_mut() else {
            return Ok(Outcome::None);
        };
        if browser.confirm_delete.is_some() {
            match key.code {
                KeyCode::Char('y' | 'Y')
                    if key.kind == KeyEventKind::Press
                        && !key.modifiers.intersects(
                            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                        ) =>
                {
                    let (space, _) = browser.confirm_delete.take().unwrap();
                    call(rpc, &Request::SpaceDeleteArchive { space }).await?;
                    self.refresh_archives(rpc).await?;
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => browser.confirm_delete = None,
                _ => return Ok(Outcome::None),
            }
            return Ok(Outcome::Redraw);
        }
        let page = scene.archive_list().height.max(1) as isize;
        let delta = match navigation_key(key) {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => {
                self.archives = None;
                self.notice = None;
                return Ok(Outcome::Redraw);
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let Some(selected) = browser.spaces.get(browser.selected) else {
                    return Ok(Outcome::None);
                };
                let id = selected.id.clone();
                call(rpc, &Request::SpaceUnarchive { space: id.clone() }).await?;
                self.archives = None;
                self.notice = None;
                self.sync(rpc).await?;
                self.select_space(&id);
                return Ok(Outcome::Redraw);
            }
            KeyCode::Char('d') if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                return Ok(if browser.request_delete() {
                    Outcome::Redraw
                } else {
                    Outcome::None
                });
            }
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -page,
            KeyCode::PageDown => page,
            KeyCode::Home => isize::MIN,
            KeyCode::End => isize::MAX,
            _ => return Ok(Outcome::None),
        };
        browser.move_by(delta, scene.archive_list().height);
        self.notice = None;
        Ok(Outcome::Redraw)
    }

    fn archives_mouse(&mut self, mouse: MouseEvent, scene: &Scene) -> Outcome {
        let Some(browser) = self.archives.as_mut() else {
            return Outcome::None;
        };
        if browser.confirm_delete.is_some() {
            return Outcome::None;
        }
        let (x, y) = (mouse.column, mouse.row);
        let list = scene.archive_list();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if hit(scene.archive_delete_button(), x, y) => {
                return if browser.request_delete() {
                    Outcome::Redraw
                } else {
                    Outcome::None
                };
            }
            MouseEventKind::Down(MouseButton::Left) if hit(list, x, y) => {
                let index = browser.offset(list.height) + usize::from(y - list.y);
                if index >= browser.spaces.len() {
                    return Outcome::None;
                }
                browser.selected = index;
            }
            MouseEventKind::Down(MouseButton::Left) if !hit(scene.archive_area(), x, y) => {
                self.archives = None;
            }
            MouseEventKind::ScrollUp if hit(scene.archive_area(), x, y) => {
                browser.move_by(-3, list.height)
            }
            MouseEventKind::ScrollDown if hit(scene.archive_area(), x, y) => {
                browser.move_by(3, list.height)
            }
            _ => return Outcome::None,
        }
        self.notice = None;
        Outcome::Redraw
    }

    fn open_help(&mut self) {
        self.help = Some(0);
        self.help_search = None;
        self.close_navigator();
        self.drag = None;
        self.mouse_pane = None;
        self.notice = None;
    }

    fn scroll_help(&mut self, delta: isize, scene: &Scene) {
        if let Some(offset) = &mut self.help {
            *offset = (*offset)
                .min(scene.help_max_offset())
                .saturating_add_signed(delta)
                .min(scene.help_max_offset());
        }
    }

    async fn command(
        &mut self,
        command: Command,
        scene: &Scene,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        if self.child_view.is_some()
            && matches!(
                command,
                Command::ClosePane
                    | Command::Split(_)
                    | Command::Resize
                    | Command::ResizePane(..)
                    | Command::Zoom
                    | Command::Focus(_)
                    | Command::NextPane
                    | Command::SwapPane(_)
            )
        {
            return Ok(Outcome::None);
        }
        match command {
            Command::Detach => return Ok(Outcome::Quit),
            Command::Help => self.open_help(),
            Command::Sidebar => {
                let visible = !scene.sidebar.is_empty();
                self.sidebar_hidden = visible;
                if visible {
                    self.close_navigator();
                } else if !scene.docked {
                    self.open_navigator(scene);
                }
            }
            Command::Navigate => self.open_navigator(scene),
            Command::BrowseArchives => {
                self.close_navigator();
                self.mouse_pane = None;
                self.archives = Some(ArchiveBrowser::default());
                self.archives_refresh_at = tokio::time::Instant::now() + Duration::from_secs(5);
                self.refresh_archives(rpc).await?;
                return Ok(Outcome::Redraw);
            }
            Command::TabSwitcher => self.toggle_switcher(),
            Command::ToggleChildInput => {
                let Some((id, unlocked)) = &self.child_view else {
                    return Ok(Outcome::None);
                };
                if self.space().is_some_and(|space| {
                    space
                        .agents
                        .iter()
                        .any(|agent| &agent.id == id && !agent.exited)
                }) {
                    self.child_view = Some((id.clone(), !unlocked));
                    self.mouse_pane = None;
                }
            }
            Command::NewSpace => self.new_space(rpc).await?,
            Command::NewWorktree => return self.new_worktree(rpc),
            Command::RenameSpace => {
                if let Some(space) = self.space() {
                    self.prompt = Some(Prompt::Rename {
                        space: space.id.clone(),
                        value: if space.auto_name {
                            String::new()
                        } else {
                            space.name.clone()
                        },
                    });
                }
            }
            Command::ArchiveSpace => {
                if let Some(space) = self.space() {
                    self.prompt = Some(Prompt::Archive {
                        space: space.id.clone(),
                        name: space.name.clone(),
                    });
                }
            }
            Command::CloseSpace => {
                if let Some(space) = self.space() {
                    self.prompt = Some(Prompt::Close {
                        space: space.id.clone(),
                        name: space.name.clone(),
                    });
                }
            }
            Command::NewTab => self.new_pane(None, rpc).await?,
            Command::RenameTab => {
                if let Some(tab) = self.current_tab() {
                    let value = self
                        .layout_doc()
                        .and_then(|doc| {
                            layout::tab_roots(doc)
                                .into_iter()
                                .find(|(id, _, _)| *id == tab)
                                .and_then(|(_, title, _)| title)
                        })
                        .unwrap_or_default()
                        .to_owned();
                    self.prompt = Some(Prompt::RenameTab {
                        tab: tab.into(),
                        value,
                    });
                }
            }
            Command::CloseTab => {
                if let Some(tab) = self.current_tab() {
                    self.prompt = Some(Prompt::CloseTab { tab: tab.into() });
                }
            }
            Command::TabIndex(index) => {
                if let Some(id) = self.layout_doc().and_then(|doc| {
                    layout::tab_roots(doc)
                        .get(index)
                        .map(|(id, _, _)| id.to_string())
                }) {
                    self.select_tab(&id);
                }
            }
            Command::Zoom => {
                self.zoom = self
                    .focus
                    .clone()
                    .filter(|id| Some(id) != self.zoom.as_ref());
            }
            Command::ToolPane(tool) => {
                if let Some(pane) = self.viewed_pane() {
                    if self.pane_info(pane).is_some_and(|pane| {
                        pane.presentation.tool == Some(tool)
                            || pane
                                .builtin
                                .as_ref()
                                .is_some_and(|builtin| builtin.view == tool)
                    }) {
                        let pane = pane.to_owned();
                        self.end_copy(&pane, rpc).await?;
                        let key = KeyEvent::new(
                            match tool {
                                crate::Tool::Git => rimuru_lens::GIT_LIST_KEY,
                                crate::Tool::Files => rimuru_lens::FILE_TREE_KEY,
                            },
                            KeyModifiers::NONE,
                        );
                        if self.builtin(&pane).is_some() {
                            return self.tool_event(&pane, Event::Key(key), rpc).await;
                        }
                        call(
                            rpc,
                            &Request::Key {
                                pane,
                                key: pane_key(key).expect("tool list key is a terminal key"),
                            },
                        )
                        .await?;
                        return Ok(Outcome::Redraw);
                    }
                    crate::tool::launch(tool, pane, self.tool_anchor(pane), None).await?;
                }
            }
            Command::CopyMode(page_up) => {
                if let Some(pane) = self
                    .viewed_pane()
                    .filter(|pane| self.builtin(pane).is_none())
                {
                    let pane = pane.to_owned();
                    if let Reply::PaneInspection(inspection) = call(
                        rpc,
                        &Request::CopyStart {
                            pane: pane.clone(),
                            page_up,
                            inspect: true,
                        },
                    )
                    .await?
                    {
                        self.copy_modes.insert(pane, CopyMode::frozen(inspection));
                    }
                }
            }
            Command::Resize => {
                self.zoom = None;
                self.resize_mode = true;
            }
            Command::ResizePane(direction, cells) => {
                if self.zoom.is_none() {
                    self.resize_focused(scene, direction, cells, rpc).await?;
                }
            }
            Command::Paste => {
                if let Some((pane, text)) = self.input_pane().zip(self.last_yank.as_ref()) {
                    call(
                        rpc,
                        &Request::Paste {
                            pane: pane.into(),
                            text: text.clone(),
                        },
                    )
                    .await?;
                }
            }
            Command::Mouse => {
                self.mouse_capture = !self.mouse_capture;
                self.drag = None;
                self.mouse_pane = None;
                self.show_notice(if self.mouse_capture {
                    "Mouse on"
                } else {
                    "Mouse off"
                });
            }
            Command::Split(direction) => self.new_pane(Some(direction), rpc).await?,
            Command::ClosePane => {
                if let Some(pane) = &self.focus {
                    self.prompt = Some(Prompt::ClosePane { pane: pane.clone() });
                }
            }
            Command::Scroll(lines) => {
                if let Some(pane) = self
                    .viewed_pane()
                    .filter(|pane| self.builtin(pane).is_none())
                {
                    call(
                        rpc,
                        &Request::Scroll {
                            pane: pane.into(),
                            lines,
                        },
                    )
                    .await?;
                }
            }
            Command::Focus(direction) => {
                let zoom = self.zoom.take();
                let geometry = zoom.as_ref().map(|_| Scene::new(self, scene.area()));
                let scene = geometry.as_ref().unwrap_or(scene);
                if let Some(next) = scene.neighbor(self.focus.as_deref(), direction) {
                    self.focus_pane(next);
                }
                self.zoom = zoom.and(self.focus.clone());
            }
            Command::NextPane | Command::SwapPane(_) => {
                let Some((space, pane, tab)) = self
                    .space()
                    .zip(self.focus.as_deref())
                    .zip(self.current_tab())
                    .map(|((space, pane), tab)| (space, pane, tab))
                else {
                    return Ok(Outcome::None);
                };
                let Some((_, _, root)) = layout::tab_roots(&space.layout)
                    .into_iter()
                    .find(|(id, _, _)| *id == tab)
                else {
                    return Ok(Outcome::None);
                };
                let mut panes = Vec::new();
                root.pane_ids(&mut panes);
                if let Some(index) = panes
                    .iter()
                    .position(|id| *id == pane)
                    .filter(|_| panes.len() > 1)
                {
                    let next = panes[cycle(
                        index,
                        panes.len(),
                        !matches!(command, Command::SwapPane(false)),
                    )]
                    .to_owned();
                    if matches!(command, Command::SwapPane(_)) {
                        call(
                            rpc,
                            &Request::PaneSwap {
                                space: Some(space.id.clone()),
                                first: pane.to_owned(),
                                second: next,
                                expected_rev: Some(space.layout_rev),
                            },
                        )
                        .await?;
                    } else {
                        self.focus_pane(&next);
                        if self.zoom.is_some() {
                            self.zoom = self.focus.clone();
                        }
                    }
                }
            }
            Command::Tab(forward) => {
                if let Some(doc) = self.layout_doc() {
                    let tabs = layout::tab_roots(doc);
                    if !tabs.is_empty() {
                        let index = tabs
                            .iter()
                            .position(|(id, _, _)| Some(*id) == self.current_tab())
                            .unwrap_or(0);
                        let id = tabs[cycle(index, tabs.len(), forward)].0.to_owned();
                        self.select_tab(&id);
                    }
                }
            }
            Command::LastTab => {
                if let Some(space) = self.space()
                    && let Some(tab) = self
                        .tab_history
                        .get(&space.id)
                        .and_then(|history| history.previous.clone())
                    && layout::tab_roots(&space.layout)
                        .iter()
                        .any(|(id, _, _)| *id == tab)
                {
                    self.select_tab(&tab);
                }
            }
            Command::LastSpace => {
                if let Some(space) = self
                    .recent_spaces
                    .iter()
                    .find(|id| Some(id.as_str()) != self.space_id.as_deref())
                    .cloned()
                    && self.spaces.iter().any(|item| item.id == space)
                {
                    self.select_space(&space);
                }
            }
            Command::SwapTab(forward) => {
                if let Some((space, active)) = self.space().zip(self.current_tab()) {
                    let tabs = layout::tab_roots(&space.layout);
                    if let Some(index) = tabs
                        .iter()
                        .position(|(id, _, _)| *id == active)
                        .filter(|_| tabs.len() > 1)
                    {
                        let next = tabs[cycle(index, tabs.len(), forward)].0;
                        call(
                            rpc,
                            &Request::TabSwap {
                                space: Some(space.id.clone()),
                                first: active.to_owned(),
                                second: next.to_owned(),
                                expected_rev: Some(space.layout_rev),
                            },
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(Outcome::Change)
    }

    async fn choose_menu(&mut self, scene: &Scene, rpc: &mut UnixStream) -> Result<Outcome> {
        let Some(menu) = self.menu.take() else {
            return Ok(Outcome::None);
        };
        self.close_navigator();
        let action = match menu.target {
            MenuTarget::Pane(pane) => {
                if !self.focus_pane(&pane) {
                    return Ok(Outcome::Change);
                }
                [
                    Command::Split(Direction::Horizontal),
                    Command::Split(Direction::Vertical),
                    Command::Zoom,
                    Command::ClosePane,
                ]
                .get(menu.selected)
                .copied()
            }
            MenuTarget::Tab(tab) => {
                self.select_tab(&tab);
                [Command::RenameTab, Command::CloseTab]
                    .get(menu.selected)
                    .copied()
            }
            MenuTarget::Space(space) => {
                self.select_space(&space);
                [
                    Command::RenameSpace,
                    Command::ArchiveSpace,
                    Command::CloseSpace,
                ]
                .get(menu.selected)
                .copied()
            }
        };
        if let Some(command) = action {
            let scene = Scene::new(self, scene.area());
            self.command(command, &scene, rpc).await
        } else {
            Ok(Outcome::Change)
        }
    }

    async fn copy_key(
        &mut self,
        pane: &str,
        key: KeyEvent,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        if key.kind == KeyEventKind::Release {
            return Ok(Outcome::None);
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let backward =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            return Ok(self.jump_reference(pane, backward));
        }
        let Some(copy) = self.copy_modes.get_mut(pane) else {
            return Ok(Outcome::None);
        };
        let Some(frame) = copy.frozen.as_ref().or_else(|| self.frames.get(&copy.pane)) else {
            self.end_copy(pane, rpc).await?;
            return Ok(Outcome::Change);
        };
        copy.notice = None;
        if let Some(reference) = copy.current_reference() {
            if binding_key(key) == (KeyCode::Char('y'), KeyModifiers::SHIFT) {
                let target = copy.reference_label(&reference.target);
                self.end_copy(pane, rpc).await?;
                self.set_yank(target.into_bytes());
                return Ok(Outcome::Redraw);
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() && copy.anchor.is_none() {
                match reference.target.clone() {
                    rimuru_lens::Target::File { path, location } => {
                        match rimuru_lens::resolve_tool_path(&copy.cwd, &path) {
                            Ok(path) => {
                                let pane = copy.pane.clone();
                                crate::tool::launch(
                                    crate::Tool::Files,
                                    &pane,
                                    self.tool_anchor(&pane),
                                    Some((&path, location)),
                                )
                                .await?;
                                self.end_copy(&pane, rpc).await?;
                            }
                            Err(error) => {
                                copy.notice = Some(format!("Could not open path: {error}"));
                            }
                        }
                    }
                    rimuru_lens::Target::Url(url) => {
                        copy.notice = Some(rimuru_lens::open_copy_url(&url));
                    }
                }
                return Ok(Outcome::Redraw);
            }
        }
        let (max_x, max_y) = (
            frame.size.cols.saturating_sub(1),
            frame.size.rows.saturating_sub(1),
        );
        let half_page = i32::from((frame.size.rows / 2).max(1));
        let page = i32::from(frame.size.rows.max(1));
        match binding_key(key) {
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                copy.anchor.get_or_insert(copy.position(frame));
                copy.shape = if matches!(copy.shape, SelectionShape::Rectangle) {
                    SelectionShape::Character
                } else {
                    SelectionShape::Rectangle
                };
                return Ok(Outcome::Change);
            }
            (KeyCode::Char('v'), KeyModifiers::SHIFT) => {
                copy.anchor.get_or_insert(copy.position(frame));
                copy.shape = SelectionShape::Line;
                return Ok(Outcome::Change);
            }
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                self.end_copy(pane, rpc).await?;
                return Ok(Outcome::Change);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                return self
                    .scroll_copy(pane, -half_page, ScrollCursor::MoveRemainder, rpc)
                    .await;
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                return self
                    .scroll_copy(pane, half_page, ScrollCursor::MoveRemainder, rpc)
                    .await;
            }
            (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                return self
                    .scroll_copy(pane, -page, ScrollCursor::KeepRow, rpc)
                    .await;
            }
            (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                return self
                    .scroll_copy(pane, page, ScrollCursor::KeepRow, rpc)
                    .await;
            }
            (KeyCode::Char('g'), KeyModifiers::SHIFT) => {
                return self
                    .scroll_copy(pane, i32::MAX, ScrollCursor::SetRow(max_y), rpc)
                    .await;
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                return self
                    .scroll_copy(pane, -i32::MAX, ScrollCursor::SetRow(0), rpc)
                    .await;
            }
            (KeyCode::Char('h'), KeyModifiers::SHIFT) => copy.cursor.0 = 0,
            (KeyCode::Char('l'), KeyModifiers::SHIFT) => {
                copy.cursor.0 = copy_line_end(frame, copy.cursor.1)
            }
            (KeyCode::Char(key @ ('w' | 'b' | 'e')), modifiers)
                if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT =>
            {
                copy.cursor = copy_word(frame, copy.cursor, key, !modifiers.is_empty());
            }
            _ => match navigation_key(key) {
                KeyCode::Esc | KeyCode::Char('q') => self.end_copy(pane, rpc).await?,
                KeyCode::Char(' ') | KeyCode::Char('v') => {
                    if matches!(copy.shape, SelectionShape::Character) && copy.anchor.is_some() {
                        copy.anchor = None;
                    } else {
                        copy.anchor.get_or_insert(copy.position(frame));
                    }
                    copy.shape = SelectionShape::Character;
                }
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.yank_selection(pane, rpc).await?;
                    return Ok(Outcome::Redraw);
                }
                KeyCode::Home | KeyCode::Char('0') => copy.cursor.0 = 0,
                KeyCode::End | KeyCode::Char('$') => {
                    copy.cursor.0 = copy_line_end(frame, copy.cursor.1)
                }
                KeyCode::Char('^') => {
                    copy.cursor.0 = frame
                        .rows
                        .get(copy.cursor.1 as usize)
                        .and_then(|row| row.iter().position(|cell| !cell.text.trim().is_empty()))
                        .map_or(0, |col| col as u16);
                }
                KeyCode::Char('M') => copy.cursor.1 = max_y / 2,
                KeyCode::Left => copy.cursor.0 = copy.cursor.0.saturating_sub(1),
                KeyCode::Right => copy.cursor.0 = copy.cursor.0.saturating_add(1).min(max_x),
                KeyCode::Up if copy.cursor.1 > 0 => copy.cursor.1 -= 1,
                KeyCode::Down if copy.cursor.1 < max_y => copy.cursor.1 += 1,
                KeyCode::Up => return self.scroll_copy(pane, -1, ScrollCursor::KeepRow, rpc).await,
                KeyCode::Down => {
                    return self.scroll_copy(pane, 1, ScrollCursor::KeepRow, rpc).await;
                }
                KeyCode::PageUp => {
                    return self
                        .scroll_copy(pane, -page, ScrollCursor::KeepRow, rpc)
                        .await;
                }
                KeyCode::PageDown => {
                    return self
                        .scroll_copy(pane, page, ScrollCursor::KeepRow, rpc)
                        .await;
                }
                _ => return Ok(Outcome::None),
            },
        }
        Ok(Outcome::Change)
    }

    async fn scroll_copy(
        &mut self,
        pane: &str,
        lines: i32,
        cursor: ScrollCursor,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        if let Some(copy) = self.copy_modes.get_mut(pane) {
            if let Some(previous) = &copy.frozen {
                if let Reply::PaneInspection(inspection) = call(
                    rpc,
                    &Request::InspectPane {
                        pane: copy.pane.clone(),
                        scroll: lines,
                        size: None,
                    },
                )
                .await?
                {
                    if previous.viewport_row != inspection.frame.viewport_row {
                        copy.references = rimuru_lens::references(&inspection);
                    }
                    let frame = inspection.frame;
                    if matches!(cursor, ScrollCursor::MoveRemainder) {
                        // Move the cursor by the part of the half page the viewport could not scroll.
                        let scrolled =
                            i64::from(frame.viewport_row) - i64::from(previous.viewport_row);
                        let row = i64::from(copy.cursor.1) + i64::from(lines) - scrolled;
                        copy.cursor.1 =
                            row.clamp(0, i64::from(frame.size.rows.saturating_sub(1))) as u16;
                    }
                    copy.frozen = Some(frame);
                }
            } else {
                call(
                    rpc,
                    &Request::Scroll {
                        pane: copy.pane.clone(),
                        lines,
                    },
                )
                .await?;
            }
            if let ScrollCursor::SetRow(row) = cursor {
                copy.cursor.1 = row;
            }
        }
        Ok(Outcome::Change)
    }

    fn jump_reference(&mut self, pane: &str, backward: bool) -> Outcome {
        let Some(copy) = self
            .copy_modes
            .get_mut(pane)
            .filter(|copy| copy.frozen.is_some())
        else {
            return Outcome::None;
        };
        copy.notice = None;
        let references = &copy.references;
        let (x, y) = copy.cursor;
        let next = if backward {
            references
                .iter()
                .rev()
                .find(|reference| (reference.row, reference.columns.end) <= (y, x))
                .or_else(|| references.last())
        } else {
            references
                .iter()
                .find(|reference| (reference.row, reference.columns.start) > (y, x))
                .or_else(|| references.first())
        };
        if let Some(next) = next {
            copy.cursor = (next.columns.start, next.row);
        }
        Outcome::Redraw
    }

    fn tool_anchor<'a>(&'a self, mut pane: &'a str) -> &'a str {
        if let Some(space) = self.space() {
            while let Some(agent) = space.agents.iter().find(|agent| agent.id == pane) {
                pane = &agent.parent;
            }
        }
        pane
    }

    async fn close_tool_pane(&mut self, pane: &str, rpc: &mut UnixStream) -> Result<()> {
        let anchor = self.builtin(pane).map(|tool| tool.anchor.clone());
        call(rpc, &Request::PaneKill { pane: pane.into() }).await?;
        self.sync(rpc).await?;
        if let Some(anchor) = anchor {
            self.focus_pane(&anchor);
        }
        Ok(())
    }

    async fn tool_event(
        &mut self,
        pane: &str,
        event: Event,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        let Some(source) = self
            .pane_info(pane)
            .and_then(|pane| pane.referrer_pane.clone())
        else {
            return Ok(Outcome::None);
        };
        let review_enabled = self.pane_info(&source).is_some() && self.is_agent_pane(&source);
        let Some(lens) = self.tool_content(pane) else {
            return Ok(Outcome::None);
        };
        lens.set_review_enabled(review_enabled);
        match lens.event(event) {
            rimuru_lens::Effect::None => {}
            rimuru_lens::Effect::Close => self.close_tool_pane(pane, rpc).await?,
            rimuru_lens::Effect::CopyPath(path) => {
                self.close_tool_pane(pane, rpc).await?;
                self.set_yank(path.into_os_string().into_encoded_bytes());
            }
            rimuru_lens::Effect::CopyText(text) => {
                self.close_tool_pane(pane, rpc).await?;
                self.set_yank(text.into_bytes());
            }
            rimuru_lens::Effect::Draft { text, close } => {
                match call(
                    rpc,
                    &Request::Send {
                        pane: source,
                        text,
                        mode: SendMode::BracketedPaste,
                        require_agent: true,
                        enter: false,
                    },
                )
                .await
                {
                    Ok(_) if close => self.close_tool_pane(pane, rpc).await?,
                    Ok(_) => lens.set_status("Review inserted into the agent's draft.".into()),
                    Err(error) => lens.set_status(error.to_string()),
                }
            }
        }
        Ok(Outcome::Redraw)
    }

    pub(crate) async fn end_copy(&mut self, pane: &str, rpc: &mut UnixStream) -> Result<()> {
        if self
            .copy_modes
            .remove(pane)
            .is_some_and(|copy| copy.frozen.is_some())
        {
            call(rpc, &Request::CopyEnd { pane: pane.into() }).await?;
        }
        Ok(())
    }

    fn set_yank(&mut self, bytes: Vec<u8>) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            self.last_yank = Some(text.to_owned());
        }
        self.clipboard = Some(bytes);
    }

    async fn yank_selection(&mut self, pane: &str, rpc: &mut UnixStream) -> Result<()> {
        if let Some(copy) = self.copy_modes.get(pane)
            && let Some(frame) = copy.frozen.as_ref().or_else(|| self.frames.get(&copy.pane))
        {
            let (start, end) = copy.range(frame);
            let linewise = matches!(copy.shape, SelectionShape::Line);
            let reply = call(
                rpc,
                &Request::CopySelection {
                    pane: copy.pane.clone(),
                    start,
                    end,
                    rectangular: matches!(copy.shape, SelectionShape::Rectangle),
                },
            )
            .await;
            self.end_copy(pane, rpc).await?;
            if let Reply::Text(mut text) = reply? {
                if linewise && !text.ends_with('\n') {
                    text.push('\n');
                }
                self.set_yank(text.into_bytes());
            }
        }
        Ok(())
    }

    pub(crate) async fn copy_mouse_at(
        &mut self,
        pane: &str,
        mouse: MouseEvent,
        viewport: ratatui::layout::Rect,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        let Some(copy) = self.copy_modes.get_mut(pane) else {
            return Ok(Outcome::None);
        };
        let Some(frame) = copy.frozen.as_ref().or_else(|| self.frames.get(&copy.pane)) else {
            self.end_copy(pane, rpc).await?;
            return Ok(Outcome::Change);
        };
        let point = mouse_cell(mouse, viewport, frame);
        copy.notice = None;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if hit(viewport, mouse.column, mouse.row) => {
                copy.cursor = point;
                copy.anchor = Some(copy.position(frame));
                copy.mouse_drag = true;
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if copy.mouse_drag =>
            {
                if copy.cursor != point {
                    copy.cursor = point;
                }
                if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                    if copy
                        .anchor
                        .is_some_and(|anchor| anchor != copy.position(frame))
                    {
                        self.yank_selection(pane, rpc).await?;
                    } else {
                        copy.mouse_drag = false;
                        copy.anchor = None;
                        if copy.frozen.is_none() {
                            self.end_copy(pane, rpc).await?;
                        }
                    }
                }
            }
            MouseEventKind::ScrollUp => {
                return self.scroll_copy(pane, -3, ScrollCursor::KeepRow, rpc).await;
            }
            MouseEventKind::ScrollDown => {
                return self.scroll_copy(pane, 3, ScrollCursor::KeepRow, rpc).await;
            }
            _ => return Ok(Outcome::None),
        }
        Ok(Outcome::Redraw)
    }

    async fn prompt_key(&mut self, key: KeyEvent, rpc: &mut UnixStream) -> Result<()> {
        let Some(prompt) = &mut self.prompt else {
            return Ok(());
        };
        if prompt.rename_input().is_some() {
            self.notice = None;
        }
        if key.code == KeyCode::Esc {
            self.prompt = None;
            return Ok(());
        }
        if let Prompt::ClosePane { pane } = prompt {
            let pane = pane.clone();
            self.prompt = None;
            if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                call(rpc, &Request::PaneKill { pane }).await?;
            }
            return Ok(());
        }
        if let Prompt::CloseTab { tab } = prompt {
            let tab = tab.clone();
            self.prompt = None;
            if matches!(key.code, KeyCode::Char('y' | 'Y'))
                && let Some(doc) = self.layout_doc()
            {
                let mut ids = Vec::new();
                if let Some((_, _, node)) = layout::tab_roots(doc)
                    .into_iter()
                    .find(|(id, _, _)| *id == tab)
                {
                    node.pane_ids(&mut ids);
                }
                for pane in ids.into_iter().map(str::to_owned).collect::<Vec<_>>() {
                    call(rpc, &Request::PaneKill { pane }).await?;
                }
            }
            return Ok(());
        }
        if let Prompt::Archive { space, .. } = prompt {
            if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                let space = space.clone();
                self.remember_selection(rpc).await?;
                call(rpc, &Request::SpaceArchive { space: Some(space) }).await?;
            }
            self.prompt = None;
            return Ok(());
        }
        if let Prompt::Close { space, .. } = prompt {
            if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                call(
                    rpc,
                    &Request::SpaceClose {
                        space: space.clone(),
                    },
                )
                .await?;
            }
            self.prompt = None;
            return Ok(());
        }
        if key.code == KeyCode::Enter {
            match prompt {
                Prompt::Rename { space, value } => {
                    call(
                        rpc,
                        &Request::SpaceRename {
                            space: space.clone(),
                            name: value.clone(),
                        },
                    )
                    .await?;
                }
                Prompt::RenameTab { tab, value } => {
                    let (tab, name) = (tab.clone(), value.trim().to_owned());
                    self.rename_tab(&tab, &name, rpc).await?;
                }
                Prompt::Close { .. }
                | Prompt::Archive { .. }
                | Prompt::CloseTab { .. }
                | Prompt::ClosePane { .. } => {}
            }
            self.prompt = None;
            return Ok(());
        }
        if let Some(value) = prompt.text() {
            match key.code {
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => value.clear(),
                KeyCode::Char(c)
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) && value.len() < 4096
                        && !c.is_control() =>
                {
                    value.push(c)
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn rename_tab(&mut self, tab: &str, name: &str, rpc: &mut UnixStream) -> Result<()> {
        let Some(space) = self.space() else {
            return Ok(());
        };
        call(
            rpc,
            &Request::TabRename {
                space: Some(space.id.clone()),
                tab: tab.to_owned(),
                name: (!name.is_empty()).then(|| name.to_owned()),
                expected_rev: Some(space.layout_rev),
            },
        )
        .await?;
        Ok(())
    }

    async fn resize_focused(
        &mut self,
        scene: &Scene,
        direction: KeyCode,
        cells: i32,
        rpc: &mut UnixStream,
    ) -> Result<()> {
        let Some(view) = scene
            .views
            .iter()
            .find(|view| Some(&view.pane) == self.focus.as_ref())
        else {
            return Ok(());
        };
        let horizontal = matches!(direction, KeyCode::Left | KeyCode::Right);
        let forward = matches!(direction, KeyCode::Right | KeyCode::Down);
        let layout_axis = if horizontal {
            Direction::Horizontal
        } else {
            Direction::Vertical
        };
        let nearest = scene
            .dividers
            .iter()
            .filter(|d| d.direction == layout_axis)
            .filter_map(|d| {
                let (start, end, a, b, overlap) = if horizontal {
                    (
                        view.rect.x,
                        view.rect.right(),
                        d.rect.x,
                        d.rect.right(),
                        view.rect.y < d.rect.bottom() && d.rect.y < view.rect.bottom(),
                    )
                } else {
                    (
                        view.rect.y,
                        view.rect.bottom(),
                        d.rect.y,
                        d.rect.bottom(),
                        view.rect.x < d.rect.right() && d.rect.x < view.rect.right(),
                    )
                };
                if !overlap {
                    return None;
                }
                if a == end {
                    Some((!forward, d))
                } else if b == start {
                    Some((forward, d))
                } else {
                    None
                }
            })
            .min_by_key(|(opposite, _)| *opposite);
        if let (Some((_, divider)), Some(space), Some(tab)) =
            (nearest, self.space(), self.current_tab())
            && let Some(percentages) =
                layout::resized_percentages(divider, if forward { cells } else { -cells })
        {
            call(
                rpc,
                &Request::SplitResize {
                    space: space.id.clone(),
                    tab: tab.to_owned(),
                    path: divider.path.clone(),
                    percentages,
                    expected_rev: space.layout_rev,
                },
            )
            .await?;
        }
        Ok(())
    }

    fn new_worktree(&mut self, rpc: &UnixStream) -> Result<Outcome> {
        if self.worktree.is_some() {
            return Ok(Outcome::None);
        }
        let Some(pane) = self.viewed_pane().map(str::to_owned) else {
            bail!("Select a pane to create a worktree");
        };
        let address = rpc.peer_addr()?;
        let Some(socket) = address.as_pathname().map(std::path::Path::to_owned) else {
            bail!("Cannot locate the Rimuru daemon socket");
        };
        self.worktree = Some(crate::AbortOnDrop(tokio::spawn(async move {
            let mut rpc = UnixStream::connect(socket).await?;
            let Reply::Id(id) = call(
                &mut rpc,
                &Request::SpaceWorktree {
                    cwd: None,
                    pane: Some(pane),
                },
            )
            .await?
            else {
                bail!("unexpected worktree reply");
            };
            Ok(id)
        })));
        Ok(Outcome::Redraw)
    }

    async fn new_space(&mut self, rpc: &mut UnixStream) -> Result<()> {
        let Reply::Id(id) = call(
            rpc,
            &Request::SpaceNewFollow {
                space: self.space_id.clone(),
                pane: self.focus.clone(),
            },
        )
        .await?
        else {
            bail!("unexpected new Space reply");
        };
        self.sync(rpc).await?;
        self.select_space(&id);
        Ok(())
    }

    async fn new_pane(&mut self, direction: Option<Direction>, rpc: &mut UnixStream) -> Result<()> {
        let Some(space) = self.space_id.clone() else {
            return self.new_space(rpc).await;
        };
        self.zoom = None;
        let split = direction
            .zip(self.focus.clone())
            .map(|(direction, pane)| (pane, direction));
        let Reply::Id(id) = call(
            rpc,
            &Request::PaneNew {
                space: Some(space),
                cwd: None,
                follow_pane: self.focus.clone(),
                referrer_pane: None,
                cmd: None,
                status_title: None,
                tool: None,
                split,
            },
        )
        .await?
        else {
            bail!("unexpected new pane reply");
        };
        self.sync(rpc).await?;
        self.focus_pane(&id);
        Ok(())
    }

    fn open_navigator(&mut self, scene: &Scene) {
        self.sidebar = true;
        self.sidebar_hidden = false;
        self.drag = None;
        self.mouse_pane = None;
        self.notice = None;
        self.tree_selection.clone_from(&self.space_id);
        let open = Scene::new(self, scene.area());
        if self.tree_selection.is_none() {
            self.tree_selection = open.tree.first().map(|row| row.space.clone());
        }
        self.reveal(&open);
    }

    fn move_selection(&mut self, scene: &Scene, delta: isize) {
        let index = scene
            .tree
            .iter()
            .position(|row| Some(&row.space) == self.tree_selection.as_ref())
            .map_or(0, |i| {
                i.saturating_add_signed(delta)
                    .min(scene.tree.len().saturating_sub(1))
            });
        if let Some(row) = scene.tree.get(index) {
            self.select_navigator_row(scene, &row.space);
        }
    }

    fn select_navigator_row(&mut self, scene: &Scene, space: &str) {
        self.tree_selection = Some(space.into());
        self.reveal(&Scene::new(self, scene.area()));
    }

    fn resize_sidebar(&mut self, width: u16, scene: &Scene) {
        let max = if scene.docked {
            scene.area().width.saturating_sub(8)
        } else {
            scene.area().width
        };
        self.sidebar_width = width.clamp(12.min(max), max).max(12);
        self.reveal(&Scene::new(self, scene.area()));
    }

    fn navigator_key(&mut self, key: KeyEvent, scene: &Scene) -> Outcome {
        let step = usize::from(scene.tree_area.height).max(1) as isize;
        let arrow = navigation_key(key);
        match arrow {
            KeyCode::Esc | KeyCode::Char('q') => self.close_navigator(),
            KeyCode::Char('[') if key.modifiers == KeyModifiers::CONTROL => self.close_navigator(),
            KeyCode::Char('s') => {
                self.sidebar_hidden = true;
                self.close_navigator();
            }
            KeyCode::Char('p') if key.modifiers.is_empty() => {
                self.sidebar_docked = !self.sidebar_docked;
                self.reveal(&Scene::new(self, scene.area()));
            }
            KeyCode::Char('+' | '=') => {
                self.resize_sidebar(scene.sidebar.width.saturating_add(2), scene)
            }
            KeyCode::Char('-') => self.resize_sidebar(scene.sidebar.width.saturating_sub(2), scene),
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Up => self.move_selection(scene, -1),
            KeyCode::Down => self.move_selection(scene, 1),
            KeyCode::PageUp => self.move_selection(scene, -step),
            KeyCode::PageDown => self.move_selection(scene, step),
            KeyCode::Home => self.move_selection(scene, isize::MIN),
            KeyCode::End => self.move_selection(scene, isize::MAX),
            KeyCode::Enter | KeyCode::Right if key.kind == KeyEventKind::Press => {
                if let Some(row) = scene
                    .tree
                    .iter()
                    .find(|row| Some(&row.space) == self.tree_selection.as_ref())
                    .or_else(|| scene.tree.iter().find(|row| scene.row_rect(row).is_some()))
                {
                    self.select_space(&row.space);
                }
                self.close_navigator();
            }
            _ => return Outcome::None,
        }
        Outcome::Change
    }

    fn close_navigator(&mut self) {
        self.sidebar = false;
        self.sidebar_resize = false;
        self.drag = None;
        self.shortcuts.armed = false;
    }

    fn navigator_mouse(&mut self, mouse: MouseEvent, scene: &Scene) -> Outcome {
        let (x, y) = (mouse.column, mouse.row);
        if self.sidebar_resize {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.resize_sidebar(x.saturating_sub(scene.sidebar.x).saturating_add(1), scene);
                }
                MouseEventKind::Up(MouseButton::Left) => self.sidebar_resize = false,
                _ => return Outcome::None,
            }
            return Outcome::Change;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp if hit(scene.sidebar, x, y) => {
                self.sidebar_offset = scene.tree_offset.saturating_sub(3)
            }
            MouseEventKind::ScrollDown if hit(scene.sidebar, x, y) => {
                self.sidebar_offset = scene.tree_offset.saturating_add(3)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hit(scene.sidebar_close, x, y) {
                    self.sidebar_hidden = true;
                    self.close_navigator();
                } else if hit(scene.sidebar, x, y) && x + 1 == scene.sidebar.right() {
                    self.sidebar_resize = true;
                } else if let Some(row) = scene
                    .tree
                    .iter()
                    .find(|row| scene.row_rect(row).is_some_and(|rect| hit(rect, x, y)))
                {
                    self.select_space(&row.space);
                    self.close_navigator();
                } else if !hit(scene.sidebar, x, y) {
                    self.close_navigator();
                }
            }
            _ => return Outcome::None,
        }
        Outcome::Change
    }

    fn reveal(&mut self, scene: &Scene) {
        let Some(row) = scene
            .tree
            .iter()
            .find(|row| Some(&row.space) == self.tree_selection.as_ref())
        else {
            return;
        };
        let height = usize::from(scene.tree_area.height).max(1);
        let top = usize::from(row.rect.y);
        self.sidebar_offset = scene
            .tree_offset
            .min(top)
            .max((top + usize::from(row.rect.height).min(height)).saturating_sub(height))
            .min(scene.tree_height.saturating_sub(height));
    }

    async fn mouse(
        &mut self,
        mouse: MouseEvent,
        scene: &Scene,
        rpc: &mut UnixStream,
    ) -> Result<Outcome> {
        let (x, y) = (mouse.column, mouse.row);
        if let Some(drag) = &mut self.drag {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let position = if drag.divider.direction == Direction::Horizontal {
                        x
                    } else {
                        y
                    };
                    drag.preview = drag.doc.clone();
                    drag.percentages = layout::resized_percentages(
                        &drag.divider,
                        i32::from(position) - i32::from(drag.start),
                    );
                    if let Some(percentages) = &drag.percentages {
                        drag.preview
                            .resize_split(&drag.tab, &drag.divider.path, percentages)?;
                    }
                    return Ok(Outcome::Change);
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if let Some(drag) = self.drag.take()
                        && drag.preview != drag.doc
                        && let Some(percentages) = drag.percentages
                    {
                        call(
                            rpc,
                            &Request::SplitResize {
                                space: drag.space,
                                tab: drag.tab,
                                path: drag.divider.path,
                                percentages,
                                expected_rev: drag.rev,
                            },
                        )
                        .await?;
                    }
                    return Ok(Outcome::Change);
                }
                _ => return Ok(Outcome::None),
            }
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some(divider) = scene
                .dividers
                .iter()
                .find(|divider| hit(divider.rect, x, y))
                && let (Some(space), Some(tab)) = (self.space(), self.current_tab())
            {
                self.drag = Some(Box::new(SplitDrag {
                    space: space.id.clone(),
                    tab: tab.to_owned(),
                    divider: divider.clone(),
                    doc: space.layout.clone(),
                    preview: space.layout.clone(),
                    percentages: None,
                    rev: space.layout_rev,
                    start: if divider.direction == Direction::Horizontal {
                        x
                    } else {
                        y
                    },
                }));
                return Ok(Outcome::Change);
            }
        }
        let grabbed = matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_));
        if grabbed && self.mouse_pane.is_none() {
            return Ok(Outcome::None);
        }
        let view = if grabbed {
            scene
                .views
                .iter()
                .find(|view| Some(&view.pane) == self.mouse_pane.as_ref())
        } else {
            scene
                .pane_at(x, y)
                .filter(|view| self.builtin(&view.pane).is_none())
        };
        if matches!(mouse.kind, MouseEventKind::Up(_)) {
            self.mouse_pane = None;
        }
        let Some(view) = view else {
            return Ok(Outcome::None);
        };
        if self
            .child_view
            .as_ref()
            .is_some_and(|(_, unlocked)| !unlocked)
        {
            let lines = match mouse.kind {
                MouseEventKind::ScrollUp => -3,
                MouseEventKind::ScrollDown => 3,
                _ => return Ok(Outcome::None),
            };
            call(
                rpc,
                &Request::Scroll {
                    pane: view.pane.clone(),
                    lines,
                },
            )
            .await?;
            return Ok(Outcome::Change);
        }
        let clicked = matches!(mouse.kind, MouseEventKind::Down(_));
        if clicked {
            self.focus_pane(&view.pane);
        }
        let body = view.rect;
        if (hit(body, x, y) || grabbed)
            && !body.is_empty()
            && let Some(mut input) = pane_mouse(mouse)
        {
            if clicked {
                self.mouse_pane = Some(view.pane.clone());
            }
            input.col = x.saturating_sub(body.x).min(body.width - 1);
            input.row = y.saturating_sub(body.y).min(body.height - 1);
            let reply = call(
                rpc,
                &Request::Mouse {
                    pane: view.pane.clone(),
                    mouse: input,
                },
            )
            .await?;
            if matches!(reply, Reply::MouseIgnored)
                && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && mouse.modifiers.is_empty()
                && let Some(frame) = self.frames.get(&view.pane)
            {
                self.mouse_pane = None;
                let cursor = mouse_cell(mouse, body, frame);
                self.copy_modes.insert(
                    view.pane.clone(),
                    CopyMode {
                        pane: view.pane.clone(),
                        cursor,
                        anchor: Some((cursor.0, frame.viewport_row + u32::from(cursor.1))),
                        shape: SelectionShape::Character,
                        mouse_drag: true,
                        frozen: None,

                        references: Vec::new(),
                        cwd: PathBuf::new(),
                        notice: None,
                    },
                );
            }
        }
        Ok(if clicked {
            Outcome::Change
        } else {
            Outcome::None
        })
    }
}

fn mouse_cell(mouse: MouseEvent, rect: ratatui::layout::Rect, frame: &PaneFrame) -> (u16, u16) {
    let row = mouse
        .row
        .saturating_sub(rect.y)
        .min(rect.height.min(frame.size.rows).saturating_sub(1));
    let mut col = mouse
        .column
        .saturating_sub(rect.x)
        .min(rect.width.min(frame.size.cols).saturating_sub(1));
    if frame
        .rows
        .get(row as usize)
        .and_then(|cells| cells.get(col as usize))
        .is_some_and(|cell| cell.attrs & attr::WIDE_TAIL != 0)
    {
        col = col.saturating_sub(1);
    }
    (col, row)
}

fn copy_line_end(frame: &PaneFrame, row: u16) -> u16 {
    frame
        .rows
        .get(row as usize)
        .and_then(|row| row.iter().rposition(|cell| !cell.text.trim().is_empty()))
        .map_or(0, |column| column as u16)
}

fn copy_word(frame: &PaneFrame, cursor: (u16, u16), motion: char, big: bool) -> (u16, u16) {
    let points: Vec<_> = frame
        .rows
        .iter()
        .enumerate()
        .flat_map(|(y, row)| {
            row.iter().enumerate().filter_map(move |(x, cell)| {
                if cell.attrs & attr::WIDE_TAIL != 0 {
                    return None;
                }
                let class = match cell.text.chars().next() {
                    None => 0,
                    Some(c) if c.is_whitespace() => 0,
                    Some(c) if big || c.is_alphanumeric() || c == '_' => 1,
                    _ => 2,
                };
                Some(((x as u16, y as u16), class))
            })
        })
        .collect();
    let current = points.partition_point(|((x, y), _)| (*y, *x) < (cursor.1, cursor.0));
    let starts = |index: usize| {
        let (point, class) = points[index];
        class != 0
            && (index == 0 || points[index - 1].0.1 != point.1 || points[index - 1].1 != class)
    };
    let target = match motion {
        'b' => (0..current).rev().find(|&index| starts(index)),
        'w' => (current + 1..points.len()).find(|&index| starts(index)),
        _ => (current + 1..points.len()).find(|&index| {
            let (point, class) = points[index];
            class != 0
                && points
                    .get(index + 1)
                    .is_none_or(|(next, next_class)| next.1 != point.1 || *next_class != class)
        }),
    };
    target.map_or(cursor, |index| points[index].0)
}

fn cycle(index: usize, count: usize, forward: bool) -> usize {
    (index + if forward { 1 } else { count - 1 }) % count
}

fn pane_key(event: KeyEvent) -> Option<Key> {
    let (code, text) = match event.code {
        KeyCode::Char(c) => (String::new(), Some(c)),
        KeyCode::Null => (String::new(), Some(' ')),
        KeyCode::F(n) => (format!("F{n}"), None),
        KeyCode::Media(_) | KeyCode::Modifier(_) => return None,
        code => (format!("{code:?}"), None),
    };
    Some(Key {
        code,
        text,
        modifiers: modifiers(event.modifiers)
            | if event.code == KeyCode::Null {
                mods::CTRL
            } else {
                0
            },
        action: match event.kind {
            KeyEventKind::Press => Action::Press,
            KeyEventKind::Repeat => Action::Repeat,
            KeyEventKind::Release => Action::Release,
        },
    })
}

fn pane_mouse(event: MouseEvent) -> Option<Mouse> {
    let (action, button) = match event.kind {
        MouseEventKind::Down(button) => (MouseAction::Press, Some(button)),
        MouseEventKind::Up(button) => (MouseAction::Release, Some(button)),
        MouseEventKind::Drag(button) => (MouseAction::Motion, Some(button)),
        MouseEventKind::Moved => (MouseAction::Motion, None),
        MouseEventKind::ScrollUp => (MouseAction::ScrollUp, None),
        MouseEventKind::ScrollDown => (MouseAction::ScrollDown, None),
        _ => return None,
    };
    Some(Mouse {
        col: 0,
        row: 0,
        action,
        modifiers: modifiers(event.modifiers),
        button: button.map(|button| match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        }),
    })
}

fn modifiers(input: KeyModifiers) -> u8 {
    [
        (KeyModifiers::CONTROL, mods::CTRL),
        (KeyModifiers::ALT, mods::ALT),
        (KeyModifiers::SHIFT, mods::SHIFT),
        (KeyModifiers::SUPER, mods::SUPER),
    ]
    .into_iter()
    .filter_map(|(key, bit)| input.contains(key).then_some(bit))
    .fold(0, |a, b| a | b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn copy_mode_yanks_a_normalized_absolute_path_with_its_location() {
        let target = rimuru_lens::Target::File {
            path: "../path/./to/missing.rs".into(),
            location: rimuru_lens::FileLocation {
                row: Some(12),
                col: Some(3),
                end_row: None,
            },
        };
        let mode = CopyMode {
            pane: "p1".into(),
            cursor: (0, 0),
            anchor: None,
            shape: SelectionShape::Character,
            mouse_drag: false,
            frozen: Some(PaneFrame {
                id: "p1".into(),
                rev: 0,
                size: rimuru_protocol::Size::default(),
                rows: vec![],
                cursor: None,
                cursor_style: None,
                viewport_row: 0,
                images: vec![],
            }),
            references: vec![rimuru_lens::ReferenceSpan {
                row: 0,
                columns: 0..1,
                occurrence: 0,
                target,
            }],
            cwd: "/Users/foo/space".into(),
            notice: None,
        };
        let expected = "/Users/foo/path/to/missing.rs:12:3";
        assert_eq!(mode.reference_label(&mode.references[0].target), expected);
        let mut app = App {
            copy_modes: [("p1".into(), mode)].into(),
            ..App::default()
        };
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                app.copy_key("p1", plain(KeyCode::Char('Y')), &mut client),
                async {
                    let request = rimuru_protocol::read_frame::<Request>(&mut server)
                        .await
                        .unwrap();
                    assert!(matches!(request, Some(Request::CopyEnd { pane }) if pane == "p1"));
                    rimuru_protocol::write_frame(&mut server, &Reply::Ok)
                        .await
                        .unwrap();
                },
            )
        })
        .await
        .unwrap();
        assert!(matches!(outcome.unwrap(), Outcome::Redraw));
        assert_eq!(app.clipboard.as_deref(), Some(expected.as_bytes()));
        assert!(app.copy_modes.is_empty());
    }

    #[tokio::test]
    async fn copy_mode_reference_jumps_keep_the_copy_selection() {
        let mut app = App {
            copy_modes: [(
                "p1".into(),
                CopyMode {
                    pane: "p1".into(),
                    cursor: (0, 0),
                    anchor: Some((0, 0)),
                    shape: SelectionShape::Character,
                    mouse_drag: false,
                    frozen: Some(PaneFrame {
                        id: "p1".into(),
                        rev: 0,
                        size: rimuru_protocol::Size::default(),
                        rows: vec![],
                        cursor: None,
                        cursor_style: None,
                        viewport_row: 0,
                        images: vec![],
                    }),

                    references: vec![
                        rimuru_lens::ReferenceSpan {
                            row: 1,
                            columns: 2..7,
                            occurrence: 0,
                            target: rimuru_lens::Target::Url("https://example.test/one".into()),
                        },
                        rimuru_lens::ReferenceSpan {
                            row: 2,
                            columns: 0..9,
                            occurrence: 0,
                            target: rimuru_lens::Target::Url("https://example.test/one".into()),
                        },
                        rimuru_lens::ReferenceSpan {
                            row: 3,
                            columns: 4..9,
                            occurrence: 1,
                            target: rimuru_lens::Target::Url("https://example.test/one".into()),
                        },
                    ],
                    cwd: PathBuf::new(),
                    notice: None,
                },
            )]
            .into(),
            ..App::default()
        };
        let (mut client, _server) = UnixStream::pair().unwrap();
        for (key, expected, highlighted_rows) in [
            (KeyCode::Tab, (2, 1), &[1, 2][..]),
            (KeyCode::Tab, (0, 2), &[1, 2]),
            (KeyCode::Tab, (4, 3), &[3]),
            (KeyCode::BackTab, (0, 2), &[1, 2]),
        ] {
            app.copy_key("p1", KeyEvent::new(key, KeyModifiers::NONE), &mut client)
                .await
                .unwrap();
            let mode = app.copy_modes.get("p1").unwrap();
            assert_eq!(mode.cursor, expected);
            assert_eq!(mode.anchor, Some((0, 0)));
            assert_eq!(
                mode.highlighted_reference_spans()
                    .map(|span| span.row)
                    .collect::<Vec<_>>(),
                highlighted_rows
            );
        }
    }

    const PREFIX: KeyEvent = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn copy_mode_character_selection_toggles_with_v_and_space() {
        let mut app = App {
            copy_modes: [(
                "p1".into(),
                CopyMode {
                    pane: "p1".into(),
                    cursor: (2, 1),
                    anchor: None,
                    shape: SelectionShape::Character,
                    mouse_drag: false,
                    frozen: Some(PaneFrame {
                        id: "p1".into(),
                        rev: 0,
                        size: rimuru_protocol::Size {
                            cols: 10,
                            rows: 4,
                            ..Default::default()
                        },
                        rows: vec![],
                        cursor: None,
                        cursor_style: None,
                        viewport_row: 0,
                        images: vec![],
                    }),

                    references: Vec::new(),
                    cwd: PathBuf::new(),
                    notice: None,
                },
            )]
            .into(),
            ..App::default()
        };
        let (mut client, _server) = UnixStream::pair().unwrap();
        for key in ['v', ' '] {
            let cursor = app.copy_modes.get("p1").unwrap().cursor;
            app.copy_key("p1", plain(KeyCode::Char(key)), &mut client)
                .await
                .unwrap();
            app.copy_key("p1", plain(KeyCode::Right), &mut client)
                .await
                .unwrap();
            assert_eq!(
                app.copy_modes.get("p1").unwrap().anchor,
                Some((cursor.0, u32::from(cursor.1)))
            );

            app.copy_key("p1", plain(KeyCode::Char(key)), &mut client)
                .await
                .unwrap();
            let mode = app.copy_modes.get("p1").unwrap();
            assert_eq!(mode.anchor, None);
            assert_eq!(mode.cursor, (cursor.0 + 1, cursor.1));
        }
    }

    #[tokio::test]
    async fn copy_mode_page_shortcuts_scroll_and_preserve_selection() {
        for (key, scroll, before, after, start_row, end_row) in [
            ('u', -5, 10, 5, 4, 4),
            ('u', -5, 2, 0, 4, 1),
            ('u', -5, 0, 0, 4, 0),
            ('d', 5, 5, 10, 4, 4),
            ('d', 5, 8, 10, 4, 7),
            ('d', 5, 10, 10, 7, 9),
            ('b', -10, 10, 0, 4, 4),
            ('f', 10, 0, 10, 4, 4),
        ] {
            let frame = PaneFrame {
                id: "p1".into(),
                rev: 0,
                size: rimuru_protocol::Size {
                    rows: 10,
                    ..Default::default()
                },
                rows: Vec::new(),
                cursor: None,
                cursor_style: None,
                viewport_row: before,
                images: Vec::new(),
            };
            let mut app = App {
                focus: Some("p1".into()),
                copy_modes: [(
                    "p1".into(),
                    CopyMode {
                        pane: frame.id.clone(),
                        cursor: (3, start_row),
                        anchor: Some((3, before + u32::from(start_row))),
                        shape: SelectionShape::Character,
                        mouse_drag: false,
                        frozen: Some(frame.clone()),

                        references: Vec::new(),
                        cwd: PathBuf::new(),
                        notice: None,
                    },
                )]
                .into(),
                ..App::default()
            };
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let scene = Scene::new(&app, ratatui::layout::Rect::new(0, 0, 80, 24));
            if key == 'b' {
                let first = tokio::time::timeout(
                    Duration::from_secs(1),
                    app.key(PREFIX, &scene, &mut client),
                )
                .await
                .expect("the first prefix should not make an RPC")
                .unwrap();
                assert!(matches!(first, Outcome::None));
                assert!(app.shortcuts.armed);
            }
            let (result, ()) = tokio::join!(
                app.key(
                    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
                    &scene,
                    &mut client
                ),
                async {
                    let request = tokio::time::timeout(
                        Duration::from_secs(1),
                        rimuru_protocol::read_frame::<Request>(&mut server),
                    )
                    .await
                    .expect("expected a scroll request")
                    .unwrap()
                    .unwrap();
                    let Request::InspectPane { scroll: lines, .. } = request else {
                        panic!("expected a frozen viewport scroll");
                    };
                    assert_eq!(lines, scroll);
                    rimuru_protocol::write_frame(
                        &mut server,
                        &Reply::PaneInspection(rimuru_protocol::PaneInspection {
                            frame: PaneFrame {
                                viewport_row: after,
                                ..frame
                            },
                            links: vec![],
                            cwd: String::new(),
                            wrapped_rows: vec![],
                            wrapped_prefix: String::new(),
                            wrapped_suffix: String::new(),
                        }),
                    )
                    .await
                    .unwrap();
                }
            );
            assert!(matches!(result.unwrap(), Outcome::Change));
            assert!(!app.shortcuts.armed);
            let copy = app.copy_modes.remove("p1").unwrap();
            assert_eq!(copy.cursor, (3, end_row));
            assert_eq!(copy.anchor, Some((3, before + u32::from(start_row))));
        }
    }

    #[test]
    fn pane_input_is_default_and_prefix_runs_one_command() {
        let mut shortcuts = Shortcuts::default();
        let split = plain(KeyCode::Char('v'));
        assert!(matches!(shortcuts.route(split, false), Route::Pane));
        assert!(matches!(
            shortcuts.route(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT), false),
            Route::Pane
        ));
        assert!(matches!(
            shortcuts.route(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT), false),
            Route::Pane
        ));
        assert!(matches!(shortcuts.route(PREFIX, false), Route::Prefix));
        assert!(matches!(
            shortcuts.route(split, false),
            Route::Command(Command::Split(Direction::Horizontal))
        ));
        assert!(matches!(
            shortcuts.route(
                KeyEvent {
                    kind: KeyEventKind::Release,
                    ..split
                },
                false
            ),
            Route::Ignore
        ));
        assert!(matches!(shortcuts.route(split, false), Route::Pane));
    }

    #[test]
    fn split_shortcuts_use_the_reported_hyphen_or_underscore() {
        for (key, modifiers, direction) in [
            ('-', KeyModifiers::NONE, Direction::Vertical),
            ('-', KeyModifiers::SHIFT, Direction::Vertical),
            ('_', KeyModifiers::NONE, Direction::Horizontal),
            ('_', KeyModifiers::SHIFT, Direction::Horizontal),
        ] {
            let mut shortcuts = Shortcuts::default();
            assert!(matches!(shortcuts.route(PREFIX, false), Route::Prefix));
            assert!(matches!(
                shortcuts.route(KeyEvent::new(KeyCode::Char(key), modifiers), false),
                Route::Command(Command::Split(actual)) if actual == direction
            ));
        }
    }

    #[test]
    fn prefix_supports_literal_cancel_and_shifted_help() {
        let mut shortcuts = Shortcuts::default();
        assert!(matches!(shortcuts.route(PREFIX, false), Route::Prefix));
        assert!(matches!(
            shortcuts.route(
                KeyEvent {
                    kind: KeyEventKind::Repeat,
                    ..PREFIX
                },
                false
            ),
            Route::Ignore
        ));
        assert!(matches!(
            shortcuts.route(PREFIX, false),
            Route::LiteralPrefix
        ));
        assert!(!shortcuts.armed);

        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(plain(KeyCode::Esc), false),
            Route::Cancel
        ));
        assert!(!shortcuts.armed);

        for key in [
            plain(KeyCode::Char('y')),
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        ] {
            shortcuts.route(PREFIX, false);
            assert!(matches!(shortcuts.route(key, false), Route::Unknown));
            assert!(!shortcuts.armed);
        }

        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
                false
            ),
            Route::Command(Command::Help)
        ));
        let esc = plain(KeyCode::Esc);
        assert!(matches!(shortcuts.route(esc, true), Route::Pane));
        assert!(matches!(
            shortcuts.route(
                KeyEvent {
                    kind: KeyEventKind::Release,
                    ..esc
                },
                false
            ),
            Route::Ignore
        ));
    }

    #[test]
    fn tmux_bindings_preserve_prefix_routing_and_limit_repeat() {
        let mut shortcuts = Shortcuts::default();
        let control = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert!(matches!(shortcuts.route(control('a'), false), Route::Pane));
        let next = control('l');
        assert!(matches!(shortcuts.route(next, false), Route::Pane));
        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(next, false),
            Route::Command(Command::Tab(true))
        ));
        assert!(matches!(
            shortcuts.route(next, false),
            Route::Command(Command::Tab(true))
        ));
        shortcuts.repeat_until = Some(Instant::now());
        assert!(matches!(shortcuts.route(next, false), Route::Pane));

        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(plain(KeyCode::Right), false),
            Route::Command(Command::Focus(KeyCode::Right))
        ));
        assert!(matches!(
            shortcuts.route(plain(KeyCode::Right), false),
            Route::Pane
        ));

        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(
                KeyEvent::new(KeyCode::Char('['), KeyModifiers::SHIFT),
                false
            ),
            Route::Command(Command::SwapTab(false))
        ));
        shortcuts.route(PREFIX, false);
        assert!(matches!(
            shortcuts.route(plain(KeyCode::Char('0')), false),
            Route::Command(Command::TabIndex(9))
        ));
    }
}
