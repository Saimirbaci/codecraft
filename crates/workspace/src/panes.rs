//! The pane grid of Terminal Mode: a window tiled with panes, each showing one view (a terminal
//! today; other kinds of view plug in through [`PaneView`]).
//!
//! The layout is a tree: a split lays its children side by side ([`PaneAxis::Row`]) or stacked
//! ([`PaneAxis::Column`]), each with a weight (its share of the split, the weights sum to 1).
//! Splits have any number of children, so a 3×3 grid is three rows of three equal panes. Pure
//! data: geometry is computed for a given area so the UI and the commands agree.

use serde::{Deserialize, Serialize};

pub type PaneId = u64;

/// The smallest share of a split a pane can be resized to.
pub const MIN_WEIGHT: f32 = 0.05;

/// What a pane shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PaneView {
    /// A terminal tab (`TerminalTab::id`).
    Terminal { tab: u64 },
    /// A web page (`WebPage::id`).
    Web { page: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneAxis {
    /// Children side by side (Split Right).
    Row,
    /// Children stacked (Split Down).
    Column,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            _ => None,
        }
    }
    fn axis(self) -> PaneAxis {
        match self {
            Self::Left | Self::Right => PaneAxis::Row,
            Self::Up | Self::Down => PaneAxis::Column,
        }
    }
    fn forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: PaneId,
    pub view: PaneView,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PaneNode {
    Leaf { pane: Pane },
    Split { axis: PaneAxis, children: Vec<PaneNode>, weights: Vec<f32> },
}

/// An axis-aligned rectangle (`x`, `y`: top-left).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PaneRect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w: w.max(0.0), h: h.max(0.0) }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

/// A draggable boundary between two children of a split: `path` leads from the root to the
/// split, `index` is the child before the boundary.
#[derive(Clone, Debug, PartialEq)]
pub struct Divider {
    pub path: Vec<usize>,
    pub index: usize,
    pub axis: PaneAxis,
    /// The boundary's strip (the gap between the two children).
    pub rect: PaneRect,
    /// The whole split's rectangle.
    pub outer: PaneRect,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneLayout {
    pub root: Option<PaneNode>,
    pub focus: Option<PaneId>,
    /// The focused pane fills the area (the others keep running, unpainted).
    #[serde(default)]
    pub zoomed: bool,
    #[serde(default)]
    next_id: PaneId,
}

/// Terminal Mode in a saved session: the layout's terminal leaves index the snapshot's
/// terminals and its web leaves index `web`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanesSnapshot {
    pub mode: bool,
    pub layout: PaneLayout,
    /// The web panes' addresses.
    pub web: Vec<String>,
}

