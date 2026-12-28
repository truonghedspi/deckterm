//! GUI workspace layout: a resizable binary split tree over session ids, plus
//! a saved form (session names + split ratios) persisted in `config.toml` so
//! the terminal layout can be restored across restarts.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Stable identity for a restored or workspace-launched terminal session.
/// Legacy profile-only names stay encoded as strings; tmux targets are explicit.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionTarget {
    Profile(String),
    Tmux(TmuxSessionTarget),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TmuxSessionTarget {
    kind: TmuxSessionKind,
    pub ssh_profile: String,
    pub session_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TmuxSessionKind {
    Tmux,
}

impl From<String> for SessionTarget {
    fn from(name: String) -> Self {
        Self::Profile(name)
    }
}

impl From<&str> for SessionTarget {
    fn from(name: &str) -> Self {
        Self::Profile(name.to_string())
    }
}

impl SessionTarget {
    pub fn tmux(ssh_profile: impl Into<String>, session_name: impl Into<String>) -> Self {
        Self::Tmux(TmuxSessionTarget {
            kind: TmuxSessionKind::Tmux,
            ssh_profile: ssh_profile.into(),
            session_name: session_name.into(),
        })
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::Profile(name) => name.clone(),
            Self::Tmux(target) => format!("{}:{}", target.ssh_profile, target.session_name),
        }
    }
}

/// Width/height in pixels of the draggable divider between two panes.
pub const DIVIDER: f32 = 5.0;
/// Smallest fraction of a split a pane may occupy.
pub const MIN_RATIO: f32 = 0.15;
pub const MAX_RATIO: f32 = 0.85;

/// Direction of a split.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDir {
    /// Left/right panes separated by a vertical divider (Ctrl+Shift+D).
    Vertical,
    /// Top/bottom panes separated by a horizontal divider (Ctrl+Shift+E).
    Horizontal,
}

/// Live layout tree; leaves hold session ids.
#[derive(Clone, Debug, PartialEq)]
pub enum PaneLayout {
    Leaf(usize),
    Split {
        dir: SplitDir,
        ratio: f32,
        a: Box<PaneLayout>,
        b: Box<PaneLayout>,
    },
}

impl PaneLayout {
    pub fn leaf(id: usize) -> Self {
        PaneLayout::Leaf(id)
    }

    /// All session ids in visual order.
    pub fn ids(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<usize>) {
        match self {
            PaneLayout::Leaf(id) => out.push(*id),
            PaneLayout::Split { a, b, .. } => {
                a.collect(out);
                b.collect(out);
            }
        }
    }

