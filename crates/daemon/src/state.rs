use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rimuru_core::TerminalEmulator;
use rimuru_protocol::{
    ArchivedSpaceInfo, BuiltinPane, BuiltinView, ChildAgent, Direction, FrameQuery, FrameUpdate,
    LayoutDoc, MouseAction, PaneInfo, PanePresentation, Reply, Request, Revisions, SendMode,
    SpaceInfo, Status, TabHistory, TabInfo, TerminalContext, WorktreeInfo, prune_recent,
    remember_recent, valid_id,
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinSet,
    time::Instant,
};

use crate::{
    Message, Notification,
    archive::{self, Archive, SessionRef},
    pane::{AgentTurn, FrozenCopy, Launch, Pane, PaneRuntime, ProcessIdentity, label},
    reaper::Reaper,
    recovery::{PaneRecovery, SessionChecks},
    snapshot_layout, worktree,
};

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Project {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree: Option<WorktreeInfo>,
}

struct Space {
    project: Project,
    layout_rev: u64,
    layout: LayoutDoc,
    tab_history: Option<TabHistory>,
    panes: BTreeMap<String, Pane>,
    sessions: Vec<SessionRef>,
    agents: BTreeMap<String, Agent>,
}

struct Agent {
    pane: Pane,
    // Pane IDs define the delegation tree independently of the OS process tree.
    parent: String,
    owner: AgentOwner,
    name: String,
    result_read: bool,
    recovery_failed: bool,
    descendants_reaped: bool,
}

enum AgentOwner {
    // Nested and restored agents follow the lifetime of their parent pane.
    Pane,
    // A top-level shell can outlive the foreground agent that spawned a child.
    ShellGeneration(u64),
    Process(ProcessIdentity),
}

impl Agent {
    fn status(&self) -> Option<Status> {
        match self.pane.turn {
            Some(AgentTurn::Submitted | AgentTurn::Working) => Some(Status::Working),
            Some(AgentTurn::Settled(Status::Done)) if !self.result_read => Some(Status::Done),
            _ => self.reported_status().map(|status| match status {
                Status::Done if self.result_read => Status::Idle,
                status => status,
            }),
        }
    }

    fn reported_status(&self) -> Option<Status> {
        self.pane
            .info
            .agent_status
            .or(self.recovery_failed.then_some(Status::Error))
    }

    fn exited(&self) -> bool {
        self.pane.exited() && self.pane.output_drained
    }

    fn recoverable(&self) -> bool {
        !self.pane.exited()
            || self.recovery_failed
            || (self.pane.resuming && (!self.pane.output_drained || self.pane.resume_failed()))
    }

    fn abnormal_exit(&self) -> Option<&portable_pty::ExitStatus> {
        self.pane.process_exit.as_ref().filter(|exit| {
            !exit.success() && (!self.recovery_failed || self.pane.info.agent_status.is_none())
        })
    }
}

fn remove_agents(agents: &mut BTreeMap<String, Agent>, parent: &str) {
    let mut parents = vec![parent.to_owned()];
    while let Some(parent) = parents.pop() {
        agents.retain(|id, agent| {
            if agent.parent == parent {
                parents.push(id.clone());
                false
            } else {
                true
            }
        });
    }
}