impl PaneLayout {
    /// Change every pane's view with `f`; panes it maps to `None` are removed.
    pub fn map_views(&mut self, mut f: impl FnMut(&PaneView) -> Option<PaneView>) {
        let panes: Vec<(PaneId, PaneView)> = self.panes().iter().map(|p| (p.id, p.view.clone())).collect();
        for (id, view) in panes {
            match f(&view) {
                Some(v) => {
                    self.set_view(id, v);
                }
                None => {
                    self.remove(id);
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// The panes in reading order (left to right, top to bottom through the tree).
    pub fn panes(&self) -> Vec<&Pane> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            collect(root, &mut out);
        }
        out
    }

    pub fn len(&self) -> usize {
        self.panes().len()
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes().into_iter().find(|p| p.id == id)
    }

    pub fn find(&self, view: &PaneView) -> Option<PaneId> {
        self.panes().into_iter().find(|p| &p.view == view).map(|p| p.id)
    }

    pub fn focused(&self) -> Option<&Pane> {
        self.focus.and_then(|id| self.pane(id))
    }

    /// Replace a pane's view.
    pub fn set_view(&mut self, id: PaneId, view: PaneView) -> bool {
        match self.root.as_mut().and_then(|r| leaf_mut(r, id)) {
            Some(pane) => {
                pane.view = view;
                true
            }
            None => false,
        }
    }

    fn new_id(&mut self) -> PaneId {
        self.next_id = self.next_id.saturating_add(1);
        self.next_id
    }

    /// Add a pane next to `target` (after it along `axis`); the first pane becomes the root.
    /// Without a target (or an unknown one) the pane is added beside the whole layout. The new
    /// pane takes half of the target's share. Returns its id (not focused).
    pub fn add(&mut self, view: PaneView, target: Option<PaneId>, axis: PaneAxis) -> PaneId {
        let id = self.new_id();
        let pane = Pane { id, view };
        let Some(root) = self.root.take() else {
            self.root = Some(PaneNode::Leaf { pane });
            return id;
        };
        let path = target.and_then(|t| path_to(&root, t));
        let mut root = root;
        match path {
            Some(path) => insert_at(&mut root, &path, pane, axis),
            None => {
                root = PaneNode::Split { axis, children: vec![root, PaneNode::Leaf { pane }], weights: vec![0.5, 0.5] };
            }
        }
        self.root = Some(normalize(root));
        id
    }

    /// Remove a pane. When it had focus, focus moves to the pane before it (or after it).
    pub fn remove(&mut self, id: PaneId) -> bool {
        let order: Vec<PaneId> = self.panes().iter().map(|p| p.id).collect();
        let Some(pos) = order.iter().position(|p| *p == id) else { return false };
        let Some(root) = self.root.take() else { return false };
        self.root = remove_leaf(root, id).map(normalize);
        if self.focus == Some(id) || self.focus.is_none() {
            let next = pos.checked_sub(1).and_then(|i| order.get(i)).or_else(|| order.get(pos + 1)).copied();
            self.focus = next.filter(|n| *n != id);
        }
        if self.root.is_none() {
            self.focus = None;
            self.zoomed = false;
        }
        true
    }

    /// Lay `views` out as a grid of `cols` columns (rows of equal panes, the last row may be
    /// shorter). Pane ids are new; focus goes to the first pane.
    pub fn grid(&mut self, views: Vec<PaneView>, cols: usize) {
        let cols = cols.max(1);
        let mut rows: Vec<PaneNode> = Vec::new();
        let mut row: Vec<PaneNode> = Vec::new();
        for view in views {
            let id = self.new_id();
            row.push(PaneNode::Leaf { pane: Pane { id, view } });
            if row.len() == cols {
                rows.push(equal(PaneAxis::Row, std::mem::take(&mut row)));
            }
        }
        if !row.is_empty() {
            rows.push(equal(PaneAxis::Row, row));
        }
        self.root = if rows.is_empty() { None } else { Some(normalize(equal(PaneAxis::Column, rows))) };
        self.focus = self.panes().first().map(|p| p.id);
        self.zoomed = false;
    }

    /// Columns for an automatic grid of `n` panes: the smallest square that holds them.
    pub fn tile_columns(n: usize) -> usize {
        (1..=n.max(1)).find(|c| c * c >= n).unwrap_or(1)
    }

    /// Give every split's children equal shares.
    pub fn equalize(&mut self) {
        if let Some(root) = self.root.as_mut() {
            equalize(root);
        }
    }

    /// Each pane's rectangle in `area`, panes separated by `gap`. A zoomed layout shows only
    /// the focused pane.
    pub fn rects(&self, area: PaneRect, gap: f32) -> Vec<(PaneId, PaneRect)> {
        let mut out = Vec::new();
        if self.zoomed
            && let Some(f) = self.focused()
        {
            out.push((f.id, area));
            return out;
        }
        if let Some(root) = &self.root {
            layout(root, area, gap, &mut Vec::new(), &mut out, &mut Vec::new());
        }
        out
    }

    /// The boundaries that can be dragged (none while zoomed).
    pub fn dividers(&self, area: PaneRect, gap: f32) -> Vec<Divider> {
        let mut out = Vec::new();
        if self.zoomed {
            return out;
        }
        if let Some(root) = &self.root {
            layout(root, area, gap, &mut Vec::new(), &mut Vec::new(), &mut out);
        }
        out
    }

    /// Move the boundary after child `index` of the split at `path` to `frac` (0..1 of the split).
    pub fn set_divider(&mut self, path: &[usize], index: usize, frac: f32) -> bool {
        let Some(PaneNode::Split { weights, .. }) = self.root.as_mut().and_then(|r| node_mut(r, path)) else {
            return false;
        };
        let (Some(&a), Some(&b)) = (weights.get(index), weights.get(index + 1)) else { return false };
        let before: f32 = weights.iter().take(index).sum();
        let pair = a + b;
        let new_a = (frac - before).clamp(MIN_WEIGHT.min(pair / 2.0), (pair - MIN_WEIGHT).max(pair / 2.0));
        if let Some(w) = weights.get_mut(index) {
            *w = new_a;
        }
        if let Some(w) = weights.get_mut(index + 1) {
            *w = pair - new_a;
        }
        true
    }

    /// The pane next to `from` in `dir` (the one overlapping it most, then the closest).
    pub fn neighbor(&self, from: PaneId, dir: Direction, area: PaneRect) -> Option<PaneId> {
        // Directions follow the whole layout, also while one pane is zoomed.
        let mut rects = Vec::new();
        if let Some(root) = &self.root {
            layout(root, area, 0.0, &mut Vec::new(), &mut rects, &mut Vec::new());
        }
        let (_, a) = rects.iter().find(|(id, _)| *id == from)?;
        let eps = 0.5;
        rects
            .iter()
            .filter(|(id, _)| *id != from)
            .filter_map(|(id, b)| {
                let (gap, overlap) = match dir {
                    Direction::Right => (b.x - a.right(), span_overlap(a.y, a.bottom(), b.y, b.bottom())),
                    Direction::Left => (a.x - b.right(), span_overlap(a.y, a.bottom(), b.y, b.bottom())),
                    Direction::Down => (b.y - a.bottom(), span_overlap(a.x, a.right(), b.x, b.right())),
                    Direction::Up => (a.y - b.bottom(), span_overlap(a.x, a.right(), b.x, b.right())),
                };
                (gap > -eps && overlap > 0.0).then_some((*id, gap, overlap, *b))
            })
            .min_by(|x, y| {
                x.1.total_cmp(&y.1).then(y.2.total_cmp(&x.2)).then_with(|| {
                    let d = |r: &PaneRect| {
                        let (cx, cy) = r.center();
                        let (ax, ay) = a.center();
                        (cx - ax).abs() + (cy - ay).abs()
                    };
                    d(&x.3).total_cmp(&d(&y.3))
                })
            })
            .map(|(id, ..)| id)
    }

    /// The pane after (or before) `from` in reading order, wrapping around.
    pub fn cycle(&self, from: Option<PaneId>, forward: bool) -> Option<PaneId> {
        let order: Vec<PaneId> = self.panes().iter().map(|p| p.id).collect();
        let n = order.len();
        if n == 0 {
            return None;
        }
        let pos = from.and_then(|f| order.iter().position(|p| *p == f));
        let next = match (pos, forward) {
            (None, _) => 0,
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
        };
        order.get(next).copied()
    }

    /// Move the boundary of `id` nearest to `dir` by `step` (a share of the split): Right grows
    /// the pane rightwards, or, for the last pane of its row, shrinks it from the left.
    pub fn resize(&mut self, id: PaneId, dir: Direction, step: f32) -> bool {
        let Some(root) = self.root.as_ref() else { return false };
        let Some(path) = path_to(root, id) else { return false };
        // The nearest enclosing split along the direction's axis with a neighbour to move.
        for depth in (0..path.len()).rev() {
            let (split_path, rest) = path.split_at(depth);
            let Some(&child) = rest.first() else { continue };
            let Some(PaneNode::Split { axis, weights, .. }) = self.root.as_mut().and_then(|r| node_mut(r, split_path))
            else {
                continue;
            };
            if *axis != dir.axis() || weights.len() < 2 {
                continue;
            }
            // The boundary to move: after the child when it has a next sibling, else before it.
            let (index, grow_first) =
                if child + 1 < weights.len() { (child, dir.forward()) } else { (child - 1, dir.forward()) };
            let (Some(&a), Some(&b)) = (weights.get(index), weights.get(index + 1)) else { return false };
            let delta = if grow_first { step } else { -step };
            let new_a = (a + delta).clamp(MIN_WEIGHT, a + b - MIN_WEIGHT);
            if let Some(w) = weights.get_mut(index) {
                *w = new_a;
            }
            if let Some(w) = weights.get_mut(index + 1) {
                *w = a + b - new_a;
            }
            return true;
        }
        false
    }

    /// Exchange the views of two panes (their places stay; the views move).
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> bool {
        let (Some(va), Some(vb)) = (self.pane(a).map(|p| p.view.clone()), self.pane(b).map(|p| p.view.clone())) else {
            return false;
        };
        self.set_view(a, vb) && self.set_view(b, va)
    }
}

fn span_overlap(a0: f32, a1: f32, b0: f32, b1: f32) -> f32 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
}

fn collect<'a>(node: &'a PaneNode, out: &mut Vec<&'a Pane>) {
    match node {
        PaneNode::Leaf { pane } => out.push(pane),
        PaneNode::Split { children, .. } => children.iter().for_each(|c| collect(c, out)),
    }
}

