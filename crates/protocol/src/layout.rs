use std::collections::HashSet;
use std::str::FromStr;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutDoc {
    pub version: u32,
    pub root: LayoutNode,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tab {
    pub id: String,
    pub title: Option<String>,
    pub content: LayoutNode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LayoutNode {
    Tabs {
        tabs: Vec<Tab>,
    },
    Split {
        direction: Direction,
        constraints: Vec<String>,
        children: Vec<LayoutNode>,
    },
    Pty(PaneNode),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SavedPaneNode")]
pub struct PaneNode {
    pub pane_id: String,
    pub title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPaneNode {
    pane_id: String,
    title: Option<String>,
    // Older layouts stored a separate identity for the view.
    #[serde(rename = "id")]
    _legacy_id: Option<String>,
}

impl From<SavedPaneNode> for PaneNode {
    fn from(node: SavedPaneNode) -> Self {
        Self {
            pane_id: node.pane_id,
            title: node.title,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Constraint {
    Percent(u16),
    Length(u16),
    Min(u16),
}

impl FromStr for Constraint {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        if let Some(percent) = value.strip_suffix('%') {
            let percent: u16 = percent.parse()?;
            ensure!((1..=100).contains(&percent), "percentage must be 1–100");
            return Ok(Self::Percent(percent));
        }
        if let Some(min) = value.strip_prefix("min(").and_then(|v| v.strip_suffix(')')) {
            return Ok(Self::Min(min.parse()?));
        }
        Ok(Self::Length(value.parse()?))
    }
}

impl Default for LayoutDoc {
    fn default() -> Self {
        Self {
            version: 1,
            root: LayoutNode::Tabs { tabs: Vec::new() },
        }
    }
}

impl LayoutDoc {
    pub fn parse(value: &str) -> Result<Self> {
        let doc: Self = serde_json::from_str(value)?;
        doc.validate()?;
        Ok(doc)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1,
            "unsupported layout version {}",
            self.version
        );
        self.root.validate(0, &mut HashSet::new())
    }

    pub fn add_tab(&mut self, pane: String) {
        let tab_id = pane.clone();
        self.add_tab_with_id(pane, &tab_id);
    }

    pub fn add_tab_with_id(&mut self, pane: String, id: &str) {
        let tab_id = unused_id(id, |candidate| match &self.root {
            LayoutNode::Tabs { tabs } => tabs.iter().any(|tab| tab.id == candidate),
            _ => candidate == "root",
        });
        let content = LayoutNode::new_leaf(pane);
        let tab = Tab {
            id: tab_id,
            title: None,
            content,
        };
        if let LayoutNode::Tabs { tabs } = &mut self.root {
            tabs.push(tab);
        } else {
            let first = Tab {
                id: "root".into(),
                title: None,
                content: self.root.clone(),
            };
            self.root = LayoutNode::Tabs {
                tabs: vec![first, tab],
            };
        }
    }

    pub fn rename_tab(&mut self, tab_id: &str, name: Option<String>) -> Result<()> {
        let LayoutNode::Tabs { tabs } = &mut self.root else {
            anyhow::bail!("no named tabs in this Space");
        };
        let tab = tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| anyhow::anyhow!("unknown Tab {tab_id:?}"))?;
        tab.title = name.filter(|name| !name.is_empty());
        Ok(())
    }

    pub fn swap_tabs(&mut self, first: &str, second: &str) -> Result<()> {
        let LayoutNode::Tabs { tabs } = &mut self.root else {
            anyhow::bail!("no tabs to reorder in this Space");
        };
        let index = |id: &str| {
            tabs.iter()
                .position(|tab| tab.id == id)
                .ok_or_else(|| anyhow::anyhow!("unknown Tab {id:?}"))
        };
        let (first, second) = (index(first)?, index(second)?);
        tabs.swap(first, second);
        Ok(())
    }

    /// Move a tab to a one-based position within its Space.
    pub fn move_tab(&mut self, id: &str, position: usize) -> Result<()> {
        let LayoutNode::Tabs { tabs } = &mut self.root else {
            anyhow::bail!("no tabs to reorder in this Space");
        };
        ensure!(
            (1..=tabs.len()).contains(&position),
            "tab position must be 1–{}",
            tabs.len()
        );
        let index = tabs
            .iter()
            .position(|tab| tab.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown Tab {id:?}"))?;
        let tab = tabs.remove(index);
        tabs.insert(position - 1, tab);
        Ok(())
    }

    /// Set the pane branch's share of the nearest split on the requested axis.
    pub fn resize_pane(&mut self, pane: &str, axis: Option<Direction>, percent: u16) -> Result<()> {
        ensure!((1..100).contains(&percent), "pane percentage must be 1–99");
        let tab = self
            .tab_for_pane(pane)
            .ok_or_else(|| anyhow::anyhow!("unknown pane {pane:?}"))?
            .to_owned();
        let root = self.tabs().find(|(id, _, _)| *id == tab).unwrap().2;
        let mut node = root;
        let mut path = Vec::new();
        let mut split = None;
        while let LayoutNode::Split {
            direction,
            children,
            constraints,
        } = node
        {
            let index = children
                .iter()
                .position(|child| child.contains_pane(pane))
                .ok_or_else(|| anyhow::anyhow!("pane is absent from its tab"))?;
            if axis.is_none_or(|axis| axis == *direction) {
                split = Some((path.clone(), index, constraints));
            }
            path.push(index);
            node = &children[index];
        }
        let (path, index, constraints) =
            split.ok_or_else(|| anyhow::anyhow!("no matching split for pane {pane:?}"))?;
        let siblings = constraints.len() - 1;
        ensure!(
            usize::from(100 - percent) >= siblings,
            "percentage must leave at least 1% for each sibling"
        );
        let weights: Vec<_> = constraints
            .iter()
            .enumerate()
            .map(|(i, constraint)| {
                if i == index {
                    return 0;
                }
                match constraint.parse() {
                    Ok(Constraint::Percent(weight)) => u32::from(weight),
                    _ => 1,
                }
            })
            .collect();
        let total: u32 = weights.iter().sum();
        let extra = u32::from(100 - percent) - siblings as u32;
        let mut prefix = 0;
        let percentages: Vec<_> = weights
            .into_iter()
            .enumerate()
            .map(|(i, weight)| {
                if i == index {
                    return percent;
                }
                let start = prefix * extra / total;
                prefix += weight;
                (1 + prefix * extra / total - start) as u16
            })
            .collect();
        self.resize_split(&tab, &path, &percentages)
    }

    pub fn resize_split(&mut self, tab: &str, path: &[usize], percentages: &[u16]) -> Result<()> {
        let mut node = match &mut self.root {
            LayoutNode::Tabs { tabs } => {
                &mut tabs
                    .iter_mut()
                    .find(|item| item.id == tab)
                    .ok_or_else(|| anyhow::anyhow!("unknown Tab {tab:?}"))?
                    .content
            }
            root if tab == "root" => root,
            _ => anyhow::bail!("unknown Tab {tab:?}"),
        };
        for &index in path {
            let LayoutNode::Split { children, .. } = node else {
                anyhow::bail!("split no longer exists");
            };
            node = children
                .get_mut(index)
                .ok_or_else(|| anyhow::anyhow!("split no longer exists"))?;
        }
        let LayoutNode::Split { constraints, .. } = node else {
            anyhow::bail!("split no longer exists");
        };
        ensure!(
            percentages.len() == constraints.len()
                && percentages
                    .iter()
                    .all(|&percent| (1..=100).contains(&percent))
                && percentages
                    .iter()
                    .map(|&percent| u32::from(percent))
                    .sum::<u32>()
                    == 100,
            "split needs one positive percentage per child, totaling 100"
        );
        *constraints = percentages
            .iter()
            .map(|percent| format!("{percent}%"))
            .collect();
        Ok(())
    }

    pub fn tabs(&self) -> impl Iterator<Item = (&str, Option<&str>, &LayoutNode)> {
        let (tabs, root) = match &self.root {
            LayoutNode::Tabs { tabs } => (tabs.as_slice(), None),
            root => (&[][..], Some(("root", None, root))),
        };
        tabs.iter()
            .map(|tab| (tab.id.as_str(), tab.title.as_deref(), &tab.content))
            .chain(root)
    }

    pub fn tab_for_pane(&self, pane: &str) -> Option<&str> {
        self.tabs()
            .find_map(|(id, _, root)| root.contains_pane(pane).then_some(id))
    }

    pub fn root_contains(&self, pane: &str) -> bool {
        self.root.contains_pane(pane)
    }

    pub fn remove_pane(&mut self, pane: &str) {
        self.root = self
            .root
            .clone()
            .without(pane)
            .unwrap_or(LayoutNode::Tabs { tabs: vec![] });
    }
}

impl LayoutNode {
    pub fn swap_panes(&mut self, first: &str, second: &str) {
        match self {
            Self::Tabs { tabs } => {
                for tab in tabs {
                    tab.content.swap_panes(first, second);
                }
            }
            Self::Split { children, .. } => {
                for child in children {
                    child.swap_panes(first, second);
                }
            }
            Self::Pty(PaneNode { pane_id, .. }) => {
                if pane_id == first {
                    *pane_id = second.into();
                } else if pane_id == second {
                    *pane_id = first.into();
                }
            }
        }
    }

    fn new_leaf(pane_id: String) -> Self {
        Self::Pty(PaneNode {
            pane_id,
            title: None,
        })
    }

    fn validate<'a>(&'a self, depth: usize, panes: &mut HashSet<&'a str>) -> Result<()> {
        ensure!(depth <= 24, "layout nesting exceeds 24 levels");
        match self {
            Self::Tabs { tabs } => {
                ensure!(depth == 0, "tabs are only supported at the root");
                ensure!(tabs.len() <= 128, "too many tabs");
                let mut tab_ids = HashSet::new();
                for tab in tabs {
                    ensure!(
                        valid_id(&tab.id) && tab_ids.insert(&tab.id),
                        "invalid or duplicate tab ID: {}",
                        tab.id
                    );
                    tab.content.validate(depth + 1, panes)?;
                }
            }
            Self::Split {
                constraints,
                children,
                ..
            } => {
                ensure!(
                    (2..=32).contains(&children.len()),
                    "split needs 2–32 children"
                );
                ensure!(
                    constraints.len() == children.len(),
                    "each split child needs one constraint"
                );
                for entry in constraints {
                    ensure!(
                        entry.parse::<Constraint>().is_ok(),
                        "invalid split constraint: {entry}"
                    );
                }
                for child in children {
                    child.validate(depth + 1, panes)?;
                }
            }
            Self::Pty(PaneNode { pane_id, .. }) => {
                ensure!(panes.len() < 128, "too many pane nodes");
                ensure!(
                    valid_id(pane_id) && panes.insert(pane_id),
                    "invalid or duplicate pane ID: {pane_id}"
                );
            }
        }
        Ok(())
    }

    fn contains_pane(&self, pane: &str) -> bool {
        match self {
            Self::Pty(PaneNode { pane_id, .. }) => pane_id == pane,
            Self::Split { children, .. } => children.iter().any(|node| node.contains_pane(pane)),
            Self::Tabs { tabs } => tabs.iter().any(|tab| tab.content.contains_pane(pane)),
        }
    }

    pub fn pane_ids<'a>(&'a self, result: &mut Vec<&'a str>) {
        match self {
            Self::Pty(PaneNode { pane_id, .. }) => result.push(pane_id),
            Self::Split { children, .. } => children.iter().for_each(|node| node.pane_ids(result)),
            Self::Tabs { tabs } => tabs.iter().for_each(|tab| tab.content.pane_ids(result)),
        }
    }

    pub fn split(&mut self, target: &str, pane: &str, direction: Direction) -> bool {
        let leaf = Self::new_leaf(pane.to_owned());
        self.replace_with_split(target, &leaf, direction)
    }

    fn replace_with_split(&mut self, target: &str, leaf: &Self, direction: Direction) -> bool {
        match self {
            Self::Pty(PaneNode { pane_id, .. }) if pane_id == target => {
                *self = Self::Split {
                    direction,
                    constraints: vec!["50%".into(), "50%".into()],
                    children: vec![self.clone(), leaf.clone()],
                };
                true
            }
            Self::Split { children, .. } => children
                .iter_mut()
                .any(|node| node.replace_with_split(target, leaf, direction)),
            Self::Tabs { tabs } => tabs
                .iter_mut()
                .any(|tab| tab.content.replace_with_split(target, leaf, direction)),
            Self::Pty(_) => false,
        }
    }

    fn without(self, target: &str) -> Option<Self> {
        match self {
            Self::Pty(PaneNode { ref pane_id, .. }) if pane_id == target => None,
            Self::Tabs { tabs } => Some(Self::Tabs {
                tabs: tabs
                    .into_iter()
                    .filter_map(|tab| {
                        Some(Tab {
                            content: tab.content.without(target)?,
                            ..tab
                        })
                    })
                    .collect(),
            }),
            Self::Split {
                direction,
                children,
                constraints,
            } => {
                let (mut children, constraints): (Vec<_>, Vec<_>) = children
                    .into_iter()
                    .zip(constraints)
                    .filter_map(|(node, constraint)| Some((node.without(target)?, constraint)))
                    .unzip();
                match children.len() {
                    0 => None,
                    1 => children.pop(),
                    _ => Some(Self::Split {
                        direction,
                        constraints,
                        children,
                    }),
                }
            }
            leaf => Some(leaf),
        }
    }
}

pub fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn unused_id(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_owned();
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_fields_and_invalid_split_constraints() {
        let invalid = [
            r#"{"version":1,"root":{"type":"pty","id":"one","pane_id":"p1","applied":false}}"#,
            r#"{"version":1,"root":{"type":"split","direction":"horizontal","constraints":["50%"],"children":[{"type":"pty","id":"one","pane_id":"p1"},{"type":"pty","id":"two","pane_id":"p2"}]}}"#,
            r#"{"version":1,"root":{"type":"split","direction":"horizontal","constraints":["-2","min(5)"],"children":[{"type":"pty","id":"one","pane_id":"p1"},{"type":"pty","id":"two","pane_id":"p2"}]}}"#,
        ];
        for doc in invalid {
            assert!(LayoutDoc::parse(doc).is_err());
        }
    }

    #[test]
    fn reopen_hidden_pane_with_user_supplied_ids() -> Result<()> {
        let mut doc = LayoutDoc::parse(
            r#"{"version":1,"root":{"type":"tabs","tabs":[{"id":"p1","content":{"type":"pty","id":"view-p1","pane_id":"p2"}}]}}"#,
        )?;
        let encoded = serde_json::to_string(&doc)?;
        assert!(!encoded.contains("view-p1"));
        assert_eq!(LayoutDoc::parse(&encoded)?, doc);
        doc.add_tab("p1".into());
        doc.validate()?;
        assert!(doc.root_contains("p1"));
        assert!(doc.root_contains("p2"));
        Ok(())
    }
}
