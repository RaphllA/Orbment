use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub label: String,
    pub bytes: u64,
    pub children: Vec<Node>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }

    fn area(self) -> f64 {
        f64::from(self.width) * f64::from(self.height)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutOptions {
    pub max_depth: usize,
    pub title_height: f32,
    pub padding: f32,
    pub min_area: f32,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            max_depth: 3,
            title_height: 22.0,
            padding: 2.0,
            min_area: 36.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrimitiveKind {
    Container,
    Leaf,
    Aggregate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Primitive {
    /// Aggregate primitives deliberately have no selectable source identity.
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub label: String,
    pub bytes: u64,
    pub rect: Rect,
    pub depth: usize,
    pub kind: PrimitiveKind,
}

#[derive(Clone, Copy, Debug)]
pub struct DiskLayoutOptions {
    pub max_depth: usize,
    pub title_height: f32,
    pub padding: f32,
    pub min_side: f32,
    pub min_area: f32,
}

impl Default for DiskLayoutOptions {
    fn default() -> Self {
        Self {
            max_depth: 3,
            title_height: 22.0,
            padding: 2.0,
            min_side: 6.0,
            min_area: 36.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverflowItems {
    /// Contiguous range `start..end` into `parent.children` (already descending by bytes).
    Range { start: usize, end: usize },
    /// Exact indices into `parent.children`, sorted descending by bytes.
    Indices(Vec<usize>),
}

impl OverflowItems {
    pub fn len(&self) -> usize {
        match self {
            Self::Range { start, end } => end.saturating_sub(*start),
            Self::Indices(indices) => indices.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, position: usize) -> Option<usize> {
        match self {
            Self::Range { start, end } => {
                let index = start.checked_add(position)?;
                (index < *end).then_some(index)
            }
            Self::Indices(indices) => indices.get(position).copied(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskOverflow {
    pub primitive_index: usize,
    /// Child-index path from the layout root down to the parent directory owning this strip.
    pub parent_path: Vec<usize>,
    pub parent_id: String,
    pub parent_label: String,
    pub depth: usize,
    pub bytes: u64,
    pub items: OverflowItems,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskPrimitiveMeta {
    pub is_directory: bool,
    pub sibling_rank: u32,
    pub overflow_index: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct DiskLayout {
    pub primitives: Vec<Primitive>,
    pub meta: Vec<DiskPrimitiveMeta>,
    pub overflows: Vec<DiskOverflow>,
}

const MAX_DISK_VISIBLE_CHILDREN: usize = 512;
const DISK_STRIP_GAP: f32 = 2.0;

struct DiskVisitState<'a> {
    node_path: Vec<usize>,
    options: DiskLayoutOptions,
    output: &'a mut DiskLayout,
}

/// Disk-specific layout that keeps every drawable file/folder individually,
/// preserves exact relative areas among normal tiles and exact byte totals,
/// and places tiny overflow items in a thin trailing strip per parent container.
pub fn layout_disk(root: &Node, bounds: Rect, options: DiskLayoutOptions) -> DiskLayout {
    if ![
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        options.title_height,
        options.padding,
        options.min_side,
        options.min_area,
    ]
    .iter()
    .all(|v| v.is_finite())
        || bounds.width <= 0.0
        || bounds.height <= 0.0
        || options.title_height < 0.0
        || options.padding < 0.0
        || options.min_side < 0.0
        || options.min_area < 0.0
    {
        return DiskLayout::default();
    }
    let mut output = DiskLayout::default();
    let mut state = DiskVisitState {
        node_path: Vec::with_capacity(options.max_depth + 1),
        options,
        output: &mut output,
    };
    visit_disk(root, None, bounds, 0, 0, &mut state);
    output
}

fn visit_disk(
    node: &Node,
    parent: Option<&str>,
    rect: Rect,
    depth: usize,
    sibling_rank: u32,
    state: &mut DiskVisitState<'_>,
) {
    let options = state.options;
    let is_directory = !node.children.is_empty();
    let has_positive_child = node.children.iter().any(|child| child.bytes > 0);
    let min_expand_w = if depth == 0 { 40.0 } else { 76.0 };
    let min_expand_h = options.title_height + if depth == 0 { 20.0 } else { 30.0 };
    let expanded = depth < options.max_depth
        && has_positive_child
        && rect.width >= min_expand_w
        && rect.height >= min_expand_h;
    state.output.primitives.push(Primitive {
        id: Some(node.id.clone()),
        parent_id: parent.map(str::to_owned),
        label: node.label.clone(),
        bytes: node.bytes,
        rect,
        depth,
        kind: if expanded {
            PrimitiveKind::Container
        } else {
            PrimitiveKind::Leaf
        },
    });
    state.output.meta.push(DiskPrimitiveMeta {
        is_directory,
        sibling_rank,
        overflow_index: None,
    });
    if !expanded {
        return;
    }
    let inner = Rect {
        x: rect.x + options.padding,
        y: rect.y + options.title_height + options.padding,
        width: rect.width - options.padding * 2.0,
        height: rect.height - options.title_height - options.padding * 2.0,
    };
    if inner.width <= 0.0 || inner.height <= 0.0 {
        return;
    }

    let mut total_bytes = 0u64;
    let mut non_zero_count = 0usize;
    let mut sorted_desc = true;
    let mut previous = u64::MAX;
    for child in &node.children {
        if child.bytes > previous {
            sorted_desc = false;
        }
        previous = child.bytes;
        if child.bytes > 0 {
            total_bytes = total_bytes.saturating_add(child.bytes);
            non_zero_count += 1;
        }
    }
    if total_bytes == 0 || non_zero_count == 0 {
        return;
    }

    let min_side = options.min_side.clamp(4.0, 48.0);
    let min_area = f64::from(options.min_area).max(f64::from(min_side) * f64::from(min_side));
    let total_f64 = total_bytes as f64;
    let inner_area = inner.area();

    let mut visible_indices: Vec<usize> = if sorted_desc {
        let limit = non_zero_count.min(MAX_DISK_VISIBLE_CHILDREN);
        let count = node.children[..limit]
            .iter()
            .take_while(|child| child.bytes as f64 / total_f64 * inner_area >= min_area)
            .count();
        (0..count).collect()
    } else {
        let mut candidates: Vec<(usize, u64)> = node
            .children
            .iter()
            .enumerate()
            .filter_map(|(index, child)| {
                (child.bytes > 0 && child.bytes as f64 / total_f64 * inner_area >= min_area)
                    .then_some((index, child.bytes))
            })
            .collect();
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        candidates.truncate(MAX_DISK_VISIBLE_CHILDREN);
        candidates.into_iter().map(|(index, _)| index).collect()
    };

    let mut rectangles: Vec<Rect> = Vec::new();
    let mut strip_rect: Option<Rect>;
    loop {
        let has_overflow = visible_indices.len() < non_zero_count;
        let (main_rect, current_strip) = if !has_overflow {
            (inner, None)
        } else if visible_indices.is_empty() {
            let strip_h = 22.0_f32.min(inner.height);
            (
                Rect::default(),
                Some(Rect {
                    x: inner.x,
                    y: inner.y,
                    width: inner.width,
                    height: strip_h,
                }),
            )
        } else {
            split_disk_overflow_strip(inner)
        };
        strip_rect = current_strip;
        if visible_indices.is_empty() {
            rectangles.clear();
            break;
        }
        if main_rect.width < min_side || main_rect.height < min_side {
            visible_indices.clear();
            continue;
        }
        let weights: Vec<f64> = visible_indices
            .iter()
            .map(|&index| node.children[index].bytes as f64)
            .collect();
        rectangles = squarify(&weights, main_rect);
        if let Some(first_thin) = rectangles
            .iter()
            .position(|tile| tile.width < min_side || tile.height < min_side)
        {
            visible_indices.truncate(first_thin);
            continue;
        }
        break;
    }

    for (rank, (&child_index, child_rect)) in visible_indices.iter().zip(rectangles).enumerate() {
        state.node_path.push(child_index);
        visit_disk(
            &node.children[child_index],
            Some(&node.id),
            child_rect,
            depth + 1,
            (rank + 1) as u32,
            state,
        );
        state.node_path.pop();
    }

    if let Some(strip_rect) = strip_rect {
        let (items, overflow_bytes) = if sorted_desc {
            let start = visible_indices.len();
            let end = non_zero_count;
            let bytes = node.children[start..end]
                .iter()
                .map(|child| child.bytes)
                .fold(0u64, u64::saturating_add);
            (OverflowItems::Range { start, end }, bytes)
        } else {
            let visible_set: HashSet<usize> = visible_indices.iter().copied().collect();
            let mut hidden: Vec<usize> = node
                .children
                .iter()
                .enumerate()
                .filter_map(|(index, child)| {
                    (child.bytes > 0 && !visible_set.contains(&index)).then_some(index)
                })
                .collect();
            hidden.sort_unstable_by(|&a, &b| {
                node.children[b]
                    .bytes
                    .cmp(&node.children[a].bytes)
                    .then_with(|| a.cmp(&b))
            });
            let bytes = hidden
                .iter()
                .map(|&index| node.children[index].bytes)
                .fold(0u64, u64::saturating_add);
            let contiguous = !hidden.is_empty()
                && hidden
                    .windows(2)
                    .all(|pair| pair[0].checked_add(1) == Some(pair[1]));
            let items = if contiguous {
                OverflowItems::Range {
                    start: hidden[0],
                    end: hidden[0] + hidden.len(),
                }
            } else {
                OverflowItems::Indices(hidden)
            };
            (items, bytes)
        };
        if !items.is_empty() {
            let overflow_index = state.output.overflows.len();
            let primitive_index = state.output.primitives.len();
            let count = items.len();
            state.output.primitives.push(Primitive {
                id: None,
                parent_id: Some(node.id.clone()),
                label: format!("+{count}"),
                bytes: overflow_bytes,
                rect: strip_rect,
                depth: depth + 1,
                kind: PrimitiveKind::Aggregate,
            });
            state.output.meta.push(DiskPrimitiveMeta {
                is_directory: false,
                sibling_rank: 0,
                overflow_index: Some(overflow_index),
            });
            state.output.overflows.push(DiskOverflow {
                primitive_index,
                parent_path: state.node_path.clone(),
                parent_id: node.id.clone(),
                parent_label: node.label.clone(),
                depth: depth + 1,
                bytes: overflow_bytes,
                items,
            });
        }
    }
}

fn split_disk_overflow_strip(inner: Rect) -> (Rect, Option<Rect>) {
    if inner.height >= 44.0 {
        let strip_h = if inner.height >= 84.0 { 20.0 } else { 18.0 };
        let main_h = (inner.height - strip_h - DISK_STRIP_GAP).max(0.0);
        (
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: main_h,
            },
            Some(Rect {
                x: inner.x,
                y: inner.y + inner.height - strip_h,
                width: inner.width,
                height: strip_h,
            }),
        )
    } else if inner.width >= 96.0 {
        let strip_w = (inner.width * 0.28).clamp(24.0, 34.0);
        let main_w = (inner.width - strip_w - DISK_STRIP_GAP).max(0.0);
        (
            Rect {
                x: inner.x,
                y: inner.y,
                width: main_w,
                height: inner.height,
            },
            Some(Rect {
                x: inner.x + inner.width - strip_w,
                y: inner.y,
                width: strip_w,
                height: inner.height,
            }),
        )
    } else {
        let strip_h = (inner.height * 0.42).clamp(12.0, 16.0);
        let main_h = (inner.height - strip_h - DISK_STRIP_GAP).max(0.0);
        (
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: main_h,
            },
            Some(Rect {
                x: inner.x,
                y: inner.y + inner.height - strip_h,
                width: inner.width,
                height: strip_h,
            }),
        )
    }
}

/// Pure, background-thread-compatible layout; parents precede children in paint order.
/// Node weights are sibling proportions; a parent's own weight need not equal its children.
pub fn layout(root: &Node, bounds: Rect, options: LayoutOptions) -> Vec<Primitive> {
    if ![
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        options.title_height,
        options.padding,
        options.min_area,
    ]
    .iter()
    .all(|v| v.is_finite())
        || bounds.width <= 0.0
        || bounds.height <= 0.0
        || options.title_height < 0.0
        || options.padding < 0.0
        || options.min_area < 0.0
    {
        return Vec::new();
    }
    let mut output = Vec::new();
    visit(root, None, bounds, 0, options, &mut output);
    output
}

fn visit(
    node: &Node,
    parent: Option<&str>,
    rect: Rect,
    depth: usize,
    options: LayoutOptions,
    output: &mut Vec<Primitive>,
) {
    let expanded = depth < options.max_depth
        && node.children.iter().any(|n| n.bytes > 0)
        && rect.width >= 80.0
        && rect.height >= options.title_height + 32.0;
    output.push(Primitive {
        id: Some(node.id.clone()),
        parent_id: parent.map(str::to_owned),
        label: node.label.clone(),
        bytes: node.bytes,
        rect,
        depth,
        kind: if expanded {
            PrimitiveKind::Container
        } else {
            PrimitiveKind::Leaf
        },
    });
    if !expanded {
        return;
    }
    let inner = Rect {
        x: rect.x + options.padding,
        y: rect.y + options.title_height + options.padding,
        width: rect.width - options.padding * 2.0,
        height: rect.height - options.title_height - options.padding * 2.0,
    };
    if inner.width <= 0.0 || inner.height <= 0.0 {
        return;
    }
    let total: f64 = node.children.iter().map(|n| n.bytes as f64).sum();
    let mut items: Vec<(Option<&Node>, u64)> = Vec::new();
    let mut small = 0u64;
    for child in &node.children {
        if child.bytes == 0 {
            continue;
        }
        if child.bytes as f64 / total * inner.area() < f64::from(options.min_area) {
            small = small.saturating_add(child.bytes);
        } else {
            items.push((Some(child), child.bytes));
        }
    }
    if small > 0 {
        items.push((None, small));
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.1));
    let weights: Vec<f64> = items.iter().map(|(_, bytes)| *bytes as f64).collect();
    let mut rectangles = squarify(&weights, inner);
    // Area alone admits unreadable strips along the final row or column.
    let mut folded = false;
    items = items
        .into_iter()
        .zip(&rectangles)
        .filter_map(|(item, rect)| {
            if item.0.is_some() && (rect.width < 22.0 || rect.height < 18.0) {
                small = small.saturating_add(item.1);
                folded = true;
                None
            } else {
                Some(item)
            }
        })
        .collect();
    if folded {
        items.retain(|(child, _)| child.is_some());
        items.push((None, small));
        items.sort_by_key(|item| std::cmp::Reverse(item.1));
        let weights: Vec<f64> = items.iter().map(|(_, bytes)| *bytes as f64).collect();
        rectangles = squarify(&weights, inner);
    }
    for ((child, bytes), child_rect) in items.into_iter().zip(rectangles) {
        if let Some(child) = child {
            visit(
                child,
                Some(&node.id),
                child_rect,
                depth + 1,
                options,
                output,
            );
        } else {
            output.push(Primitive {
                id: None,
                parent_id: Some(node.id.clone()),
                label: orbment_core::i18n::tr("memory-tree-other"),
                bytes,
                rect: child_rect,
                depth: depth + 1,
                kind: PrimitiveKind::Aggregate,
            });
        }
    }
}

fn worst(areas: &[f64], side: f64) -> f64 {
    let sum: f64 = areas.iter().sum();
    let min = areas.iter().copied().fold(f64::INFINITY, f64::min);
    let max = areas.iter().copied().fold(0.0, f64::max);
    (side * side * max / (sum * sum)).max(sum * sum / (side * side * min))
}

fn squarify(weights: &[f64], mut remaining: Rect) -> Vec<Rect> {
    let total: f64 = weights.iter().sum();
    let areas: Vec<f64> = weights
        .iter()
        .map(|w| w / total * remaining.area())
        .collect();
    let mut result = Vec::with_capacity(weights.len());
    let mut start = 0;
    while start < areas.len() {
        let side = f64::from(remaining.width.min(remaining.height));
        let mut end = start + 1;
        while end < areas.len()
            && worst(&areas[start..=end], side) <= worst(&areas[start..end], side)
        {
            end += 1;
        }
        let sum: f64 = areas[start..end].iter().sum();
        let vertical = remaining.width >= remaining.height;
        let length = if vertical {
            remaining.height
        } else {
            remaining.width
        };
        let thickness = if end == areas.len() {
            if vertical {
                remaining.width
            } else {
                remaining.height
            }
        } else {
            (sum / f64::from(length)) as f32
        };
        let mut offset = 0.0;
        for (i, area) in areas[start..end].iter().enumerate() {
            let extent = if start + i + 1 == end {
                length - offset
            } else {
                (*area / sum * f64::from(length)) as f32
            };
            result.push(if vertical {
                Rect {
                    x: remaining.x,
                    y: remaining.y + offset,
                    width: thickness,
                    height: extent,
                }
            } else {
                Rect {
                    x: remaining.x + offset,
                    y: remaining.y,
                    width: extent,
                    height: thickness,
                }
            });
            offset += extent;
        }
        if vertical {
            remaining.x += thickness;
            remaining.width -= thickness;
        } else {
            remaining.y += thickness;
            remaining.height -= thickness;
        }
        start = end;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: &str, bytes: u64) -> Node {
        Node {
            id: id.into(),
            label: id.into(),
            bytes,
            children: Vec::new(),
        }
    }

    #[test]
    fn tiles_preserve_area_and_do_not_overlap() {
        let rect = Rect {
            x: 10.0,
            y: 20.0,
            width: 600.0,
            height: 300.0,
        };
        let tiles = squarify(&[50.0, 25.0, 10.0, 9.0, 6.0], rect);
        assert!((tiles.iter().map(|r| r.area()).sum::<f64>() - rect.area()).abs() < 0.1);
        for (i, a) in tiles.iter().enumerate() {
            assert!(a.x >= rect.x && a.y >= rect.y);
            assert!(a.x + a.width <= rect.x + rect.width + 0.001);
            assert!(a.y + a.height <= rect.y + rect.height + 0.001);
            for b in &tiles[i + 1..] {
                let w = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
                let h = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
                assert!(w <= 0.001 || h <= 0.001);
            }
        }
    }

    #[test]
    fn nesting_insets_titles_limits_depth_and_aggregates_small_nodes() {
        let root = Node {
            children: vec![
                Node {
                    children: vec![leaf("grandchild", 999)],
                    ..leaf("large", 999)
                },
                leaf("tiny", 1),
                leaf("empty", 0),
            ],
            ..leaf("root", 1000)
        };
        let options = LayoutOptions {
            max_depth: 1,
            min_area: 100.0,
            ..Default::default()
        };
        let primitives = layout(
            &root,
            Rect {
                width: 100.0,
                height: 100.0,
                ..Default::default()
            },
            options,
        );
        assert_eq!(primitives.len(), 3);
        assert!(primitives.iter().skip(1).all(|p| p.rect.y >= 24.0));
        assert_eq!(primitives[1].kind, PrimitiveKind::Leaf);
        assert_eq!(primitives[2].kind, PrimitiveKind::Aggregate);
        assert_eq!(primitives[2].bytes, 1);
        assert!(primitives[2].id.is_none());
    }

    #[test]
    fn small_parents_render_as_solid_leaves_instead_of_empty_containers() {
        let root = Node {
            children: vec![leaf("child", 100)],
            ..leaf("root", 100)
        };
        for (width, height) in [(79.0, 200.0), (200.0, 53.0), (40.0, 30.0)] {
            let primitives = layout(
                &root,
                Rect {
                    width,
                    height,
                    ..Default::default()
                },
                LayoutOptions::default(),
            );
            assert_eq!(primitives.len(), 1);
            assert_eq!(primitives[0].kind, PrimitiveKind::Leaf);
            assert_eq!(primitives[0].bytes, 100);
            assert_eq!(primitives[0].id.as_deref(), Some("root"));
        }
        let primitives = layout(
            &root,
            Rect {
                width: 80.0,
                height: 54.0,
                ..Default::default()
            },
            LayoutOptions::default(),
        );
        assert_eq!(primitives[0].kind, PrimitiveKind::Container);
        assert_eq!(primitives.len(), 2);
    }

    #[test]
    fn thin_children_fold_into_one_aggregate_and_preserve_bytes_and_area() {
        let root = Node {
            children: vec![
                leaf("large", 9500),
                leaf("strip-a", 250),
                leaf("strip-b", 250),
                leaf("already-small", 1),
                leaf("empty", 0),
            ],
            ..leaf("root", 10001)
        };
        // The 250-byte children each exceed min_area, but have a short axis
        // below the legibility threshold in both layout orientations.
        for (width, height) in [(100.0, 324.0), (304.0, 124.0)] {
            let options = LayoutOptions {
                min_area: 100.0,
                ..Default::default()
            };
            let primitives = layout(
                &root,
                Rect {
                    width,
                    height,
                    ..Default::default()
                },
                options,
            );
            let children: Vec<_> = primitives.iter().filter(|p| p.depth == 1).collect();
            assert_eq!(children.len(), 2);
            assert_eq!(children.iter().map(|p| p.bytes).sum::<u64>(), root.bytes);
            let aggregate = children
                .iter()
                .find(|p| p.kind == PrimitiveKind::Aggregate)
                .unwrap();
            assert_eq!(aggregate.bytes, 501);
            assert!(aggregate.id.is_none());
            assert_eq!(aggregate.parent_id.as_deref(), Some("root"));
            assert!(children.iter().all(|p| {
                p.kind == PrimitiveKind::Aggregate
                    || (p.rect.width >= 22.0 && p.rect.height >= 18.0)
            }));
            let inner_area = f64::from(width - 4.0) * f64::from(height - 26.0);
            assert!((children.iter().map(|p| p.rect.area()).sum::<f64>() - inner_area).abs() < 0.1);
        }
    }

    #[test]
    fn disk_layout_keeps_drawable_items_and_places_tiny_items_in_tail_strip() {
        let mut children = vec![
            leaf(r"C:\video-a.mp4", 600_000),
            leaf(r"C:\video-b.mp4", 300_000),
            Node {
                children: vec![leaf(r"C:\sub\inside.bin", 100_000)],
                ..leaf(r"C:\sub", 100_000)
            },
        ];
        // 5000 tiny files whose combined bytes (1,250,000) exceed the largest single file!
        // They must stay in a thin trailing strip, never turning into a giant rank-#1 "Other" block.
        for index in 0..5000 {
            children.push(leaf(&format!(r"C:\tiny-{index:04}.txt"), 250));
        }
        let total_bytes: u64 = children.iter().map(|c| c.bytes).sum();
        let root = Node {
            children,
            ..leaf(r"C:\", total_bytes)
        };
        let result = layout_disk(
            &root,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 600.0,
                height: 400.0,
            },
            DiskLayoutOptions::default(),
        );
        assert_eq!(result.primitives.len(), result.meta.len());
        let depth1: Vec<_> = result
            .primitives
            .iter()
            .enumerate()
            .filter(|(_, p)| p.depth == 1)
            .collect();
        // Exact byte conservation across normal tiles + tail strip.
        assert_eq!(
            depth1.iter().map(|(_, p)| p.bytes).sum::<u64>(),
            total_bytes
        );
        let normal: Vec<_> = depth1
            .iter()
            .filter(|(_, p)| p.kind != PrimitiveKind::Aggregate)
            .collect();
        assert_eq!(normal.len(), 3);
        // Exact relative areas among normal tiles (600k : 300k == 2 : 1).
        let ratio = normal[0].1.rect.area() / normal[1].1.rect.area();
        assert!((ratio - 2.0).abs() < 0.02);
        // Overflow strip sits at the trailing bottom edge and stays thin.
        assert_eq!(result.overflows.len(), 1);
        let overflow = &result.overflows[0];
        let strip = &result.primitives[overflow.primitive_index];
        assert_eq!(strip.kind, PrimitiveKind::Aggregate);
        assert!(strip.id.is_none());
        assert!(strip.rect.height <= 22.0);
        assert!(strip.rect.y >= normal[0].1.rect.y + normal[0].1.rect.height);
        assert_eq!(overflow.bytes, 5000 * 250);
        assert_eq!(
            overflow.items,
            OverflowItems::Range {
                start: 3,
                end: 5003
            }
        );
        assert!(overflow.parent_path.is_empty());
        // Folder metadata distinguishes expanded directories from files.
        let sub_idx = result
            .primitives
            .iter()
            .position(|p| p.id.as_deref() == Some(r"C:\sub"))
            .unwrap();
        assert!(result.meta[sub_idx].is_directory);
        let video_idx = result
            .primitives
            .iter()
            .position(|p| p.id.as_deref() == Some(r"C:\video-a.mp4"))
            .unwrap();
        assert!(!result.meta[video_idx].is_directory);
    }

    #[test]
    fn disk_layout_handles_unsorted_children_nested_strips_and_all_tiny_folder() {
        let mut all_tiny = Vec::new();
        for index in 0..5000 {
            all_tiny.push(leaf(&format!(r"C:\bulk\f-{index}.dat"), 4));
        }
        let bulk_bytes: u64 = all_tiny.iter().map(|c| c.bytes).sum();
        let unsorted_sub = Node {
            children: vec![
                leaf(r"C:\dup\small-b.txt", 1),
                leaf(r"C:\dup\big.bin", 10_000),
                leaf(r"C:\dup\small-a.txt", 2),
            ],
            ..leaf(r"C:\dup", 10_003)
        };
        let root = Node {
            children: vec![
                Node {
                    children: all_tiny,
                    ..leaf(r"C:\bulk", bulk_bytes)
                },
                unsorted_sub,
            ],
            ..leaf(r"C:\", bulk_bytes + 10_003)
        };
        let result = layout_disk(
            &root,
            Rect {
                width: 600.0,
                height: 360.0,
                ..Default::default()
            },
            DiskLayoutOptions::default(),
        );
        assert_eq!(result.overflows.len(), 2);
        let bulk_ov = result
            .overflows
            .iter()
            .find(|ov| ov.parent_id == r"C:\bulk")
            .unwrap();
        assert_eq!(bulk_ov.parent_path, vec![0]);
        assert_eq!(
            bulk_ov.items,
            OverflowItems::Range {
                start: 0,
                end: 5000
            }
        );
        assert_eq!(bulk_ov.bytes, bulk_bytes);
        assert!(result.primitives[bulk_ov.primitive_index].rect.height <= 22.0);

        let dup_ov = result
            .overflows
            .iter()
            .find(|ov| ov.parent_id == r"C:\dup")
            .unwrap();
        assert_eq!(dup_ov.parent_path, vec![1]);
        assert_eq!(dup_ov.items, OverflowItems::Indices(vec![2, 0]));
        assert_eq!(dup_ov.bytes, 3);
    }
}