fn equal(axis: PaneAxis, children: Vec<PaneNode>) -> PaneNode {
    let n = children.len().max(1) as f32;
    let weights = vec![1.0 / n; children.len()];
    PaneNode::Split { axis, children, weights }
}

fn equalize(node: &mut PaneNode) {
    if let PaneNode::Split { children, weights, .. } = node {
        let n = children.len().max(1) as f32;
        weights.iter_mut().for_each(|w| *w = 1.0 / n);
        children.iter_mut().for_each(equalize);
    }
}

fn leaf_mut(node: &mut PaneNode, id: PaneId) -> Option<&mut Pane> {
    match node {
        PaneNode::Leaf { pane } => (pane.id == id).then_some(pane),
        PaneNode::Split { children, .. } => children.iter_mut().find_map(|c| leaf_mut(c, id)),
    }
}

/// Child indices from `node` down to the leaf `id`.
fn path_to(node: &PaneNode, id: PaneId) -> Option<Vec<usize>> {
    match node {
        PaneNode::Leaf { pane } => (pane.id == id).then(Vec::new),
        PaneNode::Split { children, .. } => children.iter().enumerate().find_map(|(i, c)| {
            path_to(c, id).map(|mut p| {
                p.insert(0, i);
                p
            })
        }),
    }
}

