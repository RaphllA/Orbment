use crate::{
    memory::{MemorySnapshot, VirtualKind, VirtualMemorySnapshot},
    process::{self, ProcessInfo},
    treemap::Node,
};
use orbment_core::i18n::tr;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
};

pub fn process_node_id(pid: u32) -> String {
    format!("process:{pid}")
}

pub fn memory_tree(snapshot: &MemorySnapshot) -> Node {
    let families = snapshot
        .families
        .iter()
        .map(|family| {
            let children: Vec<Node> = family
                .processes
                .iter()
                .map(|p| Node {
                    id: process_node_id(p.pid),
                    label: format!("{} ({})", p.name, p.pid),
                    bytes: p.working_set,
                    children: Vec::new(),
                })
                .collect();
            Node {
                id: format!("family:{}", children.first().map_or("", |n| n.id.as_str())),
                label: family.name.clone(),
                bytes: family.working_set,
                children,
            }
        })
        .collect();
    let (free, cache) = snapshot.memory_lists.as_ref().map_or(
        (snapshot.physical_available, snapshot.system_cache),
        |lists| {
            (
                lists.free_bytes,
                lists.standby_bytes.saturating_add(lists.modified_bytes),
            )
        },
    );
    // The physical chart is a bounded approximation. Raw process counters remain untouched
    // because shared working-set pages make an exact additive physical partition impossible.
    let mut remaining = snapshot.physical_total;
    let free = free.min(remaining);
    remaining -= free;
    let pools = (snapshot.kernel_paged + snapshot.kernel_nonpaged).min(remaining);
    remaining -= pools;
    let cache = cache.min(remaining);
    remaining -= cache;
    let working_set = snapshot.process_working_set.min(remaining);
    remaining -= working_set;
    Node {
        id: "memory".into(),
        label: tr("memory-tree-approximate"),
        bytes: snapshot.physical_total,
        children: vec![
            Node {
                id: "processes".into(),
                label: tr("memory-tree-processes"),
                bytes: working_set,
                children: families,
            },
            Node {
                id: "cache".into(),
                label: tr("memory-tree-cache"),
                bytes: cache,
                children: Vec::new(),
            },
            Node {
                id: "pools".into(),
                label: tr("memory-tree-pools"),
                bytes: pools,
                children: Vec::new(),
            },
            Node {
                id: "free".into(),
                label: tr("memory-tree-free"),
                bytes: free,
                children: Vec::new(),
            },
            Node {
                id: "unaccounted".into(),
                label: tr("memory-tree-other"),
                bytes: remaining,
                children: Vec::new(),
            },
        ],
    }
}

pub fn virtual_tree(snapshot: &VirtualMemorySnapshot) -> Node {
    let mut kinds: BTreeMap<VirtualKind, BTreeMap<String, Vec<Node>>> = BTreeMap::new();
    for region in &snapshot.regions {
        let allocation = region
            .mapped_path
            .clone()
            .unwrap_or_else(|| format!("0x{:X}", region.allocation_base));
        kinds
            .entry(region.kind)
            .or_default()
            .entry(allocation)
            .or_default()
            .push(Node {
                id: format!("region:{:X}", region.base_address),
                label: format!("0x{:X}", region.base_address),
                bytes: region.bytes,
                children: Vec::new(),
            });
    }
    let children = kinds
        .into_iter()
        .map(|(kind, allocations)| {
            let children: Vec<Node> = allocations
                .into_iter()
                .map(|(name, regions)| Node {
                    id: format!("allocation:{kind:?}:{name}"),
                    label: name,
                    bytes: regions.iter().map(|n| n.bytes).sum(),
                    children: regions,
                })
                .collect();
            Node {
                id: format!("virtual:{kind:?}"),
                label: tr(match kind {
                    VirtualKind::Image => "memory-tree-image",
                    VirtualKind::MappedFile => "memory-tree-mapped",
                    VirtualKind::PrivateCommit => "memory-tree-private",
                }),
                bytes: children.iter().map(|n| n.bytes).sum(),
                children,
            }
        })
        .collect();
    Node {
        id: process_node_id(snapshot.identity.pid),
        label: format!("{} {}", tr("memory-tree-virtual"), snapshot.identity.pid),
        bytes: snapshot.committed_bytes,
        children,
    }
}

