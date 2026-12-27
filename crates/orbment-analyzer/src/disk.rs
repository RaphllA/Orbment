use crate::{
    file_search::{DiskQuery, normalized_path},
    mft_engine::{MftTree, MftVolume},
    treemap::Node,
};
use orbment_core::{config::DiskAnalyzerConfig, i18n::tr};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
};

const DIRECTORY: u16 = 1;
const REPARSE_POINT: u16 = 16;
const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;
const DRIVE_FIXED: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocalDrive {
    pub root: String,
    pub letter: char,
    pub label: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl LocalDrive {
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    pub fn used_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes() as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DiskScopeSummary {
    pub root_target: String,
    pub scope_target: String,
    pub top_files: Vec<DiskEntry>,
    pub extensions: Vec<ExtensionStat>,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub matched_logical_size: u64,
    pub matched_allocated_size: u64,
    pub file_count: u64,
    pub directory_count: u64,
    pub matched_file_count: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiskEntry {
    pub path: String,
    pub name: String,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub is_directory: bool,
    pub file_ref_number: u64,
    pub volume_serial: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExtensionStat {
    pub extension: String,
    pub file_count: u64,
    pub logical_size: u64,
    pub allocated_size: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiskReport {
    pub target: String,
    pub treemap: Node,
    pub top_files: Vec<DiskEntry>,
    pub extensions: Vec<ExtensionStat>,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub file_count: u64,
    pub directory_count: u64,
}

fn identity(volume_serial: u64, file_ref_number: u64) -> (u64, u64) {
    (volume_serial, file_ref_number & RECORD_MASK)
}

struct SubtreeNode {
    source: usize,
    parent: Option<usize>,
    logical_size: u64,
    allocated_size: u64,
    is_directory: bool,
}

struct SubtreeIndex {
    volume_serial: u64,
    root_path: String,
    nodes: Vec<SubtreeNode>,
}

fn join_child_path_into(parent_path: &str, child_name: &str, out: &mut String) -> bool {
    let Some(&parent_last) = parent_path.as_bytes().last() else {
        return false;
    };
    let child_bytes = child_name.as_bytes();
    let Some(&child_first) = child_bytes.first() else {
        return false;
    };
    if parent_path.starts_with(r"\\?\")
        || parent_last == b':'
        || child_first == b'\\'
        || child_first == b'/'
        || child_bytes.get(1) == Some(&b':')
    {
        return false;
    }
    let need_sep = parent_last != b'\\' && parent_last != b'/';
    out.clear();
    out.reserve(parent_path.len() + usize::from(need_sep) + child_name.len());
    out.push_str(parent_path);
    if need_sep {
        out.push('\\');
    }
    out.push_str(child_name);
    true
}

fn join_child_path(parent_path: &str, child_name: &str) -> Option<String> {
    let mut path = String::new();
    join_child_path_into(parent_path, child_name, &mut path).then_some(path)
}

/// Single-volume parent-to-child adjacency reusable across active-report filter
/// and scope queries. Bound to the exact `MftVolume` range it was built from.
pub struct VolumeIndex {
    volume_serial: u64,
    first_node_index: u32,
    node_count: u32,
    root_offsets: Vec<u32>,
    first_child: Vec<u32>,
    next_sibling: Vec<u32>,
}

fn name_matches_normalized(name: &str, normalized_component: &str) -> bool {
    if name.is_ascii() {
        name.eq_ignore_ascii_case(normalized_component)
    } else {
        name.to_lowercase() == normalized_component
    }
}

impl VolumeIndex {
    fn build(tree: &MftTree, volume: &MftVolume) -> Result<Self, String> {
        let start = volume.first_node_index as usize;
        let end = start
            .checked_add(volume.node_count as usize)
            .ok_or("MFT volume node range is invalid")?;
        let nodes = tree
            .nodes
            .get(start..end)
            .ok_or("MFT volume node range is invalid")?;
        // Local u32 links match MFT indices. Insert in forward order so the LIFO
        // traversal visits siblings in snapshot order without a per-directory buffer.
        let mut first_child = vec![u32::MAX; nodes.len()];
        let mut next_sibling = vec![u32::MAX; nodes.len()];
        let mut root_offsets = Vec::with_capacity(1);
        for (offset, node) in nodes.iter().enumerate() {
            if node.parent_index == u32::MAX {
                root_offsets.push(offset as u32);
            } else if let Some(parent) = node.parent_index.checked_sub(volume.first_node_index)
                && let Some(head) = first_child.get_mut(parent as usize)
            {
                next_sibling[offset] = std::mem::replace(head, offset as u32);
            }
        }
        Ok(Self {
            volume_serial: volume.volume_serial,
            first_node_index: volume.first_node_index,
            node_count: volume.node_count,
            root_offsets,
            first_child,
            next_sibling,
        })
    }

    pub fn volume_serial(&self) -> u64 {
        self.volume_serial
    }

    pub fn matches_tree(&self, tree: &MftTree) -> bool {
        tree.volumes.iter().any(|volume| {
            volume.volume_serial == self.volume_serial
                && volume.first_node_index == self.first_node_index
                && volume.node_count == self.node_count
        }) && (self.first_node_index as usize)
            .checked_add(self.node_count as usize)
            .is_some_and(|end| end <= tree.nodes.len())
            && self.first_child.len() == self.node_count as usize
            && self.next_sibling.len() == self.node_count as usize
    }

    fn resolve_target(&self, tree: &MftTree, normalized: &str) -> Option<(usize, String)> {
        let start = self.first_node_index as usize;
        let mut best: Option<(usize, String)> = None;
        for &root_offset in &self.root_offsets {
            let root_index = start + root_offset as usize;
            let root_norm = normalized_path(tree.name(root_index));
            if root_norm.is_empty() {
                continue;
            }
            if normalized == root_norm {
                let path = tree.path(root_index).to_string_lossy().into_owned();
                if normalized_path(&path) == normalized
                    && best.as_ref().is_none_or(|(idx, _)| root_index < *idx)
                {
                    best = Some((root_index, path));
                }
                continue;
            }
            let Some(rest) = normalized
                .strip_prefix(root_norm.as_str())
                .and_then(|suffix| suffix.strip_prefix('\\'))
            else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            let components: Vec<&str> = rest.split('\\').collect();
            let mut stack: Vec<(u32, usize)> = Vec::with_capacity(components.len());
            stack.push((root_offset, 0));
            while let Some((dir_offset, depth)) = stack.pop() {
                let wanted = components[depth];
                let mut child = self.first_child[dir_offset as usize];
                while child != u32::MAX {
                    let child_index = start + child as usize;
                    if name_matches_normalized(tree.name(child_index), wanted) {
                        if depth + 1 == components.len() {
                            let path = tree.path(child_index).to_string_lossy().into_owned();
                            if normalized_path(&path) == normalized
                                && best.as_ref().is_none_or(|(idx, _)| child_index < *idx)
                            {
                                best = Some((child_index, path));
                            }
                        } else if self.first_child[child as usize] != u32::MAX {
                            stack.push((child, depth + 1));
                        }
                    }
                    child = self.next_sibling[child as usize];
                }
            }
        }
        best
    }
}

fn find_target_linear(
    tree: &MftTree,
    target_text: &str,
    normalized: &str,
) -> Result<(usize, String), String> {
    let basename = normalized.rsplit('\\').next().unwrap_or(normalized);
    tree.nodes
        .iter()
        .enumerate()
        .find_map(|(index, node)| {
            if node.parent_index != u32::MAX && !name_matches_normalized(tree.name(index), basename)
            {
                return None;
            }
            let path = tree.path(index).to_string_lossy().into_owned();
            (normalized_path(&path) == normalized).then_some((index, path))
        })
        .ok_or_else(|| format!("Target is not present in the MFT tree: {target_text}"))
}

// Parents precede descendants in DFS preorder. A physical file belongs to its first encountered
// path within this target, so totals add up without counting hard-link aliases twice.
fn walk_subtree_in_volume(
    tree: &MftTree,
    volume_index: &VolumeIndex,
    root: usize,
    root_path: String,
) -> Result<SubtreeIndex, String> {
    let start = volume_index.first_node_index as usize;
    let end = start
        .checked_add(volume_index.node_count as usize)
        .ok_or("MFT volume node range is invalid")?;
    if !(start..end).contains(&root) || end > tree.nodes.len() {
        return Err("Target is outside MFT volume ranges".into());
    }
    let whole_volume = tree.nodes[root].parent_index == u32::MAX
        && tree.nodes[root].flags & REPARSE_POINT == 0
        && volume_index.first_child[root - start] != u32::MAX;
    let reserve = if whole_volume {
        volume_index.node_count as usize
    } else {
        0
    };
    let mut subtree_nodes = Vec::with_capacity(reserve);
    let mut seen = HashSet::with_capacity(reserve);
    let mut pending = Vec::with_capacity(64);
    pending.push((root, None));
    while let Some((index, parent)) = pending.pop() {
        let node = &tree.nodes[index];
        if !seen.insert(node.file_ref_number & RECORD_MASK) {
            continue;
        }
        let position = subtree_nodes.len();
        let is_directory = node.flags & DIRECTORY != 0;
        subtree_nodes.push(SubtreeNode {
            source: index,
            parent,
            logical_size: if is_directory { 0 } else { node.logical_size },
            allocated_size: if is_directory { 0 } else { node.allocated_size },
            is_directory,
        });
        if is_directory && node.flags & REPARSE_POINT == 0 {
            let mut child = volume_index.first_child[index - start];
            while child != u32::MAX {
                pending.push((start + child as usize, Some(position)));
                child = volume_index.next_sibling[child as usize];
            }
        }
    }
    for index in (1..subtree_nodes.len()).rev() {
        if let Some(parent) = subtree_nodes[index].parent {
            let logical = subtree_nodes[index].logical_size;
            let allocated = subtree_nodes[index].allocated_size;
            subtree_nodes[parent].logical_size = subtree_nodes[parent]
                .logical_size
                .checked_add(logical)
                .ok_or("Logical disk size overflow")?;
            subtree_nodes[parent].allocated_size = subtree_nodes[parent]
                .allocated_size
                .checked_add(allocated)
                .ok_or("Allocated disk size overflow")?;
        }
    }
    Ok(SubtreeIndex {
        volume_serial: volume_index.volume_serial,
        root_path,
        nodes: subtree_nodes,
    })
}

fn walk_subtree_with_index(
    tree: &MftTree,
    target: &Path,
    reusable: Option<&VolumeIndex>,
) -> Result<(SubtreeIndex, Option<VolumeIndex>), String> {
    let target_text = target.to_string_lossy();
    let normalized = normalized_path(&target_text);
    if normalized.is_empty() {
        return Err("A disk analysis target is required".into());
    }
    if let Some(index) = reusable
        && index.matches_tree(tree)
        && let Some((root, root_path)) = index.resolve_target(tree, &normalized)
    {
        let subtree = walk_subtree_in_volume(tree, index, root, root_path)?;
        return Ok((subtree, None));
    }
    let (root, root_path) = find_target_linear(tree, &target_text, &normalized)?;
    let volume = tree
        .volumes
        .iter()
        .find(|volume| {
            root.checked_sub(volume.first_node_index as usize)
                .is_some_and(|offset| offset < volume.node_count as usize)
        })
        .ok_or("Target is outside MFT volume ranges")?;
    // A synthetic MFT can have names with path separators. Keep the linear
    // lookup for these exceptional misses without scanning names during index creation.
    if let Some(index) = reusable.filter(|index| {
        index.matches_tree(tree) && index.first_node_index == volume.first_node_index
    }) {
        return Ok((walk_subtree_in_volume(tree, index, root, root_path)?, None));
    }
    let built = VolumeIndex::build(tree, volume)?;
    let subtree = walk_subtree_in_volume(tree, &built, root, root_path)?;
    Ok((subtree, Some(built)))
}

fn walk_subtree(tree: &MftTree, target: &Path) -> Result<SubtreeIndex, String> {
    let (subtree, _) = walk_subtree_with_index(tree, target, None)?;
    Ok(subtree)
}

fn collect(tree: &MftTree, target: &Path) -> Result<Vec<DiskEntry>, String> {
    let subtree = walk_subtree(tree, target)?;
    let mut entries: Vec<DiskEntry> = Vec::with_capacity(subtree.nodes.len());
    for node in &subtree.nodes {
        let name = tree.name(node.source);
        let path = match node.parent {
            None => subtree.root_path.clone(),
            Some(parent) => join_child_path(&entries[parent].path, name)
                .unwrap_or_else(|| tree.path(node.source).to_string_lossy().into_owned()),
        };
        entries.push(DiskEntry {
            path,
            name: name.to_owned(),
            logical_size: node.logical_size,
            allocated_size: node.allocated_size,
            is_directory: node.is_directory,
            file_ref_number: tree.nodes[node.source].file_ref_number,
            volume_serial: subtree.volume_serial,
        });
    }
    Ok(entries)
}

fn sort_entries<T: std::borrow::Borrow<DiskEntry>>(
    entries: &mut Vec<T>,
    limit: usize,
    allocated: bool,
) {
    let order = |a: &T, b: &T| {
        let (a, b) = (a.borrow(), b.borrow());
        let a_size = if allocated {
            a.allocated_size
        } else {
            a.logical_size
        };
        let b_size = if allocated {
            b.allocated_size
        } else {
            b.logical_size
        };
        b_size.cmp(&a_size).then_with(|| a.path.cmp(&b.path))
    };
    if entries.len() > limit {
        entries.select_nth_unstable_by(limit, order);
        entries.truncate(limit);
    }
    entries.sort_unstable_by(order);
}

struct TopFiles {
    limit: usize,
    heap: BinaryHeap<(Reverse<u64>, String, usize)>,
}

impl TopFiles {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit.min(1024)),
        }
    }

    fn might_accept(&self, size: u64) -> bool {
        if self.limit == 0 {
            return false;
        }
        self.heap.len() < self.limit
            || self
                .heap
                .peek()
                .is_some_and(|(Reverse(min_size), _, _)| size >= *min_size)
    }

    fn consider(&mut self, size: u64, path: &str, position: usize) {
        if self.limit == 0 {
            return;
        }
        // A max-heap keeps the smallest file (last path in a tie) on top.
        if self.heap.len() == self.limit {
            let (Reverse(min_size), last_path, _) = self.heap.peek().unwrap();
            if size < *min_size || (size == *min_size && path >= last_path.as_str()) {
                return;
            }
            self.heap.pop();
        }
        self.heap.push((Reverse(size), path.to_owned(), position));
    }

    fn into_entries(self, tree: &MftTree, subtree: &SubtreeIndex) -> Vec<DiskEntry> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|(_, path, position)| {
                let node = &subtree.nodes[position];
                DiskEntry {
                    path,
                    name: tree.name(node.source).to_owned(),
                    logical_size: node.logical_size,
                    allocated_size: node.allocated_size,
                    is_directory: false,
                    file_ref_number: tree.nodes[node.source].file_ref_number,
                    volume_serial: subtree.volume_serial,
                }
            })
            .collect()
    }
}

fn sort_node_children(node: &mut Node) {
    node.children
        .sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
}

struct TreemapBuilder {
    stack: Vec<(usize, Node)>,
    single_file_root: Option<Node>,
}

impl TreemapBuilder {
    fn new() -> Self {
        Self {
            stack: Vec::with_capacity(32),
            single_file_root: None,
        }
    }

    fn close_to_parent(&mut self, parent: usize) {
        while self.stack.last().is_some_and(|(pos, _)| *pos != parent) {
            let (_, mut finished) = self
                .stack
                .pop()
                .expect("Disk traversal keeps active ancestors on stack");
            sort_node_children(&mut finished);
            let parent_node = &mut self
                .stack
                .last_mut()
                .expect("Non-root directory always has an active parent")
                .1;
            parent_node.bytes += finished.bytes;
            parent_node.children.push(finished);
        }
    }

    fn child_path(&self, tree: &MftTree, source: usize, name: &str) -> String {
        let parent_path = &self
            .stack
            .last()
            .expect("Active parent directory must be on stack")
            .1
            .id;
        join_child_path(parent_path, name)
            .unwrap_or_else(|| tree.path(source).to_string_lossy().into_owned())
    }

    fn push_current(
        &mut self,
        position: usize,
        is_directory: bool,
        path: String,
        label: String,
        bytes: u64,
    ) {
        let node = Node {
            id: path,
            label,
            bytes: if is_directory { 0 } else { bytes },
            children: Vec::new(),
        };
        if is_directory {
            self.stack.push((position, node));
        } else if let Some((_, parent_node)) = self.stack.last_mut() {
            parent_node.bytes += node.bytes;
            parent_node.children.push(node);
        } else {
            self.single_file_root = Some(node);
        }
    }

    fn finish(mut self) -> Node {
        if let Some(root) = self.single_file_root {
            return root;
        }
        self.close_to_parent(0);
        let (_, mut root) = self
            .stack
            .pop()
            .expect("Disk target always produces a root node");
        sort_node_children(&mut root);
        root
    }
}

fn record_extension(
    extensions: &mut HashMap<String, ExtensionStat>,
    ext_buf: &mut String,
    name: &str,
    logical_size: u64,
    allocated_size: u64,
) {
    ext_buf.clear();
    if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
        if ext.is_ascii() {
            ext_buf.reserve(ext.len());
            for &byte in ext.as_bytes() {
                ext_buf.push(byte.to_ascii_lowercase() as char);
            }
        } else {
            ext_buf.push_str(&ext.to_lowercase());
        }
    }
    if let Some(stat) = extensions.get_mut(ext_buf.as_str()) {
        stat.file_count += 1;
        stat.logical_size += logical_size;
        stat.allocated_size += allocated_size;
    } else {
        let extension = ext_buf.clone();
        extensions.insert(
            extension.clone(),
            ExtensionStat {
                extension,
                file_count: 1,
                logical_size,
                allocated_size,
            },
        );
    }
}

