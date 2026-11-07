//! Dependency graph helpers: trees and cycle detection.

use std::collections::HashSet;

use crate::render::{dim, id_text, red, status_text};
use crate::store::Issues;

/// Draw what `root` depends on, as a tree.
///
/// Without `full`, an issue that appears more than once is expanded only the
/// first time; later appearances say "(shown above)".
pub fn dep_tree(all: &Issues, root: &str, full: bool) -> String {
    let mut out = String::new();
    out.push_str(&node_label(all, root));
    out.push('\n');
    let mut seen = HashSet::from([root.to_string()]);
    let mut path = vec![root.to_string()];
    walk(all, root, "", full, &mut seen, &mut path, &mut out);
    out
}

fn walk(
    all: &Issues,
    id: &str,
    prefix: &str,
    full: bool,
    seen: &mut HashSet<String>,
    path: &mut Vec<String>,
    out: &mut String,
) {
    let Some(issue) = all.get(id) else { return };
    let mut deps: Vec<&String> = issue.meta.deps.iter().collect();
    deps.sort();
    deps.dedup();
    for (i, dep) in deps.iter().enumerate() {
        let last = i + 1 == deps.len();
        let branch = if last { "└── " } else { "├── " };
        let label = node_label(all, dep);
        if path.iter().any(|p| p == *dep) {
            out.push_str(&format!("{prefix}{branch}{label}  {}\n", red("(cycle)")));
            continue;
        }
        if !full && seen.contains(dep.as_str()) {
            out.push_str(&format!("{prefix}{branch}{label}  {}\n", dim("(shown above)")));
            continue;
        }
        out.push_str(&format!("{prefix}{branch}{label}\n"));
        seen.insert(dep.to_string());
        path.push(dep.to_string());
        let child_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
        walk(all, dep, &child_prefix, full, seen, path, out);
        path.pop();
    }
}

/// The same tree as [`dep_tree`], for `--json`. Each node has the issue's
/// `id`, `title` and `status` (or `missing: true`) and its `deps`. A node that
/// isn't expanded says why in `repeat`: `"cycle"` or `"shown_above"`.
pub fn dep_tree_json(all: &Issues, root: &str, full: bool) -> serde_json::Value {
    let mut seen = HashSet::from([root.to_string()]);
    let mut path = vec![root.to_string()];
    walk_json(all, root, full, &mut seen, &mut path)
}

fn walk_json(
    all: &Issues,
    id: &str,
    full: bool,
    seen: &mut HashSet<String>,
    path: &mut Vec<String>,
) -> serde_json::Value {
    let mut node = node_json(all, id);
    let Some(issue) = all.get(id) else { return node };
    let mut deps: Vec<&String> = issue.meta.deps.iter().collect();
    deps.sort();
    deps.dedup();
    let mut children = Vec::with_capacity(deps.len());
    for dep in deps {
        let repeat = if path.iter().any(|p| p == dep) {
            Some("cycle")
        } else if !full && seen.contains(dep.as_str()) {
            Some("shown_above")
        } else {
            None
        };
        if let Some(why) = repeat {
            let mut child = node_json(all, dep);
            child["repeat"] = why.into();
            children.push(child);
            continue;
        }
        seen.insert(dep.to_string());
        path.push(dep.to_string());
        children.push(walk_json(all, dep, full, seen, path));
        path.pop();
    }
    node["deps"] = children.into();
    node
}

fn node_json(all: &Issues, id: &str) -> serde_json::Value {
    match all.get(id) {
        Some(i) => serde_json::json!({ "id": id, "title": i.title(), "status": i.status().as_str() }),
        None => serde_json::json!({ "id": id, "missing": true }),
    }
}

fn node_label(all: &Issues, id: &str) -> String {
    match all.get(id) {
        Some(i) => format!("{}  {}  {}", id_text(id), status_text(i.status()), i.title()),
        None => format!("{}  {}", id_text(id), red("(missing)")),
    }
}

/// Dependency loops among issues that aren't closed: at least one for every
/// group of issues that wait on each other in a circle. When loops overlap,
/// not every one is listed, but breaking those reported and running this
/// again finds the rest.
///
/// Each cycle is returned starting from its smallest ID, so the same loop
/// found from different starting points is reported once.
pub fn find_cycles(all: &Issues) -> Vec<Vec<String>> {
    use rayon::prelude::*;
    let active = |p: usize| all.list[p].status().is_active();
    // Each active issue's dependencies, as positions in `all.list`. Positions
    // make the walk a matter of indexing arrays instead of hashing IDs.
    let deps: Vec<Vec<usize>> = all
        .list
        .par_iter()
        .map(|issue| {
            if !issue.status().is_active() {
                return Vec::new();
            }
            issue.meta.deps.iter().filter_map(|d| all.position(d)).filter(|&p| active(p)).collect()
        })
        .collect();

    const NEW: u8 = 0;
    const VISITING: u8 = 1;
    const DONE: u8 = 2;
    let mut marks = vec![NEW; all.list.len()];
    let mut found: Vec<Vec<String>> = Vec::new();
    let mut seen_keys: HashSet<Vec<String>> = HashSet::new();

    let mut starts: Vec<usize> = (0..all.list.len()).filter(|&p| active(p)).collect();
    starts.sort_unstable_by_key(|&p| all.list[p].id());
    for start in starts {
        if marks[start] != NEW {
            continue;
        }
        // Iterative DFS: (node, index of next dep to visit).
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        marks[start] = VISITING;
        while let Some(top) = stack.last_mut() {
            let (node, next) = *top;
            if next >= deps[node].len() {
                marks[node] = DONE;
                stack.pop();
                continue;
            }
            top.1 += 1;
            let dep = deps[node][next];
            match marks[dep] {
                DONE => {}
                VISITING => {
                    let pos = stack.iter().position(|&(n, _)| n == dep).unwrap_or(0);
                    let mut cycle: Vec<String> =
                        stack[pos..].iter().map(|&(n, _)| all.list[n].id().to_string()).collect();
                    let min = cycle.iter().enumerate().min_by_key(|(_, id)| id.as_str()).map(|(i, _)| i).unwrap_or(0);
                    cycle.rotate_left(min);
                    if seen_keys.insert(cycle.clone()) {
                        found.push(cycle);
                    }
                }
                _ => {
                    marks[dep] = VISITING;
                    stack.push((dep, 0));
                }
            }
        }
    }
    found
}

/// Would adding `from → to` create a loop among open issues?
/// (Is `from` reachable from `to` without passing through a closed issue?)
pub fn would_cycle(all: &Issues, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let mut stack = vec![to];
    let mut seen = HashSet::new();
    while let Some(id) = stack.pop() {
        if id == from {
            return true;
        }
        if !seen.insert(id) {
            continue;
        }
        if let Some(issue) = all.get(id).filter(|i| i.status().is_active()) {
            stack.extend(issue.meta.deps.iter().map(String::as_str));
        }
    }
    false
}