impl Space {
    fn snapshot(&self, layout: LayoutDoc) -> SpaceSnapshot {
        let mut ids = Vec::new();
        layout.root.pane_ids(&mut ids);
        let recovery = ids
            .into_iter()
            .filter_map(|id| {
                self.panes
                    .get(id)
                    .map(|pane| (id.to_owned(), pane.recovery.clone()))
            })
            .collect();
        SpaceSnapshot {
            project: self.project.clone(),
            layout,
            tab_history: self.tab_history.clone(),
            recovery,
            sessions: self.sessions.clone(),
            agents: self
                .agents
                .iter()
                .filter(|(_, agent)| {
                    std::iter::successors(Some(*agent), |agent| self.agents.get(&agent.parent))
                        .all(Agent::recoverable)
                })
                .map(|(id, agent)| {
                    (
                        id.clone(),
                        AgentSnapshot {
                            parent: agent.parent.clone(),
                            name: agent.name.clone(),
                            recovery: agent.pane.recovery.clone(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn observe_sessions(&mut self) {
        let mut observed = Vec::new();
        for pane in self
            .panes
            .values()
            .chain(self.agents.values().map(|agent| &agent.pane))
        {
            if let Some(session) = SessionRef::from_pane(&pane.recovery) {
                archive::remember(&mut observed, session);
            }
        }
        for session in observed {
            archive::remember(&mut self.sessions, session);
        }
    }

    fn root_pane<'a>(&'a self, mut pane: &'a str) -> &'a str {
        while let Some(agent) = self.agents.get(pane) {
            pane = &agent.parent;
        }
        pane
    }

    fn display_name(&self) -> &str {
        self.project.name.as_deref().unwrap_or_else(|| {
            let directory = if let Some(worktree) = &self.project.worktree {
                worktree.root.as_path()
            } else {
                let mut ids = Vec::new();
                self.layout.root.pane_ids(&mut ids);
                ids.first()
                    .and_then(|id| self.panes.get(*id))
                    .map_or(self.project.cwd.as_path(), |pane| Path::new(&pane.info.cwd))
            };
            directory
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(directory.to_str().unwrap_or("Space"))
        })
    }
}

const ID_DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct IdSequences {
    space: u64,
    tab: u64,
    pane: u64,
}

#[derive(Clone, Copy)]
enum IdKind {
    Space,
    Tab,
    Pane,
}

impl IdKind {
    fn prefix(self) -> char {
        match self {
            Self::Space => 's',
            Self::Tab => 't',
            Self::Pane => 'p',
        }
    }

    fn sequence(self, ids: &mut IdSequences) -> &mut u64 {
        match self {
            Self::Space => &mut ids.space,
            Self::Tab => &mut ids.tab,
            Self::Pane => &mut ids.pane,
        }
    }

    fn number(self, id: &str) -> Option<u64> {
        base36_number(id.strip_prefix(self.prefix())?)
    }

    fn ordered<V>(self, entries: &BTreeMap<String, V>) -> Vec<(&String, &V)> {
        let mut entries: Vec<_> = entries.iter().collect();
        entries.sort_by_key(|(id, _)| (self.number(id), id.as_str()));
        entries
    }

    fn allocate(self, ids: &mut IdSequences) -> Result<String> {
        let sequence = self.sequence(ids);
        *sequence = sequence.checked_add(1).context("ID sequence exhausted")?;
        Ok(prefixed_id(self.prefix(), *sequence))
    }

    fn observe(self, ids: &mut IdSequences, id: &str) {
        if let Some(number) = self.number(id) {
            let sequence = self.sequence(ids);
            *sequence = (*sequence).max(number);
        }
    }
}

fn base36_number(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| ID_DIGITS.contains(&byte)) {
        return None;
    }
    u64::from_str_radix(text, ID_DIGITS.len() as u32).ok()
}

fn prefixed_id(prefix: char, mut number: u64) -> String {
    let mut digits = Vec::new();
    while number > 0 {
        digits.push(ID_DIGITS[(number % ID_DIGITS.len() as u64) as usize]);
        number /= ID_DIGITS.len() as u64;
    }
    std::iter::once(prefix)
        .chain(digits.into_iter().rev().map(char::from))
        .collect()
}

const SNAPSHOT_VERSION: u32 = 3;
const SNAPSHOT_FILE: &str = "workspace.json";
// Routine checkpoints sample in-memory state on a fixed schedule, so PTY
// activity and focus changes cannot drive the write rate.
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Workspace {
    version: u32,
    ids: IdSequences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_space: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recent_spaces: Vec<String>,
    spaces: BTreeMap<String, SpaceSnapshot>,
    archives: BTreeMap<String, ArchivedSnapshot>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SpaceSnapshot {
    project: Project,
    layout: LayoutDoc,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab_history: Option<TabHistory>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recovery: BTreeMap<String, PaneRecovery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<SessionRef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agents: BTreeMap<String, AgentSnapshot>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct AgentSnapshot {
    parent: String,
    name: String,
    recovery: PaneRecovery,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArchivedSnapshot {
    #[serde(flatten)]
    space: SpaceSnapshot,
    archive: Archive,
}

#[derive(Deserialize)]
struct LegacyArchive {
    #[serde(flatten)]
    archive: Archive,
    sessions: Vec<SessionRef>,
}

impl Workspace {
    fn load(home: &Path, path: &Path) -> Result<Self> {
        if let Some(mut snapshot) = read_json::<Self>(path)? {
            snapshot.upgrade()?;
            return Ok(snapshot);
        }
        let toml_path = home.join("workspace.toml");
        match fs::read_to_string(&toml_path) {
            Ok(text) => {
                let mut snapshot: Self = snapshot_layout::read_legacy_toml(&text)
                    .with_context(|| format!("invalid {}", toml_path.display()))?;
                snapshot.upgrade()?;
                snapshot.write_migration(path)?;
                remove_migrated_file(&toml_path);
                return Ok(snapshot);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", toml_path.display()));
            }
        }
        let mut snapshot = Self {
            version: SNAPSHOT_VERSION,
            ids: IdSequences::default(),
            active_space: None,
            recent_spaces: Vec::new(),
            spaces: BTreeMap::new(),
            archives: BTreeMap::new(),
        };
        let active_dirs = legacy_directories(&home.join("spaces"))?;
        for (id, dir) in &active_dirs {
            if !dir.join("space.json").is_file() {
                continue;
            }
            let space = SpaceSnapshot::import(dir).with_context(|| format!("import Space {id}"))?;
            snapshot.spaces.insert(id.clone(), space);
        }
        let archived_dirs = legacy_directories(&home.join("archives"))?;
        for (id, dir) in &archived_dirs {
            ensure!(
                !snapshot.spaces.contains_key(id),
                "duplicate archived Space {id}"
            );
            let mut space =
                SpaceSnapshot::import(dir).with_context(|| format!("import archive {id}"))?;
            let legacy: LegacyArchive = read_json(&dir.join("archive.json"))?
                .with_context(|| format!("missing archive metadata for {id}"))?;
            // The archive queue supersedes the live registry after cleanup starts.
            space.sessions = legacy.sessions;
            snapshot.archives.insert(
                id.clone(),
                ArchivedSnapshot {
                    space,
                    archive: legacy.archive,
                },
            );
        }
        if snapshot.spaces.is_empty()
            && snapshot.archives.is_empty()
            && !home.join("id-sequences.json").exists()
            && !home.join("pane-sequence").exists()
        {
            return Ok(snapshot);
        }
        snapshot.observe_ids();
        snapshot.write_migration(path)?;
        // Retire only the files represented in the successfully written snapshot.
        for (_, dir) in active_dirs
            .into_iter()
            .filter(|(id, _)| snapshot.spaces.contains_key(id))
            .chain(archived_dirs)
        {
            for name in [
                "space.json",
                "layout.json",
                "recovery.json",
                "sessions.json",
                "archive.json",
            ] {
                remove_migrated_file(&dir.join(name));
            }
            let _ = fs::remove_dir(dir);
        }
        for name in ["id-sequences.json", "pane-sequence"] {
            remove_migrated_file(&home.join(name));
        }
        Ok(snapshot)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == SNAPSHOT_VERSION,
            "unsupported workspace snapshot version {}",
            self.version
        );
        for (id, space) in &self.spaces {
            ensure!(
                valid_id(id) && !self.archives.contains_key(id),
                "invalid or duplicate Space ID {id}"
            );
            space
                .layout
                .validate()
                .with_context(|| format!("invalid layout in Space {id}"))?;
            space
                .agent_restore_order()
                .with_context(|| format!("invalid child agents in Space {id}"))?;
        }
        for (id, saved) in &self.archives {
            ensure!(valid_id(id), "invalid archived Space ID {id}");
            saved
                .space
                .layout
                .validate()
                .with_context(|| format!("invalid layout in archive {id}"))?;
            saved
                .space
                .agent_restore_order()
                .with_context(|| format!("invalid child agents in archive {id}"))?;
        }
        Ok(())
    }

    fn write_migration(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).context("encode migrated workspace")?;
        ensure!(
            serde_json::from_slice::<Self>(&bytes)? == *self,
            "migrated workspace does not match the source"
        );
        save(path, &bytes)
    }

    fn upgrade(&mut self) -> Result<()> {
        if self.version == 1 {
            self.version = SNAPSHOT_VERSION;
        }
        self.validate()?;
        self.observe_ids();
        Ok(())
    }

    fn observe_ids(&mut self) {
        let ids = self
            .spaces
            .iter()
            .chain(self.archives.iter().map(|(id, entry)| (id, &entry.space)))
            .flat_map(|(id, space)| {
                let mut panes = Vec::new();
                space.layout.root.pane_ids(&mut panes);
                std::iter::once((IdKind::Space, id.as_str()))
                    .chain(space.layout.tabs().map(|(id, _, _)| (IdKind::Tab, id)))
                    .chain(
                        panes
                            .into_iter()
                            .chain(space.agents.keys().map(String::as_str))
                            .map(|id| (IdKind::Pane, id)),
                    )
            });
        for (kind, id) in ids {
            kind.observe(&mut self.ids, id);
        }
    }
}

impl SpaceSnapshot {
    fn import(dir: &Path) -> Result<Self> {
        let mut space = Self {
            project: read_json(&dir.join("space.json"))?.context("missing Space metadata")?,
            layout: LayoutDoc::parse(&fs::read_to_string(dir.join("layout.json"))?)?,
            tab_history: None,
            recovery: read_json(&dir.join("recovery.json"))?.unwrap_or_default(),
            sessions: read_json(&dir.join("sessions.json"))?.unwrap_or_default(),
            agents: BTreeMap::new(),
        };
        for session in space.recovery.values().filter_map(SessionRef::from_pane) {
            archive::remember(&mut space.sessions, session);
        }
        Ok(space)
    }

    fn agent_restore_order(&self) -> Result<Vec<&str>> {
        ensure!(self.agents.len() <= 64, "too many child agents");
        let mut roots = Vec::new();
        self.layout.root.pane_ids(&mut roots);
        let mut known: BTreeSet<_> = roots.into_iter().collect();
        for (id, agent) in &self.agents {
            ensure!(
                valid_id(id) && !known.contains(id.as_str()),
                "invalid or duplicate child pane ID {id}"
            );
            ensure!(
                checked_label(&agent.name)? == agent.name,
                "invalid name for child pane {id}"
            );
        }
        let mut order = Vec::with_capacity(self.agents.len());
        while order.len() < self.agents.len() {
            let before = order.len();
            for (id, agent) in &self.agents {
                if known.contains(agent.parent.as_str()) && known.insert(id.as_str()) {
                    order.push(id.as_str());
                }
            }
            ensure!(
                order.len() > before,
                "child agent has a missing parent or a cycle"
            );
        }
        Ok(order)
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("invalid {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn remove_migrated_file(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "ru daemon: could not remove migrated file {}: {error}",
            path.display()
        );
    }
}

fn legacy_directories(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", root.display())),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(id) = entry.file_name().to_str().filter(|name| valid_id(name))
            && entry.file_type()?.is_dir()
        {
            directories.push((id.into(), entry.path()));
        }
    }
    Ok(directories)
}

pub struct State {
    snapshot_path: PathBuf,
    workspace: Workspace,
    checkpointed_archives: BTreeMap<String, u64>,
    checkpointed_active_sessions: Vec<SessionRef>,
    deleting: Option<SessionRef>,
    socket: PathBuf,
    spaces: BTreeMap<String, Space>,
    runtime: PaneRuntime,
    changes: watch::Sender<Revisions>,
    copies: BTreeMap<u64, BTreeMap<String, FrozenCopy>>,
    git_refs: BTreeMap<PathBuf, Option<String>>,
    pane_streams: BTreeMap<String, broadcast::Sender<Vec<u8>>>,
}

impl State {
    pub fn load(
        home: PathBuf,
        socket: PathBuf,
        messages: mpsc::Sender<Message>,
        changes: watch::Sender<Revisions>,
    ) -> Result<Self> {
        let snapshot_path = home.join(SNAPSHOT_FILE);
        let workspace = Workspace::load(&home, &snapshot_path)?;
        let mut state = Self {
            snapshot_path,
            workspace,
            checkpointed_archives: BTreeMap::new(),
            checkpointed_active_sessions: Vec::new(),
            deleting: None,
            socket,
            spaces: BTreeMap::new(),
            runtime: PaneRuntime {
                messages,
                reaper: Reaper::start()?,
            },
            changes,
            copies: BTreeMap::new(),
            git_refs: BTreeMap::new(),
            pane_streams: BTreeMap::new(),
        };
        let mut checks = SessionChecks::new();
        state.track_checkpoint();
        for (id, saved) in state.workspace.spaces.clone() {
            if let Err(error) = state.restore(&id, saved, &mut checks) {
                eprintln!("ru daemon: could not restore {id}: {error:#}");
            }
        }
        if let Some(id) = state.workspace.active_space.as_deref()
            && state.spaces.contains_key(id)
        {
            remember_recent(&mut state.workspace.recent_spaces, id);
        }
        prune_recent(&mut state.workspace.recent_spaces, |id| {
            state.spaces.contains_key(id)
        });
        state.workspace.active_space = state.workspace.recent_spaces.first().cloned();
        Ok(state)
    }

    fn restore(
        &mut self,
        id: &str,
        saved: SpaceSnapshot,
        checks: &mut SessionChecks,
    ) -> Result<()> {
        // Restore topology in parent-first order. Each pane attempts its own
        // native session recovery, even when its parent can only open a shell.
        let agent_order: Vec<_> = saved
            .agent_restore_order()?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let SpaceSnapshot {
            project,
            layout,
            tab_history,
            recovery,
            sessions,
            agents: saved_agents,
        } = saved;
        let mut ids = Vec::new();
        layout.root.pane_ids(&mut ids);
        let mut panes = BTreeMap::new();
        for pane_id in ids {
            ensure!(
                self.spaces
                    .values()
                    .all(|space| !space.panes.contains_key(pane_id)
                        && !space.agents.contains_key(pane_id)),
                "pane {pane_id} is already owned by another space"
            );
            let pane = self.restore_pane(
                pane_id,
                id,
                &project.cwd,
                recovery.get(pane_id),
                checks,
                false,
            )?;
            panes.insert(pane_id.into(), pane);
        }
        let mut agents = BTreeMap::new();
        for pane_id in agent_order {
            let record = &saved_agents[&pane_id];
            ensure!(
                self.spaces.values().all(|space| {
                    !space.panes.contains_key(&pane_id) && !space.agents.contains_key(&pane_id)
                }),
                "child pane {pane_id} is already owned by another Space"
            );
            let pane = self
                .restore_pane(
                    &pane_id,
                    id,
                    &project.cwd,
                    Some(&record.recovery),
                    checks,
                    true,
                )
                .with_context(|| format!("restore child pane {pane_id}"))?;
            agents.insert(
                pane_id,
                Agent {
                    recovery_failed: !pane.resuming,
                    descendants_reaped: false,
                    pane,
                    parent: record.parent.clone(),
                    owner: AgentOwner::Pane,
                    name: record.name.clone(),
                    result_read: false,
                },
            );
        }
        self.spaces.insert(
            id.into(),
            Space {
                project,
                layout_rev: 1,
                tab_history: tab_history.and_then(|history| valid_tab_history(&layout, history)),
                layout,
                panes,
                sessions,
                agents,
            },
        );
        Ok(())
    }

    fn restore_pane(
        &self,
        pane_id: &str,
        space: &str,
        project_dir: &Path,
        saved: Option<&PaneRecovery>,
        checks: &mut SessionChecks,
        child_agent: bool,
    ) -> Result<Pane> {
        let Some(record) = saved else {
            return self.restore_shell(pane_id, space, project_dir, None, None, child_agent);
        };
        if record.builtin.is_some() {
            let mut record = record.clone();
            if !record.cwd.is_dir() {
                record.cwd = project_dir.into();
            }
            return Pane::builtin(pane_id.into(), record, &self.runtime);
        }
        if !record.cwd.is_dir() {
            return self.restore_shell(
                pane_id,
                space,
                project_dir,
                Some(record),
                Some("The saved working directory is unavailable"),
                child_agent,
            );
        }
        if record.session_id.is_some() || record.harness.is_some() {
            let resumed = checks.resume(record, &record.cwd).and_then(|argv| {
                Pane::spawn(
                    pane_id.into(),
                    space,
                    project_dir,
                    &record.cwd,
                    Launch::Resume {
                        argv: &argv,
                        child_agent,
                        origin: record.referrer_pane.as_deref(),
                    },
                    &self.socket,
                    &self.runtime,
                )
            });
            return match resumed {
                Ok(mut pane) => {
                    pane.info.session_id = record.session_id.clone();
                    pane.recovery = record.clone();
                    Ok(pane)
                }
                Err(error) => self.restore_shell(
                    pane_id,
                    space,
                    project_dir,
                    Some(record),
                    Some(&error.to_string()),
                    child_agent,
                ),
            };
        }
        // Recorded shell commands are diagnostic text. Replaying them could
        // repeat side effects, so only a harness can resume a saved session.
        let reason = (record.command.is_some() || record.program.is_some())
            .then_some("The previous command could not be restored");
        self.restore_shell(
            pane_id,
            space,
            project_dir,
            Some(record),
            reason,
            child_agent,
        )
    }

    fn restore_shell(
        &self,
        pane_id: &str,
        space: &str,
        project_dir: &Path,
        record: Option<&PaneRecovery>,
        reason: Option<&str>,
        child_agent: bool,
    ) -> Result<Pane> {
        let cwd = record
            .map(|record| record.cwd.as_path())
            .filter(|cwd| cwd.is_dir())
            .unwrap_or(project_dir);
        let mut pane = match Pane::spawn(
            pane_id.into(),
            space,
            project_dir,
            cwd,
            if child_agent {
                Launch::ChildRecoveryShell(
                    record.and_then(|record| record.referrer_pane.as_deref()),
                )
            } else {
                Launch::Shell(
                    None,
                    record.and_then(|record| record.referrer_pane.as_deref()),
                )
            },
            &self.socket,
            &self.runtime,
        ) {
            Ok(pane) => pane,
            Err(error) => {
                let record = record.cloned().unwrap_or_else(|| PaneRecovery {
                    cwd: cwd.to_owned(),
                    builtin: None,
                    referrer_pane: None,
                    command: None,
                    program: None,
                    harness: None,
                    session_id: None,
                });
                let detail = format!("Could not start a shell ({error:#})");
                let detail = if let Some(reason) = reason {
                    format!("{reason}. {detail}")
                } else {
                    detail
                };
                return Pane::recovery_notice(pane_id.into(), record, &self.runtime, &detail);
            }
        };
        if let Some(record) = record {
            pane.recovery = record.clone();
            if let Some(reason) = reason {
                pane.vt.feed_bytes(record.hint(reason, true).as_bytes());
            }
        }
        Ok(pane)
    }

    fn track_checkpoint(&mut self) {
        self.checkpointed_archives = self
            .workspace
            .archives
            .iter()
            .map(|(id, entry)| (id.clone(), entry.archive.archived_at))
            .collect();
        self.checkpointed_active_sessions = self
            .workspace
            .spaces
            .values()
            .flat_map(|space| space.sessions.iter().cloned())
            .collect();
    }

    fn checkpoint_workspace(&mut self) {
        if let Err(error) = self.save_workspace() {
            eprintln!("ru daemon: could not save workspace snapshot: {error:#}");
        }
    }

    fn save_workspace(&mut self) -> Result<()> {
        let mut foreground_changed = false;
        for (id, space) in &mut self.spaces {
            for pane in space
                .panes
                .values_mut()
                .chain(space.agents.values_mut().map(|agent| &mut agent.pane))
            {
                foreground_changed |= pane.refresh_foreground_program();
            }
            space.observe_sessions();
            self.workspace
                .spaces
                .insert(id.clone(), space.snapshot(space.layout.clone()));
        }
        let result = serde_json::to_vec(&self.workspace)
            .context("encode workspace")
            .and_then(|bytes| save(&self.snapshot_path, &bytes));
        if result.is_ok() {
            self.track_checkpoint();
        }
        self.notify(false, foreground_changed);
        result
    }

    fn archived_spaces(&self) -> Vec<(&String, &ArchivedSnapshot)> {
        let mut entries: Vec<_> = self.workspace.archives.iter().collect();
        entries.sort_by_key(|(id, record)| {
            (std::cmp::Reverse(record.archive.archived_at), id.as_str())
        });
        entries
    }

    fn archive_space(&mut self, id: &str) -> Result<()> {
        ensure!(
            !self.workspace.archives.contains_key(id),
            "Space {id} already has an archive"
        );
        let space = self.space_mut(id)?;
        for pane in space
            .panes
            .values_mut()
            .chain(space.agents.values_mut().map(|agent| &mut agent.pane))
        {
            pane.refresh_foreground_program();
        }
        space.observe_sessions();
        let archived_at = archive::now_secs();
        let saved = ArchivedSnapshot {
            space: space.snapshot(space.layout.clone()),
            archive: Archive {
                name: space.display_name().into(),
                archived_at,
                expires_at: archived_at + archive::RETENTION.as_secs(),
                purging: false,
                delete_requested: false,
                retry_after: 0,
                cleanup_error: None,
            },
        };
        self.workspace.spaces.remove(id);
        self.workspace.archives.insert(id.to_owned(), saved);
        self.spaces.remove(id);
        self.forget_space(id);
        self.changed();
        Ok(())
    }

    fn unarchive_space(&mut self, id: &str) -> Result<()> {
        ensure!(valid_id(id), "invalid Space ID");
        ensure!(
            !self.workspace.spaces.contains_key(id) && !self.spaces.contains_key(id),
            "Space {id} is already active"
        );
        let saved = self
            .workspace
            .archives
            .get(id)
            .with_context(|| format!("unknown archive {id}"))?;
        ensure!(
            !saved.archive.purging && saved.archive.expires_at > archive::now_secs(),
            "archive {id} has expired"
        );
        let restored = saved.space.clone();
        self.restore(id, restored.clone(), &mut SessionChecks::new())?;
        self.workspace.archives.remove(id);
        self.workspace.spaces.insert(id.to_owned(), restored);
        self.changed();
        Ok(())
    }

    fn delete_archive(&mut self, id: &str) -> Result<()> {
        let entry = self
            .workspace
            .archives
            .get_mut(id)
            .with_context(|| format!("unknown archive {id}"))?;
        if !entry.archive.delete_requested {
            let previous = entry.archive.clone();
            entry.archive.delete_requested = true;
            entry.archive.purging = true;
            // Persist the deletion request before invoking any harness.
            if let Err(error) = self.save_workspace() {
                self.workspace.archives.get_mut(id).unwrap().archive = previous;
                return Err(error).context("save archive deletion request");
            }
        }
        self.cleanup_archives();
        Ok(())
    }

    fn cleanup_archives(&mut self) {
        if self.deleting.is_some() {
            return;
        }
        let now = archive::now_secs();
        let mut removed = BTreeSet::new();
        let mut deleted_on_request = false;
        let mut pending = None;
        for (id, entry) in self.archived_spaces() {
            if (!entry.archive.delete_requested && entry.archive.expires_at > now)
                || entry.archive.retry_after > now
                || self.checkpointed_archives.get(id) != Some(&entry.archive.archived_at)
            {
                continue;
            }
            let mut entry = entry.clone();
            // A session referenced by another Space is still owned there.
            entry.space.sessions.retain(|session| {
                !self
                    .spaces
                    .values()
                    .any(|space| space.sessions.iter().any(|other| session.matches(other)))
                    && !self.workspace.spaces.iter().any(|(id, space)| {
                        !self.spaces.contains_key(id)
                            && space.sessions.iter().any(|other| session.matches(other))
                    })
                    && !self.workspace.archives.iter().any(|(other_id, other)| {
                        other_id != id
                            && !removed.contains(other_id)
                            && other
                                .space
                                .sessions
                                .iter()
                                .any(|other| session.matches(other))
                    })
            });
            // A crash must not restore an older live snapshot whose session
            // was already deleted by archive cleanup.
            if entry.space.sessions.iter().any(|session| {
                self.checkpointed_active_sessions
                    .iter()
                    .any(|other| session.matches(other))
            }) {
                continue;
            }
            if let Some(session) = entry.space.sessions.first().cloned() {
                entry.archive.purging = true;
                entry.archive.cleanup_error = None;
                pending = Some((id.clone(), entry, session));
                break;
            }
            deleted_on_request |= entry.archive.delete_requested;
            removed.insert(id.clone());
        }
        if pending.is_none() && removed.is_empty() {
            return;
        }
        self.workspace
            .archives
            .retain(|id, _| !removed.contains(id));
        if let Some((id, entry, session)) = pending {
            self.workspace.archives.insert(id.clone(), entry);
            self.deleting = Some(session.clone());
            let messages = self.runtime.messages.clone();
            tokio::task::spawn_blocking(move || {
                let result = archive::delete_session(&session);
                let _ =
                    messages.blocking_send(Message::ArchivedSessionDeleted(id, session, result));
            });
        }
        if deleted_on_request {
            self.checkpoint_workspace();
        }
        self.changed();
    }

    fn finish_archive_deletion(&mut self, id: &str, session: &SessionRef, result: Result<()>) {
        self.deleting = None;
        let record = self
            .workspace
            .archives
            .get_mut(id)
            .expect("archive being purged");
        match result {
            Ok(()) => record
                .space
                .sessions
                .retain(|saved| !session.matches(saved)),
            Err(error) => {
                record.space.sessions.rotate_left(1);
                record.archive.cleanup_error = Some(error.to_string());
                record.archive.retry_after = archive::now_secs() + 60;
            }
        }
        self.changed();
    }

    pub async fn run(
        &mut self,
        mut inbox: mpsc::Receiver<Message>,
        notifications: broadcast::Sender<Notification>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut retry_cleanup_at = Instant::now();
        let mut pane_metadata_sample = tokio::time::interval(Duration::from_millis(500));
        pane_metadata_sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut git_sample = tokio::time::interval(Duration::from_secs(3));
        git_sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut git_pending = false;
        let mut worktree_preparations = JoinSet::new();
        let mut worktree_checkouts = BTreeMap::new();
        let mut failed_worktrees: BTreeMap<String, (PathBuf, PathBuf)> = BTreeMap::new();
        let mut worktree_cleanups = JoinSet::new();
        let mut shutdown_pending = false;
        let mut snapshot_timer =
            tokio::time::interval_at(Instant::now() + SNAPSHOT_INTERVAL, SNAPSHOT_INTERVAL);
        snapshot_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut archive_sample = tokio::time::interval(Duration::from_secs(30));
        archive_sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                message = inbox.recv() => match message {
                    Some(Message::Request(_, Request::SpaceWorktree { cwd, pane }, response)) => {
                        match self.worktree_source(cwd, pane.as_deref()) {
                            Ok(cwd) => {
                                let directory = self.snapshot_path.with_file_name("worktrees");
                                worktree_preparations.spawn(async move {
                                    let prepared = worktree::prepare(&cwd, &directory).await;
                                    (cwd, prepared, pane, response)
                                });
                            }
                            Err(error) => {
                                let _ = response.send(Reply::Error(format!("{error:#}")));
                            }
                        }
                    }
                    Some(Message::Request(_, Request::Key { pane, key }, response))
                        if failed_worktrees.contains_key(&pane) =>
                    {
                        if key.code == "Enter" && key.modifiers == 0 && matches!(key.action, rimuru_protocol::Action::Press)
                            && let Some((cwd, path)) = failed_worktrees.remove(&pane)
                        {
                            if let Ok(space) = self.owner(&pane).map(str::to_owned) {
                                worktree_cleanups.spawn(async move {
                                    let result = worktree::cleanup(&cwd, &path).await;
                                    (space, pane, cwd, path, result)
                                });
                            }
                        }
                        let _ = response.send(Reply::Ok);
                    }
                    Some(Message::Request(client, request, response)) => {
                        let spaces_before = self.spaces.len();
                        let result = self.dispatch(client, request, &notifications)
                            .unwrap_or_else(|error| Reply::Error(format!("{error:#}")));
                        if self.spaces.len() > spaces_before {
                            git_sample.reset_immediately();
                        }
                        let _ = response.send(result);
                    }
                    Some(Message::Disconnected(client)) => {
                        self.copies.remove(&client);
                    }
                    Some(Message::PaneStream(pane, reply)) => {
                        let result = self.terminal_mut(&pane).and_then(|terminal| {
                            ensure!(!terminal.exited(), "pane has no running process");
                            Ok(())
                        }).map(|()| {
                            self.pane_streams.entry(pane)
                                .or_insert_with(|| broadcast::channel(128).0)
                                .subscribe()
                        });
                        let _ = reply.send(result);
                    }
                    Some(Message::Output(id, bytes)) => {
                        if let Some(output) = self.pane_streams.get(&id) {
                            if output.receiver_count() == 0 {
                                self.pane_streams.remove(&id);
                            } else {
                                let _ = output.send(bytes.clone());
                            }
                        }
                        if let Ok(pane) = self.pane_mut(&id) {
                            let previous = pane.shell_generation;
                            let (screen, metadata) = pane.output(&bytes, Some(&notifications));
                            let generation = pane.shell_generation;
                            let mut removed = false;
                            if previous != generation
                                && let Ok(owner) = self.owner(&id).map(str::to_owned)
                                && let Some(space) = self.spaces.get_mut(&owner)
                            {
                                let expired: Vec<_> = space.agents.iter()
                                    .filter(|(_, agent)| agent.parent == id && matches!(agent.owner, AgentOwner::ShellGeneration(old) if old != generation))
                                    .map(|(id, _)| id.clone())
                                    .collect();
                                removed = !expired.is_empty();
                                for agent in expired {
                                    remove_agents(&mut space.agents, &agent);
                                    space.agents.remove(&agent);
                                }
                            }
                            self.notify(screen, metadata || removed);
                        } else if let Ok(agent) = self.agent_mut(&id) {
                            let (screen, metadata) = agent.pane.output(&bytes, None);
                            self.notify(screen, metadata);
                        }
                    }
                    Some(Message::OutputDrained(id)) => {
                        if let Ok(pane) = self.pane_mut(&id) {
                            pane.output_drained = true;
                        } else if let Ok(agent) = self.agent_mut(&id) {
                            agent.pane.output_drained = true;
                            self.changed();
                        }
                    }
                    Some(Message::ArchivedSessionDeleted(id, session, result)) => {
                        self.finish_archive_deletion(&id, &session, result);
                        archive_sample.reset_immediately();
                        if shutdown_pending {
                            self.checkpoint_workspace();
                            break;
                        }
                    }
                    Some(Message::GitRefs(mut refs)) => {
                        git_pending = false;
                        // A scan started before a worktree was created lacks its initial HEAD.
                        for space in self.spaces.values().filter(|space| space.project.worktree.is_some()) {
                            let cwd = &space.project.cwd;
                            if let Some(current) = self.git_refs.get(cwd)
                                && !refs.contains_key(cwd)
                            {
                                refs.insert(cwd.clone(), current.clone());
                            }
                        }
                        let changed = self.git_refs != refs;
                        self.git_refs = refs;
                        self.notify(false, changed);
                    }
                    Some(Message::Shutdown) | None => {
                        if self.deleting.is_some() {
                            shutdown_pending = true;
                        } else {
                            self.checkpoint_workspace();
                            break;
                        }
                    }
                },
                Some(Ok((cwd, prepared, referrer, response))) = worktree_preparations.join_next(), if !worktree_preparations.is_empty() => {
                    match prepared.and_then(|prepared| self.start_worktree(&cwd, prepared, referrer.as_deref())) {
                        Ok((space, pane, path)) => {
                            worktree_checkouts.insert(pane, (cwd, path, response));
                            self.remember_space(&space);
                            let _ = notifications.send(Notification::Select { space, tab: None, pane: None });
                        }
                        Err(error) => {
                            let _ = response.send(Reply::Error(format!("{error:#}")));
                        }
                    }
                }
                Some(Ok((space, pane, cwd, path, result))) = worktree_cleanups.join_next(), if !worktree_cleanups.is_empty() => {
                    match result {
                        Ok(()) => {
                            if self.spaces.contains_key(&space) {
                                let _ = self.close_space(&space);
                            }
                        }
                        Err(error) => {
                            if let Ok(terminal) = self.pane_mut(&pane) {
                                let message = format!("Cleanup failed: {}. Press Enter to retry.", label(&error.to_string()));
                                terminal.output(format!("\r\n{message}\r\n").as_bytes(), None);
                                failed_worktrees.insert(pane, (cwd, path));
                                self.notify(true, false);
                            }
                        }
                    }
                }
                _ = snapshot_timer.tick(), if !shutdown_pending => {
                    self.checkpoint_workspace();
                }
                _ = archive_sample.tick(), if !shutdown_pending => {
                    self.cleanup_archives();
                }
                _ = git_sample.tick(), if !git_pending => {
                    let directories: BTreeSet<_> = self.spaces.values()
                        .flat_map(|space| {
                            std::iter::once(space.project.cwd.clone())
                                .chain(space.panes.values().map(|pane| PathBuf::from(&pane.info.cwd)))
                        })
                        .collect();
                    if !directories.is_empty() {
                        git_pending = true;
                        let messages = self.runtime.messages.clone();
                        tokio::task::spawn_blocking(move || {
                            let refs = directories.into_iter().map(|path| {
                                let reference = git_ref(&path);
                                (path, reference)
                            }).collect();
                            let _ = messages.blocking_send(Message::GitRefs(refs));
                        });
                    }
                }
                _ = pane_metadata_sample.tick() => {
                    let mut changed = false;
                    let mut cwd_changed = false;
                    for space in self.spaces.values_mut() {
                        for pane in space.panes.values_mut().filter(|pane| pane.info.builtin.is_none()) {
                            changed |= pane.refresh_foreground_program();
                            cwd_changed |= pane.refresh_current_dir();
                        }
                    }
                    let mut checked = BTreeMap::new();
                    for space in self.spaces.values_mut() {
                        let expired: Vec<_> = space.agents.iter()
                            .filter_map(|(id, agent)| {
                                let AgentOwner::Process(process) = agent.owner else { return None };
                                (*checked.entry(process).or_insert_with(|| process.exited())).then(|| id.clone())
                            }).collect();
                        changed |= !expired.is_empty();
                        for id in expired {
                            remove_agents(&mut space.agents, &id);
                            space.agents.remove(&id);
                        }
                    }
                    if cwd_changed {
                        git_sample.reset_immediately();
                    }
                    for space in self.spaces.values_mut() {
                        space.observe_sessions();
                    }
                    self.notify(false, changed || cwd_changed);
                }
                _ = tick.tick() => {
                    let mut screen = false;
                    let mut metadata = false;
                    let mut exited = Vec::new();
                    let mut failed_children = Vec::new();
                    let cleanup_due = Instant::now() >= retry_cleanup_at;
                    for pane in self.spaces.values_mut().flat_map(|space| space.panes.values_mut()) {
                        if pane.info.builtin.is_some() {
                            continue;
                        }
                        let (screen_changed, status_changed) = pane.tick();
                        screen |= screen_changed;
                        metadata |= status_changed;
                        if cleanup_due && pane.exited() && !pane.is_recovery_notice() && !pane.retain_on_exit
                            && (!pane.resuming || pane.output_drained)
                        {
                            exited.push(pane.info.id.clone());
                        }
                    }
                    for (space_id, space) in &mut self.spaces {
                        let mut ended = Vec::new();
                        for (id, agent) in &mut space.agents {
                            let (screen_changed, changed) = agent.pane.tick();
                            screen |= screen_changed;
                            metadata |= changed;
                            if agent.pane.resume_failed() {
                                if cleanup_due {
                                    failed_children.push((space_id.clone(), id.clone()));
                                }
                            } else if agent.pane.exited()
                                && !agent.recovery_failed
                                && !agent.descendants_reaped
                                && (!agent.pane.resuming || agent.pane.output_drained)
                            {
                                agent.descendants_reaped = true;
                                ended.push(id.clone());
                            }
                        }
                        for id in ended {
                            let count = space.agents.len();
                            remove_agents(&mut space.agents, &id);
                            metadata |= count != space.agents.len();
                        }
                    }
                    let dismissed: Vec<_> = failed_worktrees.keys()
                        .filter(|pane| self.owner(pane).is_err()).cloned().collect();
                    for pane in dismissed {
                        let (cwd, path) = failed_worktrees.remove(&pane).expect("failed worktree");
                        worktree_cleanups.spawn(async move {
                            let result = worktree::cleanup(&cwd, &path).await;
                            (String::new(), pane, cwd, path, result)
                        });
                    }
                    let finished: Vec<_> = worktree_checkouts.keys().filter(|id| {
                        let terminal = self.owner(id).ok().and_then(|space| self.spaces[space].panes.get(*id));
                        terminal.is_none_or(|pane| pane.exited() && pane.output_drained)
                    }).cloned().collect();
                    for pane in finished {
                        let (cwd, path, response) = worktree_checkouts.remove(&pane).expect("pending worktree");
                        let reply = match self.finish_worktree(&pane, &path) {
                            Ok(space) => {
                                git_sample.reset_immediately();
                                Reply::Id(space)
                            }
                            Err(error) => {
                                if let Ok(terminal) = self.pane_mut(&pane) {
                                    terminal.info.foreground_failed = true;
                                    terminal.info.foreground_running = false;
                                    terminal.output(
                                        b"\r\nWorktree setup failed. Press Enter to clean up and close this Space.\r\n",
                                        None,
                                    );
                                    failed_worktrees.insert(pane.clone(), (cwd, path));
                                    screen = true;
                                } else {
                                    worktree_cleanups.spawn(async move {
                                        let result = worktree::cleanup(&cwd, &path).await;
                                        (String::new(), pane, cwd, path, result)
                                    });
                                }
                                Reply::Error(format!("{error:#}"))
                            }
                        };
                        let _ = response.send(reply);
                        metadata = true;
                    }
                    for pane in exited {
                        if let Err(error) = self.cleanup_exited_pane(&pane) {
                            eprintln!("ru daemon: could not close exited pane {pane}: {error:#}");
                            retry_cleanup_at = Instant::now() + Duration::from_secs(1);
                        } else {
                            metadata = true;
                        }
                    }
                    for (space, child) in failed_children {
                        if let Err(error) = self.cleanup_failed_child(&space, &child) {
                            eprintln!("ru daemon: could not recover exited child pane {child}: {error:#}");
                            retry_cleanup_at = Instant::now() + Duration::from_secs(1);
                        } else {
                            metadata = true;
                        }
                    }
                    if !self.pane_streams.is_empty() {
                        self.pane_streams.retain(|id, output| {
                            output.receiver_count() != 0 && self.spaces.values().any(|space| {
                                space.panes.get(id).or_else(|| space.agents.get(id).map(|agent| &agent.pane))
                                    .is_some_and(|pane| !pane.exited())
                            })
                        });
                    }
                    self.notify(screen, metadata);
                }
            }
        }
    }

    fn dispatch(
        &mut self,
        client: u64,
        request: Request,
        notifications: &broadcast::Sender<Notification>,
    ) -> Result<Reply> {
        let target = match &request {
            Request::AgentSend { agent, .. } | Request::AgentWait { agent } => Some(agent),
            Request::AgentBindSession { pane, .. } => Some(pane),
            Request::AgentSpawn { parent, .. } => Some(parent),
            _ => None,
        };
        if let Some(id) = target
            && let Ok(agent) = self.agent_mut(id)
        {
            let exited = agent.pane.poll_exit();
            let failure = agent.abnormal_exit().map(ToString::to_string);
            if exited {
                self.changed();
            }
            if let Some(failure) = failure {
                anyhow::bail!(
                    "Agent {id} exited unexpectedly ({failure}). Inspect its output with ru agent read {id}."
                );
            }
        }
        let response = match request {
            Request::SpaceArchives => Reply::ArchivedSpaces(
                self.archived_spaces()
                    .into_iter()
                    .map(|(id, record)| ArchivedSpaceInfo {
                        id: id.clone(),
                        name: record.archive.name.clone(),
                        cwd: record.space.project.cwd.to_string_lossy().into_owned(),
                        worktree: record.space.project.worktree.clone(),
                        archived_at: record.archive.archived_at,
                        expires_at: record.archive.expires_at,
                        purging: record.archive.purging,
                        pending_sessions: record.space.sessions.len(),
                        cleanup_error: record.archive.cleanup_error.clone(),
                    })
                    .collect(),
            ),
            Request::SpaceArchive { space } => {
                let id = self.resolve(space)?;
                self.archive_space(&id)?;
                Reply::Id(id)
            }
            Request::SpaceUnarchive { space } => {
                self.unarchive_space(&space)?;
                Reply::Id(space)
            }
            Request::SpaceDeleteArchive { space } => {
                self.delete_archive(&space)?;
                Reply::Ok
            }
            Request::Current { pane } => Reply::Current(self.terminal_context(pane)?),
            Request::ActiveSpace => Reply::ActiveSpace(self.workspace.active_space.clone()),
            Request::RecentSpaces => Reply::RecentSpaces(self.workspace.recent_spaces.clone()),
            Request::RememberSpace { space } => {
                if self.spaces.contains_key(&space) {
                    self.remember_space(&space);
                }
                Reply::Ok
            }
            Request::Spaces => Reply::Spaces(
                IdKind::Space
                    .ordered(&self.spaces)
                    .into_iter()
                    .map(|(id, space)| SpaceInfo {
                        id: id.clone(),
                        name: space.display_name().into(),
                        auto_name: space.project.name.is_none(),
                        cwd: space.project.cwd.to_string_lossy().into_owned(),
                        worktree: space.project.worktree.clone(),
                        creating_worktree: space
                            .panes
                            .values()
                            .any(|pane| pane.retain_on_exit && !pane.exited()),
                        git_ref: self.git_refs.get(&space.project.cwd).cloned().flatten(),
                        layout: space.layout.clone(),
                        layout_rev: space.layout_rev,
                        tab_history: space.tab_history.clone(),
                        panes: IdKind::Pane
                            .ordered(&space.panes)
                            .into_iter()
                            .map(|(_, pane)| self.pane_info(pane))
                            .collect(),
                        agents: IdKind::Pane
                            .ordered(&space.agents)
                            .into_iter()
                            .map(|(id, agent)| ChildAgent {
                                id: id.clone(),
                                parent: agent.parent.clone(),
                                name: agent.name.clone(),
                                status: agent.status(),
                                exited: agent.exited(),
                                agent_app: agent
                                    .pane
                                    .info
                                    .agent_app
                                    .clone()
                                    .or_else(|| agent.pane.recovery.harness.clone()),
                                session_id: agent.pane.info.session_id.clone(),
                            })
                            .collect(),
                    })
                    .collect(),
            ),
            Request::SpaceNew { cwd, name } => {
                Reply::Id(self.new_space(Path::new(&cwd), name, None)?)
            }
            Request::SpaceNewFollow { space, pane } => {
                let source = space.as_deref().and_then(|id| self.spaces.get(id));
                let focused = source.and_then(|space| space.panes.get(pane.as_deref()?));
                let cwd = focused
                    .and_then(Pane::current_dir)
                    .filter(|path| path.is_dir())
                    .or_else(|| {
                        source
                            .map(|space| space.project.cwd.clone())
                            .filter(|path| path.is_dir())
                    })
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .filter(|path| path.is_dir())
                    });
                let cwd = match cwd {
                    Some(path) => path,
                    None => std::env::current_dir()?,
                };
                let referrer = focused.map(|pane| pane.info.id.clone());
                Reply::Id(self.new_space(&cwd, None, referrer.as_deref())?)
            }
            Request::SpaceRename { space, name } => {
                let name = (!name.trim().is_empty())
                    .then(|| checked_label(&name))
                    .transpose()?;
                self.space_mut(&space)?.project.name = name;
                self.changed();
                Reply::Ok
            }
            Request::SpaceClose { space } => {
                self.close_space(&space)?;
                Reply::Ok
            }
            Request::RememberTabs { space, history } => {
                if let Some(space) = self.spaces.get_mut(&space)
                    && let Some(history) = valid_tab_history(&space.layout, history)
                {
                    space.tab_history = Some(history);
                }
                Reply::Ok
            }
            Request::PaneNew {
                space,
                cwd,
                follow_pane,
                referrer_pane,
                cmd,
                status_title,
                tool,
                split,
            } => {
                let space = if let Some((target, _)) = &split {
                    let owner = self.owner(target)?;
                    ensure!(
                        space.as_deref().is_none_or(|id| id == owner),
                        "split target belongs to another Space"
                    );
                    owner.to_owned()
                } else {
                    self.resolve(space)?
                };
                let followed = follow_pane
                    .as_deref()
                    .and_then(|pane| self.spaces.get(&space)?.panes.get(pane))
                    .and_then(Pane::current_dir)
                    .filter(|path| path.is_dir());
                let cwd = cwd.as_deref().map(Path::new).or(followed.as_deref());
                Reply::Id(
                    self.new_pane(
                        &space,
                        cwd,
                        cmd.as_deref(),
                        split,
                        referrer_pane.as_deref().or(follow_pane.as_deref()),
                        PanePresentation {
                            status_title: status_title
                                .as_deref()
                                .filter(|title| !title.is_empty())
                                .map(checked_label)
                                .transpose()?,
                            tool,
                            ..Default::default()
                        },
                    )?,
                )
            }
            Request::PaneTitle { pane, title } => {
                let title = title
                    .as_deref()
                    .filter(|title| !title.is_empty())
                    .map(checked_label)
                    .transpose()?;
                self.terminal_mut(&pane)?.info.presentation.status_title = title;
                self.changed();
                Reply::Ok
            }
            Request::PaneTool { pane, tool } => {
                self.terminal_mut(&pane)?.info.presentation.tool = tool;
                self.changed();
                Reply::Ok
            }
            Request::PanePointer { pane, passthrough } => {
                self.terminal_mut(&pane)?
                    .info
                    .presentation
                    .mouse_passthrough = passthrough;
                self.changed();
                Reply::Ok
            }
            Request::PanePrefix { pane, passthrough } => {
                self.terminal_mut(&pane)?
                    .info
                    .presentation
                    .prefix_passthrough = passthrough;
                self.changed();
                Reply::Ok
            }
            Request::PaneKittyGraphics { pane, enabled } => {
                self.terminal_mut(&pane)?.info.presentation.kitty_graphics = enabled;
                self.changed();
                Reply::Ok
            }
            Request::PaneMove {
                pane,
                target,
                direction,
            } => {
                ensure!(pane != target, "cannot move a pane next to itself");
                let space = self.owner(&pane)?.to_owned();
                self.edit_layout(&space, None, |layout| {
                    ensure!(
                        layout.root_contains(&target),
                        "target pane must be in the same Space"
                    );
                    layout.remove_pane(&pane);
                    ensure!(
                        layout.root.split(&target, &pane, direction),
                        "target is absent from the layout"
                    );
                    Ok(())
                })?;
                Reply::Ok
            }
            Request::PaneResize {
                pane,
                axis,
                percent,
            } => {
                let owner = self.owner(&pane)?.to_owned();
                self.edit_layout(&owner, None, |layout| {
                    layout.resize_pane(&pane, axis, percent)
                })?;
                Reply::Ok
            }
            Request::PaneInfo { pane } => {
                let context = self.terminal_context(pane.clone())?;
                let space = self.space(&context.space)?;
                let pane = space
                    .panes
                    .get(&pane)
                    .or_else(|| space.agents.get(&pane).map(|agent| &agent.pane))
                    .context("unknown pane")?;
                Reply::PaneDetails {
                    pane: self.pane_info(pane),
                    size: pane.info.builtin.is_none().then_some(pane.size),
                }
            }
            Request::Select { space, tab, pane } => {
                let (space, tab) = if let Some(pane) = &pane {
                    let space = self.owner(pane)?.to_owned();
                    let tab = self
                        .space(&space)?
                        .layout
                        .tab_for_pane(pane)
                        .map(str::to_owned);
                    (space, tab)
                } else {
                    (self.resolve_location(space, tab.as_deref())?, tab)
                };
                notifications
                    .send(Notification::Select { space, tab, pane })
                    .map_err(|_| anyhow::anyhow!("no Rimuru TUI is attached"))?;
                Reply::Ok
            }
            Request::TabNew {
                space,
                referrer,
                cwd,
                cmd,
                name,
            } => {
                let space = self.resolve(space)?;
                let cwd = cwd.as_deref().map(PathBuf::from).or_else(|| {
                    self.space(&space)
                        .ok()?
                        .panes
                        .get(referrer.as_deref()?)?
                        .current_dir()
                });
                let name = name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .map(checked_label)
                    .transpose()?;
                let pane = self.new_pane(
                    &space,
                    cwd.as_deref(),
                    cmd.as_deref(),
                    None,
                    referrer.as_deref(),
                    PanePresentation::default(),
                )?;
                let tab = self
                    .space(&space)?
                    .layout
                    .tab_for_pane(&pane)
                    .context("new pane has no tab")?
                    .to_owned();
                if name.is_some() {
                    self.edit_layout(&space, None, |layout| layout.rename_tab(&tab, name))?;
                }
                Reply::Id(tab)
            }
            Request::TabClose { space, tab } => {
                let space = self.resolve_location(space, Some(&tab))?;
                self.close_tab(&space, &tab)?;
                Reply::Ok
            }
            Request::TabMove {
                space,
                tab,
                position,
            } => {
                let space = self.resolve_location(space, Some(&tab))?;
                self.edit_layout(&space, None, |layout| layout.move_tab(&tab, position))?;
                Reply::Ok
            }
            Request::BuiltinOpen { source, view } => Reply::Id(self.open_builtin(&source, view)?),
            Request::TabList { space, tab } => {
                let id = self.resolve_location(space, tab.as_deref())?;
                let layout = &self.space(&id)?.layout;
                let tabs = layout
                    .tabs()
                    .enumerate()
                    .map(|(index, (tab, title, root))| {
                        let mut panes = Vec::new();
                        root.pane_ids(&mut panes);
                        TabInfo {
                            id: tab.into(),
                            space: id.clone(),
                            name: title.map_or_else(|| format!("Tab {}", index + 1), str::to_owned),
                            panes: panes.into_iter().map(str::to_owned).collect(),
                        }
                    })
                    .collect();
                Reply::Tabs(tabs)
            }
            Request::PaneList {
                space,
                tab,
                include_agents,
            } => {
                let id = self.resolve_location(space, tab.as_deref())?;
                let space = self.space(&id)?;
                let matches_tab = |pane: &str| {
                    tab.as_deref()
                        .is_none_or(|tab| space.layout.tab_for_pane(pane) == Some(tab))
                };
                let mut panes: Vec<_> = IdKind::Pane
                    .ordered(&space.panes)
                    .into_iter()
                    .filter(|(id, _)| matches_tab(id))
                    .map(|(_, pane)| self.pane_info(pane))
                    .collect();
                if include_agents {
                    panes.extend(
                        IdKind::Pane
                            .ordered(&space.agents)
                            .into_iter()
                            .filter(|(id, _)| matches_tab(space.root_pane(id)))
                            .map(|(_, agent)| self.pane_info(&agent.pane)),
                    );
                }
                Reply::Panes(panes)
            }
            Request::AgentBindSession {
                pane,
                session_id,
                harness,
            } => {
                ensure!(
                    !session_id.is_empty()
                        && session_id.len() <= 256
                        && !session_id
                            .chars()
                            .any(|ch| ch.is_control() || ch.is_whitespace()),
                    "expected a native session ID without whitespace (up to 256 bytes)"
                );
                let harness = harness
                    .as_deref()
                    .map(|name| {
                        rimuru_harness::find(name)
                            .map(|h| h.program)
                            .with_context(|| format!("unsupported harness {name:?}"))
                    })
                    .transpose()?;
                ensure!(
                    !self
                        .deleting
                        .as_ref()
                        .is_some_and(|session| session.id == session_id
                            && harness
                                .is_none_or(|harness| session.harness.as_deref() == Some(harness))),
                    "this session is being deleted from an expired archive"
                );
                let owner = self
                    .spaces
                    .iter()
                    .find(|(_, space)| {
                        space.panes.contains_key(&pane) || space.agents.contains_key(&pane)
                    })
                    .map(|(id, _)| id.clone())
                    .context("terminal has no owning Space")?;
                let pane = self.terminal_mut(&pane)?;
                ensure!(!pane.exited(), "terminal has exited");
                pane.record_binding(session_id, harness);
                self.space_mut(&owner)?.observe_sessions();
                self.changed();
                Reply::Ok
            }
            Request::AgentSpawn {
                parent,
                name,
                cwd,
                argv,
            } => Reply::Id(self.spawn_agent(&parent, name, cwd.as_deref(), &argv)?),
            Request::AgentSend { agent, text } => {
                let agent = self.agent_mut(&agent)?;
                ensure!(
                    !agent.recovery_failed || agent.pane.info.agent_status.is_some(),
                    "the agent could not be restored; inspect its pane for details"
                );
                ensure!(!agent.pane.exited(), "the agent has exited");
                ensure!(!text.trim().is_empty(), "prompt is empty");
                if agent.pane.info.agent_status.is_none() && agent.pane.turn.is_none() {
                    return Ok(Reply::AgentPending);
                }
                ensure!(
                    matches!(
                        agent.pane.info.agent_status,
                        Some(Status::Idle | Status::Done | Status::Blocked)
                    ),
                    "agent is not ready for a prompt"
                );
                ensure!(
                    !matches!(
                        agent.pane.turn,
                        Some(AgentTurn::Submitted | AgentTurn::Working)
                    ),
                    "agent already has a pending turn"
                );
                let mut input = agent.pane.vt.paste(text)?;
                input.push(b'\r');
                agent.pane.send(input)?;
                agent.pane.turn = Some(AgentTurn::Submitted);
                agent.result_read = false;
                self.changed();
                Reply::Ok
            }
            Request::AgentWait { agent } => {
                let agent = self.agent_mut(&agent)?;
                if agent.exited() && !agent.recovery_failed {
                    Reply::Text("exited".into())
                } else {
                    let status = match agent.pane.turn {
                        Some(AgentTurn::Submitted | AgentTurn::Working) => None,
                        Some(AgentTurn::Settled(status)) => Some(status),
                        None => agent.reported_status(),
                    };
                    match status {
                        None | Some(Status::Working) => Reply::AgentPending,
                        Some(status) => Reply::Text(
                            match status {
                                Status::Idle => "idle",
                                Status::Done => "done",
                                Status::Blocked => "blocked",
                                Status::Error => "error",
                                Status::Working => unreachable!(),
                            }
                            .into(),
                        ),
                    }
                }
            }
            Request::AgentRead { agent, lines } => {
                let agent = self.agent_mut(&agent)?;
                let text = agent.pane.vt.capture_text(lines.min(10_000))?;
                if matches!(agent.pane.turn, Some(AgentTurn::Settled(Status::Done)))
                    && !agent.result_read
                {
                    agent.result_read = true;
                    self.changed();
                }
                Reply::Text(text)
            }
            Request::AgentClose { agent } => {
                let space = self
                    .spaces
                    .values_mut()
                    .find(|space| space.agents.contains_key(&agent))
                    .with_context(|| format!("unknown agent {agent:?}"))?;
                remove_agents(&mut space.agents, &agent);
                space.agents.remove(&agent);
                self.changed();
                Reply::Ok
            }
            Request::PaneKill { pane } => {
                self.close_pane(&pane)?;
                Reply::Ok
            }
            Request::Capture { pane, lines } => {
                Reply::Text(self.pane_mut(&pane)?.vt.capture_text(lines.min(10_000))?)
            }
            Request::Send {
                pane,
                text,
                enter,
                mode,
                require_agent,
            } => {
                let pane = if require_agent {
                    let pane = self.pane_mut(&pane)?;
                    ensure!(
                        pane.info.agent_status.is_some(),
                        "input requires a detected agent in the target pane"
                    );
                    pane
                } else {
                    self.terminal_mut(&pane)?
                };
                let mut input = match mode {
                    SendMode::Raw => text.into_bytes(),
                    SendMode::Paste | SendMode::BracketedPaste => {
                        ensure!(text.len() <= 1024 * 1024, "paste exceeds 1 MiB");
                        ensure!(
                            !text
                                .chars()
                                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
                            "paste contains unsupported control characters"
                        );
                        if mode == SendMode::BracketedPaste {
                            ensure!(
                                pane.vt.bracketed_paste()?,
                                "target pane has not enabled bracketed paste"
                            );
                        }
                        pane.vt.paste(text)?
                    }
                };
                if enter {
                    input.push(b'\r');
                }
                pane.send(input)?;
                Reply::Ok
            }
            Request::Paste { pane, text } => {
                let pane = self.terminal_mut(&pane)?;
                pane.send(pane.vt.paste(text)?)?;
                Reply::Ok
            }
            Request::Key { pane, key } => {
                let pane = self.terminal_mut(&pane)?;
                let bytes = pane.vt.key(key)?;
                if !bytes.is_empty() {
                    pane.send(bytes)?;
                    if pane.vt.follow_output()? {
                        pane.rev += 1;
                        self.notify(true, false);
                    }
                }
                Reply::Ok
            }
            Request::Focus { pane, focused } => {
                let pane = self.terminal_mut(&pane)?;
                pane.send(pane.vt.focus(focused)?.to_vec())?;
                Reply::Ok
            }
            Request::Mouse { pane, mouse } => {
                let pane = self.terminal_mut(&pane)?;
                let scroll = matches!(
                    mouse.action,
                    MouseAction::ScrollUp | MouseAction::ScrollDown
                );
                let bytes = pane.vt.mouse(mouse)?;
                if !bytes.is_empty() {
                    pane.send(bytes)?;
                    Reply::Ok
                } else if scroll {
                    pane.rev += 1;
                    self.notify(true, false);
                    Reply::Ok
                } else {
                    Reply::MouseIgnored
                }
            }
            Request::Scroll { pane, lines } => {
                let pane = self.terminal_mut(&pane)?;
                pane.vt.scroll(lines);
                pane.rev += 1;
                self.notify(true, false);
                Reply::Ok
            }
            Request::CopyStart {
                pane,
                page_up,
                inspect,
            } => {
                let mut copy = self.terminal_mut(&pane)?.freeze()?;
                let mut frame = copy.frame()?;
                if page_up {
                    copy.vt.scroll(-i32::from(frame.size.rows));
                    frame = copy.frame()?;
                }
                let reply = if inspect {
                    Reply::PaneInspection(copy.inspect(frame)?)
                } else {
                    Reply::Frame(frame)
                };
                self.copies.entry(client).or_default().insert(pane, copy);
                reply
            }
            Request::InspectPane { pane, scroll, size } => {
                let copy = self
                    .copies
                    .get_mut(&client)
                    .and_then(|copies| copies.get_mut(&pane))
                    .context("frozen source pane is unavailable")?;
                if let Some(size) = size {
                    copy.resize(size)?;
                }
                if scroll != 0 {
                    copy.vt.scroll(scroll);
                }
                let frame = copy.frame()?;
                Reply::PaneInspection(copy.inspect(frame)?)
            }
            Request::CopyEnd { pane } => {
                if let Some(copies) = self.copies.get_mut(&client) {
                    copies.remove(&pane);
                }
                Reply::Ok
            }
            Request::CopyImage {
                pane,
                id,
                generation,
            } => {
                let copy = self
                    .copies
                    .get(&client)
                    .and_then(|copies| copies.get(&pane))
                    .context("frozen source pane is unavailable")?;
                Reply::Image(copy.vt.image(id, generation)?)
            }
            Request::CopySelection {
                pane,
                start,
                end,
                rectangular,
            } => {
                let terminal: &dyn TerminalEmulator = match self
                    .copies
                    .get(&client)
                    .and_then(|copies| copies.get(&pane))
                {
                    Some(copy) => &copy.vt,
                    _ => self.terminal_mut(&pane)?.vt.as_ref(),
                };
                Reply::Text(terminal.copy_selection(start, end, rectangular)?)
            }
            Request::Frame { pane, size, known } => {
                match self.frame(FrameQuery { pane, size, known }, false)? {
                    Some(FrameUpdate::Full(frame)) => Reply::Frame(frame),
                    None => Reply::Ok,
                    _ => unreachable!("single frame requests only accept full frames"),
                }
            }
            Request::Frames { panes } => {
                ensure!(panes.len() <= 128, "too many pane frames requested");
                let mut updates = Vec::new();
                for query in panes {
                    let id = query.pane.clone();
                    if self.terminal_mut(&id).is_err() {
                        updates.push(FrameUpdate::Missing(id));
                        continue;
                    }
                    match self.frame(query, true) {
                        Ok(Some(update)) => updates.push(update),
                        Ok(None) => {}
                        Err(error) => updates.push(FrameUpdate::Unavailable {
                            pane: id,
                            error: error.to_string(),
                        }),
                    }
                }
                Reply::Frames(updates)
            }
            Request::Image {
                pane,
                id,
                generation,
            } => Reply::Image(self.terminal_mut(&pane)?.vt.image(id, generation)?),
            Request::TabRename {
                space,
                tab,
                name,
                expected_rev,
            } => {
                let space = self.resolve_location(space, Some(&tab))?;
                self.edit_layout(&space, expected_rev, |layout| layout.rename_tab(&tab, name))?;
                Reply::Ok
            }
            Request::TabSwap {
                space,
                first,
                second,
                expected_rev,
            } => {
                let space = self.resolve_location(space, Some(&first))?;
                self.edit_layout(&space, expected_rev, |layout| {
                    layout.swap_tabs(&first, &second)
                })?;
                Reply::Ok
            }
            Request::PaneSwap {
                space,
                first,
                second,
                expected_rev,
            } => {
                let owner = self.owner(&first)?;
                ensure!(
                    space.as_deref().is_none_or(|id| id == owner),
                    "pane belongs to another Space"
                );
                let space = owner.to_owned();
                self.edit_layout(&space, expected_rev, |layout| {
                    ensure!(
                        layout.root_contains(&first) && layout.root_contains(&second),
                        "both panes must be visible in this Space"
                    );
                    layout.root.swap_panes(&first, &second);
                    Ok(())
                })?;
                Reply::Ok
            }
            Request::SplitResize {
                space,
                tab,
                path,
                percentages,
                expected_rev,
            } => {
                self.edit_layout(&space, Some(expected_rev), |layout| {
                    layout.resize_split(&tab, &path, &percentages)
                })?;
                Reply::Ok
            }
            Request::SpaceWorktree { .. } => unreachable!("handled by the async worktree worker"),
            Request::PaneStream { .. }
            | Request::Subscribe
            | Request::SubscribeUpdates
            | Request::SubscribeNotifications
            | Request::Shutdown => {
                unreachable!("handled at IPC connection")
            }
        };
        Ok(response)
    }

    fn resolve(&self, space: Option<String>) -> Result<String> {
        match space {
            Some(id) => {
                self.space(&id)?;
                Ok(id)
            }
            None if self.spaces.len() == 1 => {
                Ok(self.spaces.keys().next().expect("one space").clone())
            }
            None if self.spaces.is_empty() => {
                anyhow::bail!("no Spaces yet; create one with ru space new")
            }
            None => anyhow::bail!("select a Space with --space or RIMURU_SPACE"),
        }
    }

    fn resolve_location(&self, space: Option<String>, tab: Option<&str>) -> Result<String> {
        let Some(tab) = tab else {
            return self.resolve(space);
        };
        let mut matches = self.spaces.iter().filter(|(id, item)| {
            space.as_ref().is_none_or(|space| space == *id)
                && item.layout.tabs().any(|(id, _, _)| id == tab)
        });
        let (id, _) = matches
            .next()
            .with_context(|| format!("unknown Tab {tab:?}"))?;
        ensure!(
            matches.next().is_none(),
            "Tab {tab:?} exists in more than one Space; specify --space"
        );
        Ok(id.clone())
    }

    fn space(&self, id: &str) -> Result<&Space> {
        self.spaces
            .get(id)
            .with_context(|| format!("unknown Space {id:?}"))
    }

    fn space_mut(&mut self, id: &str) -> Result<&mut Space> {
        self.spaces
            .get_mut(id)
            .with_context(|| format!("unknown Space {id:?}"))
    }

    fn terminal_context(&self, pane: String) -> Result<TerminalContext> {
        let (id, space, terminal) = self
            .spaces
            .iter()
            .find_map(|(id, space)| {
                let terminal = space
                    .panes
                    .get(&pane)
                    .or_else(|| space.agents.get(&pane).map(|agent| &agent.pane))?;
                Some((id, space, terminal))
            })
            .with_context(|| format!("unknown terminal {pane:?}"))?;
        let tab = space
            .layout
            .tab_for_pane(space.root_pane(&pane))
            .context("terminal has no tab in its Space")?;
        Ok(TerminalContext {
            tab: tab.into(),
            space: id.clone(),
            session_id: terminal.info.session_id.clone(),
            pane,
        })
    }

    fn owner(&self, pane: &str) -> Result<&str> {
        self.spaces
            .iter()
            .find(|(_, space)| space.panes.contains_key(pane))
            .map(|(id, _)| id.as_str())
            .with_context(|| format!("unknown pane {pane:?}"))
    }

    fn pane_mut(&mut self, pane: &str) -> Result<&mut Pane> {
        let owner = self.owner(pane)?.to_owned();
        Ok(self
            .space_mut(&owner)?
            .panes
            .get_mut(pane)
            .expect("pane's owner exists"))
    }

    fn terminal_mut(&mut self, id: &str) -> Result<&mut Pane> {
        self.spaces
            .values_mut()
            .find_map(|space| {
                space
                    .panes
                    .get_mut(id)
                    .or_else(|| space.agents.get_mut(id).map(|agent| &mut agent.pane))
            })
            .with_context(|| format!("unknown terminal {id:?}"))
    }

    fn agent_mut(&mut self, id: &str) -> Result<&mut Agent> {
        self.spaces
            .values_mut()
            .find_map(|space| space.agents.get_mut(id))
            .with_context(|| format!("unknown agent {id:?}"))
    }

    fn spawn_agent(
        &mut self,
        parent: &str,
        name: Option<String>,
        cwd: Option<&str>,
        argv: &[String],
    ) -> Result<String> {
        let program = argv
            .first()
            .filter(|program| !program.is_empty())
            .context("missing agent program")?;
        let name = checked_label(name.as_deref().unwrap_or_else(|| {
            Path::new(program)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(program)
        }))?;
        let (space_id, space, source) = self
            .spaces
            .iter()
            .find_map(|(id, space)| {
                let source = space
                    .panes
                    .get(parent)
                    .or_else(|| space.agents.get(parent).map(|agent| &agent.pane))?;
                Some((id, space, source))
            })
            .with_context(|| format!("unknown parent {parent:?}"))?;
        ensure!(!source.exited(), "parent has exited");
        let owner = if space.panes.contains_key(parent) {
            source.foreground_agent_process().map_or(
                AgentOwner::ShellGeneration(source.shell_generation),
                AgentOwner::Process,
            )
        } else {
            AgentOwner::Pane
        };
        ensure!(
            space.agents.len() < 64,
            "this Space already has 64 child agents"
        );
        let cwd = match cwd {
            Some(cwd) => directory(&space.project.cwd.join(cwd))?,
            None => source
                .current_dir()
                .filter(|path| path.is_dir())
                .unwrap_or_else(|| space.project.cwd.clone()),
        };
        let space_id = space_id.clone();
        let space_dir = space.project.cwd.clone();
        let id = self.next_id(IdKind::Pane)?;
        let pane = Pane::spawn(
            id.clone(),
            &space_id,
            &space_dir,
            &cwd,
            Launch::Agent(argv, parent),
            &self.socket,
            &self.runtime,
        )?;
        self.space_mut(&space_id)?.agents.insert(
            id.clone(),
            Agent {
                pane,
                parent: parent.into(),
                owner,
                name,
                result_read: false,
                recovery_failed: false,
                descendants_reaped: false,
            },
        );
        self.changed();
        Ok(id)
    }

    fn next_id(&mut self, kind: IdKind) -> Result<String> {
        kind.allocate(&mut self.workspace.ids)
    }

    fn worktree_source(&mut self, cwd: Option<String>, pane: Option<&str>) -> Result<PathBuf> {
        match (cwd, pane) {
            (Some(cwd), None) => Ok(PathBuf::from(cwd)),
            (None, Some(pane)) => {
                let terminal = self.terminal_mut(pane)?;
                Ok(terminal
                    .foreground_dir()
                    .map(PathBuf::from)
                    .or_else(|| terminal.current_dir())
                    .unwrap_or_else(|| PathBuf::from(&terminal.info.cwd)))
            }
            _ => anyhow::bail!("Select a working directory or a pane to create a worktree"),
        }
    }

    fn start_worktree(
        &mut self,
        cwd: &Path,
        prepared: worktree::PreparedWorktree,
        referrer: Option<&str>,
    ) -> Result<(String, String, PathBuf)> {
        let cwd = directory(cwd)?;
        let space = self.open_space(
            Project {
                cwd,
                name: None,
                worktree: Some(prepared.info),
            },
            Launch::Worktree(prepared.directory.path(), referrer),
        )?;
        let pane = self.space(&space)?.panes.keys().next().unwrap().clone();
        Ok((space, pane, prepared.directory.keep()))
    }

    fn finish_worktree(&mut self, pane: &str, path: &Path) -> Result<String> {
        let id = self.owner(pane)?.to_owned();
        let exit = self.space(&id)?.panes[pane]
            .process_exit
            .as_ref()
            .context("Git is still running")?;
        ensure!(
            exit.success(),
            "Git worktree checkout failed ({exit}); see Space {id}, pane {pane}"
        );
        let checkout_tab = self
            .space(&id)?
            .layout
            .tab_for_pane(pane)
            .context("missing worktree checkout tab")?
            .to_owned();
        let cwd = directory(path)?;
        let source = std::mem::replace(&mut self.space_mut(&id)?.project.cwd, cwd.clone());
        if let Err(error) = self.new_pane(&id, None, None, None, None, PanePresentation::default())
        {
            self.space_mut(&id)?.project.cwd = source;
            return Err(error).with_context(|| {
                format!(
                    "Worktree created at {}, but opening its tab failed",
                    cwd.display()
                )
            });
        }
        self.close_tab(&id, &checkout_tab)?;
        self.git_refs.insert(cwd.clone(), git_ref(&cwd));
        Ok(id)
    }

    fn new_space(
        &mut self,
        cwd: &Path,
        name: Option<String>,
        referrer: Option<&str>,
    ) -> Result<String> {
        self.open_space(
            Project {
                cwd: directory(cwd)?,
                name: name.as_deref().map(checked_label).transpose()?,
                worktree: None,
            },
            Launch::Shell(None, referrer),
        )
    }

    fn open_space(&mut self, project: Project, launch: Launch<'_>) -> Result<String> {
        let id = self.next_id(IdKind::Space)?;
        let tab_id = self.next_id(IdKind::Tab)?;
        let pane_id = self.next_id(IdKind::Pane)?;
        let mut layout = LayoutDoc::default();
        layout.add_tab_with_id(pane_id.clone(), &tab_id);
        let pane = Pane::spawn(
            pane_id.clone(),
            &id,
            &project.cwd,
            &project.cwd,
            launch,
            &self.socket,
            &self.runtime,
        )?;
        let space = Space {
            project,
            layout_rev: 1,
            layout,
            tab_history: None,
            panes: BTreeMap::from([(pane_id, pane)]),
            sessions: Vec::new(),
            agents: BTreeMap::new(),
        };
        self.spaces.insert(id.clone(), space);
        self.changed();
        Ok(id)
    }

    fn new_pane(
        &mut self,
        id: &str,
        cwd: Option<&Path>,
        command: Option<&str>,
        split: Option<(String, Direction)>,
        referrer: Option<&str>,
        presentation: PanePresentation,
    ) -> Result<String> {
        let pane_id = self.next_id(IdKind::Pane)?;
        let tab_id = split
            .is_none()
            .then(|| self.next_id(IdKind::Tab))
            .transpose()?;
        let space = self.space(id)?;
        let cwd = match cwd {
            Some(path) => directory(&space.project.cwd.join(path))?,
            None => space.project.cwd.clone(),
        };
        let origin = split
            .as_ref()
            .map(|(target, _)| target.as_str())
            .or(referrer.filter(|pane| {
                space.panes.contains_key(*pane) || space.agents.contains_key(*pane)
            }));
        let mut layout = space.layout.clone();
        if let Some((target, direction)) = &split {
            ensure!(
                layout.root.split(target, &pane_id, *direction),
                "split target is absent from the layout"
            );
        } else if let Some(tab_id) = tab_id {
            layout.add_tab_with_id(pane_id.clone(), &tab_id);
        }
        layout.validate()?;
        let mut pane = Pane::spawn(
            pane_id.clone(),
            id,
            &space.project.cwd,
            &cwd,
            Launch::Shell(command, origin),
            &self.socket,
            &self.runtime,
        )?;
        pane.info.presentation = presentation;
        self.space_mut(id)?.panes.insert(pane_id.clone(), pane);
        if let Err(error) = self.set_layout(id, layout) {
            self.space_mut(id)?.panes.remove(&pane_id);
            return Err(error);
        }
        Ok(pane_id)
    }

    fn close_tab(&mut self, space: &str, tab: &str) -> Result<()> {
        let mut layout = self.space(space)?.layout.clone();
        let mut panes = Vec::new();
        let (_, _, root) = layout
            .tabs()
            .find(|(id, _, _)| *id == tab)
            .context("unknown tab")?;
        root.pane_ids(&mut panes);
        let panes: Vec<_> = panes.into_iter().map(str::to_owned).collect();
        for pane in &panes {
            layout.remove_pane(pane);
        }
        if layout == LayoutDoc::default() {
            return self.close_space(space);
        }
        self.set_layout(space, layout)?;
        let space = self.space_mut(space)?;
        for pane in panes {
            space.panes.remove(&pane);
            remove_agents(&mut space.agents, &pane);
        }
        Ok(())
    }

    fn open_builtin(&mut self, source: &str, view: BuiltinView) -> Result<String> {
        let context = self.terminal_context(source.into())?;
        let pane_id = self.next_id(IdKind::Pane)?;
        let space = self.space(&context.space)?;
        let target = space.root_pane(source);
        let cwd = space
            .panes
            .get(target)
            .and_then(Pane::current_dir)
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| space.project.cwd.clone());
        let mut layout = space.layout.clone();
        ensure!(
            layout.root.split(target, &pane_id, Direction::Horizontal),
            "source pane is absent from the layout"
        );
        let pane = Pane::builtin(
            pane_id.clone(),
            PaneRecovery {
                cwd,
                builtin: Some(BuiltinPane {
                    view,
                    anchor: target.into(),
                }),
                referrer_pane: Some(source.into()),
                command: None,
                program: None,
                harness: None,
                session_id: None,
            },
            &self.runtime,
        )?;
        self.space_mut(&context.space)?
            .panes
            .insert(pane_id.clone(), pane);
        if let Err(error) = self.set_layout(&context.space, layout) {
            self.space_mut(&context.space)?.panes.remove(&pane_id);
            return Err(error);
        }
        Ok(pane_id)
    }

    fn frame(&mut self, query: FrameQuery, patches: bool) -> Result<Option<FrameUpdate>> {
        let pane = self.terminal_mut(&query.pane)?;
        let size = query.size.unwrap_or(pane.size);
        let resized = pane.size != size;
        let frame = pane.frame(size, query.known, patches)?;
        if resized {
            self.notify(true, false);
        }
        Ok(frame)
    }

    fn close_space(&mut self, id: &str) -> Result<()> {
        self.space(id)?;
        self.workspace.spaces.remove(id);
        self.spaces.remove(id);
        self.forget_space(id);
        self.changed();
        Ok(())
    }

    fn remember_space(&mut self, id: &str) {
        remember_recent(&mut self.workspace.recent_spaces, id);
        self.workspace.active_space = Some(id.into());
    }

    fn forget_space(&mut self, id: &str) {
        self.workspace.recent_spaces.retain(|saved| saved != id);
        if self.workspace.active_space.as_deref() == Some(id) {
            self.workspace.active_space = self.workspace.recent_spaces.first().cloned();
        }
    }

    fn cleanup_exited_pane(&mut self, pane: &str) -> Result<()> {
        let id = self.owner(pane)?.to_owned();
        let space = self.space(&id)?;
        let previous = &space.panes[pane];
        if !previous.resume_failed() {
            return self.close_pane(pane);
        }
        let mut shell = self.restore_shell(
            pane,
            &id,
            &space.project.cwd,
            Some(&previous.recovery),
            Some("The resumed agent exited unexpectedly"),
            false,
        )?;
        shell.rev = previous.rev + 1;
        let space = self.space_mut(&id)?;
        let expired: Vec<_> = space
            .agents
            .iter()
            .filter(|(_, agent)| agent.parent == pane && !matches!(agent.owner, AgentOwner::Pane))
            .map(|(id, _)| id.clone())
            .collect();
        for child in expired {
            remove_agents(&mut space.agents, &child);
            space.agents.remove(&child);
        }
        space.panes.insert(pane.into(), shell);
        Ok(())
    }

    fn cleanup_failed_child(&mut self, space: &str, id: &str) -> Result<()> {
        let space_ref = self.space(space)?;
        let Some(agent) = space_ref.agents.get(id) else {
            return Ok(());
        };
        let mut shell = self.restore_shell(
            id,
            space,
            &space_ref.project.cwd,
            Some(&agent.pane.recovery),
            Some("The resumed agent exited unexpectedly"),
            true,
        )?;
        shell.rev = agent.pane.rev + 1;
        shell.process_exit.clone_from(&agent.pane.process_exit);
        let agent = self
            .space_mut(space)?
            .agents
            .get_mut(id)
            .expect("child pane still exists");
        agent.pane = shell;
        agent.recovery_failed = true;
        agent.result_read = false;
        Ok(())
    }

    fn close_pane(&mut self, pane: &str) -> Result<()> {
        let id = self.owner(pane)?.to_owned();
        let mut layout = self.space(&id)?.layout.clone();
        if layout.root_contains(pane) {
            layout.remove_pane(pane);
            if layout == LayoutDoc::default() {
                return self.close_space(&id);
            }
            self.set_layout(&id, layout)?;
        }
        let space = self.space_mut(&id)?;
        space.panes.remove(pane);
        remove_agents(&mut space.agents, pane);
        self.changed();
        Ok(())
    }

    fn edit_layout(
        &mut self,
        id: &str,
        expected_rev: Option<u64>,
        edit: impl FnOnce(&mut LayoutDoc) -> Result<()>,
    ) -> Result<()> {
        let space = self.space(id)?;
        ensure!(
            expected_rev.is_none_or(|rev| space.layout_rev == rev),
            "layout changed since it was read"
        );
        let mut layout = space.layout.clone();
        edit(&mut layout)?;
        if layout != space.layout {
            self.set_layout(id, layout)?;
        }
        Ok(())
    }

    fn set_layout(&mut self, id: &str, layout: LayoutDoc) -> Result<()> {
        let space = self.space(id)?;
        layout.validate()?;
        let mut ids = Vec::new();
        layout.root.pane_ids(&mut ids);
        let missing: BTreeSet<_> = ids
            .into_iter()
            .filter(|id| !space.panes.contains_key(*id))
            .collect();
        ensure!(
            missing.is_empty(),
            "layout references panes outside this Space or already closed: {missing:?}"
        );
        let space = self.space_mut(id)?;
        space.tab_history = space
            .tab_history
            .take()
            .and_then(|history| valid_tab_history(&layout, history));
        space.layout = layout;
        space.layout_rev += 1;
        self.changed();
        Ok(())
    }

    fn changed(&self) {
        self.notify(false, true);
    }

    fn pane_info(&self, pane: &Pane) -> PaneInfo {
        let mut info = pane.info.clone();
        info.git_ref = self.git_refs.get(Path::new(&info.cwd)).cloned().flatten();
        info
    }

    fn notify(&self, screen: bool, metadata: bool) {
        if screen || metadata {
            self.changes.send_modify(|rev| {
                rev.screen += u64::from(screen);
                rev.metadata += u64::from(metadata);
            });
        }
    }
}

fn valid_tab_history(layout: &LayoutDoc, mut history: TabHistory) -> Option<TabHistory> {
    history.prune(layout).then_some(history)
}

fn git_ref(cwd: &Path) -> Option<String> {
    let git = |args: &[&str]| worktree::git(cwd).args(args).output().ok();
    let branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch.status.success() {
        let branch = label(String::from_utf8_lossy(&branch.stdout).trim());
        return (!branch.is_empty()).then_some(branch);
    }
    if branch.status.code() != Some(1) {
        return None;
    }
    let commit = git(&["rev-parse", "--short", "HEAD"])?;
    commit.status.success().then(|| {
        format!(
            "HEAD {}",
            label(String::from_utf8_lossy(&commit.stdout).trim())
        )
    })
}

fn checked_label(text: &str) -> Result<String> {
    let name = label(text.trim());
    ensure!(!name.is_empty(), "Space name is empty");
    Ok(name)
}

fn directory(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("resolve project directory {}", path.display()))?;
    ensure!(path.is_dir(), "{} is not a directory", path.display());
    Ok(path)
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing data directory")?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("save {}", path.display()))?;
    fs::File::open(parent)?
        .sync_all()
        .context("sync workspace directory")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base36_ids_count_independently_and_roll_over() -> Result<()> {
        let mut ids = IdSequences::default();
        assert_eq!(IdKind::Space.allocate(&mut ids)?, "s1");
        assert_eq!(IdKind::Tab.allocate(&mut ids)?, "t1");
        ids.pane = 9;
        assert_eq!(IdKind::Pane.allocate(&mut ids)?, "pa");
        ids.pane = 35;
        assert_eq!(IdKind::Pane.allocate(&mut ids)?, "p10");
        ids.pane = u64::MAX - 1;
        let last = IdKind::Pane.allocate(&mut ids)?;
        assert_eq!(IdKind::Pane.number(&last), Some(u64::MAX));
        assert!(IdKind::Pane.allocate(&mut ids).is_err());
        Ok(())
    }