pub fn analyze(
    tree: &MftTree,
    target: &Path,
    config: &DiskAnalyzerConfig,
    filter: &str,
) -> Result<DiskReport, String> {
    let (report, _) = analyze_with_index(tree, target, config, filter, None)?;
    Ok(report)
}

pub fn analyze_with_index(
    tree: &MftTree,
    target: &Path,
    config: &DiskAnalyzerConfig,
    filter: &str,
    volume_index: Option<&VolumeIndex>,
) -> Result<(DiskReport, Option<VolumeIndex>), String> {
    let mut query = DiskQuery::parse(filter)?;
    let (subtree, built_index) = walk_subtree_with_index(tree, target, volume_index)?;
    let report = analyze_subtree(tree, subtree, config, &mut query)?;
    Ok((report, built_index))
}

fn analyze_subtree(
    tree: &MftTree,
    subtree: SubtreeIndex,
    config: &DiskAnalyzerConfig,
    query: &mut DiskQuery,
) -> Result<DiskReport, String> {
    let mut extensions = HashMap::<String, ExtensionStat>::new();
    let mut ext_buf = String::new();
    let mut top_files = TopFiles::new(config.max_top_files as usize);
    let mut file_count = 0u64;
    let mut directory_count = 0u64;

    // Filtering changes the visible tree and file list, never the target's accounting.
    let mut treemap = if query.is_empty() {
        let mut builder = TreemapBuilder::new();
        for (position, node) in subtree.nodes.iter().enumerate() {
            let name = tree.name(node.source);
            let path = if let Some(parent) = node.parent {
                builder.close_to_parent(parent);
                builder.child_path(tree, node.source, name)
            } else {
                subtree.root_path.clone()
            };
            let bytes = if node.is_directory {
                directory_count += 1;
                0
            } else {
                file_count += 1;
                record_extension(
                    &mut extensions,
                    &mut ext_buf,
                    name,
                    node.logical_size,
                    node.allocated_size,
                );
                let size = if config.show_allocated_size {
                    node.allocated_size
                } else {
                    node.logical_size
                };
                top_files.consider(size, &path, position);
                size
            };
            builder.push_current(position, node.is_directory, path, name.to_owned(), bytes);
        }
        builder.finish()
    } else {
        let len = subtree.nodes.len();
        let needs_path = query.needs_path();
        let mut visible = vec![false; len];
        let mut inherited_match = vec![false; len];
        let mut path_stack: Vec<(usize, String)> = Vec::new();
        let mut path_buf = String::new();

        for (position, node) in subtree.nodes.iter().enumerate() {
            let name = tree.name(node.source);
            if node.is_directory {
                directory_count += 1;
            } else {
                file_count += 1;
                record_extension(
                    &mut extensions,
                    &mut ext_buf,
                    name,
                    node.logical_size,
                    node.allocated_size,
                );
            }
            let parent_matches = node.parent.is_some_and(|parent| inherited_match[parent]);
            if parent_matches {
                inherited_match[position] = true;
                visible[position] = true;
                continue;
            }
            let source = &tree.nodes[node.source];
            let mut path_ready = false;
            let matches = if !query.matches_disk_without_path(
                name,
                node.logical_size,
                source.modified_time_ns100,
                node.is_directory,
            ) {
                false
            } else if !needs_path {
                true
            } else {
                let candidate_path = if let Some(parent) = node.parent {
                    while path_stack.last().is_some_and(|(pos, _)| *pos != parent) {
                        path_stack.pop();
                    }
                    let parent_path = &path_stack
                        .last()
                        .expect("Active ancestor path must be on stack")
                        .1;
                    if !join_child_path_into(parent_path, name, &mut path_buf) {
                        path_buf.clear();
                        path_buf.push_str(&tree.path(node.source).to_string_lossy());
                    }
                    path_ready = true;
                    path_buf.as_str()
                } else {
                    subtree.root_path.as_str()
                };
                query.matches_disk_path_terms(candidate_path)
            };
            inherited_match[position] = node.is_directory && matches;
            visible[position] = matches;
            if needs_path
                && node.is_directory
                && !matches
                && subtree
                    .nodes
                    .get(position + 1)
                    .is_some_and(|next| next.parent == Some(position))
            {
                let dir_path = if let Some(parent) = node.parent {
                    if path_ready {
                        path_buf.clone()
                    } else {
                        while path_stack.last().is_some_and(|(pos, _)| *pos != parent) {
                            path_stack.pop();
                        }
                        let parent_path = &path_stack
                            .last()
                            .expect("Active ancestor path must be on stack")
                            .1;
                        join_child_path(parent_path, name).unwrap_or_else(|| {
                            tree.path(node.source).to_string_lossy().into_owned()
                        })
                    }
                } else {
                    subtree.root_path.clone()
                };
                path_stack.push((position, dir_path));
            }
        }

        let mut keep = visible.clone();
        keep[0] = true;
        for position in (1..len).rev() {
            if keep[position]
                && let Some(parent) = subtree.nodes[position].parent
            {
                keep[parent] = true;
            }
        }

        let mut builder = TreemapBuilder::new();
        for (position, node) in subtree.nodes.iter().enumerate() {
            if !keep[position] {
                continue;
            }
            let name = tree.name(node.source);
            let path = if let Some(parent) = node.parent {
                builder.close_to_parent(parent);
                builder.child_path(tree, node.source, name)
            } else {
                subtree.root_path.clone()
            };
            let bytes = if !node.is_directory && visible[position] {
                let size = if config.show_allocated_size {
                    node.allocated_size
                } else {
                    node.logical_size
                };
                top_files.consider(size, &path, position);
                size
            } else {
                0
            };
            builder.push_current(position, node.is_directory, path, name.to_owned(), bytes);
        }
        builder.finish()
    };

    let root = &subtree.nodes[0];
    if config.show_free_space
        && tree.nodes[root.source].parent_index == u32::MAX
        && let Some(free) = volume_free_space(Path::new(&subtree.root_path))?
    {
        treemap.children.push(Node {
            id: format!("orbment:free-space:{}", subtree.volume_serial),
            label: tr("file_tools.free_space"),
            bytes: free,
            children: Vec::new(),
        });
        treemap.bytes = treemap
            .bytes
            .checked_add(free)
            .ok_or("Disk treemap size overflow")?;
    }
    let mut extensions: Vec<_> = extensions.into_values().collect();
    extensions.sort_unstable_by(|a, b| {
        let a_size = if config.show_allocated_size {
            a.allocated_size
        } else {
            a.logical_size
        };
        let b_size = if config.show_allocated_size {
            b.allocated_size
        } else {
            b.logical_size
        };
        b_size
            .cmp(&a_size)
            .then_with(|| a.extension.cmp(&b.extension))
    });
    Ok(DiskReport {
        target: subtree.root_path.clone(),
        treemap,
        top_files: top_files.into_entries(tree, &subtree),
        extensions,
        logical_size: root.logical_size,
        allocated_size: root.allocated_size,
        file_count,
        directory_count,
    })
}

