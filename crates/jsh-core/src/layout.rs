use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::ids::TabId;
use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayoutNode {
    Split {
        direction: Direction,
        ratio: f32,
        children: [Box<LayoutNode>; 2],
    },
    TabSet {
        tabs: Vec<TabId>,
        active: TabId,
    },
    Leaf {
        tab_id: TabId,
    },
}

/// 布局变换全是纯函数（见 01 §5 / 02 §3），可独立单测。
impl LayoutNode {
    pub fn leaf(tab_id: TabId) -> Self {
        Self::Leaf { tab_id }
    }

    pub fn split(first: Self, second: Self, direction: Direction, ratio: f32) -> Self {
        Self::Split {
            direction,
            ratio: ratio.clamp(0.05, 0.95),
            children: [Box::new(first), Box::new(second)],
        }
    }

    /// 布局中出现过的最大标签 id（含 TabSet 的 active）。
    /// 重启恢复布局前用它推进 `TabId` 计数器，避免新建标签复用旧 id。
    pub fn max_tab_id(&self) -> Option<TabId> {
        match self {
            Self::Leaf { tab_id } => Some(*tab_id),
            Self::TabSet { tabs, active } => {
                tabs.iter().copied().chain(std::iter::once(*active)).max()
            }
            Self::Split { children, .. } => children.iter().filter_map(|c| c.max_tab_id()).max(),
        }
    }

    pub fn contains(&self, tab: TabId) -> bool {
        match self {
            Self::Leaf { tab_id } => *tab_id == tab,
            Self::TabSet { tabs, .. } => tabs.contains(&tab),
            Self::Split { children, .. } => children.iter().any(|c| c.contains(tab)),
        }
    }

    /// 在 `anchor` 所在叶子旁切出一个新标签（新标签置于 second 侧）。
    pub fn insert_next_to(
        &self,
        anchor: TabId,
        new_tab: TabId,
        direction: Direction,
    ) -> Result<Self> {
        fn walk(
            node: &LayoutNode,
            anchor: TabId,
            new_tab: TabId,
            dir: Direction,
        ) -> Option<LayoutNode> {
            match node {
                LayoutNode::Leaf { tab_id } if *tab_id == anchor => Some(LayoutNode::split(
                    LayoutNode::leaf(anchor),
                    LayoutNode::leaf(new_tab),
                    dir,
                    0.5,
                )),
                LayoutNode::TabSet { tabs, active } if tabs.contains(&anchor) => {
                    let mut next = tabs.clone();
                    let pos = next.iter().position(|t| *t == anchor).unwrap();
                    next.insert(pos + 1, new_tab);
                    Some(LayoutNode::TabSet {
                        tabs: next,
                        active: if *active == anchor { new_tab } else { *active },
                    })
                }
                LayoutNode::Split {
                    direction,
                    ratio,
                    children,
                } => {
                    if let Some(first) = walk(&children[0], anchor, new_tab, dir) {
                        return Some(LayoutNode::Split {
                            direction: *direction,
                            ratio: *ratio,
                            children: [Box::new(first), children[1].clone()],
                        });
                    }
                    walk(&children[1], anchor, new_tab, dir).map(|second| LayoutNode::Split {
                        direction: *direction,
                        ratio: *ratio,
                        children: [children[0].clone(), Box::new(second)],
                    })
                }
                _ => None,
            }
        }

        walk(self, anchor, new_tab, direction)
            .ok_or_else(|| DomainError::user(format!("锚点标签 {anchor} 不在当前布局中")))
    }

    /// 关闭标签并收缩布局树。
    pub fn close_tab(&self, tab: TabId) -> Result<Option<Self>> {
        fn walk(node: &LayoutNode, tab: TabId) -> (Option<LayoutNode>, bool) {
            match node {
                LayoutNode::Leaf { tab_id } if *tab_id == tab => (None, true),
                LayoutNode::TabSet { tabs, active } => {
                    let mut next: Vec<TabId> = tabs.iter().copied().filter(|t| *t != tab).collect();
                    let removed = next.len() != tabs.len();
                    if !removed {
                        return (Some(node.clone()), false);
                    }
                    if next.is_empty() {
                        return (None, true);
                    }
                    let active = if *active == tab { next[0] } else { *active };
                    if next.len() == 1 {
                        return (Some(LayoutNode::leaf(next[0])), true);
                    }
                    next.shrink_to_fit();
                    (Some(LayoutNode::TabSet { tabs: next, active }), true)
                }
                LayoutNode::Split {
                    direction,
                    ratio,
                    children,
                } => {
                    let (left, lremoved) = walk(&children[0], tab);
                    if lremoved {
                        // 子树只是被修改（没有整枝消失）时必须保留兄弟节点：
                        // 直接返回 Some(l) 会把另一半布局连同其中的标签一起丢掉。
                        return match left {
                            Some(l) => (
                                Some(LayoutNode::Split {
                                    direction: *direction,
                                    ratio: *ratio,
                                    children: [Box::new(l), children[1].clone()],
                                }),
                                true,
                            ),
                            None => (Some(children[1].as_ref().clone()), true),
                        };
                    }
                    let (right, rremoved) = walk(&children[1], tab);
                    if rremoved {
                        return match right {
                            Some(r) => (
                                Some(LayoutNode::Split {
                                    direction: *direction,
                                    ratio: *ratio,
                                    children: [children[0].clone(), Box::new(r)],
                                }),
                                true,
                            ),
                            None => (Some(children[0].as_ref().clone()), true),
                        };
                    }
                    (Some(node.clone()), false)
                }
                _ => (Some(node.clone()), false),
            }
        }

        let (result, removed) = walk(self, tab);
        if !removed {
            return Err(DomainError::user(format!("标签 {tab} 不在当前布局中")));
        }
        Ok(result)
    }