fn node_mut<'a>(node: &'a mut PaneNode, path: &[usize]) -> Option<&'a mut PaneNode> {
    match path.split_first() {
        None => Some(node),
        Some((i, rest)) => match node {
            PaneNode::Split { children, .. } => children.get_mut(*i).and_then(|c| node_mut(c, rest)),
            PaneNode::Leaf { .. } => None,
        },
    }
}

/// Insert `pane` after the leaf at `path`: into its parent when the parent runs along `axis`,
/// else by turning the leaf into a two-pane split.
fn insert_at(root: &mut PaneNode, path: &[usize], pane: Pane, axis: PaneAxis) {
    if let Some((last, parent_path)) = path.split_last()
        && let Some(PaneNode::Split { axis: a, children, weights }) = node_mut(root, parent_path)
        && *a == axis
    {
        let half = weights.get(*last).copied().unwrap_or(0.5) / 2.0;
        if let Some(w) = weights.get_mut(*last) {
            *w = half;
        }
        let at = (*last + 1).min(children.len());
        children.insert(at, PaneNode::Leaf { pane });
        weights.insert(at.min(weights.len()), half);
        return;
    }
    if let Some(node) = node_mut(root, path) {
        let old = std::mem::replace(node, PaneNode::Split { axis, children: Vec::new(), weights: Vec::new() });
        *node = PaneNode::Split { axis, children: vec![old, PaneNode::Leaf { pane }], weights: vec![0.5, 0.5] };
    }
}