fn scoped_node_path<'a>(
    tree: &MftTree,
    subtree: &'a SubtreeIndex,
    node: &SubtreeNode,
    name: &str,
    path_stack: &[(usize, String)],
    path_buf: &'a mut String,
) -> &'a str {
    if node.parent.is_some() {
        let parent_path = &path_stack
            .last()
            .expect("Active ancestor path must be on stack")
            .1;
        if !join_child_path_into(parent_path, name, path_buf) {
            path_buf.clear();
            path_buf.push_str(&tree.path(node.source).to_string_lossy());
        }
        path_buf.as_str()
    } else {
        subtree.root_path.as_str()
    }
}

pub fn analyze_scope(
    tree: &MftTree,
    root_target: &Path,
    scope_target: &Path,
    config: &DiskAnalyzerConfig,
    filter: &str,
) -> Result<DiskScopeSummary, String> {
    let (summary, _) =
        analyze_scope_with_index(tree, root_target, scope_target, config, filter, None)?;
    Ok(summary)
}

pub fn analyze_scope_with_index(
    tree: &MftTree,
    root_target: &Path,
    scope_target: &Path,
    config: &DiskAnalyzerConfig,
    filter: &str,
    volume_index: Option<&VolumeIndex>,
) -> Result<(DiskScopeSummary, Option<VolumeIndex>), String> {
    let mut query = DiskQuery::parse(filter)?;
    let (subtree, built_index) = walk_subtree_with_index(tree, scope_target, volume_index)?;
    let summary =
        analyze_scope_subtree(tree, root_target, scope_target, subtree, config, &mut query)?;
    Ok((summary, built_index))
}

