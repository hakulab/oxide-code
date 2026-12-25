//! Pure parent-child session hierarchy builder for tree rendering in TUI and CLI.

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::HashMap;

use super::SessionSummary;

/// A session positioned within a parent-child hierarchy for tree rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTreeNode {
    /// Index of the session in the original slice passed to [`build_session_tree`].
    pub summary_index: usize,
    /// Nesting depth (`0` for root sessions, `1` for direct children, and so on).
    pub depth: usize,
    /// Index of the parent node in the returned tree slice, or `None` for roots.
    pub parent_index: Option<usize>,
    /// Whether this node has one or more child sessions in the tree.
    pub has_children: bool,
    /// Total number of descendant sessions under this node.
    pub descendant_count: usize,
    /// Maximum `updated_at` timestamp across this node and all of its descendants.
    pub subtree_updated_at: i64,
    /// For each ancestor at depth `1..depth`, whether that ancestor has a following sibling.
    ///
    /// Renderers use this to draw vertical continuation guides (`│  `) versus blank indentation
    /// (`   `). Empty for roots and direct children of roots.
    pub ancestor_continuations: Vec<bool>,
    /// Whether this node is the last sibling within its parent group (or root list).
    pub is_last_sibling: bool,
}

/// Builds a pre-order forest of [`SessionTreeNode`]s from a flat slice of [`SessionSummary`]s.
///
/// Sessions whose `parent_session_id` is absent from `sessions` (or forms a cycle) are promoted to
/// roots so every input session appears exactly once. Roots and sibling groups are sorted by
/// `(subtree_updated_at DESC, id ASC)`, where `subtree_updated_at` is the maximum `updated_at`
/// across a node and all of its descendants.
#[must_use]
pub fn build_session_tree<S: Borrow<SessionSummary>>(sessions: &[S]) -> Vec<SessionTreeNode> {
    if sessions.is_empty() {
        return Vec::new();
    }

    let mut id_to_index = HashMap::with_capacity(sessions.len());
    for (idx, session) in sessions.iter().enumerate() {
        id_to_index
            .entry(session.borrow().id.as_str())
            .or_insert(idx);
    }

    let mut raw_children: Vec<Vec<usize>> = vec![Vec::new(); sessions.len()];
    let mut parent_of: Vec<Option<usize>> = vec![None; sessions.len()];
    let mut candidate_roots = Vec::new();
    for (idx, session) in sessions.iter().enumerate() {
        if let Some(parent_id) = session.borrow().parent_session_id.as_deref()
            && let Some(&parent_idx) = id_to_index.get(parent_id)
            && parent_idx != idx
        {
            raw_children[parent_idx].push(idx);
            parent_of[idx] = Some(parent_idx);
        } else {
            candidate_roots.push(idx);
        }
    }

    let mut visited = vec![false; sessions.len()];
    let mut forest_children: Vec<Vec<usize>> = vec![Vec::new(); sessions.len()];
    let mut roots = Vec::new();

    for root in candidate_roots {
        if !visited[root] {
            roots.push(root);
            build_spanning_tree(root, &raw_children, &mut visited, &mut forest_children);
        }
    }

    for start in 0..sessions.len() {
        if visited[start] {
            continue;
        }
        let cycle_root = find_cycle_root(start, &parent_of, sessions);
        roots.push(cycle_root);
        build_spanning_tree(
            cycle_root,
            &raw_children,
            &mut visited,
            &mut forest_children,
        );
    }

    let mut subtree_updated_at = vec![0i64; sessions.len()];
    let mut descendant_count = vec![0usize; sessions.len()];
    for &root in &roots {
        compute_subtree_metrics(
            root,
            sessions,
            &forest_children,
            &mut subtree_updated_at,
            &mut descendant_count,
        );
    }

    let cmp_nodes = |&a: &usize, &b: &usize| {
        Reverse(subtree_updated_at[a])
            .cmp(&Reverse(subtree_updated_at[b]))
            .then_with(|| sessions[a].borrow().id.cmp(&sessions[b].borrow().id))
    };
    roots.sort_by(cmp_nodes);
    for children in &mut forest_children {
        children.sort_by(cmp_nodes);
    }

    let ctx = PreorderCtx {
        forest_children: &forest_children,
        subtree_updated_at: &subtree_updated_at,
        descendant_count: &descendant_count,
    };
    let mut out = Vec::with_capacity(sessions.len());
    let root_count = roots.len();
    for (pos, root) in roots.into_iter().enumerate() {
        emit_preorder(&ctx, root, 0, None, &[], pos + 1 == root_count, &mut out);
    }

    out
}

