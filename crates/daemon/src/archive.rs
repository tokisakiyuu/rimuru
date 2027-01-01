use std::{
    io::{Read, Seek},
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::recovery::PaneRecovery;

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionRef {
    pub harness: Option<String>,
    pub id: String,
    pub cwd: PathBuf,
}

impl SessionRef {
    pub fn from_pane(record: &PaneRecovery) -> Option<Self> {
        Some(Self {
            harness: record.harness.clone(),
            id: record.session_id.clone()?,
            cwd: record.cwd.clone(),
        })
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.id == other.id
            && (self.harness == other.harness || self.harness.is_none() || other.harness.is_none())
    }
}

/// Merge observations of the same session, keeping the latest known directory.
pub(crate) fn remember(sessions: &mut Vec<SessionRef>, session: SessionRef) {
    if let Some(existing) = sessions.iter_mut().find(|item| item.matches(&session)) {
        if *existing == session || (existing.harness.is_some() && session.harness.is_none()) {
            return;
        }
        *existing = session;
    } else {
        sessions.push(session);
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Archive {
    pub name: String,
    pub archived_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub purging: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub delete_requested: bool,
    #[serde(default)]
    pub retry_after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn delete_session(session: &SessionRef) -> Result<()> {
    let adapter = session
        .harness
        .as_deref()
        .and_then(rimuru_harness::find)
        .context("session was reported without a supported harness")?;
    let mut command = adapter.delete(&session.id)?;
    // OpenCode selects the project from cwd. Codex and AGY use a full UUID.
    if adapter.program == "opencode" || session.cwd.is_dir() {
        command.current_dir(&session.cwd);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let (status, output) = run(command, deadline)?;
    if adapter.reports_session_missing(&session.id, &output) {
        return Ok(());
    }
    ensure!(
        status.success(),
        "{} session deletion returned {status}",
        adapter.program
    );
    if let Some(mut check) = adapter.deletion_check(&session.id)? {
        if session.cwd.is_dir() {
            check.current_dir(&session.cwd);
        }
        let (_, output) = run(check, deadline)?;
        ensure!(
            adapter.reports_session_missing(&session.id, &output),
            "{} did not confirm deletion of the session",
            adapter.program
        );
    }
    Ok(())
}

fn run(mut command: Command, deadline: Instant) -> Result<(ExitStatus, String)> {
    let program = command.get_program().to_string_lossy().into_owned();
    ensure!(
        Instant::now() < deadline,
        "{program} session deletion timed out"
    );
    let mut output = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .spawn()
        .with_context(|| format!("start {} session deletion", program))?;
    loop {
        if let Some(status) = child.try_wait()? {
            output.rewind()?;
            let mut bytes = Vec::new();
            output.take(64 * 1024).read_to_end(&mut bytes)?;
            return Ok((status, String::from_utf8_lossy(&bytes).into_owned()));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{} session deletion timed out", program);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