pub fn application_tree(snapshot: &MemorySnapshot) -> Node {
    let processes = &snapshot.processes;
    let meta: Vec<ProcessMeta> = processes.iter().map(ProcessMeta::from_process).collect();
    let trusted_parent = build_trusted_parents(processes, &meta);
    let owners = resolve_owners(&meta, &trusted_parent);

    let mut grouped: HashMap<GroupKey, GroupBuilder> = HashMap::new();
    let mut seen_pids = HashSet::with_capacity(processes.len());
    for (idx, process) in processes.iter().enumerate() {
        if !seen_pids.insert(process.pid) {
            continue;
        }
        let (key, owner_idx) = match owners[idx] {
            Some(owner_idx) => {
                let key = if meta[owner_idx].has_valid_identity {
                    meta[owner_idx]
                        .norm_path
                        .as_ref()
                        .map_or(GroupKey::Process(owner_idx), |path| {
                            GroupKey::AppPath(path.clone())
                        })
                } else {
                    GroupKey::Process(owner_idx)
                };
                (key, owner_idx)
            }
            None => (GroupKey::Process(idx), idx),
        };
        let entry = grouped.entry(key).or_default();
        if idx == owner_idx {
            entry.owners.push(idx);
        }
        if let Some(bytes) = process.private_working_set
            && bytes > 0
        {
            entry.children.push((
                process.pid,
                Node {
                    id: process_node_id(process.pid),
                    label: format!("{} ({})", process.name, process.pid),
                    bytes,
                    children: Vec::new(),
                },
            ));
        }
    }

    let mut groups = Vec::with_capacity(grouped.len());
    for mut builder in grouped.into_values() {
        if builder.children.is_empty() {
            continue;
        }
        let Some(rep_idx) = pick_representative(&builder.owners, processes, &meta) else {
            continue;
        };
        builder
            .children
            .sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(&b.0)));
        let children: Vec<Node> = builder.children.into_iter().map(|(_, node)| node).collect();
        let bytes = children
            .iter()
            .map(|child| child.bytes)
            .fold(0u64, u64::saturating_add);
        let rep = &processes[rep_idx];
        let label = group_label(rep);
        let label_lower = label.to_lowercase();
        groups.push(BuiltGroup {
            node: Node {
                id: format!("family:{}", process_node_id(rep.pid)),
                label,
                bytes,
                children,
            },
            label_lower,
            rep_pid: rep.pid,
        });
    }

    groups.sort_by(|a, b| {
        b.node
            .bytes
            .cmp(&a.node.bytes)
            .then_with(|| a.label_lower.cmp(&b.label_lower))
            .then_with(|| a.node.label.cmp(&b.node.label))
            .then_with(|| a.rep_pid.cmp(&b.rep_pid))
    });

    let children: Vec<Node> = groups.into_iter().map(|group| group.node).collect();
    let total_bytes = children
        .iter()
        .map(|group| group.bytes)
        .fold(0u64, u64::saturating_add);

    Node {
        id: "applications".into(),
        label: tr("memory-tree-applications"),
        bytes: total_bytes,
        children,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessRole {
    SystemHost,
    RuntimeOrShell,
    Helper,
    App,
}

struct ProcessMeta {
    has_valid_identity: bool,
    norm_path: Option<String>,
    role: ProcessRole,
}

impl ProcessMeta {
    fn from_process(process: &ProcessInfo) -> Self {
        let has_valid_identity = has_valid_identity(process);
        let norm_path = process.path.as_deref().and_then(normalize_path);
        let role = classify_role(process, norm_path.as_deref());
        Self {
            has_valid_identity,
            norm_path,
            role,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum GroupKey {
    AppPath(String),
    Process(usize),
}

#[derive(Default)]
struct GroupBuilder {
    owners: Vec<usize>,
    children: Vec<(u32, Node)>,
}

struct BuiltGroup {
    node: Node,
    label_lower: String,
    rep_pid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    Visiting,
    Done,
}

fn has_valid_identity(process: &ProcessInfo) -> bool {
    matches!(
        process.identity,
        Some(id) if id.pid == process.pid && id.creation_time > 0
    )
}

fn normalize_path(path: &str) -> Option<String> {
    let trimmed = path
        .trim()
        .trim_start_matches(r"\\?\")
        .trim_start_matches(r"\??\");
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.replace('/', "\\").to_lowercase())
}

fn parent_dir(path: &str) -> Option<&str> {
    let (dir, file) = path.rsplit_once('\\')?;
    if dir.is_empty() || file.is_empty() {
        None
    } else {
        Some(dir)
    }
}

fn strip_exe_suffix(name: &str) -> &str {
    let trimmed = name.trim();
    let Some((prefix, suffix)) = trimmed.rsplit_once('.') else {
        return trimmed;
    };
    if !prefix.is_empty() && suffix.eq_ignore_ascii_case("exe") {
        prefix
    } else {
        trimmed
    }
}

fn process_file_name(process: &ProcessInfo) -> &str {
    let name = process.name.trim();
    if !name.is_empty() {
        name
    } else {
        process
            .path
            .as_deref()
            .and_then(|path| path.trim().rsplit(['\\', '/']).next())
            .unwrap_or("")
    }
}

fn group_label(process: &ProcessInfo) -> String {
    strip_exe_suffix(process_file_name(process)).to_owned()
}

// Only a validated process lineage can attach a helper. Independent programs
// started by a shell, browser or launcher still have their own identity.
fn classify_role(process: &ProcessInfo, path: Option<&str>) -> ProcessRole {
    let name = strip_exe_suffix(process_file_name(process)).to_ascii_lowercase();
    let stem = name.as_str();
    if matches!(
        stem,
        "cmd"
            | "powershell"
            | "pwsh"
            | "conhost"
            | "openconsole"
            | "bash"
            | "sh"
            | "wsl"
            | "node"
            | "deno"
            | "bun"
            | "python"
            | "pythonw"
            | "python3"
            | "py"
            | "java"
            | "javaw"
            | "dotnet"
            | "uv"
            | "uvx"
            | "npx"
            | "npm"
            | "pnpm"
            | "yarn"
            | "wscript"
            | "cscript"
    ) {
        return ProcessRole::RuntimeOrShell;
    }
    if process.pid == 0
        || matches!(
            stem,
            "system"
                | "explorer"
                | "services"
                | "svchost"
                | "wininit"
                | "winlogon"
                | "userinit"
                | "taskhostw"
                | "dllhost"
                | "rundll32"
                | "runtimebroker"
                | "sihost"
        )
        || path.is_some_and(|p| {
            p.split_once('\\')
                .is_some_and(|(_, p)| p.starts_with("windows\\"))
        })
    {
        return ProcessRole::SystemHost;
    }
    // Only the explicit stdio mode belongs to the client. Running Orbment
    // normally, even with a caller, is a separate application.
    let stdio = stem == "orbment"
        && process.command_line.as_deref().is_some_and(|cmd| {
            let cmd = cmd.trim_start();
            let tail = if let Some(exe) = cmd.strip_prefix('"') {
                exe.split_once('"').map(|(_, tail)| tail)
            } else {
                cmd.split_once(char::is_whitespace).map(|(_, tail)| tail)
            };
            tail.and_then(|s| s.split_whitespace().next())
                .is_some_and(|arg| arg.trim_matches('"') == "mcp")
        });
    let helper = matches!(
        stem,
        "msedgewebview2"
            | "cefsubprocess"
            | "qtwebengineprocess"
            | "fastctx"
            | "crashpad_handler"
            | "language_server"
            | "language-server"
    ) || stem.split(['-', '_', '.', ' ']).any(|word| {
        matches!(
            word,
            "mcp"
                | "helper"
                | "worker"
                | "sidecar"
                | "subprocess"
                | "webview"
                | "lsp"
                | "langserver"
        )
    }) || ["helper", "webview2", "languageserver", "crashreporter"]
        .iter()
        .any(|end| stem.ends_with(end));
    if stdio || helper {
        ProcessRole::Helper
    } else {
        ProcessRole::App
    }
}

fn is_app_child_of(owner_path: Option<&str>, child_path: Option<&str>) -> bool {
    let (Some(owner), Some(child)) = (owner_path, child_path) else {
        return false;
    };
    if owner == child || child.contains(r"\node_modules\") || child.contains(r"\site-packages\") {
        return true;
    }
    // Sharing a directory is not enough: portable tools, launchers and their
    // applications often sit beside each other. A WindowsApps package is scoped.
    let Some(folder) = parent_dir(owner) else {
        return false;
    };
    // Bundled helpers can have generic names (for example a search tool).
    // Require a component boundary and the application's own resource folder.
    if folder.contains('\\')
        && child.strip_prefix(folder).is_some_and(|suffix| {
            suffix.starts_with(r"\resources\") || suffix.starts_with(r"\helpers\")
        })
    {
        return true;
    }
    let Some((_, package)) = folder.split_once(r"\windowsapps\") else {
        return false;
    };
    let Some((_, child_pkg)) = child.split_once(r"\windowsapps\") else {
        return false;
    };
    let package = package.split('\\').next().unwrap_or_default();
    !package.is_empty() && child_pkg.split('\\').next() == Some(package)
}

fn build_trusted_parents(processes: &[ProcessInfo], meta: &[ProcessMeta]) -> Vec<Option<usize>> {
    let n = processes.len();
    let mut pid_index: HashMap<u32, Option<usize>> = HashMap::with_capacity(n);
    for (idx, process) in processes.iter().enumerate() {
        if process.pid == 0 {
            continue;
        }
        pid_index
            .entry(process.pid)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(idx));
    }

    let mut trusted_parent = vec![None; n];
    for (idx, child) in processes.iter().enumerate() {
        let info = &meta[idx];
        if child.parent_pid == 0 || !info.has_valid_identity || info.norm_path.is_none() {
            continue;
        }
        if let Some(&Some(parent_idx)) = pid_index.get(&child.parent_pid)
            && meta[parent_idx].has_valid_identity
            && meta[parent_idx].norm_path.is_some()
            && process::valid_parent(child, &processes[parent_idx])
        {
            trusted_parent[idx] = Some(parent_idx);
        }
    }

    let mut state = vec![VisitState::Unvisited; n];
    let mut in_cycle = vec![false; n];
    let mut chain = Vec::new();
    for start in 0..n {
        if state[start] != VisitState::Unvisited {
            continue;
        }
        chain.clear();
        let mut current = Some(start);
        while let Some(idx) = current {
            match state[idx] {
                VisitState::Unvisited => {
                    state[idx] = VisitState::Visiting;
                    chain.push(idx);
                    current = trusted_parent[idx];
                }
                VisitState::Visiting => {
                    if let Some(pos) = chain.iter().position(|&member| member == idx) {
                        for &member in &chain[pos..] {
                            in_cycle[member] = true;
                        }
                    }
                    break;
                }
                VisitState::Done => break,
            }
        }
        for &idx in &chain {
            state[idx] = VisitState::Done;
        }
    }

    for (parent, &cyclic) in trusted_parent.iter_mut().zip(&in_cycle) {
        if cyclic || parent.is_some_and(|parent_idx| in_cycle[parent_idx]) {
            *parent = None;
        }
    }
    trusted_parent
}

fn resolve_owners(meta: &[ProcessMeta], trusted_parent: &[Option<usize>]) -> Vec<Option<usize>> {
    let n = meta.len();
    let mut resolved: Vec<Option<Option<usize>>> = vec![None; n];
    let mut stack = Vec::new();
    for start in 0..n {
        if resolved[start].is_some() {
            continue;
        }
        stack.clear();
        let mut current = Some(start);
        while let Some(idx) = current {
            if resolved[idx].is_some() {
                break;
            }
            stack.push(idx);
            current = trusted_parent[idx];
        }
        while let Some(idx) = stack.pop() {
            let parent_owner = trusted_parent[idx].and_then(|parent| resolved[parent].flatten());
            let owner = match meta[idx].role {
                ProcessRole::SystemHost => None,
                ProcessRole::RuntimeOrShell | ProcessRole::Helper => parent_owner,
                ProcessRole::App => match parent_owner {
                    Some(owner_idx)
                        if is_app_child_of(
                            meta[owner_idx].norm_path.as_deref(),
                            meta[idx].norm_path.as_deref(),
                        ) =>
                    {
                        Some(owner_idx)
                    }
                    _ => Some(idx),
                },
            };
            resolved[idx] = Some(owner);
        }
    }
    resolved.into_iter().map(Option::flatten).collect()
}

fn pick_representative(
    owners: &[usize],
    processes: &[ProcessInfo],
    meta: &[ProcessMeta],
) -> Option<usize> {
    owners.iter().copied().min_by_key(|&idx| {
        let process = &processes[idx];
        let creation = process.identity.map_or(u64::MAX, |id| id.creation_time);
        let bytes = process.private_working_set.unwrap_or(0);
        (
            !meta[idx].has_valid_identity,
            creation,
            Reverse(bytes),
            process.pid,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessIdentity;
    use std::collections::BTreeSet;

    fn snapshot(processes: Vec<ProcessInfo>) -> MemorySnapshot {
        MemorySnapshot {
            physical_total: 0,
            physical_available: 0,
            load_pct: 0,
            commit_total: 0,
            commit_limit: 0,
            virtual_total: 0,
            virtual_available: 0,
            system_cache: 0,
            kernel_paged: 0,
            kernel_nonpaged: 0,
            process_working_set: 0,
            memory_lists: None,
            approximate: true,
            processes,
            families: Vec::new(),
            inaccessible_processes: 0,
        }
    }

    fn proc_info(
        pid: u32,
        parent_pid: u32,
        created: u64,
        name: &str,
        path: Option<&str>,
        private_working_set: Option<u64>,
    ) -> ProcessInfo {
        ProcessInfo {
            identity: (created > 0).then_some(ProcessIdentity {
                pid,
                creation_time: created,
            }),
            pid,
            parent_pid,
            name: name.into(),
            path: path.map(str::to_owned),
            command_line: None,
            working_set: 999_999,
            private_bytes: 888_888,
            private_working_set,
            accessible: created > 0,
        }
    }

    fn group<'a>(tree: &'a Node, id: &str) -> &'a Node {
        tree.children
            .iter()
            .find(|node| node.id == id)
            .unwrap_or_else(|| panic!("missing group {id} in {:?}", tree.children))
    }

    fn child_ids(node: &Node) -> Vec<&str> {
        node.children
            .iter()
            .map(|child| child.id.as_str())
            .collect()
    }

    #[test]
    fn application_tree_uses_only_private_working_set_and_skips_zero_byte_groups() {
        let none_only = application_tree(&snapshot(vec![proc_info(
            10,
            0,
            100,
            "App.exe",
            Some(r"C:\Apps\App\App.exe"),
            None,
        )]));
        assert_eq!(none_only.id, "applications");
        assert_eq!(none_only.label, tr("memory-tree-applications"));
        assert_eq!(none_only.bytes, 0);
        assert!(none_only.children.is_empty());

        let mixed = application_tree(&snapshot(vec![
            proc_info(
                10,
                0,
                100,
                "Solo.exe",
                Some(r"C:\Apps\Solo\Solo.exe"),
                Some(4096),
            ),
            proc_info(
                11,
                0,
                101,
                "Zero.exe",
                Some(r"C:\Apps\Zero\Zero.exe"),
                Some(0),
            ),
            proc_info(
                12,
                0,
                102,
                "Unavailable.exe",
                Some(r"C:\Apps\Unavailable\Unavailable.exe"),
                None,
            ),
        ]));
        assert_eq!(mixed.bytes, 4096);
        assert_eq!(mixed.children.len(), 1);
        let solo = &mixed.children[0];
        assert_eq!(solo.id, "family:process:10");
        assert_eq!(solo.label, "Solo");
        assert_eq!(solo.bytes, 4096);
        assert_eq!(solo.children.len(), 1);
        assert_eq!(solo.children[0].id, "process:10");
        assert_eq!(solo.children[0].label, "Solo.exe (10)");
        assert_eq!(solo.children[0].bytes, 4096);
    }

    #[test]
    fn application_tree_attributes_multilayer_helpers_and_keeps_zero_byte_parent() {
        let tree = application_tree(&snapshot(vec![
            proc_info(
                10,
                0,
                100,
                "Codex.exe",
                Some(r"C:\Users\u\AppData\Local\Programs\Codex\Codex.exe"),
                Some(0),
            ),
            proc_info(
                11,
                10,
                101,
                "cmd.exe",
                Some(r"C:\Windows\System32\cmd.exe"),
                Some(0),
            ),
            proc_info(
                12,
                11,
                102,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(300),
            ),
            proc_info(
                13,
                12,
                103,
                "mcp-server.exe",
                Some(r"C:\Tools\mcp-server.exe"),
                Some(200),
            ),
            proc_info(
                14,
                12,
                104,
                "esbuild.exe",
                Some(r"C:\Users\u\proj\node_modules\@esbuild\win32-x64\esbuild.exe"),
                Some(100),
            ),
            proc_info(
                15,
                10,
                105,
                "rg.exe",
                Some(r"C:\Users\u\AppData\Local\Programs\Codex\resources\rg.exe"),
                Some(50),
            ),
        ]));
        assert_eq!(tree.bytes, 650);
        assert_eq!(tree.children.len(), 1);
        let codex = &tree.children[0];
        assert_eq!(codex.id, "family:process:10");
        assert_eq!(codex.label, "Codex");
        assert_eq!(codex.bytes, 650);
        assert_eq!(
            child_ids(codex),
            vec!["process:12", "process:13", "process:14", "process:15"]
        );
    }

    #[test]
    fn application_tree_keeps_independent_apps_launchers_and_services_separate() {
        let tree = application_tree(&snapshot(vec![
            proc_info(
                10,
                0,
                10,
                "explorer.exe",
                Some(r"C:\Windows\explorer.exe"),
                Some(50),
            ),
            proc_info(
                20,
                10,
                20,
                "Code.exe",
                Some(r"C:\Users\u\AppData\Local\Programs\VSCode\Code.exe"),
                Some(400),
            ),
            proc_info(
                21,
                20,
                21,
                "pwsh.exe",
                Some(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                Some(40),
            ),
            proc_info(
                22,
                21,
                22,
                "Codex.exe",
                Some(r"C:\Users\u\AppData\Local\Programs\Codex\Codex.exe"),
                Some(200),
            ),
            proc_info(
                23,
                20,
                23,
                "chrome.exe",
                Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                Some(300),
            ),
            proc_info(
                30,
                0,
                10,
                "services.exe",
                Some(r"C:\Windows\System32\services.exe"),
                Some(30),
            ),
            proc_info(
                31,
                30,
                11,
                "svchost.exe",
                Some(r"C:\Windows\System32\svchost.exe"),
                Some(60),
            ),
            proc_info(
                32,
                30,
                12,
                "svchost.exe",
                Some(r"C:\Windows\System32\svchost.exe"),
                Some(70),
            ),
            proc_info(
                33,
                30,
                13,
                "FooService.exe",
                Some(r"C:\Services\Foo\FooService.exe"),
                Some(80),
            ),
            proc_info(
                34,
                31,
                14,
                "BarService.exe",
                Some(r"C:\Services\Bar\BarService.exe"),
                Some(90),
            ),
        ]));
        assert_eq!(tree.bytes, 1320);
        assert_eq!(tree.children.len(), 9);
        let code = group(&tree, "family:process:20");
        assert_eq!(code.label, "Code");
        assert_eq!(code.bytes, 440);
        assert_eq!(child_ids(code), vec!["process:20", "process:21"]);
        assert_eq!(group(&tree, "family:process:22").bytes, 200);
        assert_eq!(group(&tree, "family:process:23").bytes, 300);
        assert_eq!(group(&tree, "family:process:31").bytes, 60);
        assert_eq!(group(&tree, "family:process:32").bytes, 70);
        assert_eq!(group(&tree, "family:process:33").bytes, 80);
        assert_eq!(group(&tree, "family:process:34").bytes, 90);
    }

    #[test]
    fn application_tree_isolates_nodes_across_parents_and_standalone_runtimes() {
        let node_path = Some(r"C:\Program Files\nodejs\node.exe");
        let tree = application_tree(&snapshot(vec![
            proc_info(
                10,
                0,
                10,
                "explorer.exe",
                Some(r"C:\Windows\explorer.exe"),
                Some(0),
            ),
            proc_info(
                20,
                10,
                20,
                "Codex.exe",
                Some(r"C:\Apps\Codex\Codex.exe"),
                Some(100),
            ),
            proc_info(21, 20, 21, "node.exe", node_path, Some(250)),
            proc_info(
                30,
                10,
                30,
                "Code.exe",
                Some(r"C:\Apps\Code\Code.exe"),
                Some(150),
            ),
            proc_info(31, 30, 31, "node.exe", node_path, Some(350)),
            proc_info(40, 10, 40, "node.exe", node_path, Some(120)),
            proc_info(41, 10, 41, "node.exe", node_path, Some(130)),
        ]));
        assert_eq!(tree.bytes, 1100);
        assert_eq!(tree.children.len(), 4);
        let code = group(&tree, "family:process:30");
        assert_eq!(code.bytes, 500);
        assert_eq!(child_ids(code), vec!["process:31", "process:30"]);
        let codex = group(&tree, "family:process:20");
        assert_eq!(codex.bytes, 350);
        assert_eq!(child_ids(codex), vec!["process:21", "process:20"]);
        assert_eq!(group(&tree, "family:process:40").bytes, 120);
        assert_eq!(group(&tree, "family:process:41").bytes, 130);
    }

    #[test]
    fn application_tree_merges_same_app_path_only_and_rejects_same_name_different_path() {
        let tree = application_tree(&snapshot(vec![
            proc_info(
                100,
                0,
                50,
                "chrome.exe",
                Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                Some(100),
            ),
            proc_info(
                200,
                0,
                60,
                "CHROME.EXE",
                Some("c:/program files/google/chrome/application/CHROME.EXE"),
                Some(300),
            ),
            proc_info(
                300,
                0,
                70,
                "chrome.exe",
                Some(r"D:\Portable\Chrome\chrome.exe"),
                Some(200),
            ),
            proc_info(400, 0, 80, "tool.exe", None, Some(40)),
            proc_info(401, 0, 81, "tool.exe", None, Some(50)),
        ]));
        assert_eq!(tree.bytes, 690);
        assert_eq!(tree.children.len(), 4);
        let merged = group(&tree, "family:process:100");
        assert_eq!(merged.label, "chrome");
        assert_eq!(merged.bytes, 400);
        assert_eq!(child_ids(merged), vec!["process:200", "process:100"]);
        assert_eq!(group(&tree, "family:process:300").bytes, 200);
        assert_eq!(group(&tree, "family:process:400").bytes, 40);
        assert_eq!(group(&tree, "family:process:401").bytes, 50);
    }

    #[test]
    fn application_tree_rejects_missing_identity_pid_reuse_cycles_and_ambiguity() {
        let tree = application_tree(&snapshot(vec![
            // PID reuse: parent created after child.
            proc_info(
                10,
                0,
                500,
                "Codex.exe",
                Some(r"C:\Apps\Codex\Codex.exe"),
                Some(100),
            ),
            proc_info(
                11,
                10,
                200,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(110),
            ),
            // Missing identity on child.
            proc_info(
                12,
                10,
                0,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(120),
            ),
            // Missing parent PID 999.
            proc_info(
                13,
                999,
                600,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(130),
            ),
            // 2-node cycle + child pointing into cycle.
            proc_info(
                20,
                21,
                100,
                "CycleA.exe",
                Some(r"C:\Apps\CycleA\CycleA.exe"),
                Some(200),
            ),
            proc_info(
                21,
                20,
                100,
                "CycleB.exe",
                Some(r"C:\Apps\CycleB\CycleB.exe"),
                Some(210),
            ),
            proc_info(
                22,
                20,
                105,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(220),
            ),
            // Duplicate/ambiguous PID 30: counted once and rejected as parent.
            proc_info(
                30,
                0,
                100,
                "Dup.exe",
                Some(r"C:\Apps\Dup\Dup.exe"),
                Some(300),
            ),
            proc_info(
                30,
                0,
                101,
                "Dup.exe",
                Some(r"C:\Apps\Dup\Dup.exe"),
                Some(300),
            ),
            proc_info(
                31,
                30,
                110,
                "node.exe",
                Some(r"C:\Program Files\nodejs\node.exe"),
                Some(310),
            ),
        ]));
        assert_eq!(tree.bytes, 1700);
        assert_eq!(tree.children.len(), 9);
        assert_eq!(
            child_ids(group(&tree, "family:process:10")),
            vec!["process:10"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:11")),
            vec!["process:11"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:12")),
            vec!["process:12"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:13")),
            vec!["process:13"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:20")),
            vec!["process:20"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:21")),
            vec!["process:21"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:22")),
            vec!["process:22"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:30")),
            vec!["process:30"]
        );
        assert_eq!(
            child_ids(group(&tree, "family:process:31")),
            vec!["process:31"]
        );
    }

    #[test]
    fn application_tree_sorts_deterministically_and_counts_each_process_once() {
        let mut procs = vec![
            proc_info(
                50,
                0,
                10,
                "Beta.exe",
                Some(r"C:\Apps\Beta\Beta.exe"),
                Some(500),
            ),
            proc_info(
                40,
                0,
                10,
                "alpha.exe",
                Some(r"C:\Apps\Alpha1\alpha.exe"),
                Some(500),
            ),
            proc_info(
                30,
                0,
                10,
                "Alpha.exe",
                Some(r"C:\Apps\Alpha2\Alpha.exe"),
                Some(500),
            ),
            proc_info(
                60,
                0,
                10,
                "Big.exe",
                Some(r"C:\Apps\Big\Big.exe"),
                Some(900),
            ),
        ];
        let first = application_tree(&snapshot(procs.clone()));
        procs.reverse();
        let second = application_tree(&snapshot(procs));

        fn ids(node: &Node) -> Vec<&str> {
            node.children
                .iter()
                .map(|group| group.id.as_str())
                .collect()
        }
        assert_eq!(
            ids(&first),
            vec![
                "family:process:60",
                "family:process:30",
                "family:process:40",
                "family:process:50",
            ]
        );
        assert_eq!(ids(&first), ids(&second));

        let mut seen = BTreeSet::new();
        let mut sum = 0u64;
        for group in &first.children {
            let group_sum: u64 = group.children.iter().map(|child| child.bytes).sum();
            assert_eq!(group.bytes, group_sum);
            sum += group.bytes;
            for child in &group.children {
                assert!(seen.insert(child.id.as_str()));
            }
        }
        assert_eq!(first.bytes, sum);
    }

    #[test]
    fn only_the_mcp_client_mode_is_a_helper_and_siblings_are_independent() {
        let mut bridge = proc_info(
            12,
            11,
            102,
            "orbment.exe",
            Some(r"D:\Shared Tools\orbment.exe"),
            Some(8),
        );
        bridge.command_line =
            Some(r#""D:\Shared Tools\orbment.exe" mcp --history-and-files"#.into());
        let mut desktop = proc_info(
            13,
            10,
            103,
            "orbment.exe",
            Some(r"D:\Shared Tools\orbment.exe"),
            Some(40),
        );
        desktop.command_line = Some(r#""D:\Shared Tools\orbment.exe" --data-dir D:\mcp"#.into());
        let tree = application_tree(&snapshot(vec![
            proc_info(
                10,
                0,
                100,
                "Editor.exe",
                Some(r"D:\Shared Tools\Editor.exe"),
                Some(150),
            ),
            proc_info(
                11,
                10,
                101,
                "node.exe",
                Some(r"D:\Runtime\node.exe"),
                Some(12),
            ),
            bridge,
            desktop,
            proc_info(
                14,
                10,
                104,
                "fastctx.exe",
                Some(r"D:\Shared Tools\fastctx.exe"),
                Some(4),
            ),
            proc_info(
                15,
                10,
                105,
                "Browser.exe",
                Some(r"D:\Shared Tools\Browser.exe"),
                Some(120),
            ),
        ]));
        assert_eq!(tree.children.len(), 3);
        assert_eq!(group(&tree, "family:process:10").bytes, 174);
        assert_eq!(group(&tree, "family:process:13").bytes, 40);
        assert_eq!(group(&tree, "family:process:15").bytes, 120);
        assert_eq!(tree.bytes, 334);
    }

    #[test]
    fn language_service_is_scoped_to_its_verified_client() {
        let tree = application_tree(&snapshot(vec![
            proc_info(
                100,
                0,
                90,
                "Editor.exe",
                Some(r"D:\Editor\Editor.exe"),
                Some(300),
            ),
            proc_info(
                101,
                100,
                100,
                "language_server.exe",
                Some(r"D:\Tools\language_server.exe"),
                Some(240),
            ),
            proc_info(
                102,
                101,
                110,
                "cmd.exe",
                Some(r"C:\Windows\System32\cmd.exe"),
                Some(10),
            ),
            proc_info(
                103,
                998,
                115,
                "language_server.exe",
                Some(r"D:\Tools\language_server.exe"),
                Some(200),
            ),
        ]));
        assert_eq!(group(&tree, "family:process:100").bytes, 550);
        assert_eq!(group(&tree, "family:process:103").bytes, 200);
    }
}