/// The tree without the leaf `id` (`None` when nothing is left). Its share goes to the sibling
/// before it (or after it).
fn remove_leaf(node: PaneNode, id: PaneId) -> Option<PaneNode> {
    match node {
        PaneNode::Leaf { pane } if pane.id == id => None,
        leaf @ PaneNode::Leaf { .. } => Some(leaf),
        PaneNode::Split { axis, children, weights } => {
            let mut kept = Vec::new();
            let mut kept_w: Vec<f32> = Vec::new();
            let mut freed = 0.0;
            for (child, w) in children.into_iter().zip(weights.iter().copied().chain(std::iter::repeat(0.0))) {
                match remove_leaf(child, id) {
                    Some(c) => {
                        kept.push(c);
                        kept_w.push(w + freed);
                        freed = 0.0;
                    }
                    None => {
                        // Give it to the previous sibling, else to the next one.
                        match kept_w.last_mut() {
                            Some(prev) => *prev += w,
                            None => freed += w,
                        }
                    }
                }
            }
            if kept.is_empty() {
                return None;
            }
            Some(PaneNode::Split { axis, children: kept, weights: kept_w })
        }
    }
}

/// Collapse one-child splits, merge a split into a parent of the same axis, and make each
/// split's weights positive and sum to 1.
fn normalize(node: PaneNode) -> PaneNode {
    match node {
        leaf @ PaneNode::Leaf { .. } => leaf,
        PaneNode::Split { axis, children, weights } => {
            let mut out_c = Vec::new();
            let mut out_w = Vec::new();
            for (child, w) in children.into_iter().zip(weights.iter().copied().chain(std::iter::repeat(0.0))) {
                let w = if w.is_finite() && w > 0.0 { w } else { MIN_WEIGHT };
                match normalize(child) {
                    PaneNode::Split { axis: a, children: cc, weights: cw } if a == axis => {
                        let total: f32 = cw.iter().sum::<f32>().max(f32::EPSILON);
                        for (c, x) in cc.into_iter().zip(cw) {
                            out_c.push(c);
                            out_w.push(w * x / total);
                        }
                    }
                    other => {
                        out_c.push(other);
                        out_w.push(w);
                    }
                }
            }
            if out_c.len() == 1
                && let Some(only) = out_c.pop()
            {
                return only;
            }
            let total: f32 = out_w.iter().sum::<f32>().max(f32::EPSILON);
            out_w.iter_mut().for_each(|w| *w /= total);
            PaneNode::Split { axis, children: out_c, weights: out_w }
        }
    }
}