fn analyze_scope_subtree(
    tree: &MftTree,
    root_target: &Path,
    scope_target: &Path,
    subtree: SubtreeIndex,
    config: &DiskAnalyzerConfig,
    query: &mut DiskQuery,
) -> Result<DiskScopeSummary, String> {
    let root_norm = normalized_path(&root_target.to_string_lossy());
    if root_norm.is_empty() {
        return Err("A disk analysis target is required".into());
    }
    let scope_norm = normalized_path(&subtree.root_path);
    let needs_path = query.needs_path();
    let (root_path, ancestor_matched) = if scope_norm == root_norm {
        (subtree.root_path.clone(), false)
    } else {
        let mut current = tree.nodes[subtree.nodes[0].source].parent_index;
        let mut remaining = tree.nodes.len();
        let mut matched_root = None;
        let mut inherited = false;
        while current != u32::MAX && remaining > 0 {
            remaining -= 1;
            let index = current as usize;
            let Some(source) = tree.nodes.get(index) else {
                break;
            };
            let path = tree.path(index).to_string_lossy().into_owned();
            if !query.is_empty() && !inherited {
                let name = tree.name(index);
                if query.matches_disk_without_path(name, 0, source.modified_time_ns100, true)
                    && (!needs_path || query.matches_disk_path_terms(&path))
                {
                    inherited = true;
                }
            }
            if normalized_path(&path) == root_norm {
                matched_root = Some(path);
                break;
            }
            current = source.parent_index;
        }
        let root_path = matched_root.ok_or_else(|| {
            format!(
                "Scope is outside the active disk target: {}",
                scope_target.display()
            )
        })?;
        (root_path, inherited)
    };

    let mut extensions = HashMap::<String, ExtensionStat>::new();
    let mut ext_buf = String::new();
    let mut top_files = TopFiles::new(config.max_top_files as usize);
    let mut file_count = 0u64;
    let mut directory_count = 0u64;
    let mut matched_file_count = 0u64;
    let mut matched_logical_size = 0u64;
    let mut matched_allocated_size = 0u64;
    let mut path_stack: Vec<(usize, String)> = Vec::with_capacity(32);
    let mut path_buf = String::new();
    let len = subtree.nodes.len();

    if query.is_empty() || ancestor_matched {
        for (position, node) in subtree.nodes.iter().enumerate() {
            let name = tree.name(node.source);
            if let Some(parent) = node.parent {
                while path_stack.last().is_some_and(|(pos, _)| *pos != parent) {
                    path_stack.pop();
                }
            }
            if node.is_directory {
                directory_count += 1;
                let has_children = subtree
                    .nodes
                    .get(position + 1)
                    .is_some_and(|next| next.parent == Some(position));
                if has_children {
                    let dir_path =
                        scoped_node_path(tree, &subtree, node, name, &path_stack, &mut path_buf)
                            .to_owned();
                    path_stack.push((position, dir_path));
                }
            } else {
                file_count += 1;
                matched_file_count += 1;
                matched_logical_size += node.logical_size;
                matched_allocated_size += node.allocated_size;
                record_extension(
                    &mut extensions,
                    &mut ext_buf,
                    name,
                    node.logical_size,
                    node.allocated_size,
                );
                let size = if config.show_allocated_size {
                    node.allocated_size
                } else {
                    node.logical_size
                };
                if top_files.might_accept(size) {
                    let file_path =
                        scoped_node_path(tree, &subtree, node, name, &path_stack, &mut path_buf);
                    top_files.consider(size, file_path, position);
                }
            }
        }
    } else {
        let mut inherited_match = vec![false; len];
        for (position, node) in subtree.nodes.iter().enumerate() {
            let name = tree.name(node.source);
            if let Some(parent) = node.parent {
                while path_stack.last().is_some_and(|(pos, _)| *pos != parent) {
                    path_stack.pop();
                }
            }
            let parent_matches = node.parent.is_some_and(|parent| inherited_match[parent]);
            let mut path_ready = false;
            let matches = if parent_matches {
                true
            } else {
                let source = &tree.nodes[node.source];
                if !query.matches_disk_without_path(
                    name,
                    node.logical_size,
                    source.modified_time_ns100,
                    node.is_directory,
                ) {
                    false
                } else if !needs_path {
                    true
                } else {
                    let candidate_path =
                        scoped_node_path(tree, &subtree, node, name, &path_stack, &mut path_buf);
                    path_ready = true;
                    query.matches_disk_path_terms(candidate_path)
                }
            };
            if node.is_directory {
                directory_count += 1;
                inherited_match[position] = matches;
                let has_children = subtree
                    .nodes
                    .get(position + 1)
                    .is_some_and(|next| next.parent == Some(position));
                if has_children {
                    let dir_path = if path_ready {
                        if node.parent.is_some() {
                            path_buf.clone()
                        } else {
                            subtree.root_path.clone()
                        }
                    } else {
                        scoped_node_path(tree, &subtree, node, name, &path_stack, &mut path_buf)
                            .to_owned()
                    };
                    path_stack.push((position, dir_path));
                }
            } else {
                file_count += 1;
                if matches {
                    matched_file_count += 1;
                    matched_logical_size += node.logical_size;
                    matched_allocated_size += node.allocated_size;
                    record_extension(
                        &mut extensions,
                        &mut ext_buf,
                        name,
                        node.logical_size,
                        node.allocated_size,
                    );
                    let size = if config.show_allocated_size {
                        node.allocated_size
                    } else {
                        node.logical_size
                    };
                    if top_files.might_accept(size) {
                        let file_path = if path_ready {
                            if node.parent.is_some() {
                                path_buf.as_str()
                            } else {
                                subtree.root_path.as_str()
                            }
                        } else {
                            scoped_node_path(tree, &subtree, node, name, &path_stack, &mut path_buf)
                        };
                        top_files.consider(size, file_path, position);
                    }
                }
            }
        }
    }

    let mut extensions: Vec<_> = extensions.into_values().collect();
    extensions.sort_unstable_by(|a, b| {
        let a_size = if config.show_allocated_size {
            a.allocated_size
        } else {
            a.logical_size
        };
        let b_size = if config.show_allocated_size {
            b.allocated_size
        } else {
            b.logical_size
        };
        b_size
            .cmp(&a_size)
            .then_with(|| a.extension.cmp(&b.extension))
    });
    let root = &subtree.nodes[0];
    Ok(DiskScopeSummary {
        root_target: root_path,
        scope_target: subtree.root_path.clone(),
        top_files: top_files.into_entries(tree, &subtree),
        extensions,
        logical_size: root.logical_size,
        allocated_size: root.allocated_size,
        matched_logical_size,
        matched_allocated_size,
        file_count,
        directory_count,
        matched_file_count,
    })
}

