use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PaneRecovery {
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<rimuru_protocol::BuiltinPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer_pane: Option<String>,
    pub command: Option<String>,
    pub program: Option<String>,
    pub harness: Option<String>,
    pub session_id: Option<String>,
}

impl PaneRecovery {
    pub fn hint(&self, reason: &str, shell_started: bool) -> String {
        let state = if shell_started {
            "Opened a shell instead."
        } else {
            "No shell could be started. This pane shows the recovery details."
        };
        let mut hint = format!("Rimuru: {}.\r\n{state}", display_text(reason),);
        if let Some(command) = &self.command {
            hint.push_str(&format!(
                "\r\nLast recorded command: {}",
                display_text(command)
            ));
        } else if let Some(program) = self.program.as_ref().or(self.harness.as_ref()) {
            hint.push_str(&format!(
                "\r\nLast recorded program: {}",
                display_text(program)
            ));
        }
        hint.push_str("\r\n\r\n");
        hint
    }
}

fn display_text(text: &str) -> String {
    let mut display = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            display.extend(ch.escape_default());
        } else {
            display.push(ch);
        }
    }
    display
}

pub(crate) struct SessionChecks {
    listings: BTreeMap<(&'static str, PathBuf), Option<BTreeSet<String>>>,
    deadline: Instant,
}

impl SessionChecks {
    pub fn new() -> Self {
        Self {
            listings: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(2),
        }
    }

    pub fn resume(&mut self, record: &PaneRecovery, cwd: &Path) -> Result<Vec<String>> {
        let id = record
            .session_id
            .as_deref()
            .context("No agent session ID was reported")?;
        let harness = record
            .harness
            .as_deref()
            .and_then(rimuru_harness::find)
            .context("The agent harness is unknown or unsupported")?;
        let command = harness.resume(id)?;
        if let Some(args) = harness.session_list_args {
            // OpenCode may start a new session for an unknown ID. Verify first
            // and reuse the listing for panes restored in the same directory.
            let ids = self
                .listings
                .entry((harness.program, cwd.into()))
                .or_insert_with(|| list_sessions(harness.program, args, cwd, self.deadline).ok());
            ensure!(
                ids.as_ref().is_some_and(|ids| ids.contains(id)),
                "The saved {} session could not be verified",
                harness.program
            );
        }
        Ok(std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect())
    }
}

fn list_sessions(
    program: &str,
    args: &[&str],
    cwd: &Path,
    deadline: Instant,
) -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct SessionId {
        id: String,
    }

    ensure!(Instant::now() < deadline, "session listing timed out");
    let mut output = tempfile::tempfile()?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "session listing failed");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("session listing timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    output.rewind()?;
    let sessions: Vec<SessionId> = serde_json::from_reader(output.take(4 * 1024 * 1024))?;
    Ok(sessions.into_iter().map(|session| session.id).collect())
}