/// Computes whether each session in `sessions` is effectively archived, returning a `Vec<bool>`
/// aligned by index with `sessions`.
///
/// A session is effectively archived when its own `archived_at` is `Some` or any ancestor present
/// in `sessions` is effectively archived. Missing parents and parent cycles are handled safely
/// without panicking or looping.
#[must_use]
pub fn effective_archived_flags(sessions: &[SessionSummary]) -> Vec<bool> {
    if sessions.is_empty() {
        return Vec::new();
    }

    let mut id_to_index = HashMap::with_capacity(sessions.len());
    for (idx, session) in sessions.iter().enumerate() {
        id_to_index.entry(session.id.as_str()).or_insert(idx);
    }

    // 0 = unvisited, 1 = visiting, 2 = resolved.
    let mut state = vec![0u8; sessions.len()];
    let mut effective = vec![false; sessions.len()];
    let mut path = Vec::new();

    for start in 0..sessions.len() {
        if state[start] == 2 {
            continue;
        }
        path.clear();
        let mut curr = start;
        let mut inherited = false;

        loop {
            if state[curr] == 2 {
                inherited = effective[curr];
                break;
            }
            if state[curr] == 1 {
                break;
            }
            state[curr] = 1;
            path.push(curr);
            if sessions[curr].archived_at.is_some() {
                inherited = true;
                break;
            }
            let Some(parent_id) = sessions[curr].parent_session_id.as_deref() else {
                break;
            };
            let Some(&parent_idx) = id_to_index.get(parent_id) else {
                break;
            };
            curr = parent_idx;
        }

        for &idx in path.iter().rev() {
            effective[idx] = inherited;
            state[idx] = 2;
        }
    }

    effective
}

struct PreorderCtx<'a> {
    forest_children: &'a [Vec<usize>],
    subtree_updated_at: &'a [i64],
    descendant_count: &'a [usize],
}

fn find_cycle_root<S: Borrow<SessionSummary>>(
    start: usize,
    parent_of: &[Option<usize>],
    sessions: &[S],
) -> usize {
    let mut path = Vec::new();
    let mut pos_in_path = HashMap::new();
    let mut curr = start;

    let cycle_start = loop {
        if let Some(&pos) = pos_in_path.get(&curr) {
            break pos;
        }
        pos_in_path.insert(curr, path.len());
        path.push(curr);
        let Some(parent) = parent_of[curr] else {
            return curr;
        };
        curr = parent;
    };

    path[cycle_start..]
        .iter()
        .copied()
        .min_by(|&a, &b| {
            let sa = sessions[a].borrow();
            let sb = sessions[b].borrow();
            Reverse(sa.updated_at)
                .cmp(&Reverse(sb.updated_at))
                .then_with(|| sa.id.cmp(&sb.id))
        })
        .unwrap_or(start)
}

fn build_spanning_tree(
    node: usize,
    raw_children: &[Vec<usize>],
    visited: &mut [bool],
    forest_children: &mut [Vec<usize>],
) {
    visited[node] = true;
    for &child in &raw_children[node] {
        if !visited[child] {
            forest_children[node].push(child);
            build_spanning_tree(child, raw_children, visited, forest_children);
        }
    }
}

fn compute_subtree_metrics<S: Borrow<SessionSummary>>(
    node: usize,
    sessions: &[S],
    forest_children: &[Vec<usize>],
    subtree_updated_at: &mut [i64],
    descendant_count: &mut [usize],
) {
    let mut max_updated = sessions[node].borrow().updated_at;
    let mut descendants = 0usize;
    for &child in &forest_children[node] {
        compute_subtree_metrics(
            child,
            sessions,
            forest_children,
            subtree_updated_at,
            descendant_count,
        );
        max_updated = max_updated.max(subtree_updated_at[child]);
        descendants += 1 + descendant_count[child];
    }
    subtree_updated_at[node] = max_updated;
    descendant_count[node] = descendants;
}