fn collect_fixed_drives<FType, FSpace, FLabel>(
    drive_mask: u32,
    mut drive_type: FType,
    mut disk_space: FSpace,
    mut volume_label: FLabel,
) -> Vec<LocalDrive>
where
    FType: FnMut(&str) -> u32,
    FSpace: FnMut(&str) -> Option<(u64, u64)>,
    FLabel: FnMut(&str) -> Option<String>,
{
    let mut drives = Vec::new();
    for offset in 0..26u8 {
        if drive_mask & (1u32 << offset) == 0 {
            continue;
        }
        let letter = (b'A' + offset) as char;
        let root = format!("{letter}:\\");
        if drive_type(&root) != DRIVE_FIXED {
            continue;
        }
        let Some((total_bytes, free_bytes)) = disk_space(&root) else {
            continue;
        };
        if total_bytes == 0 {
            continue;
        }
        let free_bytes = free_bytes.min(total_bytes);
        let label = volume_label(&root)
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        drives.push(LocalDrive {
            root,
            letter,
            label,
            total_bytes,
            free_bytes,
        });
    }
    drives
}

pub fn list_fixed_drives() -> Vec<LocalDrive> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{
            GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
        },
        core::PCWSTR,
    };

    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Vec::new();
    }
    let to_wide = |root: &str| -> Vec<u16> {
        std::ffi::OsStr::new(root)
            .encode_wide()
            .chain(Some(0))
            .collect()
    };
    collect_fixed_drives(
        mask,
        |root| {
            let wide = to_wide(root);
            unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }
        },
        |root| {
            let wide = to_wide(root);
            let mut available = 0u64;
            let mut total = 0u64;
            unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut available),
                    Some(&mut total),
                    None,
                )
            }
            .ok()?;
            Some((total, available))
        },
        |root| {
            let wide = to_wide(root);
            let mut buffer = [0u16; 261];
            unsafe {
                GetVolumeInformationW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut buffer),
                    None,
                    None,
                    None,
                    None,
                )
            }
            .ok()?;
            let length = buffer
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(buffer.len());
            Some(String::from_utf16_lossy(&buffer[..length]))
        },
    )
}

pub fn top_consumers(
    tree: &MftTree,
    target: &Path,
    limit: usize,
    allocated: bool,
) -> Result<Vec<DiskEntry>, String> {
    let mut entries = collect(tree, target)?;
    // The selected directory is the container, not one of its own consumers.
    if entries.first().is_some_and(|entry| entry.is_directory) {
        entries.remove(0);
    }
    sort_entries(&mut entries, limit, allocated);
    Ok(entries)
}

pub fn files_in_subtree(tree: &MftTree, target: &Path) -> Result<Vec<DiskEntry>, String> {
    Ok(collect(tree, target)?
        .into_iter()
        .filter(|entry| !entry.is_directory)
        .collect())
}

fn volume_free_space(path: &Path) -> Result<Option<u64>, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumePathNameW},
        core::PCWSTR,
    };
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut mount = vec![0u16; 32768];
    unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut mount) }
        .map_err(|e| format!("Resolve volume root for {}: {e}", path.display()))?;
    let length = mount
        .iter()
        .position(|&ch| ch == 0)
        .ok_or("Volume root path is not terminated")?;
    let root = String::from_utf16_lossy(&mount[..length]);
    // A targeted fallback scan also has a parentless node, but it is not a volume.
    if normalized_path(&path.to_string_lossy()) != normalized_path(&root) {
        return Ok(None);
    }
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(mount.as_ptr()), None, None, Some(&mut free)) }
        .map_err(|e| format!("Read free space for {}: {e}", path.display()))?;
    Ok(Some(free))
}

fn duplicate_candidates(entries: &[DiskEntry]) -> BTreeMap<u64, Vec<&DiskEntry>> {
    let mut seen = HashSet::new();
    let mut paths = HashSet::new();
    let mut sizes = BTreeMap::<u64, Vec<&DiskEntry>>::new();
    for entry in entries {
        if !entry.is_directory
            && seen.insert(identity(entry.volume_serial, entry.file_ref_number))
            && paths.insert(normalized_path(&entry.path))
        {
            sizes.entry(entry.logical_size).or_default().push(entry);
        }
    }
    sizes.retain(|_, entries| entries.len() > 1);
    sizes
}

/// Only an explicit user request calls this. Files are grouped by logical size first;
/// no hashes, persistent content cache, or background file reads are involved.
pub fn find_duplicates(entries: &[DiskEntry]) -> Result<Vec<Vec<String>>, String> {
    let mut duplicates = Vec::new();
    for candidates in duplicate_candidates(entries).into_values() {
        let mut groups: Vec<Vec<&DiskEntry>> = Vec::new();
        for candidate in candidates {
            let mut matching = None;
            for (index, group) in groups.iter().enumerate() {
                if same_contents(group[0], candidate)? {
                    matching = Some(index);
                    break;
                }
            }
            if let Some(index) = matching {
                groups[index].push(candidate);
            } else {
                groups.push(vec![candidate]);
            }
        }
        duplicates.extend(
            groups
                .into_iter()
                .filter(|group| group.len() > 1)
                .map(|group| {
                    group
                        .into_iter()
                        .map(|entry| entry.path.clone())
                        .collect::<Vec<_>>()
                }),
        );
    }
    for group in &mut duplicates {
        group.sort();
    }
    duplicates.sort();
    Ok(duplicates)
}

fn open_comparison(entry: &DiskEntry) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    // Denying write sharing gives each comparison a stable view and fails explicitly
    // for files currently open for writing instead of reporting a racy duplicate.
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1 | 4)
        .open(&entry.path)
        .map_err(|e| format!("Open duplicate candidate {}: {e}", entry.path))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("Inspect duplicate candidate {}: {e}", entry.path))?;
    if !metadata.is_file() || metadata.len() != entry.logical_size {
        return Err(format!(
            "Duplicate candidate changed since indexing: {}",
            entry.path
        ));
    }
    Ok(file)
}

