use std::collections::HashMap;

use rimuru_protocol::{AgentBlocked, DesktopNotification};

use crate::{App, layout::tab_roots, view::harness_name};

enum Protocol {
    Osc9,
    Osc777,
}

impl Protocol {
    fn encode(&self, title: &str, body: &str) -> String {
        let title = clean(title);
        let body = clean(body);
        if title.is_empty() && body.is_empty() {
            return String::new();
        }
        match self {
            Self::Osc9 => {
                let message = match (title.is_empty(), body.is_empty()) {
                    (true, _) => body,
                    (_, true) => title,
                    _ => format!("{title}: {body}"),
                };
                format!("\x1b]9;{}\x1b\\", message.replace(';', "；"))
            }
            Self::Osc777 => {
                let title = if title.is_empty() { "Rimuru" } else { &title };
                let title = title.replace(';', "；");
                let body = body.replace(';', "；");
                format!("\x1b]777;notify;{title};{body}\x07")
            }
        }
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(1024)
        .collect()
}

pub(crate) struct Notifications {
    counts: HashMap<String, u64>,
}

impl Notifications {
    pub(crate) fn new(app: &App) -> Self {
        Self {
            counts: Self::snapshot(app),
        }
    }

    pub(crate) fn collect(&mut self, app: &App) -> Vec<u8> {
        let previous = std::mem::replace(&mut self.counts, Self::snapshot(app));
        if self.counts == previous {
            return Vec::new();
        }

        let mut messages = Vec::new();
        for space in &app.spaces {
            let completed: Vec<_> = space
                .panes
                .iter()
                .filter(|pane| pane.agent_completion > previous.get(&pane.id).copied().unwrap_or(0))
                .collect();
            if completed.is_empty() {
                continue;
            }

            let space_name = &space.name;
            for (index, (_, title, node)) in tab_roots(&space.layout).into_iter().enumerate() {
                let mut panes = Vec::new();
                node.pane_ids(&mut panes);
                for pane in completed
                    .iter()
                    .filter(|pane| panes.contains(&pane.id.as_str()))
                {
                    let tab = title.map_or_else(|| format!("Tab {}", index + 1), str::to_owned);
                    messages.extend(
                        agent_message(space_name, &tab, pane.agent_app.as_deref(), "Done", None)
                            .bytes(),
                    );
                }
            }
        }
        messages
    }

    fn snapshot(app: &App) -> HashMap<String, u64> {
        app.spaces
            .iter()
            .flat_map(|space| &space.panes)
            .filter(|pane| pane.agent_completion != 0)
            .map(|pane| (pane.id.clone(), pane.agent_completion))
            .collect()
    }
}

pub(crate) fn blocked(app: &App, report: &AgentBlocked) -> Option<String> {
    let space = app
        .spaces
        .iter()
        .find(|space| space.panes.iter().any(|pane| pane.id == report.pane))?;
    let (index, (_, title, _)) =
        tab_roots(&space.layout)
            .into_iter()
            .enumerate()
            .find(|(_, (_, _, node))| {
                let mut ids = Vec::new();
                node.pane_ids(&mut ids);
                ids.contains(&report.pane.as_str())
            })?;
    let tab = title.map_or_else(|| format!("Tab {}", index + 1), str::to_owned);
    Some(agent_message(
        &space.name,
        &tab,
        report.app.as_deref(),
        "Blocked",
        report.question.as_deref(),
    ))
}

fn agent_message(
    space: &str,
    tab: &str,
    app: Option<&str>,
    status: &str,
    question: Option<&str>,
) -> String {
    let harness = app.map_or("Unknown agent", harness_name);
    let mut message = format!("{space} / {tab} / {harness} — {status}");
    if let Some(question) = question {
        message.push_str(" · ");
        message.push_str(question);
    }
    Protocol::Osc777.encode("Rimuru", &message)
}

pub(crate) fn forward(notification: DesktopNotification) -> String {
    let protocol = if notification.title.is_empty() {
        Protocol::Osc9
    } else {
        Protocol::Osc777
    };
    protocol.encode(&notification.title, &notification.body)
}

#[cfg(test)]
mod tests {
    use rimuru_protocol::{Direction, LayoutDoc, PaneInfo, SpaceInfo, Status};

    use super::*;

    #[test]
    fn reports_new_statuses_using_the_owning_tab_and_sanitizes_osc_fields() {
        let mut layout = LayoutDoc::default();
        layout.add_tab("shell".into());
        layout.add_tab("first-pane".into());
        assert!(
            layout
                .root
                .split("first-pane", "agent", Direction::Horizontal)
        );
        let mut app = App {
            spaces: vec![SpaceInfo {
                id: "project".into(),
                name: "Project".into(),
                auto_name: false,
                cwd: "/tmp".into(),
                worktree: None,
                creating_worktree: false,
                git_ref: None,
                agents: vec![],
                layout_rev: 1,
                tab_history: None,
                layout,
                panes: vec![PaneInfo {
                    id: "agent".into(),
                    title: "Agent pane".into(),
                    builtin: None,
                    presentation: Default::default(),
                    referrer_pane: None,
                    window_title: None,
                    foreground_program: None,
                    foreground_running: false,
                    foreground_failed: false,
                    status: Status::Idle,
                    agent_status: Some(Status::Idle),
                    agent_app: Some("codex".into()),
                    session_id: None,
                    agent_completion: 1,
                    cwd: "/tmp".into(),
                    git_ref: None,
                }],
            }],
            ..App::default()
        };
        let mut notifications = Notifications::new(&app);
        assert!(notifications.collect(&app).is_empty());
        let mut report = AgentBlocked {
            pane: "agent".into(),
            app: Some("codex".into()),
            question: None,
        };
        assert_eq!(
            blocked(&app, &report).unwrap(),
            "\x1b]777;notify;Rimuru;Project / Tab 2 / Codex — Blocked\x07"
        );
        assert!(notifications.collect(&app).is_empty());

        report.question = Some("Apply; then continue?".into());
        assert_eq!(
            blocked(&app, &report).unwrap(),
            "\x1b]777;notify;Rimuru;Project / Tab 2 / Codex — Blocked · Apply； then continue?\x07"
        );

        app.spaces[0]
            .layout
            .rename_tab("first-pane", Some("Review; changes\x07".into()))
            .unwrap();
        app.spaces[0].panes[0].agent_completion += 1;
        assert_eq!(
            String::from_utf8(notifications.collect(&app)).unwrap(),
            "\x1b]777;notify;Rimuru;Project / Review； changes / Codex — Done\x07"
        );
        assert!(notifications.collect(&app).is_empty());
    }
}