fn layout(
    node: &PaneNode,
    rect: PaneRect,
    gap: f32,
    path: &mut Vec<usize>,
    rects: &mut Vec<(PaneId, PaneRect)>,
    dividers: &mut Vec<Divider>,
) {
    match node {
        PaneNode::Leaf { pane } => rects.push((pane.id, rect)),
        PaneNode::Split { axis, children, weights } => {
            let n = children.len();
            let total = match axis {
                PaneAxis::Row => rect.w,
                PaneAxis::Column => rect.h,
            };
            let free = (total - gap * n.saturating_sub(1) as f32).max(0.0);
            let mut at = 0.0;
            for (i, child) in children.iter().enumerate() {
                let len = free * weights.get(i).copied().unwrap_or(0.0);
                let r = match axis {
                    PaneAxis::Row => PaneRect::new(rect.x + at, rect.y, len, rect.h),
                    PaneAxis::Column => PaneRect::new(rect.x, rect.y + at, rect.w, len),
                };
                path.push(i);
                layout(child, r, gap, path, rects, dividers);
                path.pop();
                at += len;
                if i + 1 < n {
                    let strip = match axis {
                        PaneAxis::Row => PaneRect::new(rect.x + at, rect.y, gap, rect.h),
                        PaneAxis::Column => PaneRect::new(rect.x, rect.y + at, rect.w, gap),
                    };
                    dividers.push(Divider { path: path.clone(), index: i, axis: *axis, rect: strip, outer: rect });
                    at += gap;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(tab: u64) -> PaneView {
        PaneView::Terminal { tab }
    }
    fn area() -> PaneRect {
        PaneRect::new(0.0, 0.0, 900.0, 600.0)
    }
    fn tabs(l: &PaneLayout) -> Vec<u64> {
        l.panes()
            .iter()
            .filter_map(|p| match p.view {
                PaneView::Terminal { tab } => Some(tab),
                _ => None,
            })
            .collect()
    }
    fn id_of(l: &PaneLayout, tab: u64) -> PaneId {
        l.find(&t(tab)).unwrap()
    }

    #[test]
    fn splitting_right_twice_makes_three_columns_and_down_nests_a_column() {
        let mut l = PaneLayout::default();
        let a = l.add(t(1), None, PaneAxis::Row);
        let b = l.add(t(2), Some(a), PaneAxis::Row);
        l.add(t(3), Some(b), PaneAxis::Row);
        assert_eq!(tabs(&l), [1, 2, 3]);
        let PaneNode::Split { axis: PaneAxis::Row, children, weights } = l.root.clone().unwrap() else { panic!() };
        assert_eq!(children.len(), 3, "same-axis splits stay flat");
        assert!((weights.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        // Split Down inside the middle column.
        l.add(t(4), Some(b), PaneAxis::Column);
        let rects = l.rects(area(), 0.0);
        let r2 = rects.iter().find(|(id, _)| *id == b).unwrap().1;
        let r4 = rects.iter().find(|(id, _)| *id == id_of(&l, 4)).unwrap().1;
        assert_eq!((r2.x, r2.w), (r4.x, r4.w));
        assert!(r4.y > r2.y);
    }

    #[test]
    fn grids_and_tiling() {
        let mut l = PaneLayout::default();
        l.grid((1..=9).map(t).collect(), 3);
        let rects = l.rects(area(), 0.0);
        assert_eq!(rects.len(), 9);
        assert!(rects.iter().all(|(_, r)| (r.w - 300.0).abs() < 0.01 && (r.h - 200.0).abs() < 0.01));
        assert_eq!(PaneLayout::tile_columns(6), 3);
        assert_eq!(PaneLayout::tile_columns(4), 2);
        assert_eq!(PaneLayout::tile_columns(1), 1);
        l.grid((1..=5).map(t).collect(), 3);
        assert_eq!(tabs(&l), [1, 2, 3, 4, 5]);
        let rects = l.rects(area(), 0.0);
        assert!((rects[3].1.w - 450.0).abs() < 0.01, "the short last row shares its width");
        l.grid(vec![t(7)], 3);
        assert!(matches!(l.root, Some(PaneNode::Leaf { .. })), "one pane is a leaf");
    }

    #[test]
    fn focus_moves_by_direction_and_cycles_in_reading_order() {
        let mut l = PaneLayout::default();
        l.grid((1..=6).map(t).collect(), 3);
        let a = area();
        assert_eq!(l.neighbor(id_of(&l, 1), Direction::Right, a), Some(id_of(&l, 2)));
        assert_eq!(l.neighbor(id_of(&l, 2), Direction::Down, a), Some(id_of(&l, 5)));
        assert_eq!(l.neighbor(id_of(&l, 5), Direction::Up, a), Some(id_of(&l, 2)));
        assert_eq!(l.neighbor(id_of(&l, 4), Direction::Left, a), None);
        assert_eq!(l.neighbor(id_of(&l, 3), Direction::Right, a), None);
        assert_eq!(l.cycle(Some(id_of(&l, 6)), true), Some(id_of(&l, 1)));
        assert_eq!(l.cycle(Some(id_of(&l, 1)), false), Some(id_of(&l, 6)));
        assert_eq!(l.cycle(None, true), Some(id_of(&l, 1)));
        // While zoomed, directions still follow the unzoomed layout.
        l.focus = Some(id_of(&l, 1));
        l.zoomed = true;
        assert_eq!(l.rects(a, 0.0).len(), 1);
        assert_eq!(l.neighbor(id_of(&l, 1), Direction::Right, a), Some(id_of(&l, 2)));
    }

    #[test]
    fn removing_gives_the_space_back_and_collapses_splits() {
        let mut l = PaneLayout::default();
        let a = l.add(t(1), None, PaneAxis::Row);
        let b = l.add(t(2), Some(a), PaneAxis::Row);
        let c = l.add(t(3), Some(b), PaneAxis::Column);
        l.focus = Some(c);
        assert!(l.remove(c));
        assert_eq!(l.focus, Some(b), "focus goes to the pane before");
        assert_eq!(tabs(&l), [1, 2]);
        let PaneNode::Split { children, weights, .. } = l.root.clone().unwrap() else { panic!() };
        assert!(children.iter().all(|c| matches!(c, PaneNode::Leaf { .. })), "the one-child column collapsed");
        assert!((weights.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(l.remove(a));
        assert!(matches!(l.root, Some(PaneNode::Leaf { .. })));
        assert!(!l.remove(a), "already gone");
        assert!(l.remove(b));
        assert!(l.is_empty());
        assert_eq!(l.focus, None);
    }

    #[test]
    fn resizing_moves_the_nearest_boundary_within_limits() {
        let mut l = PaneLayout::default();
        l.grid((1..=3).map(t).collect(), 3);
        let w = |l: &PaneLayout, tab| l.rects(area(), 0.0).into_iter().find(|(id, _)| *id == id_of(l, tab)).unwrap().1.w;
        assert!(l.resize(id_of(&l, 1), Direction::Right, 0.1));
        assert!((w(&l, 1) - 390.0).abs() < 0.5);
        // The last pane grows to the left with Left.
        assert!(l.resize(id_of(&l, 3), Direction::Left, 0.1));
        assert!((w(&l, 3) - 390.0).abs() < 0.5, "{}", w(&l, 3));
        assert!(!l.resize(id_of(&l, 1), Direction::Down, 0.1), "no column to resize in");
        for _ in 0..50 {
            l.resize(id_of(&l, 1), Direction::Right, 0.1);
        }
        assert!(w(&l, 2) >= MIN_WEIGHT * 900.0 - 0.5);
        l.equalize();
        assert!((w(&l, 2) - 300.0).abs() < 0.5);
    }

    #[test]
    fn dividers_drag_and_swap() {
        let mut l = PaneLayout::default();
        l.grid((1..=4).map(t).collect(), 2);
        let ds = l.dividers(area(), 4.0);
        // One between the rows, one in each row.
        assert_eq!(ds.len(), 3);
        let row = ds.iter().find(|d| d.axis == PaneAxis::Row).unwrap().clone();
        assert!(l.set_divider(&row.path, row.index, 0.25));
        let rects = l.rects(area(), 0.0);
        assert!((rects[0].1.w - 225.0).abs() < 0.5);
        assert!(l.set_divider(&row.path, row.index, 2.0), "clamped");
        let rects = l.rects(area(), 0.0);
        assert!(rects[1].1.w >= MIN_WEIGHT * 900.0 - 0.5);
        assert!(!l.set_divider(&[9], 0, 0.5));
        let (one, four) = (id_of(&l, 1), id_of(&l, 4));
        assert!(l.swap(one, four));
        assert_eq!(tabs(&l), [4, 2, 3, 1]);
    }

    #[test]
    fn views_are_mapped_and_unmapped_panes_removed() {
        let mut l = PaneLayout::default();
        l.grid((1..=4).map(t).collect(), 2);
        l.map_views(|v| match v {
            PaneView::Terminal { tab: 2 } => None,
            PaneView::Terminal { tab } => Some(t(tab * 10)),
            other => Some(other.clone()),
        });
        assert_eq!(tabs(&l), [10, 30, 40]);
    }

    #[test]
    fn a_layout_round_trips_through_json() {
        let mut l = PaneLayout::default();
        l.grid(vec![t(1), PaneView::Web { page: 2 }], 2);
        let json = serde_json::to_string(&l).unwrap();
        let back: PaneLayout = serde_json::from_str(&json).unwrap();
        assert_eq!(back, l);
        let id = back.clone().add(t(5), None, PaneAxis::Row);
        assert!(back.pane(id).is_none() && id > 2, "ids continue after a restore");
    }
}
