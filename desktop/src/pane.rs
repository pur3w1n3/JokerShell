//! Recursive pane tree model, layout and PaneTemplate persistence helpers.

use jsh_prefs::{PaneDirection, PaneTemplate};

pub(crate) const MAX_PANES: usize = 4;
pub(crate) const TREE_RATIO_MIN: f32 = 0.05;
pub(crate) const TREE_RATIO_MAX: f32 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SplitDirection {
    /// Left/right columns (`columns` toolbar icon).
    Horizontal,
    /// Top/bottom rows (`rows` toolbar icon).
    Vertical,
}

impl SplitDirection {
    pub(crate) fn code(self) -> i32 {
        match self {
            SplitDirection::Horizontal => 0,
            SplitDirection::Vertical => 1,
        }
    }

    pub(crate) fn from_code(code: i32) -> Self {
        if code == 1 {
            SplitDirection::Vertical
        } else {
            SplitDirection::Horizontal
        }
    }

    pub(crate) fn from_pref(dir: PaneDirection) -> Self {
        match dir {
            PaneDirection::Horizontal => SplitDirection::Horizontal,
            PaneDirection::Vertical => SplitDirection::Vertical,
        }
    }

    pub(crate) fn to_pref(self) -> PaneDirection {
        match self {
            SplitDirection::Horizontal => PaneDirection::Horizontal,
            SplitDirection::Vertical => PaneDirection::Vertical,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            SplitDirection::Horizontal => "左右分屏",
            SplitDirection::Vertical => "上下分屏",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PaneNode {
    Leaf {
        id: i32,
        session_id: Option<i32>,
    },
    Split {
        id: i32,
        direction: SplitDirection,
        ratio: f32,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PaneState {
    pub root: PaneNode,
    pub active_leaf: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LayoutRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LayoutRect {
    pub fn whole() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LeafLayout {
    pub leaf_id: i32,
    pub session_id: Option<i32>,
    pub rect: LayoutRect,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DividerLayout {
    pub split_id: i32,
    /// 0 horizontal (vertical bar), 1 vertical (horizontal bar).
    pub direction: i32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub ratio: f32,
}

pub(crate) fn clamp_tree_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(TREE_RATIO_MIN, TREE_RATIO_MAX)
    } else {
        0.5
    }
}

impl PaneNode {
    pub fn leaf(id: i32, session_id: Option<i32>) -> Self {
        PaneNode::Leaf { id, session_id }
    }

    pub fn is_split(&self) -> bool {
        matches!(self, PaneNode::Split { .. })
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            PaneNode::Leaf { .. } => 1,
            PaneNode::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn ordered_leaves(&self) -> Vec<(i32, Option<i32>)> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<(i32, Option<i32>)>) {
        match self {
            PaneNode::Leaf { id, session_id } => out.push((*id, *session_id)),
            PaneNode::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    pub fn leaf_ids(&self) -> Vec<i32> {
        self.ordered_leaves()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    pub fn session_ids(&self) -> Vec<i32> {
        self.ordered_leaves()
            .into_iter()
            .filter_map(|(_, sid)| sid)
            .collect()
    }

    pub fn first_leaf_id(&self) -> i32 {
        match self {
            PaneNode::Leaf { id, .. } => *id,
            PaneNode::Split { first, .. } => first.first_leaf_id(),
        }
    }

    pub fn contains_leaf(&self, leaf_id: i32) -> bool {
        match self {
            PaneNode::Leaf { id, .. } => *id == leaf_id,
            PaneNode::Split { first, second, .. } => {
                first.contains_leaf(leaf_id) || second.contains_leaf(leaf_id)
            }
        }
    }

    pub fn leaf_binding(&self, leaf_id: i32) -> Option<Option<i32>> {
        match self {
            PaneNode::Leaf { id, session_id } => (*id == leaf_id).then_some(*session_id),
            PaneNode::Split { first, second, .. } => first
                .leaf_binding(leaf_id)
                .or_else(|| second.leaf_binding(leaf_id)),
        }
    }

    pub fn set_leaf_binding(&mut self, leaf_id: i32, sid: Option<i32>) -> bool {
        match self {
            PaneNode::Leaf { id, session_id } => {
                if *id == leaf_id {
                    *session_id = sid;
                    true
                } else {
                    false
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.set_leaf_binding(leaf_id, sid) || second.set_leaf_binding(leaf_id, sid)
            }
        }
    }

    pub fn split_leaf(
        &mut self,
        leaf_id: i32,
        direction: SplitDirection,
        new_leaf_id: i32,
        new_split_id: i32,
        ratio: f32,
    ) -> Result<(), String> {
        if self.leaf_count() >= MAX_PANES {
            return Err(format!("最多支持 {MAX_PANES} 个终端窗格，请先关闭一个窗格"));
        }
        if !self.split_leaf_inner(leaf_id, direction, new_leaf_id, new_split_id, ratio) {
            return Err("找不到要拆分的窗格".into());
        }
        Ok(())
    }

    fn split_leaf_inner(
        &mut self,
        leaf_id: i32,
        direction: SplitDirection,
        new_leaf_id: i32,
        new_split_id: i32,
        ratio: f32,
    ) -> bool {
        match self {
            PaneNode::Leaf { id, session_id } => {
                if *id != leaf_id {
                    return false;
                }
                let existing = PaneNode::Leaf {
                    id: *id,
                    session_id: *session_id,
                };
                let fresh = PaneNode::Leaf {
                    id: new_leaf_id,
                    session_id: None,
                };
                *self = PaneNode::Split {
                    id: new_split_id,
                    direction,
                    ratio: clamp_tree_ratio(ratio),
                    first: Box::new(existing),
                    second: Box::new(fresh),
                };
                true
            }
            PaneNode::Split { first, second, .. } => {
                first.split_leaf_inner(leaf_id, direction, new_leaf_id, new_split_id, ratio)
                    || second.split_leaf_inner(leaf_id, direction, new_leaf_id, new_split_id, ratio)
            }
        }
    }

    pub fn remove_leaf(&mut self, leaf_id: i32) -> LeafRemoval {
        let ordered = self.ordered_leaves();
        let pos = ordered.iter().position(|(id, _)| *id == leaf_id);
        let Some(pos) = pos else {
            return LeafRemoval::default();
        };
        let removed_sid = ordered[pos].1;
        let neighbor = ordered
            .get(pos + 1)
            .or_else(|| pos.checked_sub(1).and_then(|p| ordered.get(p)))
            .map(|(id, _)| *id);
        let mut removed = false;
        let node = Self::remove_inner(self.clone(), leaf_id, &mut removed);
        LeafRemoval {
            node,
            removed_sid,
            neighbor_leaf: neighbor,
            removed,
        }
    }

    fn remove_inner(node: PaneNode, leaf_id: i32, removed: &mut bool) -> Option<PaneNode> {
        match node {
            PaneNode::Leaf { id, session_id } => {
                if id == leaf_id {
                    *removed = true;
                    None
                } else {
                    Some(PaneNode::Leaf { id, session_id })
                }
            }
            PaneNode::Split {
                id,
                direction,
                ratio,
                first,
                second,
            } => {
                let f = Self::remove_inner(*first, leaf_id, removed);
                let s = Self::remove_inner(*second, leaf_id, removed);
                match (f, s) {
                    (Some(a), Some(b)) => Some(PaneNode::Split {
                        id,
                        direction,
                        ratio,
                        first: Box::new(a),
                        second: Box::new(b),
                    }),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            }
        }
    }

    pub fn update_split_ratio(&mut self, split_id: i32, ratio: f32) -> bool {
        match self {
            PaneNode::Leaf { .. } => false,
            PaneNode::Split {
                id,
                ratio: current,
                first,
                second,
                ..
            } => {
                if *id == split_id {
                    *current = clamp_tree_ratio(ratio);
                    true
                } else {
                    first.update_split_ratio(split_id, ratio)
                        || second.update_split_ratio(split_id, ratio)
                }
            }
        }
    }

    pub fn to_template(&self) -> PaneTemplate {
        match self {
            PaneNode::Leaf { .. } => PaneTemplate::Leaf,
            PaneNode::Split {
                direction,
                ratio,
                first,
                second,
                ..
            } => PaneTemplate::Split {
                direction: direction.to_pref(),
                ratio: f64::from(clamp_tree_ratio(*ratio)),
                first: Box::new(first.to_template()),
                second: Box::new(second.to_template()),
            },
        }
    }

    pub fn from_template(template: &PaneTemplate, primary_sid: i32, next_id: &mut i32) -> PaneNode {
        let mut assigned = false;
        let mut leaves = 0usize;
        Self::from_template_inner(
            template,
            primary_sid,
            &mut assigned,
            &mut leaves,
            next_id,
            0,
        )
        .unwrap_or_else(|| {
            *next_id += 1;
            PaneNode::Leaf {
                id: *next_id,
                session_id: Some(primary_sid),
            }
        })
    }

    fn from_template_inner(
        template: &PaneTemplate,
        primary_sid: i32,
        assigned: &mut bool,
        leaves: &mut usize,
        next_id: &mut i32,
        depth: usize,
    ) -> Option<PaneNode> {
        if depth > jsh_prefs::MAX_PANE_TEMPLATE_DEPTH {
            return None;
        }
        match template {
            PaneTemplate::Leaf => {
                if *leaves >= MAX_PANES {
                    return None;
                }
                *next_id += 1;
                let id = *next_id;
                let sid = if !*assigned {
                    *assigned = true;
                    Some(primary_sid)
                } else {
                    None
                };
                *leaves += 1;
                Some(PaneNode::Leaf {
                    id,
                    session_id: sid,
                })
            }
            PaneTemplate::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                let f = Self::from_template_inner(
                    first,
                    primary_sid,
                    assigned,
                    leaves,
                    next_id,
                    depth + 1,
                );
                let s = Self::from_template_inner(
                    second,
                    primary_sid,
                    assigned,
                    leaves,
                    next_id,
                    depth + 1,
                );
                match (f, s) {
                    (Some(a), Some(b)) => {
                        *next_id += 1;
                        let id = *next_id;
                        Some(PaneNode::Split {
                            id,
                            direction: SplitDirection::from_pref(*direction),
                            ratio: clamp_tree_ratio(*ratio as f32),
                            first: Box::new(a),
                            second: Box::new(b),
                        })
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            }
        }
    }

    /// 子树中的最大节点 id（叶或分隔节点）；合并进主窗口后用于把主窗口的
    /// `next_pane_id` 抬到所有导入节点之上，避免后续分配撞号。
    pub fn max_node_id(&self) -> i32 {
        match self {
            PaneNode::Leaf { id, .. } => *id,
            PaneNode::Split {
                id, first, second, ..
            } => (*id).max(first.max_node_id()).max(second.max_node_id()),
        }
    }

    /// 按映射表重映射叶子上的会话 id（用于跨窗口合并）。
    pub fn remap_sessions(&mut self, map: &std::collections::HashMap<i32, i32>) {
        match self {
            PaneNode::Leaf { session_id, .. } => {
                if let Some(old) = session_id {
                    if let Some(new_id) = map.get(old) {
                        *old = *new_id;
                    }
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.remap_sessions(map);
                second.remap_sessions(map);
            }
        }
    }

    pub fn layout(&self) -> (Vec<LeafLayout>, Vec<DividerLayout>) {
        let mut leaves = Vec::new();
        let mut dividers = Vec::new();
        self.layout_walk(LayoutRect::whole(), &mut leaves, &mut dividers);
        (leaves, dividers)
    }

    fn layout_walk(
        &self,
        rect: LayoutRect,
        leaves: &mut Vec<LeafLayout>,
        dividers: &mut Vec<DividerLayout>,
    ) {
        match self {
            PaneNode::Leaf { id, session_id } => leaves.push(LeafLayout {
                leaf_id: *id,
                session_id: *session_id,
                rect,
            }),
            PaneNode::Split {
                id,
                direction,
                ratio,
                first,
                second,
            } => {
                let ratio = clamp_tree_ratio(*ratio);
                dividers.push(DividerLayout {
                    split_id: *id,
                    direction: direction.code(),
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    ratio,
                });
                match direction {
                    SplitDirection::Horizontal => {
                        let a = LayoutRect {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w * ratio,
                            h: rect.h,
                        };
                        let b = LayoutRect {
                            x: rect.x + rect.w * ratio,
                            y: rect.y,
                            w: rect.w * (1.0 - ratio),
                            h: rect.h,
                        };
                        first.layout_walk(a, leaves, dividers);
                        second.layout_walk(b, leaves, dividers);
                    }
                    SplitDirection::Vertical => {
                        let a = LayoutRect {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w,
                            h: rect.h * ratio,
                        };
                        let b = LayoutRect {
                            x: rect.x,
                            y: rect.y + rect.h * ratio,
                            w: rect.w,
                            h: rect.h * (1.0 - ratio),
                        };
                        first.layout_walk(a, leaves, dividers);
                        second.layout_walk(b, leaves, dividers);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LeafRemoval {
    pub node: Option<PaneNode>,
    pub removed_sid: Option<i32>,
    pub neighbor_leaf: Option<i32>,
    pub removed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_partitions_whole_area_and_non_overlapping() {
        let tree = PaneNode::Split {
            id: 10,
            direction: SplitDirection::Horizontal,
            ratio: 0.5,
            first: Box::new(PaneNode::Leaf {
                id: 1,
                session_id: Some(1),
            }),
            second: Box::new(PaneNode::Split {
                id: 11,
                direction: SplitDirection::Vertical,
                ratio: 0.4,
                first: Box::new(PaneNode::Leaf {
                    id: 2,
                    session_id: Some(2),
                }),
                second: Box::new(PaneNode::Leaf {
                    id: 3,
                    session_id: None,
                }),
            }),
        };
        let (leaves, dividers) = tree.layout();
        assert_eq!(leaves.len(), 3);
        assert_eq!(dividers.len(), 2);
        let area: f32 = leaves.iter().map(|l| l.rect.w * l.rect.h).sum();
        assert!((area - 1.0).abs() < 1e-5);
        for i in 0..leaves.len() {
            for j in i + 1..leaves.len() {
                let a = &leaves[i].rect;
                let b = &leaves[j].rect;
                let overlap_w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let overlap_h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(overlap_w <= 1e-5 || overlap_h <= 1e-5);
            }
        }
    }

    #[test]
    fn template_roundtrip_is_recursive_and_capped() {
        let tpl = PaneTemplate::Split {
            direction: PaneDirection::Horizontal,
            ratio: 0.4,
            first: Box::new(PaneTemplate::Leaf),
            second: Box::new(PaneTemplate::Split {
                direction: PaneDirection::Vertical,
                ratio: 0.6,
                first: Box::new(PaneTemplate::Leaf),
                second: Box::new(PaneTemplate::Leaf),
            }),
        };
        let mut next_id = 0;
        let tree = PaneNode::from_template(&tpl, 42, &mut next_id);
        assert_eq!(tree.leaf_count(), 3);
        assert_eq!(
            tree.ordered_leaves()
                .iter()
                .filter(|(_, s)| s.is_some())
                .count(),
            1
        );
        // f32 布局比例转回 f64 模板时存在极小的浮点误差，按容差核对嵌套结构。
        match tree.to_template() {
            PaneTemplate::Split {
                direction: PaneDirection::Horizontal,
                ratio,
                first,
                second,
            } => {
                assert!((ratio - 0.4).abs() < 1e-5);
                assert!(matches!(*first, PaneTemplate::Leaf));
                match *second {
                    PaneTemplate::Split {
                        direction: PaneDirection::Vertical,
                        ratio,
                        first,
                        second,
                    } => {
                        assert!((ratio - 0.6).abs() < 1e-5);
                        assert!(matches!(*first, PaneTemplate::Leaf));
                        assert!(matches!(*second, PaneTemplate::Leaf));
                    }
                    other => panic!("嵌套模板不符合预期: {other:?}"),
                }
            }
            other => panic!("根模板不符合预期: {other:?}"),
        }
    }
}