fn emit_preorder(
    ctx: &PreorderCtx<'_>,
    summary_index: usize,
    depth: usize,
    parent_index: Option<usize>,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
    out: &mut Vec<SessionTreeNode>,
) {
    let children = &ctx.forest_children[summary_index];
    let node_index = out.len();
    out.push(SessionTreeNode {
        summary_index,
        depth,
        parent_index,
        has_children: !children.is_empty(),
        descendant_count: ctx.descendant_count[summary_index],
        subtree_updated_at: ctx.subtree_updated_at[summary_index],
        ancestor_continuations: ancestor_continuations.to_vec(),
        is_last_sibling,
    });

    if children.is_empty() {
        return;
    }

    let mut next_continuations = Vec::with_capacity(depth);
    if depth > 0 {
        next_continuations.extend_from_slice(ancestor_continuations);
        next_continuations.push(!is_last_sibling);
    }

    let child_count = children.len();
    for (pos, &child) in children.iter().enumerate() {
        emit_preorder(
            ctx,
            child,
            depth + 1,
            Some(node_index),
            &next_continuations,
            pos + 1 == child_count,
            out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionTreeNode, build_session_tree, effective_archived_flags};
    use crate::session::SessionSummary;
    use crate::test_support::TEST_MODEL;

    #[test]
    fn builds_nested_tree_with_continuations_and_subtree_recency_bubbling() {
        let sessions = vec![
            make_summary("root-old", None, 100),
            make_summary("root-mid", None, 200),
            make_summary("child-1", Some("root-old"), 150),
            make_summary("grandchild", Some("child-1"), 500),
            make_summary("child-2", Some("root-old"), 180),
        ];

        let tree = build_session_tree(&sessions);
        let ids: Vec<&str> = tree
            .iter()
            .map(|node| sessions[node.summary_index].id.as_str())
            .collect();

        assert_eq!(
            ids,
            vec!["root-old", "child-1", "grandchild", "child-2", "root-mid"]
        );

        assert_eq!(tree[0].depth, 0);
        assert_eq!(tree[0].parent_index, None);
        assert!(tree[0].has_children);
        assert_eq!(tree[0].descendant_count, 3);
        assert_eq!(tree[0].subtree_updated_at, 500);
        assert_eq!(tree[0].ancestor_continuations, Vec::<bool>::new());
        assert!(!tree[0].is_last_sibling);

        assert_eq!(tree[1].depth, 1);
        assert_eq!(tree[1].parent_index, Some(0));
        assert!(tree[1].has_children);
        assert_eq!(tree[1].descendant_count, 1);
        assert_eq!(tree[1].subtree_updated_at, 500);
        assert_eq!(tree[1].ancestor_continuations, Vec::<bool>::new());
        assert!(!tree[1].is_last_sibling);

        assert_eq!(tree[2].depth, 2);
        assert_eq!(tree[2].parent_index, Some(1));
        assert!(!tree[2].has_children);
        assert_eq!(tree[2].descendant_count, 0);
        assert_eq!(tree[2].ancestor_continuations, vec![true]);
        assert!(tree[2].is_last_sibling);

        assert_eq!(tree[3].depth, 1);
        assert_eq!(tree[3].parent_index, Some(0));
        assert!(!tree[3].has_children);
        assert_eq!(tree[3].ancestor_continuations, Vec::<bool>::new());
        assert!(tree[3].is_last_sibling);

        assert_eq!(tree[4].depth, 0);
        assert_eq!(tree[4].parent_index, None);
        assert!(!tree[4].has_children);
        assert_eq!(tree[4].descendant_count, 0);
        assert!(tree[4].is_last_sibling);
    }

    #[test]
    fn promotes_orphans_and_breaks_ties_by_id_ascending() {
        let sessions = vec![
            make_summary("s-b", Some("deleted-parent"), 300),
            make_summary("s-a", Some("missing-parent"), 300),
            make_summary("s-child", Some("s-a"), 100),
        ];

        let tree = build_session_tree(&sessions);
        let ids: Vec<&str> = tree
            .iter()
            .map(|node| sessions[node.summary_index].id.as_str())
            .collect();

        assert_eq!(ids, vec!["s-a", "s-child", "s-b"]);
        assert_eq!(tree[0].depth, 0);
        assert_eq!(tree[1].depth, 1);
        assert_eq!(tree[1].parent_index, Some(0));
        assert_eq!(tree[2].depth, 0);
    }

    #[test]
    fn guards_against_self_loops_and_multi_node_cycles_without_dropping_sessions() {
        let sessions = vec![
            make_summary("self-loop", Some("self-loop"), 100),
            make_summary("cycle-a", Some("cycle-b"), 400),
            make_summary("cycle-b", Some("cycle-a"), 200),
            make_summary("cycle-leaf", Some("cycle-b"), 900),
        ];

        let tree = build_session_tree(&sessions);
        let ids: Vec<&str> = tree
            .iter()
            .map(|node| sessions[node.summary_index].id.as_str())
            .collect();

        assert_eq!(ids, vec!["cycle-a", "cycle-b", "cycle-leaf", "self-loop"]);
        assert_eq!(tree[0].depth, 0);
        assert_eq!(tree[0].subtree_updated_at, 900);
        assert_eq!(tree[1].depth, 1);
        assert_eq!(tree[1].parent_index, Some(0));
        assert_eq!(tree[2].depth, 2);
        assert_eq!(tree[2].parent_index, Some(1));
        assert_eq!(tree[2].ancestor_continuations, vec![false]);
        assert_eq!(tree[3].depth, 0);
    }

    #[test]
    fn empty_input_returns_empty_tree() {
        let empty: &[SessionSummary] = &[];
        assert_eq!(build_session_tree(empty), Vec::<SessionTreeNode>::new());
    }

    #[test]
    fn effective_archived_flags_propagates_through_ancestors_orphans_and_cycles() {
        assert_eq!(effective_archived_flags(&[]), Vec::<bool>::new());

        let mut root_archived = make_summary("root-arch", None, 100);
        root_archived.archived_at = Some(500);
        let child_inherited = make_summary("child", Some("root-arch"), 200);
        let grandchild_inherited = make_summary("grandchild", Some("child"), 300);
        let child_after_archived_parent = make_summary("child-after-arch", Some("root-arch"), 250);
        let active_root = make_summary("root-active", None, 400);
        let child_after_active_parent =
            make_summary("child-after-active", Some("root-active"), 450);
        let orphan_active = make_summary("orphan-active", Some("missing-parent"), 500);
        let mut orphan_archived = make_summary("orphan-arch", Some("missing-parent"), 600);
        orphan_archived.archived_at = Some(700);
        let self_loop = make_summary("self-loop", Some("self-loop"), 800);
        let cycle_active_a = make_summary("cyc-a", Some("cyc-b"), 900);
        let cycle_active_b = make_summary("cyc-b", Some("cyc-a"), 900);
        let cycle_arch_a = make_summary("cyc-arch-a", Some("cyc-arch-b"), 900);
        let mut cycle_arch_b = make_summary("cyc-arch-b", Some("cyc-arch-a"), 900);
        cycle_arch_b.archived_at = Some(950);

        let sessions = vec![
            grandchild_inherited,
            child_inherited,
            root_archived,
            child_after_archived_parent,
            active_root,
            child_after_active_parent,
            orphan_active,
            orphan_archived,
            self_loop,
            cycle_active_a,
            cycle_active_b,
            cycle_arch_a,
            cycle_arch_b,
        ];

        assert_eq!(
            effective_archived_flags(&sessions),
            vec![
                true, true, true, true, false, false, false, true, false, false, false, true, true
            ]
        );
    }

    fn make_summary(id: &str, parent: Option<&str>, updated_at: i64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: format!("Title {id}"),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/app".to_owned(),
            parent_session_id: parent.map(ToOwned::to_owned),
            created_at: 100,
            updated_at,
            archived_at: None,
            message_count: 2,
            compaction_count: 0,
        }
    }
}
