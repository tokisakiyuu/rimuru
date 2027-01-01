use std::time::Duration;

use clap_complete::{ArgValueCandidates, CompletionCandidate};
use rimuru_protocol::{Reply, Request, call};
use tokio::net::UnixStream;

#[derive(Clone, Copy)]
pub enum Target {
    Space,
    Archive,
    Tab,
    Pane,
    Agent,
}

pub fn ids(target: Target) -> ArgValueCandidates {
    ArgValueCandidates::new(move || candidates(target))
}

pub fn harnesses() -> ArgValueCandidates {
    ArgValueCandidates::new(|| {
        ["opencode", "codex", "agy"]
            .into_iter()
            .map(CompletionCandidate::new)
            .collect()
    })
}

fn candidates(target: Target) -> Vec<CompletionCandidate> {
    let Ok((_, socket)) = rimuru_daemon::paths() else {
        return Vec::new();
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    let request = match target {
        Target::Archive => Request::SpaceArchives,
        _ => Request::Spaces,
    };
    // Completion should return quickly and must not start a daemon just to
    // supply suggestions.
    let reply = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(100), async {
            let mut rpc = UnixStream::connect(socket).await?;
            call(&mut rpc, &request).await
        })
        .await
    });
    match reply {
        Ok(Ok(Reply::Spaces(spaces))) => {
            let mut items = Vec::new();
            for space in spaces {
                match target {
                    Target::Space => items.push(candidate(space.id, &space.name)),
                    Target::Tab => items.extend(space.layout.tabs().map(|(id, title, _)| {
                        candidate(id.to_owned(), title.unwrap_or(&space.name))
                    })),
                    Target::Pane => {
                        items.extend(
                            space
                                .panes
                                .into_iter()
                                .map(|pane| candidate(pane.id, &pane.title)),
                        );
                        items.extend(
                            space
                                .agents
                                .into_iter()
                                .map(|agent| candidate(agent.id, &agent.name)),
                        );
                    }
                    Target::Agent => items.extend(
                        space
                            .agents
                            .into_iter()
                            .map(|agent| candidate(agent.id, &agent.name)),
                    ),
                    Target::Archive => {}
                }
            }
            items
        }
        Ok(Ok(Reply::ArchivedSpaces(spaces))) => spaces
            .into_iter()
            .map(|space| candidate(space.id, &space.name))
            .collect(),
        _ => Vec::new(),
    }
}

fn candidate(id: String, label: &str) -> CompletionCandidate {
    let label: String = label.chars().filter(|ch| !ch.is_control()).collect();
    CompletionCandidate::new(id).help(Some(label.into()))
}