    /// 交换两个标签的位置。要求 a、b 都存在于当前布局，否则拒绝，
    /// 避免用不存在的 TabId 覆盖真实标签造成布局损坏。
    pub fn swap(&self, a: TabId, b: TabId) -> Result<Self> {
        if a == b {
            return if self.contains(a) {
                Ok(self.clone())
            } else {
                Err(DomainError::user("交换的标签不在布局中"))
            };
        }
        if !self.contains(a) || !self.contains(b) {
            return Err(DomainError::user("交换的标签不在布局中"));
        }

        // 返回值：(新节点, 是否命中 a, 是否命中 b)。必须两者都命中才合法。
        fn walk(node: &LayoutNode, a: TabId, b: TabId) -> (LayoutNode, bool, bool) {
            match node {
                LayoutNode::Leaf { tab_id } if *tab_id == a => (LayoutNode::leaf(b), true, false),
                LayoutNode::Leaf { tab_id } if *tab_id == b => (LayoutNode::leaf(a), false, true),
                LayoutNode::TabSet { tabs, active } => {
                    let mut next = tabs.clone();
                    let mut found_a = false;
                    let mut found_b = false;
                    for t in next.iter_mut() {
                        if *t == a {
                            *t = b;
                            found_a = true;
                        } else if *t == b {
                            *t = a;
                            found_b = true;
                        }
                    }
                    // active 必须始终指向本 TabSet 内仍存在的标签：
                    // 若原 active 被换到了别的分支，就让它跟随换入本组的标签，
                    // 否则退回到本组第一个标签。
                    let active = if next.contains(active) {
                        *active
                    } else if *active == a && found_a && next.contains(&b) {
                        b
                    } else if *active == b && found_b && next.contains(&a) {
                        a
                    } else {
                        next.first().copied().unwrap_or(*active)
                    };
                    (LayoutNode::TabSet { tabs: next, active }, found_a, found_b)
                }
                LayoutNode::Split {
                    direction,
                    ratio,
                    children,
                } => {
                    let (l, la, lb) = walk(&children[0], a, b);
                    let (r, ra, rb) = walk(&children[1], a, b);
                    (
                        LayoutNode::Split {
                            direction: *direction,
                            ratio: *ratio,
                            children: [Box::new(l), Box::new(r)],
                        },
                        la || ra,
                        lb || rb,
                    )
                }
                _ => (node.clone(), false, false),
            }
        }

        let (result, found_a, found_b) = walk(self, a, b);
        if !found_a || !found_b {
            return Err(DomainError::user("交换的标签不在布局中"));
        }
        Ok(result)
    }

    pub fn serialize(&self) -> String {
        serde_json::to_string(self).expect("LayoutNode 序列化 infallible")
    }

