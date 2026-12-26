//! Tiling pane layout: a binary tree over session ids.
//!
//! A leaf shows one session. A split divides its area in two, either stacked
//! (`horizontal` divider) or side-by-side (vertical divider).

use ratatui::layout::Rect;

#[derive(Clone, Debug)]
pub enum Layout {
    Leaf(usize),
    Split {
        /// `true`: divider runs horizontally → children stacked (a on top).
        horizontal: bool,
        a: Box<Layout>,
        b: Box<Layout>,
    },
}

impl Layout {
    pub fn leaf(id: usize) -> Self {
        Layout::Leaf(id)
    }

    /// All session ids in the layout, in visual order.
    pub fn ids(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<usize>) {
        match self {
            Layout::Leaf(id) => out.push(*id),
            Layout::Split { a, b, .. } => {
                a.collect(out);
                b.collect(out);
            }
        }
    }

    pub fn contains(&self, id: usize) -> bool {
        match self {
            Layout::Leaf(x) => *x == id,
            Layout::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }
}

/// Compute the rect of every leaf, oldest-first in visual order.
pub fn layout_rects(layout: &Layout, area: Rect) -> Vec<(usize, Rect)> {
    let mut out = Vec::new();
    walk(layout, area, &mut out);
    out
}

fn walk(layout: &Layout, area: Rect, out: &mut Vec<(usize, Rect)>) {
    match layout {
        Layout::Leaf(id) => out.push((*id, area)),
        Layout::Split { horizontal, a, b } => {
            if *horizontal {
                let top_h = area.height.saturating_sub(1) / 2;
                if top_h == 0 {
                    walk(a, area, out);
                    walk(b, area, out);
                    return;
                }
                let top = Rect::new(area.x, area.y, area.width, top_h);
                let bot = Rect::new(
                    area.x,
                    area.y + top_h + 1,
                    area.width,
                    area.height - top_h - 1,
                );
                walk(a, top, out);
                walk(b, bot, out);
            } else {
                let left_w = area.width.saturating_sub(1) / 2;
                if left_w == 0 {
                    walk(a, area, out);
                    walk(b, area, out);
                    return;
                }
                let left = Rect::new(area.x, area.y, left_w, area.height);
                let right = Rect::new(
                    area.x + left_w + 1,
                    area.y,
                    area.width - left_w - 1,
                    area.height,
                );
                walk(a, left, out);
                walk(b, right, out);
            }
        }
    }
}

/// Split the leaf `target` in two, adding `new_id` as the new sibling.
pub fn split_leaf(layout: &Layout, target: usize, new_id: usize, horizontal: bool) -> Layout {
    match layout {
        Layout::Leaf(id) if *id == target => Layout::Split {
            horizontal,
            a: Box::new(Layout::Leaf(*id)),
            b: Box::new(Layout::Leaf(new_id)),
        },
        Layout::Leaf(_) => layout.clone(),
        Layout::Split {
            horizontal: h,
            a,
            b,
        } => Layout::Split {
            horizontal: *h,
            a: Box::new(split_leaf(a, target, new_id, horizontal)),
            b: Box::new(split_leaf(b, target, new_id, horizontal)),
        },
    }
}

/// Remove the leaf `target`. Returns `None` if the whole layout collapses.
pub fn remove_leaf(layout: &Layout, target: usize) -> Option<Layout> {
    match layout {
        Layout::Leaf(id) if *id == target => None,
        Layout::Leaf(_) => Some(layout.clone()),
        Layout::Split { horizontal, a, b } => {
            let na = remove_leaf(a, target);
            let nb = remove_leaf(b, target);
            match (na, nb) {
                (Some(a2), Some(b2)) => Some(Layout::Split {
                    horizontal: *horizontal,
                    a: Box::new(a2),
                    b: Box::new(b2),
                }),
                // One side collapsed: the sibling takes the whole area.
                (Some(a2), None) => Some(a2),
                (None, Some(b2)) => Some(b2),
                (None, None) => None,
            }
        }
    }
}

/// Replace leaf `old` with `new`.
pub fn replace_leaf(layout: &Layout, old: usize, new: usize) -> Layout {
    match layout {
        Layout::Leaf(id) if *id == old => Layout::Leaf(new),
        Layout::Leaf(_) => layout.clone(),
        Layout::Split {
            horizontal: h,
            a,
            b,
        } => Layout::Split {
            horizontal: *h,
            a: Box::new(replace_leaf(a, old, new)),
            b: Box::new(replace_leaf(b, old, new)),
        },
    }
}

/// Swap the positions of two leaves.
pub fn swap_leaf(layout: &Layout, x: usize, y: usize) -> Layout {
    if x == y {
        return layout.clone();
    }
    match layout {
        Layout::Leaf(id) => {
            if *id == x {
                Layout::Leaf(y)
            } else if *id == y {
                Layout::Leaf(x)
            } else {
                layout.clone()
            }
        }
        Layout::Split {
            horizontal: h,
            a,
            b,
        } => Layout::Split {
            horizontal: *h,
            a: Box::new(swap_leaf(a, x, y)),
            b: Box::new(swap_leaf(b, x, y)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn rects_for_side_by_side_split() {
        let layout = split_leaf(&Layout::leaf(0), 0, 1, false);
        let rects = layout_rects(&layout, r(0, 0, 11, 5));
        assert_eq!(rects.len(), 2);
        // divider consumes one column: 5 + 1 + 5
        assert_eq!(rects[0], (0, r(0, 0, 5, 5)));
        assert_eq!(rects[1], (1, r(6, 0, 5, 5)));
    }

    #[test]
    fn rects_for_stacked_split() {
        let layout = split_leaf(&Layout::leaf(0), 0, 1, true);
        let rects = layout_rects(&layout, r(0, 0, 10, 7));
        assert_eq!(rects[0], (0, r(0, 0, 10, 3)));
        assert_eq!(rects[1], (1, r(0, 4, 10, 3)));
    }

    #[test]
    fn remove_leaf_collapses_split() {
        let layout = split_leaf(&Layout::leaf(0), 0, 1, false);
        let collapsed = remove_leaf(&layout, 0).unwrap();
        assert_eq!(collapsed.ids(), vec![1]);
        assert!(remove_leaf(&Layout::leaf(7), 7).is_none());
    }

    #[test]
    fn replace_and_swap() {
        let layout = split_leaf(&Layout::leaf(0), 0, 1, false);
        let replaced = replace_leaf(&layout, 0, 2);
        assert_eq!(replaced.ids(), vec![2, 1]);
        let swapped = swap_leaf(&layout, 0, 1);
        assert_eq!(swapped.ids(), vec![1, 0]);
    }
}