    pub fn contains(&self, id: usize) -> bool {
        match self {
            PaneLayout::Leaf(x) => *x == id,
            PaneLayout::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    /// Split the leaf `target` in two, placing `new_id` on the right/bottom.
    /// If `target` is not in the tree the layout is returned unchanged.
    pub fn split_leaf(&self, target: usize, new_id: usize, dir: SplitDir) -> PaneLayout {
        match self {
            PaneLayout::Leaf(id) if *id == target => PaneLayout::Split {
                dir,
                ratio: 0.5,
                a: Box::new(PaneLayout::Leaf(target)),
                b: Box::new(PaneLayout::Leaf(new_id)),
            },
            PaneLayout::Leaf(id) => PaneLayout::Leaf(*id),
            PaneLayout::Split {
                dir: d,
                ratio,
                a,
                b,
            } => PaneLayout::Split {
                dir: *d,
                ratio: *ratio,
                a: Box::new(a.split_leaf(target, new_id, dir)),
                b: Box::new(b.split_leaf(target, new_id, dir)),
            },
        }
    }

    /// Remove the leaf `target`; collapses single-child splits. Returns
    /// `None` when the whole layout becomes empty.
    pub fn remove_leaf(&self, target: usize) -> Option<PaneLayout> {
        match self {
            PaneLayout::Leaf(id) => {
                if *id == target {
                    None
                } else {
                    Some(PaneLayout::Leaf(*id))
                }
            }
            PaneLayout::Split { dir, ratio, a, b } => {
                match (a.remove_leaf(target), b.remove_leaf(target)) {
                    (Some(na), Some(nb)) => Some(PaneLayout::Split {
                        dir: *dir,
                        ratio: *ratio,
                        a: Box::new(na),
                        b: Box::new(nb),
                    }),
                    (Some(na), None) => Some(na),
                    (None, Some(nb)) => Some(nb),
                    (None, None) => None,
                }
            }
        }
    }

    /// Replace the leaf `old` with `new`.
    pub fn replace_leaf(&self, old: usize, new: usize) -> PaneLayout {
        match self {
            PaneLayout::Leaf(id) => {
                if *id == old {
                    PaneLayout::Leaf(new)
                } else {
                    PaneLayout::Leaf(*id)
                }
            }
            PaneLayout::Split { dir, ratio, a, b } => PaneLayout::Split {
                dir: *dir,
                ratio: *ratio,
                a: Box::new(a.replace_leaf(old, new)),
                b: Box::new(b.replace_leaf(old, new)),
            },
        }
    }

    /// Adjust the split ratio of the node at `path` (empty = this node).
    /// `delta` is in fraction units; the ratio stays clamped.
    pub fn adjust_ratio(&self, path: &[bool], delta: f32) -> PaneLayout {
        match self {
            PaneLayout::Leaf(id) => PaneLayout::Leaf(*id),
            PaneLayout::Split { dir, ratio, a, b } => {
                if path.is_empty() {
                    PaneLayout::Split {
                        dir: *dir,
                        ratio: (*ratio + delta).clamp(MIN_RATIO, MAX_RATIO),
                        a: a.clone(),
                        b: b.clone(),
                    }
                } else {
                    let (first, rest) = (path[0], &path[1..]);
                    PaneLayout::Split {
                        dir: *dir,
                        ratio: *ratio,
                        a: if first {
                            a.clone()
                        } else {
                            Box::new(a.adjust_ratio(rest, delta))
                        },
                        b: if first {
                            Box::new(b.adjust_ratio(rest, delta))
                        } else {
                            b.clone()
                        },
                    }
                }
            }
        }
    }

    /// Convert to the persisted form using session names.
    pub fn to_saved(&self, targets: &HashMap<usize, SessionTarget>) -> SavedLayout {
        match self {
            PaneLayout::Leaf(id) => SavedLayout::Leaf {
                name: targets
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| SessionTarget::Profile(format!("session-{id}"))),
            },
            PaneLayout::Split { dir, ratio, a, b } => SavedLayout::Split {
                dir: *dir,
                ratio: *ratio,
                a: Box::new(a.to_saved(targets)),
                b: Box::new(b.to_saved(targets)),
            },
        }
    }

    /// Rebuild a layout from its saved form; unresolved leaves collapse.
    pub fn from_saved<F: FnMut(&SessionTarget) -> Option<usize>>(
        saved: &SavedLayout,
        lookup: F,
    ) -> Option<PaneLayout> {
        let mut lookup = lookup;
        from_saved_inner(saved, &mut lookup)
    }
}

fn from_saved_inner<F: FnMut(&SessionTarget) -> Option<usize>>(
    saved: &SavedLayout,
    lookup: &mut F,
) -> Option<PaneLayout> {
    match saved {
        SavedLayout::Leaf { name } => lookup(name).map(PaneLayout::leaf),
        SavedLayout::Split { dir, ratio, a, b } => {
            let a = from_saved_inner(a, lookup);
            let b = from_saved_inner(b, lookup);
            match (a, b) {
                (Some(a), Some(b)) => Some(PaneLayout::Split {
                    dir: *dir,
                    ratio: (*ratio).clamp(MIN_RATIO, MAX_RATIO),
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
    }
}

/// Persisted layout tree (session targets instead of ephemeral session ids).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedLayout {
    Leaf {
        name: SessionTarget,
    },
    Split {
        dir: SplitDir,
        ratio: f32,
        a: Box<SavedLayout>,
        b: Box<SavedLayout>,
    },
}

impl SavedLayout {
    /// Session targets in visual order.
    pub fn targets(&self) -> Vec<SessionTarget> {
        let mut out = Vec::new();
        self.collect_targets(&mut out);
        out
    }

    fn collect_targets(&self, out: &mut Vec<SessionTarget>) {
        match self {
            SavedLayout::Leaf { name } => out.push(name.clone()),
            SavedLayout::Split { a, b, .. } => {
                a.collect_targets(out);
                b.collect_targets(out);
            }
        }
    }
}

/// Axis-aligned rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
}

#[derive(Clone, Debug)]
pub struct LeafRect {
    pub id: usize,
    pub rect: RectF,
    /// Path from the root (false = a/left/top, true = b/right/bottom).
    pub path: Vec<bool>,
}

#[derive(Clone, Debug)]
pub struct Divider {
    pub path: Vec<bool>,
    pub dir: SplitDir,
    pub rect: RectF,
    pub ratio: f32,
    /// Usable length along the split axis (total minus divider thickness).
    pub span: f32,
}

/// Compute leaf rectangles and divider rectangles for `layout` inside `area`.
pub fn compute(
    layout: &PaneLayout,
    area: RectF,
    leaves: &mut Vec<LeafRect>,
    dividers: &mut Vec<Divider>,
) {
    let mut path = Vec::new();
    walk(layout, area, &mut path, leaves, dividers);
}

fn walk(
    node: &PaneLayout,
    area: RectF,
    path: &mut Vec<bool>,
    leaves: &mut Vec<LeafRect>,
    dividers: &mut Vec<Divider>,
) {
    match node {
        PaneLayout::Leaf(id) => leaves.push(LeafRect {
            id: *id,
            rect: area,
            path: path.clone(),
        }),
        PaneLayout::Split { dir, ratio, a, b } => {
            let r = ratio.clamp(MIN_RATIO, MAX_RATIO);
            match dir {
                SplitDir::Vertical => {
                    let span = (area.w - DIVIDER).max(0.0);
                    let aw = span * r;
                    let bw = (span - aw).max(0.0);
                    let a_rect = RectF {
                        x: area.x,
                        y: area.y,
                        w: aw,
                        h: area.h,
                    };
                    let div_rect = RectF {
                        x: area.x + aw,
                        y: area.y,
                        w: DIVIDER,
                        h: area.h,
                    };
                    let b_rect = RectF {
                        x: div_rect.x + DIVIDER,
                        y: area.y,
                        w: bw,
                        h: area.h,
                    };
                    dividers.push(Divider {
                        path: path.clone(),
                        dir: *dir,
                        rect: div_rect,
                        ratio: *ratio,
                        span,
                    });
                    path.push(false);
                    walk(a, a_rect, path, leaves, dividers);
                    path.pop();
                    path.push(true);
                    walk(b, b_rect, path, leaves, dividers);
                    path.pop();
                }
                SplitDir::Horizontal => {
                    let span = (area.h - DIVIDER).max(0.0);
                    let ah = span * r;
                    let bh = (span - ah).max(0.0);
                    let a_rect = RectF {
                        x: area.x,
                        y: area.y,
                        w: area.w,
                        h: ah,
                    };
                    let div_rect = RectF {
                        x: area.x,
                        y: area.y + ah,
                        w: area.w,
                        h: DIVIDER,
                    };
                    let b_rect = RectF {
                        x: area.x,
                        y: div_rect.y + DIVIDER,
                        w: area.w,
                        h: bh,
                    };
                    dividers.push(Divider {
                        path: path.clone(),
                        dir: *dir,
                        rect: div_rect,
                        ratio: *ratio,
                        span,
                    });
                    path.push(false);
                    walk(a, a_rect, path, leaves, dividers);
                    path.pop();
                    path.push(true);
                    walk(b, b_rect, path, leaves, dividers);
                    path.pop();
                }
            }
        }
    }
}

/// Build a balanced split layout for `ids` (root split side-by-side, nested
/// levels alternate orientation). Single id → leaf; empty → `None`.
pub fn layout_from_ids(ids: &[usize]) -> Option<PaneLayout> {
    fn build(ids: &[usize], vertical: bool) -> Option<PaneLayout> {
        match ids.len() {
            0 => None,
            1 => Some(PaneLayout::leaf(ids[0])),
            n => {
                let mid = n / 2;
                let a = build(&ids[..mid], !vertical);
                let b = build(&ids[mid..], !vertical);
                match (a, b) {
                    (Some(a), Some(b)) => Some(PaneLayout::Split {
                        dir: if vertical {
                            SplitDir::Vertical
                        } else {
                            SplitDir::Horizontal
                        },
                        ratio: 0.5,
                        a: Box::new(a),
                        b: Box::new(b),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }
    build(ids, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_remove_leaves() {
        let l = PaneLayout::leaf(1)
            .split_leaf(1, 2, SplitDir::Vertical)
            .split_leaf(2, 3, SplitDir::Horizontal);
        assert_eq!(l.ids(), vec![1, 2, 3]);
        assert!(l.contains(3));
        let reduced = l.remove_leaf(2).unwrap();
        assert_eq!(reduced.ids(), vec![1, 3]);
        assert_eq!(reduced.remove_leaf(1).unwrap().ids(), vec![3]);
        assert!(reduced.remove_leaf(3).unwrap().remove_leaf(1).is_none());
    }

    #[test]
    fn replace_leaf_keeps_structure() {
        let l = PaneLayout::leaf(1).split_leaf(1, 2, SplitDir::Vertical);
        let r = l.replace_leaf(2, 9);
        assert_eq!(r.ids(), vec![1, 9]);
        assert!(!r.contains(2));
        // Splitting a missing leaf is a no-op.
        assert_eq!(r.split_leaf(42, 7, SplitDir::Vertical), r);
    }

    #[test]
    fn ratio_adjustment_is_clamped() {
        let l = PaneLayout::leaf(1).split_leaf(1, 2, SplitDir::Vertical);
        let l = l.adjust_ratio(&[], 0.2);
        match &l {
            PaneLayout::Split { ratio, .. } => assert!((*ratio - 0.7).abs() < 1e-6),
            _ => panic!("expected split"),
        }
        let l = l.adjust_ratio(&[], 5.0);
        match &l {
            PaneLayout::Split { ratio, .. } => assert_eq!(*ratio, MAX_RATIO),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn saved_layout_roundtrip_and_collapse() {
        let ps = SessionTarget::Profile("ps".into());
        let cmd = SessionTarget::Profile("cmd".into());
        let mut targets = HashMap::new();
        targets.insert(1, ps.clone());
        targets.insert(2, cmd.clone());
        let l = PaneLayout::leaf(1).split_leaf(1, 2, SplitDir::Horizontal);
        let saved = l.to_saved(&targets);
        assert_eq!(saved.targets(), vec![ps.clone(), cmd.clone()]);
        let restored = PaneLayout::from_saved(&saved, |target| match target {
            SessionTarget::Profile(name) if name == "ps" => Some(10),
            SessionTarget::Profile(name) if name == "cmd" => Some(20),
            _ => None,
        })
        .unwrap();
        assert_eq!(restored.ids(), vec![10, 20]);
        // Unknown leaf collapses the split down to the surviving leaf.
        let collapsed = PaneLayout::from_saved(&saved, |target| {
            matches!(target, SessionTarget::Profile(name) if name == "ps").then_some(10)
        })
        .unwrap();
        assert_eq!(collapsed, PaneLayout::Leaf(10));
        assert!(PaneLayout::from_saved(&saved, |_| None).is_none());
    }

    #[test]
    fn typed_tmux_target_roundtrips_with_legacy_profile_strings() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Targets {
            sessions: Vec<SessionTarget>,
        }

        let parsed: Targets = toml::from_str(
            r#"sessions = [
                "prod",
                { kind = "tmux", ssh_profile = "prod", session_name = "api" },
            ]"#,
        )
        .unwrap();
        assert_eq!(
            parsed.sessions,
            vec![
                SessionTarget::Profile("prod".into()),
                SessionTarget::tmux("prod", "api"),
            ]
        );
        let encoded = toml::to_string(&parsed).unwrap();
        let decoded: Targets = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded, parsed);
    }

    #[test]
    fn balanced_layout_for_workspace_ids() {
        assert!(layout_from_ids(&[]).is_none());
        assert_eq!(layout_from_ids(&[7]), Some(PaneLayout::Leaf(7)));
        let two = layout_from_ids(&[1, 2]).unwrap();
        assert_eq!(two.ids(), vec![1, 2]);
        match two {
            PaneLayout::Split { dir, .. } => assert_eq!(dir, SplitDir::Vertical),
            _ => panic!("expected split"),
        }
        let three = layout_from_ids(&[1, 2, 3]).unwrap();
        assert_eq!(three.ids(), vec![1, 2, 3]);
        match three {
            PaneLayout::Split { dir, a, b, .. } => {
                assert_eq!(dir, SplitDir::Vertical);
                assert_eq!(*a, PaneLayout::Leaf(1));
                match *b {
                    PaneLayout::Split { dir, .. } => assert_eq!(dir, SplitDir::Horizontal),
                    _ => panic!("expected nested horizontal split"),
                }
            }
            _ => panic!("expected split"),
        }
        let four = layout_from_ids(&[1, 2, 3, 4]).unwrap();
        assert_eq!(four.ids(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn compute_vertical_split_with_divider() {
        let l = PaneLayout::leaf(1).split_leaf(1, 2, SplitDir::Vertical);
        let area = RectF {
            x: 0.0,
            y: 0.0,
            w: 205.0,
            h: 100.0,
        };
        let mut leaves = Vec::new();
        let mut dividers = Vec::new();
        compute(&l, area, &mut leaves, &mut dividers);
        assert_eq!(leaves.len(), 2);
        assert_eq!(dividers.len(), 1);
        assert_eq!(leaves[0].id, 1);
        assert_eq!(leaves[1].id, 2);
        // 205 - 5 divider = 200 usable -> 100 each.
        assert!((leaves[0].rect.w - 100.0).abs() < 1e-4);
        assert!((leaves[1].rect.x - 105.0).abs() < 1e-4);
        assert!((dividers[0].span - 200.0).abs() < 1e-4);
        assert_eq!(dividers[0].dir, SplitDir::Vertical);
    }
}