fn live_identity(file: &File, path: &str) -> Result<(u64, [u8; 16]), String> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx},
    };
    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|e| format!("Read duplicate candidate identity {path}: {e}"))?;
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn same_contents(left: &DiskEntry, right: &DiskEntry) -> Result<bool, String> {
    if left.logical_size != right.logical_size
        || identity(left.volume_serial, left.file_ref_number)
            == identity(right.volume_serial, right.file_ref_number)
    {
        return Ok(false);
    }
    let mut left_file = open_comparison(left)?;
    let mut right_file = open_comparison(right)?;
    // Recheck opened handles: a path may have become a hard link since the scan.
    if live_identity(&left_file, &left.path)? == live_identity(&right_file, &right.path)? {
        return Ok(false);
    }
    let mut left_bytes = vec![0u8; 64 * 1024];
    let mut right_bytes = vec![0u8; 64 * 1024];
    let mut remaining = left.logical_size;
    while remaining > 0 {
        let length = remaining.min(left_bytes.len() as u64) as usize;
        left_file
            .read_exact(&mut left_bytes[..length])
            .map_err(|e| format!("Read duplicate candidate {}: {e}", left.path))?;
        right_file
            .read_exact(&mut right_bytes[..length])
            .map_err(|e| format!("Read duplicate candidate {}: {e}", right.path))?;
        if left_bytes[..length] != right_bytes[..length] {
            return Ok(false);
        }
        remaining -= length as u64;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mft_engine::MftNode;

    fn fixture() -> MftTree {
        let mut tree = MftTree {
            volumes: Vec::new(),
            nodes: Vec::new(),
            strings: Vec::new(),
        };
        for (name, parent, frn, flags, logical, allocated) in [
            ("C:\\", u32::MAX, 5, DIRECTORY, 0, 0),
            ("docs", 0, 6, DIRECTORY, 0, 0),
            ("one.txt", 1, 0x0001_0000_0000_0020, 8, 100, 4096),
            ("alias.txt", 0, 0x0002_0000_0000_0020, 8, 100, 4096),
            ("video.mp4", 0, 33, 0, 200, 8192),
            ("junction", 0, 34, DIRECTORY | REPARSE_POINT, 0, 0),
            ("outside.bin", 5, 35, 0, 1000, 4096),
        ] {
            let offset = tree.strings.len() as u32;
            tree.strings.extend_from_slice(name.as_bytes());
            tree.nodes.push(MftNode {
                file_ref_number: frn,
                logical_size: logical,
                allocated_size: allocated,
                modified_time_ns100: 0,
                parent_index: parent,
                name_offset: offset,
                name_len: name.len() as u16,
                flags,
                reserved: 0,
            });
        }
        tree.volumes.push(MftVolume {
            volume_serial: 9,
            usn_journal_id: 0,
            last_usn: 0,
            root_frn: 5,
            first_node_index: 0,
            node_count: tree.nodes.len() as u32,
            drive_letter: b'C' as u16,
            flags: 0,
            reserved: 0,
        });
        tree
    }

    #[test]
    fn subtree_deduplicates_low48_frns_and_never_follows_junctions() {
        let tree = fixture();
        let config = DiskAnalyzerConfig::default();
        let report = analyze(&tree, Path::new("C:\\"), &config, "").unwrap();
        assert_eq!(report.logical_size, 300);
        assert_eq!(report.allocated_size, 12288);
        assert_eq!(report.file_count, 2);
        assert_eq!(report.directory_count, 3);
        assert_eq!(report.treemap.bytes, 12288);
        let subtree = analyze(&tree, Path::new("C:\\docs"), &config, "").unwrap();
        assert_eq!(subtree.logical_size, 100);
        let filtered = analyze(&tree, Path::new("C:\\"), &config, "*.mp4").unwrap();
        assert_eq!(filtered.logical_size, 300);
        assert_eq!(filtered.treemap.bytes, 8192);
        assert_eq!(filtered.top_files.len(), 1);
    }

    #[test]
    fn second_volume_uses_local_links_and_stable_ranking() {
        let mut tree = fixture();
        let mut other = fixture();
        other.strings[0] = b'D';
        other.volumes[0].volume_serial = 10;
        other.nodes[4].allocated_size = 4096;
        tree.replace_volume(other).unwrap();
        let mut config = DiskAnalyzerConfig {
            show_free_space: false,
            max_top_files: 1,
            ..Default::default()
        };
        let root = Path::new(r"D:\");
        let report = analyze(&tree, root, &config, "").unwrap();
        assert_eq!(report.file_count, 2);
        assert_eq!(report.top_files[0].path, r"D:\docs\one.txt");
        assert_eq!(report.top_files[0].volume_serial, 10);
        config.show_allocated_size = false;
        assert_eq!(
            analyze(&tree, root, &config, "").unwrap().top_files[0].name,
            "video.mp4"
        );
        config.max_top_files = 100;
        assert_eq!(
            analyze(&tree, root, &config, "").unwrap().top_files.len(),
            2
        );
        assert!(
            analyze(&tree, root, &config, "*.none")
                .unwrap()
                .top_files
                .is_empty()
        );
    }

    #[test]
    fn duplicate_candidates_exclude_hardlinks_but_keep_equal_frns_on_other_volumes() {
        let entry = |path: &str, volume_serial, file_ref_number, logical_size| DiskEntry {
            path: path.into(),
            name: path.into(),
            logical_size,
            allocated_size: 4096,
            is_directory: false,
            volume_serial,
            file_ref_number,
        };
        let entries = vec![
            entry("C:\\one", 1, 0x0001_0000_0000_0020, 100),
            entry("C:\\alias", 1, 0x0002_0000_0000_0020, 100),
            entry("D:\\other", 2, 0x0001_0000_0000_0020, 100),
            entry("C:\\large", 1, 33, 200),
        ];
        let groups = duplicate_candidates(&entries);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[&100].len(), 2);
        assert_eq!(groups[&100][1].path, "D:\\other");
    }

    fn build_tree(
        volume_serial: u64,
        drive_letter: u16,
        specs: &[(&str, u32, u64, u16, u64, u64)],
    ) -> MftTree {
        let mut tree = MftTree::default();
        for &(name, parent, frn, flags, logical, allocated) in specs {
            let offset = tree.strings.len() as u32;
            tree.strings.extend_from_slice(name.as_bytes());
            tree.nodes.push(MftNode {
                file_ref_number: frn,
                logical_size: logical,
                allocated_size: allocated,
                modified_time_ns100: 0,
                parent_index: parent,
                name_offset: offset,
                name_len: name.len() as u16,
                flags,
                reserved: 0,
            });
        }
        tree.volumes.push(MftVolume {
            volume_serial,
            usn_journal_id: 0,
            last_usn: 0,
            root_frn: 5,
            first_node_index: 0,
            node_count: tree.nodes.len() as u32,
            drive_letter,
            flags: 0,
            reserved: 0,
        });
        tree
    }

    #[test]
    fn incremental_paths_match_tree_path_for_drive_unc_and_abnormal_components() {
        let drive_tree = build_tree(
            1,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("dir", 0, 6, DIRECTORY, 0, 0),
                (r"\escaped", 1, 7, DIRECTORY, 0, 0),
                ("leaf.rs", 2, 8, 0, 100, 4096),
                (r"D:\hijack.rs", 1, 9, 0, 200, 4096),
                ("", 1, 10, 0, 50, 4096),
                ("nested/slash.txt", 1, 11, 0, 75, 4096),
            ],
        );
        let walked = walk_subtree(&drive_tree, Path::new(r"C:\")).unwrap();
        let collected = collect(&drive_tree, Path::new(r"C:\")).unwrap();
        assert_eq!(collected.len(), drive_tree.nodes.len());
        for (node, entry) in walked.nodes.iter().zip(&collected) {
            assert_eq!(entry.path, drive_tree.path(node.source).to_string_lossy());
        }

        let bare_drive_tree = build_tree(
            3,
            b'C' as u16,
            &[
                ("C:", u32::MAX, 5, DIRECTORY, 0, 0),
                ("rel.txt", 0, 6, 0, 10, 4096),
            ],
        );
        let bare_collected = collect(&bare_drive_tree, Path::new("C:")).unwrap();
        assert_eq!(
            bare_collected[1].path,
            bare_drive_tree.path(1).to_string_lossy()
        );

        let config = DiskAnalyzerConfig {
            show_free_space: false,
            ..Default::default()
        };
        let escaped_rs = analyze(
            &drive_tree,
            Path::new(r"C:\"),
            &config,
            r"C:\escaped ext:rs",
        )
        .unwrap();
        assert_eq!(escaped_rs.top_files.len(), 1);
        assert_eq!(escaped_rs.top_files[0].path, r"C:\escaped\leaf.rs");
        assert_eq!(escaped_rs.treemap.bytes, 4096);

        let unc_tree = build_tree(
            2,
            0,
            &[
                (r"\\Server\Share", u32::MAX, 5, DIRECTORY, 0, 0),
                ("Docs", 0, 6, DIRECTORY, 0, 0),
                ("Report.RS", 1, 7, 0, 300, 4096),
            ],
        );
        let unc_report =
            analyze(&unc_tree, Path::new(r"\\server\share"), &config, "ext:rs").unwrap();
        assert_eq!(unc_report.target, r"\\Server\Share");
        assert_eq!(unc_report.top_files.len(), 1);
        assert_eq!(
            unc_report.top_files[0].path,
            r"\\Server\Share\Docs\Report.RS"
        );
        assert_eq!(unc_report.treemap.bytes, 4096);
    }

    #[test]
    fn analyze_preserves_inheritance_extensions_tie_order_and_single_file_targets() {
        let tree = build_tree(
            7,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("sub", 0, 6, DIRECTORY, 0, 0),
                ("b.RS", 1, 7, 0, 100, 4096),
                ("a.rs", 1, 8, 0, 100, 4096),
                (".rs", 1, 9, 0, 50, 4096),
                ("other", 0, 10, DIRECTORY, 0, 0),
                ("note.TXT", 5, 11, 0, 200, 8192),
                ("empty_dir", 0, 12, DIRECTORY, 0, 0),
            ],
        );
        let config = DiskAnalyzerConfig {
            show_free_space: false,
            max_top_files: 2,
            ..Default::default()
        };

        // Directory match inherits all descendants regardless of their own names.
        let inherited = analyze(&tree, Path::new(r"C:\"), &config, "sub").unwrap();
        assert_eq!(inherited.file_count, 4);
        assert_eq!(inherited.directory_count, 4);
        assert_eq!(inherited.logical_size, 450);
        assert_eq!(inherited.allocated_size, 20480);
        assert_eq!(inherited.treemap.bytes, 12288);
        assert_eq!(inherited.treemap.children.len(), 1);
        assert_eq!(inherited.treemap.children[0].id, r"C:\sub");
        // Tie-breaker orders equal-sized files by ascending path.
        assert_eq!(inherited.top_files.len(), 2);
        assert_eq!(inherited.top_files[0].path, r"C:\sub\.rs");
        assert_eq!(inherited.top_files[1].path, r"C:\sub\a.rs");

        // Extension stats follow Path::extension (".rs" has empty extension) and lowercase ASCII.
        let ext_map: HashMap<_, _> = inherited
            .extensions
            .iter()
            .map(|stat| {
                (
                    stat.extension.as_str(),
                    (stat.file_count, stat.logical_size),
                )
            })
            .collect();
        assert_eq!(ext_map.get("rs"), Some(&(2, 200)));
        assert_eq!(ext_map.get("txt"), Some(&(1, 200)));
        assert_eq!(ext_map.get(""), Some(&(1, 50)));

        // Matching an empty directory still keeps it visible in the treemap.
        let empty_dir = analyze(&tree, Path::new(r"C:\"), &config, "empty_dir").unwrap();
        assert_eq!(empty_dir.treemap.bytes, 0);
        assert_eq!(empty_dir.treemap.children.len(), 1);
        assert_eq!(empty_dir.treemap.children[0].id, r"C:\empty_dir");

        // A single-file target excluded by filter keeps zero treemap bytes and full accounting.
        let single = analyze(&tree, Path::new(r"C:\other\note.TXT"), &config, "ext:rs").unwrap();
        assert_eq!(single.file_count, 1);
        assert_eq!(single.logical_size, 200);
        assert_eq!(single.treemap.id, r"C:\other\note.TXT");
        assert_eq!(single.treemap.bytes, 0);
        assert!(single.top_files.is_empty());
    }

    #[test]
    fn analyze_scope_computes_true_subtree_top_files_and_matching_extensions() {
        let tree = build_tree(
            11,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("huge.iso", 0, 6, 0, 10_000, 16_384),
                ("projects", 0, 7, DIRECTORY, 0, 0),
                ("app", 2, 8, DIRECTORY, 0, 0),
                ("video.mp4", 3, 9, 0, 500, 4_096),
                ("clip.mp4", 3, 10, 0, 300, 8_192),
                ("notes.txt", 3, 11, 0, 900, 4_096),
            ],
        );
        let mut config = DiskAnalyzerConfig {
            show_free_space: false,
            show_allocated_size: false,
            max_top_files: 1,
            ..Default::default()
        };

        // Full-drive Top-1 only contains huge.iso, yet scoped Top-1 inside C:\projects\app must find notes.txt.
        let root_report = analyze(&tree, Path::new(r"C:\"), &config, "").unwrap();
        assert_eq!(root_report.top_files.len(), 1);
        assert_eq!(root_report.top_files[0].path, r"C:\huge.iso");

        let scope = analyze_scope(
            &tree,
            Path::new(r"C:\"),
            Path::new(r"C:\projects\app"),
            &config,
            "",
        )
        .unwrap();
        assert_eq!(scope.root_target, r"C:\");
        assert_eq!(scope.scope_target, r"C:\projects\app");
        assert_eq!(scope.top_files.len(), 1);
        assert_eq!(scope.top_files[0].path, r"C:\projects\app\notes.txt");
        assert_eq!(scope.file_count, 3);
        assert_eq!(scope.matched_file_count, 3);
        assert_eq!(scope.matched_logical_size, 1_700);
        assert_eq!(scope.extensions.len(), 2);

        // Filtering limits both top_files and extension stats to matching files in the scope.
        let filtered = analyze_scope(
            &tree,
            Path::new(r"C:\"),
            Path::new(r"C:\projects\app"),
            &config,
            "*.mp4",
        )
        .unwrap();
        assert_eq!(filtered.top_files.len(), 1);
        assert_eq!(filtered.top_files[0].path, r"C:\projects\app\video.mp4");
        assert_eq!(filtered.matched_file_count, 2);
        assert_eq!(filtered.matched_logical_size, 800);
        assert_eq!(filtered.extensions.len(), 1);
        assert_eq!(filtered.extensions[0].extension, "mp4");
        assert_eq!(filtered.extensions[0].file_count, 2);

        // Switching to allocated size re-ranks clip.mp4 above video.mp4.
        config.show_allocated_size = true;
        let allocated = analyze_scope(
            &tree,
            Path::new(r"C:\"),
            Path::new(r"C:\projects\app"),
            &config,
            "*.mp4",
        )
        .unwrap();
        assert_eq!(allocated.top_files[0].path, r"C:\projects\app\clip.mp4");

        // Matching an ancestor directory ("projects") inherits down into its drilled descendant ("app").
        let inherited = analyze_scope(
            &tree,
            Path::new(r"C:\"),
            Path::new(r"C:\projects\app"),
            &config,
            "projects",
        )
        .unwrap();
        assert_eq!(inherited.matched_file_count, 3);
        assert_eq!(inherited.extensions.len(), 2);

        // Rejects a scope outside the active root target.
        assert!(
            analyze_scope(
                &tree,
                Path::new(r"C:\projects"),
                Path::new(r"C:\"),
                &config,
                "",
            )
            .is_err()
        );
    }

    #[test]
    fn collect_fixed_drives_skips_remote_removable_and_zero_capacity_volumes() {
        let mask = (1u32 << (b'C' - b'A'))
            | (1u32 << (b'D' - b'A'))
            | (1u32 << (b'E' - b'A'))
            | (1u32 << (b'F' - b'A'))
            | (1u32 << (b'Z' - b'A'));
        let mut probed_space = Vec::new();
        let drives = collect_fixed_drives(
            mask,
            |root| match root {
                r"C:\" | r"D:\" | r"F:\" => DRIVE_FIXED,
                r"E:\" => 2, // DRIVE_REMOVABLE
                r"Z:\" => 4, // DRIVE_REMOTE
                _ => 0,
            },
            |root| {
                probed_space.push(root.to_owned());
                match root {
                    r"C:\" => Some((1000, 250)),
                    r"D:\" => Some((2000, 2500)),
                    r"F:\" => Some((0, 0)),
                    _ => None,
                }
            },
            |root| match root {
                r"C:\" => Some(" 系统 ".into()),
                _ => None,
            },
        );
        // Removable and network drives must never be probed for free space.
        assert_eq!(probed_space, vec![r"C:\", r"D:\", r"F:\"]);
        assert_eq!(drives.len(), 2);
        assert_eq!(drives[0].root, r"C:\");
        assert_eq!(drives[0].letter, 'C');
        assert_eq!(drives[0].label, "系统");
        assert_eq!(drives[0].used_bytes(), 750);
        assert!((drives[0].used_ratio() - 0.75).abs() < 0.001);
        assert_eq!(drives[1].root, r"D:\");
        assert!(drives[1].label.is_empty());
        assert_eq!(drives[1].free_bytes, 2000);
        assert_eq!(drives[1].used_bytes(), 0);
    }

    fn assert_entries_eq(left: &[DiskEntry], right: &[DiskEntry]) {
        assert_eq!(left.len(), right.len());
        for (a, b) in left.iter().zip(right) {
            assert_eq!(a.path, b.path);
            assert_eq!(a.name, b.name);
            assert_eq!(a.logical_size, b.logical_size);
            assert_eq!(a.allocated_size, b.allocated_size);
            assert_eq!(a.is_directory, b.is_directory);
            assert_eq!(a.file_ref_number, b.file_ref_number);
            assert_eq!(a.volume_serial, b.volume_serial);
        }
    }

    fn assert_extensions_eq(left: &[ExtensionStat], right: &[ExtensionStat]) {
        assert_eq!(left.len(), right.len());
        for (a, b) in left.iter().zip(right) {
            assert_eq!(a.extension, b.extension);
            assert_eq!(a.file_count, b.file_count);
            assert_eq!(a.logical_size, b.logical_size);
            assert_eq!(a.allocated_size, b.allocated_size);
        }
    }

    fn assert_treemap_eq(left: &Node, right: &Node) {
        assert_eq!(left.id, right.id);
        assert_eq!(left.label, right.label);
        assert_eq!(left.bytes, right.bytes);
        assert_eq!(left.children.len(), right.children.len());
        for (a, b) in left.children.iter().zip(&right.children) {
            assert_treemap_eq(a, b);
        }
    }

    fn assert_scope_eq(left: &DiskScopeSummary, right: &DiskScopeSummary) {
        assert_eq!(left.root_target, right.root_target);
        assert_eq!(left.scope_target, right.scope_target);
        assert_entries_eq(&left.top_files, &right.top_files);
        assert_extensions_eq(&left.extensions, &right.extensions);
        assert_eq!(left.logical_size, right.logical_size);
        assert_eq!(left.allocated_size, right.allocated_size);
        assert_eq!(left.matched_logical_size, right.matched_logical_size);
        assert_eq!(left.matched_allocated_size, right.matched_allocated_size);
        assert_eq!(left.file_count, right.file_count);
        assert_eq!(left.directory_count, right.directory_count);
        assert_eq!(left.matched_file_count, right.matched_file_count);
    }

    #[test]
    fn volume_index_matches_full_analysis_and_scope_across_filters_hardlinks_and_junctions() {
        let mut tree = build_tree(
            21,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("Projects", 0, 6, DIRECTORY, 0, 0),
                ("文档", 1, 7, DIRECTORY, 0, 0),
                ("b.MP4", 2, 0x0001_0000_0000_0050, 8, 500, 4096),
                ("alias.mp4", 2, 0x0002_0000_0000_0050, 8, 500, 4096),
                ("a.mp4", 2, 51, 0, 500, 4096),
                ("clip.mp4", 2, 52, 0, 300, 8192),
                ("notes.txt", 2, 53, 0, 900, 4096),
                ("link_dir", 1, 54, DIRECTORY | REPARSE_POINT, 0, 0),
                ("hidden.bin", 8, 55, 0, 9999, 16384),
                ("other.iso", 0, 56, 0, 10_000, 16384),
            ],
        );
        let second = build_tree(
            22,
            b'D' as u16,
            &[
                (r"D:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("Projects", 0, 6, DIRECTORY, 0, 0),
                ("data.mp4", 1, 7, 0, 777, 4096),
            ],
        );
        tree.replace_volume(second).unwrap();

        let base_config = DiskAnalyzerConfig {
            show_free_space: false,
            max_top_files: 2,
            ..Default::default()
        };
        let (root_report, built) =
            analyze_with_index(&tree, Path::new(r"C:\"), &base_config, "", None).unwrap();
        let volume_index = built.expect("initial analysis builds single-volume index");
        assert_eq!(volume_index.volume_serial(), 21);
        assert!(volume_index.matches_tree(&tree));

        let expected_root = analyze(&tree, Path::new(r"C:\"), &base_config, "").unwrap();
        assert_treemap_eq(&root_report.treemap, &expected_root.treemap);
        assert_entries_eq(&root_report.top_files, &expected_root.top_files);
        assert_extensions_eq(&root_report.extensions, &expected_root.extensions);
        assert_eq!(root_report.file_count, expected_root.file_count);
        assert_eq!(root_report.directory_count, expected_root.directory_count);

        for show_allocated in [false, true] {
            let config = DiskAnalyzerConfig {
                show_free_space: false,
                show_allocated_size: show_allocated,
                max_top_files: 2,
                ..Default::default()
            };
            for filter in [
                "",
                "*.mp4",
                "ext:txt",
                "projects",
                r"c:\projects\文档 ext:mp4",
                "*.none",
            ] {
                let (indexed_report, rebuilt) = analyze_with_index(
                    &tree,
                    Path::new(r"C:\"),
                    &config,
                    filter,
                    Some(&volume_index),
                )
                .unwrap();
                assert!(rebuilt.is_none(), "same volume must reuse adjacency");
                let baseline_report = analyze(&tree, Path::new(r"C:\"), &config, filter).unwrap();
                assert_treemap_eq(&indexed_report.treemap, &baseline_report.treemap);
                assert_entries_eq(&indexed_report.top_files, &baseline_report.top_files);
                assert_extensions_eq(&indexed_report.extensions, &baseline_report.extensions);

                for scope in [
                    r"C:\",
                    r"c:/projects/文档/",
                    r"\\?\C:\Projects\文档\notes.txt",
                    r"C:\Projects\link_dir",
                ] {
                    let (indexed_scope, rebuilt) = analyze_scope_with_index(
                        &tree,
                        Path::new(r"C:\"),
                        Path::new(scope),
                        &config,
                        filter,
                        Some(&volume_index),
                    )
                    .unwrap();
                    assert!(rebuilt.is_none(), "scoped drill-down must reuse adjacency");
                    let baseline_scope =
                        analyze_scope(&tree, Path::new(r"C:\"), Path::new(scope), &config, filter)
                            .unwrap();
                    assert_scope_eq(&indexed_scope, &baseline_scope);
                }
            }
        }

        // Cross-volume scope is rejected identically to baseline without corrupting results.
        assert!(
            analyze_scope_with_index(
                &tree,
                Path::new(r"C:\"),
                Path::new(r"D:\Projects"),
                &base_config,
                "",
                Some(&volume_index),
            )
            .is_err()
        );

        // Replacing the volume invalidates the old VolumeIndex via range/count check.
        let mut updated = tree.clone();
        let replacement = build_tree(
            21,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("fresh.bin", 0, 99, 0, 123, 4096),
            ],
        );
        updated.replace_volume(replacement).unwrap();
        assert!(!volume_index.matches_tree(&updated));
        let (fresh_scope, rebuilt) = analyze_scope_with_index(
            &updated,
            Path::new(r"C:\"),
            Path::new(r"C:\fresh.bin"),
            &base_config,
            "",
            Some(&volume_index),
        )
        .unwrap();
        assert!(rebuilt.is_some());
        let expected_fresh = analyze_scope(
            &updated,
            Path::new(r"C:\"),
            Path::new(r"C:\fresh.bin"),
            &base_config,
            "",
        )
        .unwrap();
        assert_scope_eq(&fresh_scope, &expected_fresh);
    }

    #[test]
    fn volume_index_handles_traversal_roots_unc_and_abnormal_names() {
        let config = DiskAnalyzerConfig {
            show_free_space: false,
            ..Default::default()
        };

        // Parentless traversal root whose name contains multiple path components.
        let traversal = build_tree(
            31,
            b'C' as u16,
            &[
                (r"C:\Users\work", u32::MAX, 5, DIRECTORY, 0, 0),
                ("sub", 0, 6, DIRECTORY, 0, 0),
                ("a.rs", 1, 7, 0, 100, 4096),
            ],
        );
        let (_, built) =
            analyze_with_index(&traversal, Path::new(r"C:\Users\work"), &config, "", None).unwrap();
        let index = built.unwrap();
        let (indexed, reused) = analyze_scope_with_index(
            &traversal,
            Path::new(r"C:\Users\work"),
            Path::new(r"C:\Users\work\sub"),
            &config,
            "ext:rs",
            Some(&index),
        )
        .unwrap();
        assert!(reused.is_none());
        let baseline = analyze_scope(
            &traversal,
            Path::new(r"C:\Users\work"),
            Path::new(r"C:\Users\work\sub"),
            &config,
            "ext:rs",
        )
        .unwrap();
        assert_scope_eq(&indexed, &baseline);

        // Abnormal child names fall back safely within the single volume.
        let abnormal = build_tree(
            32,
            b'C' as u16,
            &[
                (r"C:\", u32::MAX, 5, DIRECTORY, 0, 0),
                ("dir", 0, 6, DIRECTORY, 0, 0),
                (r"\escaped", 1, 7, DIRECTORY, 0, 0),
                ("leaf.rs", 2, 8, 0, 100, 4096),
            ],
        );
        let (_, built) =
            analyze_with_index(&abnormal, Path::new(r"C:\"), &config, "", None).unwrap();
        let index = built.unwrap();
        let (indexed, reused) = analyze_scope_with_index(
            &abnormal,
            Path::new(r"C:\"),
            Path::new(r"C:\escaped\leaf.rs"),
            &config,
            "ext:rs",
            Some(&index),
        )
        .unwrap();
        assert!(reused.is_none());
        let baseline = analyze_scope(
            &abnormal,
            Path::new(r"C:\"),
            Path::new(r"C:\escaped\leaf.rs"),
            &config,
            "ext:rs",
        )
        .unwrap();
        assert_scope_eq(&indexed, &baseline);
    }
}
