use ratatui::layout::Rect;
use rimuru_protocol::{Constraint, Direction, LayoutDoc, LayoutNode, PaneInfo};

#[derive(Clone)]
pub struct View {
    pub pane: String,
    pub rect: Rect,
    pub mouse_passthrough: bool,
}

#[derive(Clone)]
pub struct Divider {
    pub path: Vec<usize>,
    pub direction: Direction,
    pub index: usize,
    pub sizes: Vec<u16>,
    pub rect: Rect,
}

pub fn tab_roots(doc: &LayoutDoc) -> Vec<(&str, Option<&str>, &LayoutNode)> {
    doc.tabs().collect()
}

pub fn views(node: &LayoutNode, area: Rect, panes: &[PaneInfo]) -> (Vec<View>, Vec<Divider>) {
    let mut leaves = Vec::new();
    let mut dividers = Vec::new();
    subdivide(node, area, &mut Vec::new(), &mut leaves, &mut dividers);
    for view in &mut leaves {
        if let Some(pane) = panes.iter().find(|pane| pane.id == view.pane) {
            view.mouse_passthrough = pane.presentation.mouse_passthrough;
        }
    }
    (leaves, dividers)
}

fn subdivide(
    node: &LayoutNode,
    area: Rect,
    path: &mut Vec<usize>,
    views: &mut Vec<View>,
    dividers: &mut Vec<Divider>,
) {
    if area.is_empty() {
        return;
    }
    match node {
        LayoutNode::Pty(node) => views.push(View {
            pane: node.pane_id.clone(),
            rect: area,
            mouse_passthrough: false,
        }),
        LayoutNode::Split {
            direction,
            constraints,
            children,
        } => {
            let horizontal = *direction == Direction::Horizontal;
            let length = if horizontal { area.width } else { area.height };
            let gaps = u16::from(usize::from(length) >= 2 * children.len() - 1);
            let usable = length - gaps * (children.len() as u16 - 1);
            let active: Vec<_> = constraints.iter().map(String::as_str).collect();
            let sizes = allocate(usable, &active);
            let mut offset = 0;
            for (index, (child, &size)) in children.iter().zip(&sizes).enumerate() {
                let cut = |start, length| {
                    if horizontal {
                        Rect::new(area.x + start, area.y, length, area.height)
                    } else {
                        Rect::new(area.x, area.y + start, area.width, length)
                    }
                };
                path.push(index);
                subdivide(child, cut(offset, size), path, views, dividers);
                path.pop();
                offset += size;
                if gaps != 0 && index + 1 < sizes.len() {
                    dividers.push(Divider {
                        path: path.clone(),
                        direction: *direction,
                        index,
                        sizes: sizes.clone(),
                        rect: cut(offset, gaps),
                    });
                    offset += gaps;
                }
            }
        }
        LayoutNode::Tabs { .. } => {}
    }
}

fn allocate(total: u16, constraints: &[&str]) -> Vec<u16> {
    let total = u32::from(total);
    let parsed: Vec<_> = constraints
        .iter()
        .map(|value| value.parse().unwrap_or(Constraint::Min(1)))
        .collect();
    let count = parsed.len();
    let minimum = u32::from(total >= count as u32);
    let weights: Vec<_> = parsed
        .iter()
        .map(|entry| {
            match entry {
                Constraint::Percent(p) => u32::from(*p) * total / 100,
                Constraint::Length(n) | Constraint::Min(n) => u32::from(*n),
            }
            .max(minimum)
        })
        .collect();
    let wanted: u32 = weights.iter().sum();
    if wanted > total {
        let leftover = total - minimum * count as u32;
        let scale = wanted - minimum * count as u32;
        let mut prefix = 0;
        return weights
            .iter()
            .map(|&weight| {
                let start = u64::from(prefix) * u64::from(leftover) / u64::from(scale);
                prefix += weight - minimum;
                (u64::from(minimum) + u64::from(prefix) * u64::from(leftover) / u64::from(scale)
                    - start) as u16
            })
            .collect();
    }
    let remaining = total - wanted;
    let flexible = parsed
        .iter()
        .filter(|entry| matches!(entry, Constraint::Min(_)))
        .count();
    let mut index = 0;
    weights
        .iter()
        .zip(&parsed)
        .enumerate()
        .map(|(i, (&size, entry))| {
            let extra = if flexible == 0 {
                u32::from(i + 1 == count) * remaining
            } else if matches!(entry, Constraint::Min(_)) {
                let start = index * remaining / flexible as u32;
                index += 1;
                index * remaining / flexible as u32 - start
            } else {
                0
            };
            (size + extra) as u16
        })
        .collect()
}

pub fn resized_percentages(divider: &Divider, delta: i32) -> Option<Vec<u16>> {
    let mut sizes = divider.sizes.clone();
    let left = i32::from(sizes[divider.index]);
    let right = i32::from(sizes[divider.index + 1]);
    if left + right < 2 {
        return None;
    }
    let new_left = (left + delta).clamp(1, left + right - 1);
    if new_left == left {
        return None;
    }
    sizes[divider.index] = new_left as u16;
    sizes[divider.index + 1] = (left + right - new_left) as u16;
    let available = 100 - sizes.len() as u32;
    let sum: u32 = sizes.iter().map(|size| u32::from(*size)).sum();
    let mut prefix = 0;
    // Allocate percentages cumulatively so the rounded shares add up to 100.
    let percentages = sizes
        .into_iter()
        .map(|size| {
            let start = (prefix * available + sum / 2) / sum;
            prefix += u32::from(size);
            let percent = 1 + (prefix * available + sum / 2) / sum - start;
            percent as u16
        })
        .collect();
    Some(percentages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_conserves_extent_and_respects_minimums_when_possible() {
        assert_eq!(allocate(100, &["25%", "10", "min(20)"]), [25, 10, 65]);
        assert_eq!(allocate(4, &["50%", "min(40)"]), [1, 3]);
        assert_eq!(allocate(0, &["50%", "50%"]), [0, 0]);
    }
}
