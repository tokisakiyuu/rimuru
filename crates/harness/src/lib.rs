//! Command adapters for external harness sessions.
//!
//! Commands use the harness's own session ID. Their caller supplies the
//! working directory and decides when and how to run them, including whether
//! to start an interactive process in a PTY.

use std::{error::Error, fmt, process::Command};

/// Describes the commands supported by a harness.
pub struct Harness {
    pub program: &'static str,
    pub aliases: &'static [&'static str],
    pub session_list_args: Option<&'static [&'static str]>,
    pub launch_args: &'static [&'static str],
    pub resume_args: &'static [&'static str],
    pub delete_args: &'static [&'static str],
    pub validate_session_id: fn(&str) -> bool,
}

impl Harness {
    /// Build the command to start a fresh interactive session.
    ///
    /// Starting the process does not guarantee that a session has already
    /// been saved. A harness may wait until the first turn to persist it.
    pub fn launch(&self) -> Command {
        self.command(self.launch_args)
    }

    /// Build the harness's native resume command for a known session ID.
    ///
    /// The harness determines what happens if the ID no longer exists.
    pub fn resume(&self, session_id: &str) -> Result<Command, InvalidSessionId> {
        self.session_command(self.resume_args, session_id)
    }

    /// Build a non-interactive deletion command for the supplied session ID.
    ///
    /// Run this only after authorizing permanent deletion. The harness may
    /// also delete native child sessions of the specified session.
    pub fn delete(&self, session_id: &str) -> Result<Command, InvalidSessionId> {
        self.session_command(self.delete_args, session_id)
    }

    /// AGY can skip a conversation during cleanup. A dry run checks the exact ID again.
    pub fn deletion_check(&self, session_id: &str) -> Result<Option<Command>, InvalidSessionId> {
        if self.program == "agy" {
            return self
                .session_command(&["conversations", "clean", "--dry-run"], session_id)
                .map(Some);
        }
        Ok(None)
    }

    pub fn reports_session_missing(&self, session_id: &str, output: &str) -> bool {
        self.program == "agy"
            && output
                .lines()
                .any(|line| line.trim() == format!("Error: conversation {session_id:?} not found"))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.program);
        command.args(args);
        command
    }

    fn session_command(
        &self,
        args: &[&str],
        session_id: &str,
    ) -> Result<Command, InvalidSessionId> {
        if session_id.is_empty()
            || session_id.starts_with('-')
            || !(self.validate_session_id)(session_id)
        {
            return Err(InvalidSessionId {
                harness: self.program,
            });
        }
        let mut command = self.command(args);
        command.arg(session_id);
        Ok(command)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidSessionId {
    pub harness: &'static str,
}

impl fmt::Display for InvalidSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected a full {} session ID", self.harness)
    }
}

impl Error for InvalidSessionId {}

pub static OPENCODE: Harness = Harness {
    program: "opencode",
    aliases: &[],
    session_list_args: Some(&["session", "list", "--format", "json"]),
    launch_args: &[],
    resume_args: &["--session"],
    delete_args: &["session", "delete"],
    validate_session_id: |id| {
        id.strip_prefix("ses_").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    },
};

pub static AGY: Harness = Harness {
    program: "agy",
    aliases: &["antigravity", "antigravity-cli"],
    session_list_args: None,
    launch_args: &[],
    resume_args: &["--conversation"],
    delete_args: &["conversations", "clean", "--yes"],
    validate_session_id: is_uuid,
};

const CODEX_NO_UPDATE: &str = "check_for_update_on_startup=false";

pub static CODEX: Harness = Harness {
    program: "codex",
    aliases: &[],
    session_list_args: None,
    launch_args: &["--no-daemon", "-c", CODEX_NO_UPDATE],
    resume_args: &["resume", "--no-daemon", "-c", CODEX_NO_UPDATE],
    delete_args: &["delete", "--force"],
    validate_session_id: is_uuid,
};

/// Find a built-in adapter by executable name or a known OSC 7501 app name.
pub fn find(name: &str) -> Option<&'static Harness> {
    [&OPENCODE, &AGY, &CODEX].into_iter().find(|harness| {
        harness.program.eq_ignore_ascii_case(name)
            || harness
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
    })
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_command(command: Command, program: &str, args: &[&str]) {
        assert_eq!(command.get_program(), program);
        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
    }

    #[test]
    fn builds_native_session_commands() {
        let open = find("opencode").unwrap();
        let agy = find("agy").unwrap();
        let codex = find("codex").unwrap();
        let open_id = "ses_d45697960ffekJydN75jWgujZ0";
        let uuid = "0f6f107f-c720-4c9a-8e12-7d4b1f9a2c08";
        assert_command(open.launch(), "opencode", &[]);
        assert_command(
            open.resume(open_id).unwrap(),
            "opencode",
            &["--session", open_id],
        );
        assert_command(
            open.delete(open_id).unwrap(),
            "opencode",
            &["session", "delete", open_id],
        );
        assert_command(agy.launch(), "agy", &[]);
        assert_command(agy.resume(uuid).unwrap(), "agy", &["--conversation", uuid]);
        assert_command(
            agy.delete(uuid).unwrap(),
            "agy",
            &["conversations", "clean", "--yes", uuid],
        );
        assert_command(
            codex.launch(),
            "codex",
            &["--no-daemon", "-c", CODEX_NO_UPDATE],
        );
        assert_command(
            codex.resume(uuid).unwrap(),
            "codex",
            &["resume", "--no-daemon", "-c", CODEX_NO_UPDATE, uuid],
        );
        assert_command(
            codex.delete(uuid).unwrap(),
            "codex",
            &["delete", "--force", uuid],
        );
        assert!(find("unknown").is_none());
    }

    #[test]
    fn requires_an_explicit_native_id() {
        for harness in [&OPENCODE, &AGY, &CODEX] {
            for id in [
                "",
                "--yes",
                "p2",
                "a name",
                "ses_",
                "ses_bad/id",
                "0f6f107f",
            ] {
                assert!(harness.resume(id).is_err());
                assert!(harness.delete(id).is_err());
            }
        }
    }
}
