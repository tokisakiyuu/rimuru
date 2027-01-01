use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use rimuru_protocol::{Direction, LayoutDoc, LayoutNode, PaneNode, Tab};
use serde::{Deserialize, de::DeserializeOwned};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FlatLayout {
    version: u32,
    root: String,
    nodes: BTreeMap<String, Node>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Node {
    Tabs {
        tabs: Vec<TabLink>,
    },
    Split {
        direction: Direction,
        constraints: Vec<String>,
        children: Vec<String>,
    },
    Pty {
        pane_id: String,
        title: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TabLink {
    id: String,
    title: Option<String>,
    content: String,
}

pub(crate) fn read_legacy_toml<T: DeserializeOwned>(text: &str) -> Result<T> {
    // Convert only the retired TOML representation. JSON checkpoints use LayoutDoc directly.
    let mut workspace = serde_json::to_value(toml::from_str::<toml::Value>(text)?)?;
    for kind in ["spaces", "archives"] {
        let entries = workspace
            .get_mut(kind)
            .and_then(serde_json::Value::as_object_mut)
            .with_context(|| format!("workspace is missing the {kind} table"))?;
        for (id, entry) in entries {
            let layout = entry
                .get_mut("layout")
                .with_context(|| format!("missing layout in {id}"))?;
            let mut flat: FlatLayout = serde_json::from_value(layout.take())
                .with_context(|| format!("invalid layout in {id}"))?;
            let root = expand(&flat.root, &mut flat.nodes, 0)?;
            ensure!(
                flat.nodes.is_empty(),
                "unreferenced snapshot layout nodes in {id}"
            );
            *layout = serde_json::to_value(LayoutDoc {
                version: flat.version,
                root,
            })?;
        }
    }
    Ok(serde_json::from_value(workspace)?)
}

fn expand(id: &str, nodes: &mut BTreeMap<String, Node>, depth: usize) -> Result<LayoutNode> {
    ensure!(depth <= 24, "layout nesting exceeds 24 levels");
    // Consuming each node rejects cycles and multiple references to the same node.
    let node = nodes
        .remove(id)
        .with_context(|| format!("missing or repeated layout node {id}"))?;
    Ok(match node {
        Node::Tabs { tabs } => LayoutNode::Tabs {
            tabs: tabs
                .into_iter()
                .map(|tab| {
                    Ok(Tab {
                        id: tab.id,
                        title: tab.title,
                        content: expand(&tab.content, nodes, depth + 1)?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        Node::Split {
            direction,
            constraints,
            children,
        } => LayoutNode::Split {
            direction,
            constraints,
            children: children
                .into_iter()
                .map(|id| expand(&id, nodes, depth + 1))
                .collect::<Result<_>>()?,
        },
        Node::Pty { pane_id, title } => LayoutNode::Pty(PaneNode { pane_id, title }),
    })
}