    pub fn deserialize(s: &str) -> Result<Self> {
        serde_json::from_str(s).map_err(|e| DomainError::user(format!("布局反序列化失败: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> LayoutNode {
        let a = LayoutNode::leaf(TabId(1));
        let b = LayoutNode::leaf(TabId(2));
        LayoutNode::split(a, b, Direction::Horizontal, 0.5)
    }

    #[test]
    fn insert_next_to_leaf() {
        let t = tree();
        let next = t
            .insert_next_to(TabId(1), TabId(3), Direction::Vertical)
            .unwrap();
        assert!(next.contains(TabId(3)));
        assert!(next.serialize().contains("Vertical"));
    }

    #[test]
    fn close_collapses_split() {
        let t = tree();
        let after = t.close_tab(TabId(2)).unwrap().unwrap();
        assert_eq!(after, LayoutNode::leaf(TabId(1)));
        assert!(!after.contains(TabId(2)));
    }

    #[test]
    fn close_missing_is_error() {
        assert!(tree().close_tab(TabId(99)).is_err());
    }

    #[test]
    fn close_nested_tab_keeps_sibling_subtree() {
        // Split(Split(leaf1, leaf2), leaf3)：关闭 1 后必须保留 2 和 3。
        let inner = LayoutNode::split(
            LayoutNode::leaf(TabId(1)),
            LayoutNode::leaf(TabId(2)),
            Direction::Vertical,
            0.5,
        );
        let t = LayoutNode::split(
            inner,
            LayoutNode::leaf(TabId(3)),
            Direction::Horizontal,
            0.5,
        );
        let after = t.close_tab(TabId(1)).unwrap().unwrap();
        assert!(!after.contains(TabId(1)));
        assert!(after.contains(TabId(2)), "兄弟叶子 2 不能丢: {after:?}");
        assert!(after.contains(TabId(3)), "外层兄弟 3 不能丢: {after:?}");
        assert_eq!(after.max_tab_id(), Some(TabId(3)));

        // 另一侧对称：关闭 3 时保留 1/2 子树。
        let after = t.close_tab(TabId(3)).unwrap().unwrap();
        assert!(after.contains(TabId(1)) && after.contains(TabId(2)));

        // TabSet 少一个标签但未消失：同样不能丢掉兄弟。
        let set = LayoutNode::TabSet {
            tabs: vec![TabId(4), TabId(5), TabId(6)],
            active: TabId(4),
        };
        let t2 = LayoutNode::split(set, LayoutNode::leaf(TabId(7)), Direction::Horizontal, 0.5);
        let after = t2.close_tab(TabId(4)).unwrap().unwrap();
        assert!(after.contains(TabId(5)) && after.contains(TabId(6)) && after.contains(TabId(7)));
    }

    #[test]
    fn swap_changes_both_leaves() {
        let t = tree();
        let swapped = t.swap(TabId(1), TabId(2)).unwrap();
        assert!(swapped.contains(TabId(1)));
        assert!(swapped.contains(TabId(2)));
        assert_ne!(swapped.serialize(), t.serialize());
    }

    #[test]
    fn swap_missing_target_is_error() {
        let t = tree();
        // b 不在布局中：不得把 a 替换成不存在的 TabId。
        assert!(t.swap(TabId(1), TabId(99)).is_err());
        assert!(t.swap(TabId(99), TabId(1)).is_err());
        assert_eq!(t, tree());
    }

    #[test]
    fn swap_same_tab_is_noop() {
        let t = tree();
        assert_eq!(t.swap(TabId(1), TabId(1)).unwrap(), t);
    }

    #[test]
    fn swap_within_tabset() {
        let t = LayoutNode::TabSet {
            tabs: vec![TabId(1), TabId(2), TabId(3)],
            active: TabId(1),
        };
        let swapped = t.swap(TabId(1), TabId(3)).unwrap();
        assert_eq!(
            swapped,
            LayoutNode::TabSet {
                tabs: vec![TabId(3), TabId(2), TabId(1)],
                active: TabId(1), // active 跟随标签本身，而不是位置
            }
        );
    }

    #[test]
    fn swap_across_tabset_and_leaf() {
        let t = LayoutNode::split(
            LayoutNode::TabSet {
                tabs: vec![TabId(1), TabId(2)],
                active: TabId(1),
            },
            LayoutNode::leaf(TabId(3)),
            Direction::Horizontal,
            0.5,
        );
        let swapped = t.swap(TabId(1), TabId(3)).unwrap();
        assert!(swapped.contains(TabId(1)));
        assert!(swapped.contains(TabId(3)));
        // 两个 ID 都只出现一次，没有凭空多出或丢失标签。
        assert_eq!(
            swapped,
            LayoutNode::split(
                LayoutNode::TabSet {
                    tabs: vec![TabId(3), TabId(2)],
                    active: TabId(3),
                },
                LayoutNode::leaf(TabId(1)),
                Direction::Horizontal,
                0.5,
            )
        );
    }

    #[test]
    fn max_tab_id_covers_leaves_tabsets_and_splits() {
        let t = LayoutNode::split(
            LayoutNode::TabSet {
                tabs: vec![TabId(4), TabId(9)],
                active: TabId(4),
            },
            LayoutNode::leaf(TabId(7)),
            Direction::Vertical,
            0.5,
        );
        assert_eq!(t.max_tab_id(), Some(TabId(9)));
        assert_eq!(LayoutNode::leaf(TabId(3)).max_tab_id(), Some(TabId(3)));
        let empty = LayoutNode::TabSet {
            tabs: vec![],
            active: TabId(5),
        };
        assert_eq!(empty.max_tab_id(), Some(TabId(5)));
    }

    #[test]
    fn roundtrip_serde() {
        let t = tree();
        let json = t.serialize();
        assert_eq!(LayoutNode::deserialize(&json).unwrap(), t);
    }
}
