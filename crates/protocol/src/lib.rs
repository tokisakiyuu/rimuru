mod layout;
pub use layout::*;

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME: usize = 64 * 1024 * 1024;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revisions {
    pub screen: u64,
    pub metadata: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopNotification {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentBlocked {
    pub pane: String,
    pub app: Option<String>,
    pub question: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl Status {
    pub fn priority(self) -> u8 {
        match self {
            Self::Blocked => 4,
            Self::Working => 3,
            Self::Error => 2,
            Self::Done => 1,
            Self::Idle => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinView {
    Git,
    Files,
}

impl BuiltinView {
    pub fn title(self) -> &'static str {
        match self {
            Self::Git => "Git",
            Self::Files => "Files",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinPane {
    pub view: BuiltinView,
    pub anchor: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanePresentation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<BuiltinView>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mouse_passthrough: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prefix_passthrough: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kitty_graphics: bool,
}

impl PanePresentation {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<BuiltinPane>,
    #[serde(default, skip_serializing_if = "PanePresentation::is_default")]
    pub presentation: PanePresentation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer_pane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_program: Option<String>,
    #[serde(default)]
    pub foreground_running: bool,
    #[serde(default)]
    pub foreground_failed: bool,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub agent_completion: u64,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub auto_name: bool,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub creating_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub layout_rev: u64,
    pub layout: LayoutDoc,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_history: Option<TabHistory>,
    pub panes: Vec<PaneInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<ChildAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    /// Root directory of the repository's main worktree.
    pub root: std::path::PathBuf,
}

/// Focus order is newest first, scoped to a Space's tabs and each tab's panes.
/// Keep the scalar fields for older snapshots and seed missing histories from
/// them before pruning IDs against the current layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabHistory {
    pub active: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub focused_panes: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_tabs: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub recent_panes: std::collections::BTreeMap<String, Vec<String>>,
}

impl TabHistory {
    pub fn select_tab(&mut self, tab: &str) -> bool {
        let changed = remember_recent(&mut self.recent_tabs, tab);
        if changed {
            self.active = self.recent_tabs[0].clone();
            self.previous = self.recent_tabs.get(1).cloned();
        }
        changed
    }

    pub fn focus_pane(&mut self, tab: &str, pane: &str) -> bool {
        let changed = remember_recent(self.recent_panes.entry(tab.into()).or_default(), pane);
        if changed {
            self.focused_panes.insert(tab.into(), pane.into());
        }
        changed
    }

    pub fn prune(&mut self, layout: &LayoutDoc) -> bool {
        if self.recent_tabs.is_empty() {
            self.recent_tabs.push(self.active.clone());
            self.recent_tabs.extend(self.previous.clone());
        }
        for (tab, pane) in &self.focused_panes {
            self.recent_panes
                .entry(tab.clone())
                .or_insert_with(|| vec![pane.clone()]);
        }
        prune_recent(&mut self.recent_tabs, |tab| {
            layout.tabs().any(|(id, _, _)| id == tab)
        });
        if self.recent_tabs.is_empty() {
            let Some((tab, _, _)) = layout.tabs().next() else {
                return false;
            };
            self.recent_tabs.push(tab.into());
        }
        self.active.clone_from(&self.recent_tabs[0]);
        self.previous = self.recent_tabs.get(1).cloned();
        self.recent_panes.retain(|tab, panes| {
            prune_recent(panes, |pane| layout.tab_for_pane(pane) == Some(tab));
            !panes.is_empty()
        });
        self.focused_panes = self
            .recent_panes
            .iter()
            .map(|(tab, panes)| (tab.clone(), panes[0].clone()))
            .collect();
        true
    }
}

pub fn remember_recent(order: &mut Vec<String>, id: &str) -> bool {
    if order.first().is_some_and(|current| current == id) {
        return false;
    }
    order.retain(|previous| previous != id);
    order.insert(0, id.into());
    true
}

pub fn prune_recent(order: &mut Vec<String>, exists: impl Fn(&str) -> bool) {
    let mut seen = std::collections::HashSet::new();
    order.retain(|id| exists(id) && seen.insert(id.clone()));
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivedSpaceInfo {
    pub id: String,
    pub name: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    pub archived_at: u64,
    pub expires_at: u64,
    pub purging: bool,
    pub pending_sessions: usize,
    pub cleanup_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: String,
    pub space: String,
    pub name: String,
    pub panes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalContext {
    pub pane: String,
    pub tab: String,
    pub space: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildAgent {
    /// The Pane ID of the delegated terminal.
    pub id: String,
    pub parent: String,
    pub name: String,
    pub status: Option<Status>,
    pub exited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Default for Size {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attrs: u16,
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

pub mod attr {
    pub const BOLD: u16 = 1;
    pub const ITALIC: u16 = 2;
    pub const DIM: u16 = 4;
    pub const UNDERLINE: u16 = 8;
    pub const REVERSE: u16 = 16;
    pub const HIDDEN: u16 = 32;
    pub const STRIKE: u16 = 64;
    pub const BLINK: u16 = 128;
    pub const WIDE_TAIL: u16 = 256;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    BlinkingBlock,
    SteadyBlock,
    BlinkingUnderline,
    SteadyUnderline,
    BlinkingBar,
    SteadyBar,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneFrame {
    pub id: String,
    pub rev: u64,
    pub size: Size,
    pub rows: Vec<Arc<[Cell]>>,
    pub cursor: Option<(u16, u16)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_style: Option<CursorStyle>,
    #[serde(default)]
    pub viewport_row: u32,
    pub images: Vec<Placement>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ViewportLink {
    pub row: u16,
    pub start: u16,
    pub end: u16,
    pub uri: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PaneInspection {
    pub frame: PaneFrame,
    pub links: Vec<ViewportLink>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wrapped_rows: Vec<u16>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wrapped_prefix: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wrapped_suffix: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FrameQuery {
    pub pane: String,
    pub size: Option<Size>,
    pub known: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum FrameUpdate {
    Full(PaneFrame),
    Patch(FramePatch),
    Missing(String),
    Unavailable { pane: String, error: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FramePatch {
    pub id: String,
    pub base: u64,
    pub rev: u64,
    pub rows: Vec<(u16, Arc<[Cell]>)>,
    pub cursor: Option<(u16, u16)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_style: Option<CursorStyle>,
    #[serde(default)]
    pub viewport_row: u32,
    // Absent when the placements match the base frame.
    pub images: Option<Vec<Placement>>,
}

impl PaneFrame {
    pub fn patch_from(&self, base: &Self) -> Option<FramePatch> {
        if self.id != base.id || self.size != base.size || self.rows.len() != base.rows.len() {
            return None;
        }
        let rows: Vec<_> = self
            .rows
            .iter()
            .zip(&base.rows)
            .enumerate()
            .filter(|(_, (row, old))| !Arc::ptr_eq(row, old) && row != old)
            .map(|(n, (row, _))| (n as u16, row.clone()))
            .collect();
        if rows.len() == self.rows.len() {
            return None;
        }
        Some(FramePatch {
            id: self.id.clone(),
            base: base.rev,
            rev: self.rev,
            rows,
            cursor: self.cursor,
            cursor_style: self.cursor_style,
            viewport_row: self.viewport_row,
            images: (self.images != base.images).then(|| self.images.clone()),
        })
    }

    pub fn apply_patch(&mut self, patch: FramePatch) -> Result<()> {
        ensure!(
            self.id == patch.id && self.rev == patch.base,
            "pane frame revision mismatch"
        );
        ensure!(
            patch.rows.iter().all(|(n, row)| self
                .rows
                .get(*n as usize)
                .is_some_and(|base| base.len() == row.len())),
            "invalid pane row patch"
        );
        for (n, row) in patch.rows {
            self.rows[n as usize] = row;
        }
        self.rev = patch.rev;
        self.cursor = patch.cursor;
        self.cursor_style = patch.cursor_style;
        self.viewport_row = patch.viewport_row;
        if let Some(images) = patch.images {
            self.images = images;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub image_id: u32,
    pub generation: u64,
    pub col: i32,
    pub row: i32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub source: [u32; 4],
    pub z: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub format: u8,
    pub data: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Action {
    Press,
    Repeat,
    Release,
}

pub mod mods {
    pub const SHIFT: u8 = 1;
    pub const ALT: u8 = 2;
    pub const CTRL: u8 = 4;
    pub const SUPER: u8 = 8;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Key {
    pub code: String,
    pub text: Option<char>,
    pub modifiers: u8,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mouse {
    pub col: u16,
    pub row: u16,
    pub button: Option<u8>,
    pub action: MouseAction,
    pub modifiers: u8,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    #[default]
    Raw,
    Paste,
    BracketedPaste,
}

impl SendMode {
    fn is_raw(&self) -> bool {
        *self == Self::Raw
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Spaces,
    ActiveSpace,
    RecentSpaces,
    RememberSpace {
        space: String,
    },
    SpaceArchives,
    SpaceArchive {
        space: Option<String>,
    },
    SpaceUnarchive {
        space: String,
    },
    SpaceDeleteArchive {
        space: String,
    },
    Current {
        pane: String,
    },
    SpaceNew {
        cwd: String,
        name: Option<String>,
    },
    SpaceNewFollow {
        space: Option<String>,
        pane: Option<String>,
    },
    SpaceWorktree {
        cwd: Option<String>,
        pane: Option<String>,
    },
    SpaceRename {
        space: String,
        name: String,
    },
    SpaceClose {
        space: String,
    },
    RememberTabs {
        space: String,
        history: TabHistory,
    },
    PaneNew {
        space: Option<String>,
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_pane: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        referrer_pane: Option<String>,
        cmd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<BuiltinView>,
        split: Option<(String, Direction)>,
    },
    PaneTitle {
        pane: String,
        title: Option<String>,
    },
    PaneTool {
        pane: String,
        tool: Option<BuiltinView>,
    },
    PanePointer {
        pane: String,
        passthrough: bool,
    },
    PanePrefix {
        pane: String,
        passthrough: bool,
    },
    PaneKittyGraphics {
        pane: String,
        enabled: bool,
    },
    PaneStream {
        pane: String,
    },
    PaneMove {
        pane: String,
        target: String,
        direction: Direction,
    },
    PaneResize {
        pane: String,
        axis: Option<Direction>,
        percent: u16,
    },
    PaneInfo {
        pane: String,
    },
    Select {
        space: Option<String>,
        tab: Option<String>,
        pane: Option<String>,
    },
    TabNew {
        space: Option<String>,
        referrer: Option<String>,
        cwd: Option<String>,
        cmd: Option<String>,
        name: Option<String>,
    },
    TabClose {
        space: Option<String>,
        tab: String,
    },
    TabMove {
        space: Option<String>,
        tab: String,
        position: usize,
    },
    BuiltinOpen {
        source: String,
        view: BuiltinView,
    },
    TabList {
        space: Option<String>,
        tab: Option<String>,
    },
    PaneList {
        space: Option<String>,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default)]
        include_agents: bool,
    },
    AgentBindSession {
        pane: String,
        session_id: String,
        #[serde(default)]
        harness: Option<String>,
    },
    AgentSpawn {
        parent: String,
        name: Option<String>,
        cwd: Option<String>,
        argv: Vec<String>,
    },
    AgentSend {
        agent: String,
        text: String,
    },
    AgentWait {
        agent: String,
    },
    AgentRead {
        agent: String,
        lines: usize,
    },
    AgentClose {
        agent: String,
    },
    PaneKill {
        pane: String,
    },
    Capture {
        pane: String,
        lines: usize,
    },
    Send {
        pane: String,
        text: String,
        enter: bool,
        #[serde(default, skip_serializing_if = "SendMode::is_raw")]
        mode: SendMode,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_agent: bool,
    },
    Key {
        pane: String,
        key: Key,
    },
    Mouse {
        pane: String,
        mouse: Mouse,
    },
    Paste {
        pane: String,
        text: String,
    },
    Focus {
        pane: String,
        focused: bool,
    },
    Scroll {
        pane: String,
        lines: i32,
    },
    CopyStart {
        pane: String,
        page_up: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inspect: bool,
    },
    InspectPane {
        pane: String,
        #[serde(default)]
        scroll: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<Size>,
    },
    CopyEnd {
        pane: String,
    },
    CopyImage {
        pane: String,
        id: u32,
        generation: u64,
    },
    CopySelection {
        pane: String,
        start: (u16, u32),
        end: (u16, u32),
        rectangular: bool,
    },
    Frame {
        pane: String,
        size: Option<Size>,
        known: u64,
    },
    Frames {
        panes: Vec<FrameQuery>,
    },
    Image {
        pane: String,
        id: u32,
        generation: u64,
    },
    TabRename {
        space: Option<String>,
        tab: String,
        name: Option<String>,
        expected_rev: Option<u64>,
    },
    TabSwap {
        space: Option<String>,
        first: String,
        second: String,
        expected_rev: Option<u64>,
    },
    PaneSwap {
        space: Option<String>,
        first: String,
        second: String,
        expected_rev: Option<u64>,
    },
    SplitResize {
        space: String,
        tab: String,
        path: Vec<usize>,
        percentages: Vec<u16>,
        expected_rev: u64,
    },
    Subscribe,
    SubscribeUpdates,
    SubscribeNotifications,
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    MouseIgnored,
    Error(String),
    Id(String),
    Text(String),
    Spaces(Vec<SpaceInfo>),
    ActiveSpace(Option<String>),
    RecentSpaces(Vec<String>),
    ArchivedSpaces(Vec<ArchivedSpaceInfo>),
    Current(TerminalContext),
    PaneDetails {
        pane: PaneInfo,
        size: Option<Size>,
    },
    Select {
        space: String,
        tab: Option<String>,
        pane: Option<String>,
    },
    Panes(Vec<PaneInfo>),
    Tabs(Vec<TabInfo>),
    Frame(PaneFrame),
    PaneOutput(Vec<u8>),
    PaneInspection(PaneInspection),
    Frames(Vec<FrameUpdate>),
    Image(Image),
    Changed(u64),
    Updated(Revisions),
    Notification(DesktopNotification),
    ClipboardWrite {
        pane: String,
        text: String,
    },
    AgentBlocked(AgentBlocked),
    AgentPending,
}

impl Reply {
    pub fn checked(self) -> Result<Self> {
        match self {
            Self::Error(error) => anyhow::bail!("{error}"),
            reply => Ok(reply),
        }
    }
}

pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<T>> {
    let mut header = [0; 4];
    let received = reader.read(&mut header).await?;
    if received == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[received..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&len),
        "invalid IPC frame length: {len}"
    );
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(Some(
        serde_json::from_slice(&bytes).context("invalid IPC message")?,
    ))
}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    msg: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    ensure!(
        bytes.len() <= MAX_FRAME,
        "IPC frame exceeds {MAX_FRAME} bytes"
    );
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    Ok(())
}

pub async fn call(socket: &mut tokio::net::UnixStream, request: &Request) -> Result<Reply> {
    write_frame(socket, request).await?;
    read_frame::<Reply>(socket)
        .await?
        .context("daemon disconnected")?
        .checked()
}