    #[test]
    fn legacy_json_preserves_ids_and_child_agent_links() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(SNAPSHOT_FILE);
        let mut layout = LayoutDoc::default();
        layout.add_tab_with_id("p100".into(), "t9");
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "ids": {"space": 8, "tab": 9, "pane": 100},
                "active_space": "s8",
                "spaces": {"s8": {
                    "project": {"cwd": home.path()},
                    "layout": layout,
                    "agents": {"001z": {
                        "parent": "p100", "name": "agent", "recovery": {"cwd": home.path()}
                    }}
                }},
                "archives": {}
            }))?,
        )?;

        let mut workspace = Workspace::load(home.path(), &path)?;
        assert_eq!(workspace.version, SNAPSHOT_VERSION);
        assert_eq!(workspace.active_space.as_deref(), Some("s8"));
        assert_eq!(workspace.spaces["s8"].layout, layout);
        assert_eq!(workspace.spaces["s8"].agents["001z"].parent, "p100");
        assert_eq!(IdKind::Space.allocate(&mut workspace.ids)?, "s9");
        assert_eq!(IdKind::Pane.allocate(&mut workspace.ids)?, "p101");
        workspace.write_migration(&path)?;
        assert!(Workspace::load(home.path(), &path)? == workspace);
        Ok(())
    }

    #[test]
    fn migrates_toml_to_single_line_json() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(SNAPSHOT_FILE);
        let toml = home.path().join("workspace.toml");
        fs::write(
            &toml,
            r#"
version = 1
[ids]
space = 2
tab = 2
pane = 3
[spaces.s2.project]
name = "测试项目"
cwd = "/tmp"
[spaces.s2.tab_history]
active = "t2"
previous = "t1"
[spaces.s2.layout]
version = 1
root = "n5"
[spaces.s2.layout.nodes.n5]
type = "tabs"
tabs = [{id = "t1", content = "n3"}, {id = "t2", content = "n4"}]
[spaces.s2.layout.nodes.n3]
type = "split"
direction = "horizontal"
constraints = ["50%", "50%"]
children = ["n1", "n2"]
[spaces.s2.layout.nodes.n1]
type = "pty"
pane_id = "p1"
[spaces.s2.layout.nodes.n2]
type = "pty"
pane_id = "p2"
[spaces.s2.layout.nodes.n4]
type = "pty"
pane_id = "p3"
[archives.s1.project]
cwd = "/tmp"
[archives.s1.layout]
version = 1
root = "n1"
[archives.s1.layout.nodes.n1]
type = "pty"
pane_id = "p4"
[archives.s1.archive]
name = "Archived"
archived_at = 100
expires_at = 200
purging = true
cleanup_error = "Deletion failed"
"#,
        )?;
        let migrated = Workspace::load(home.path(), &path)?;
        assert!(!toml.exists());
        let contents = fs::read_to_string(&path)?;
        assert_eq!(contents.lines().count(), 1);
        assert!(contents.contains(r#""children":[{"type":"pty""#));
        let space = &migrated.spaces["s2"];
        assert!(space.layout.root_contains("p2"));
        assert_eq!(
            migrated.archives["s1"].archive.cleanup_error.as_deref(),
            Some("Deletion failed")
        );
        assert_eq!(
            space.tab_history.as_ref().unwrap().previous.as_deref(),
            Some("t1")
        );
        assert!(migrated == Workspace::load(home.path(), &path)?);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn first_routine_checkpoint_runs_after_ten_minutes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(SNAPSHOT_FILE);
        let (sender, inbox) = mpsc::channel(4);
        let (changes, _) = watch::channel(Revisions::default());
        let (notifications, _) = broadcast::channel(4);
        let mut state = State::load(
            home.path().to_owned(),
            home.path().join("ru.sock"),
            sender.clone(),
            changes,
        )?;
        state.workspace.ids.space = 11;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let actor =
                    tokio::task::spawn_local(async move { state.run(inbox, notifications).await });
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_secs(599)).await;
                tokio::task::yield_now().await;
                assert!(!path.exists());

                tokio::time::advance(Duration::from_secs(1)).await;
                for _ in 0..8 {
                    if path.exists() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    read_json::<Workspace>(&path)?
                        .context("missing checkpoint")?
                        .ids
                        .space,
                    11
                );
                sender.send(Message::Shutdown).await?;
                actor.await?;
                Ok(())
            })
            .await
    }

    #[test]
    fn imports_live_spaces_and_archives_into_one_snapshot() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home = home.path();
        let live = home.join("spaces/s3");
        let archived = home.join("archives/s7");
        for (dir, tab, pane) in [(&live, "t3", "p3"), (&archived, "t8", "p9")] {
            fs::create_dir_all(dir)?;
            let mut layout = LayoutDoc::default();
            layout.add_tab_with_id(pane.into(), tab);
            fs::write(dir.join("layout.json"), serde_json::to_vec(&layout)?)?;
            fs::write(
                dir.join("space.json"),
                serde_json::to_vec(&Project {
                    name: Some("Legacy Space".into()),
                    cwd: home.into(),
                    worktree: None,
                })?,
            )?;
        }
        let session = SessionRef {
            harness: Some("opencode".into()),
            id: "ses_pending".into(),
            cwd: home.into(),
        };
        fs::write(
            archived.join("archive.json"),
            serde_json::to_vec(&serde_json::json!({
                "name": "Archived Space",
                "archived_at": 10,
                "expires_at": 1000,
                "sessions": [&session],
                "purging": true,
                "cleanup_error": "Failed once",
            }))?,
        )?;
        fs::write(live.join("other-file"), b"leave this in place")?;

        let path = home.join(SNAPSHOT_FILE);
        let imported = Workspace::load(home, &path)?;
        assert_eq!(imported.ids.space, 7);
        assert_eq!(imported.ids.tab, 8);
        assert_eq!(imported.ids.pane, 9);
        assert!(imported.spaces.contains_key("s3"));
        let entry = &imported.archives["s7"];
        assert!(entry.archive.purging);
        assert_eq!(entry.archive.cleanup_error.as_deref(), Some("Failed once"));
        assert_eq!(entry.space.sessions, [session]);
        assert!(!live.join("space.json").exists());
        assert!(live.join("other-file").is_file());
        assert!(!archived.exists());
        assert_eq!(Workspace::load(home, &path)?.archives.len(), 1);

        fs::write(&path, b"{broken")?;
        assert!(Workspace::load(home, &path).is_err());
        assert_eq!(fs::read(path)?, b"{broken");
        Ok(())
    }
}
