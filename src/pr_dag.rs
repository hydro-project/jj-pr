use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Deref;

use anyhow::Result;
use renderdag::{Ancestor, GraphRowRenderer, Renderer};
use slotmap::{SecondaryMap, SlotMap, SparseSecondaryMap, new_key_type};

use crate::gh::{GhPr, PrNum};
use crate::graph_algorithms;
use crate::jj::{self, JjLogEntry};
use crate::types::{AsRevset, Bookmark, ChangeId, CommitId, Owner, REMOTE_GIT, REMOTE_ORIGIN, Remote};

new_key_type! {
    pub struct NodeKey;
}

/// The unified view of the repo state.
#[derive(Debug, Default)]
pub struct RepoState<'a> {
    /// All the nodes in the repo state.
    pub nodes: SlotMap<NodeKey, Node>,
    /// The node key for `root()` (synthetic boundary below trunk).
    pub root_node: NodeKey,
    /// Node -> parent Nodes.
    pub node_preds: SecondaryMap<NodeKey, Vec<NodeKey>>,
    /// Node -> child Nodes.
    pub node_succs: SecondaryMap<NodeKey, Vec<NodeKey>>,

    /// Topological order of nodes (parents before children).
    pub topo_order: Vec<NodeKey>,

    /// Graph-computed: commit_id -> owning node.
    pub commit_node: HashMap<&'a CommitId<str>, NodeKey>,
    /// PRs whose local bookmark points to a different commit than the remote bookmark.
    pub pr_needs_push: HashSet<PrNum>,
    /// The remote each (tracked, owned) PR's bookmark lives on and must be pushed to.
    /// Resolved from the PR's `head_repo_owner` via `remote_owners` (authoritative), falling
    /// back to the bookmark's single tracked remote. PRs absent from this map are pushed to
    /// jj's default push remote (`git.push` config, usually `origin`).
    pub pr_push_remote: HashMap<PrNum, Remote>,
    /// PRs whose local bookmark is *not* tracked on their `pr_push_remote` (e.g. a
    /// collaborator's PR whose bookmark is only tracked on `origin`). `jj git push` would
    /// refuse to create a new remote bookmark there, so `sync` skips these with a warning.
    pub pr_push_remote_untracked: HashSet<PrNum>,
    /// Nodes that have any pending sync action (push, rebase, base update), including
    /// transitive descendants of nodes that need rebase.
    /// Value: `true` = propagates to children (push/rebase), `false` = local only (base mismatch).
    pub node_needs_sync: SparseSecondaryMap<NodeKey, bool>,

    /// Bookmarks with conflicting targets that block sync (user must resolve with `jj bookmark`).
    pub bookmarks_blocking: BTreeSet<&'a Bookmark<str>>,

    /// Nodes containing at least one commit with content conflicts.
    pub node_conflicted: SparseSecondaryMap<NodeKey, ()>,

    /// Closed PR nodes that can be hidden from display (leaf-only: all successors also hidden).
    pub node_hidden: SparseSecondaryMap<NodeKey, ()>,

    /// The node containing the working copy (`@`), if any.
    pub node_current: Option<NodeKey>,
}

/// Represents a contiguous set of changes/commits within the JJ graph, usually for a PR.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Node {
    /// Represents the root - the synthetic "everything before trunk" boundary.
    Root,
    /// Represents the tip of `trunk()` - what top-level PRs should be rebased upon.
    TrunkTip,
    /// Represents a single PR.
    Pr(PrNum),
    /// Represents one or more ambiguous changes/commits.
    ///
    /// A node may be ambiguous either because its trailer PR num doesn't match the branch PR,
    /// or if there are multiple branch PRs that could own this commit (due to multiple children).
    Ambiguous {
        /// The set of branch PRs that could include this node.
        branch_prs: BTreeSet<PrNum>,
        /// The set of trailer PRs in commits in this node.
        trailer_prs: BTreeSet<PrNum>,
    },
}

impl Node {
    /// Whether this node contains the given PR.
    fn contains_pr(&self, pr_num: PrNum) -> bool {
        match self {
            Node::Root => false,
            Node::TrunkTip => false,
            Node::Pr(other_pr_num) => *other_pr_num == pr_num,
            Node::Ambiguous {
                branch_prs,
                trailer_prs,
            } => branch_prs.contains(&pr_num) || trailer_prs.contains(&pr_num),
        }
    }
}

/// Build the repo state from raw jj and GitHub data.
///
/// `jj_entries` must be in reverse topological order (children to parents to `trunk()`).
pub fn build<'a>(
    jj_entries: &'a [JjLogEntry],
    prs: &BTreeMap<PrNum, &GhPr>,
    default_branch: &Bookmark<str>,
    tracked_bookmarks: Option<&BTreeMap<Bookmark, BTreeSet<Remote>>>,
    remote_owners: &BTreeMap<Remote, Owner>,
) -> Result<RepoState<'a>> {
    let mut nodes = SlotMap::with_key();
    let root_node = nodes.insert(Node::Root);
    let mut node_preds = SecondaryMap::new();
    node_preds.insert(root_node, Vec::new()); // `root()` has no parent nodes.

    let mut repo_state = RepoState {
        nodes,
        root_node,
        node_preds,
        ..Default::default()
    };

    // Reverse lookup: owner → remote. Multiple remotes may have the same owner, although this is discouraged.
    let owner_to_remotes = {
        let mut map = HashMap::<&Owner<str>, Vec<&Remote<str>>>::new();
        for (remote, owner) in remote_owners.iter() {
            map.entry(&**owner).or_default().push(&**remote);
        }
        map
    };

    let (cid_pr_tip, pr_local) = {
        // For each commit_id, Which PR it belongs to, but only for the tip (last commit in the PR).
        let mut cid_pr_tip: HashMap<&CommitId<str>, Vec<PrNum>> = HashMap::new();

        // GH PR head ref name -> GH PR data.
        // TODO(mingwei): handle multiple PRs sharing the same bookmark (e.g. Open + Closed/Merged).
        let head_to_pr: HashMap<&Bookmark<str>, &GhPr> = prs.values().map(|&pr| (&*pr.head_ref_name, pr)).collect();

        let mut pr_local = HashSet::new();

        for jj_entry in jj_entries.iter() {
            for local_bookmark in jj_entry.local_bookmarks.iter() {
                let local_bookmark_name = &*local_bookmark.name;
                if let Some(pr) = head_to_pr.get(local_bookmark_name) {
                    // Only consider this a PR bookmark if it's tracked on some remote.
                    // `None` means all bookmarks are considered tracked (legacy/old fixtures).
                    let is_tracked = tracked_bookmarks.is_none_or(|tb| tb.contains_key(local_bookmark_name));
                    if !is_tracked {
                        continue;
                    }
                    // Skip PRs from other users' forks.
                    if let Some(pr_owner) = pr.head_repo_owner.as_deref()
                        && !owner_to_remotes.is_empty()
                        && !owner_to_remotes.contains_key(pr_owner)
                    {
                        continue;
                    }
                    // This is a PR bookmark.
                    if 1 < local_bookmark.target.len() {
                        // Conflict! Check if this is a merged PR with a deleted remote
                        // (one side is null in an add slot). If so, we can auto-resolve
                        // by deleting the bookmark.
                        // Only process on the local side (index 0) to avoid duplicate
                        // handling — conflicted bookmarks appear on all non-null add commits.
                        let is_local_side = local_bookmark
                            .target
                            .first()
                            .is_some_and(|t| t.as_ref() == Some(&jj_entry.commit.commit_id));
                        // Check if any non-local add slot is null, indicating the
                        // remote side deleted the branch. Index 0 (local add) is
                        // checked separately via is_local_side.
                        let has_null_add = local_bookmark
                            .target
                            .iter()
                            .step_by(2) // even indices only (add slots)
                            .skip(1) // skip index 0 (local add)
                            .any(|t| t.is_none());
                        if is_local_side && has_null_add && pr.state == gh::PrState::Merged {
                            // Treat as the tip of a merged PR — bookmark will be deleted during abandon.
                            cid_pr_tip
                                .entry(&*jj_entry.commit.commit_id)
                                .or_default()
                                .push(pr.number);
                            pr_local.insert(pr.number);
                        } else if is_local_side {
                            // Only block on the local side to avoid duplicate insertions.
                            repo_state.bookmarks_blocking.insert(local_bookmark_name);
                            pr_local.insert(pr.number);
                        }
                    } else if let [Some(cid)] = local_bookmark.target.as_slice()
                        && *cid == jj_entry.commit.commit_id
                    {
                        // Note `local_bookmark.target == vec![Some(jj_entry.commit.commit_id)]`
                        // in the non-conflicted case.
                        cid_pr_tip
                            .entry(&*jj_entry.commit.commit_id)
                            .or_default()
                            .push(pr.number);
                        pr_local.insert(pr.number);
                    }
                }
            }
        }

        (cid_pr_tip, pr_local)
    };

    // Compute pr_needs_push: compare local vs remote bookmark targets for PR bookmarks.
    {
        let mut local_targets: HashMap<&Bookmark<str>, &CommitId<str>> = HashMap::new();
        // Remote targets keyed by (bookmark, remote). BTreeMap enables range queries by bookmark.
        let mut remote_targets: BTreeMap<(&Bookmark<str>, &Remote<str>), &CommitId<str>> = BTreeMap::new();
        for jj_entry in jj_entries.iter() {
            for bm in &jj_entry.local_bookmarks {
                local_targets.insert(&bm.name, &jj_entry.commit.commit_id);
            }
            for bm in &jj_entry.remote_bookmarks {
                if let Some(remote) = bm.remote.as_deref() {
                    // Exclude @git (local tracking ref, not a real push remote).
                    if remote == REMOTE_GIT {
                        continue;
                    }
                    remote_targets
                        .entry((&bm.name, remote))
                        .or_insert(&jj_entry.commit.commit_id);
                }
            }
        }
        for gh_pr in prs.values() {
            let bookmark = &*gh_pr.head_ref_name;
            // Only consider bookmarks we own (tracked on some remote).
            let is_tracked = tracked_bookmarks.is_none_or(|tb| tb.contains_key(bookmark));
            if !is_tracked {
                continue;
            }
            // Skip PRs from other users' forks.
            if let Some(pr_owner) = gh_pr.head_repo_owner.as_deref()
                && !owner_to_remotes.is_empty()
                && !owner_to_remotes.contains_key(pr_owner)
            {
                continue;
            }

            let local = local_targets.get(bookmark);

            // Resolve the remote for this PR from head_repo_owner (authoritative, from GitHub).
            if let Some(pr_owner) = gh_pr.head_repo_owner.as_deref()
                && let Some(remotes) = owner_to_remotes.get(pr_owner)
            {
                debug_assert_ne!(0, remotes.len());
                if 1 < remotes.len() {
                    tracing::warn!(
                        "GitHub owner {:?} has multiple remotes, using the first: {:?}.\n\
                        To resolve ambiguity, remove all except one with `jj git remote remove <REMOTE>`.",
                        pr_owner,
                        remotes,
                    )
                }
                let remote = *remotes.first().unwrap();
                // The PR's head branch lives on this remote (e.g. a collaborator's fork), so that
                // is where `sync` must push — pushing to the default remote would try to create
                // a new, unrelated branch there. If the bookmark isn't tracked on that remote,
                // `jj git push` would refuse too; record it so `plan_sync` can skip with a hint.
                if let Some(tracked) = tracked_bookmarks.and_then(|tb| tb.get(bookmark))
                    && !tracked.contains(remote)
                {
                    repo_state.pr_push_remote_untracked.insert(gh_pr.number);
                }
                repo_state.pr_push_remote.insert(gh_pr.number, remote.to_owned());
                let remote_target = remote_targets.get(&(bookmark, remote));
                if local != remote_target {
                    repo_state.pr_needs_push.insert(gh_pr.number);
                }
            } else {
                // head_repo_owner not available or not in owner_to_remotes (legacy fixtures).
                // Push to the bookmark's single tracked remote, if known.
                if let Some(tracked) = tracked_bookmarks.and_then(|tb| tb.get(bookmark))
                    && tracked.len() == 1
                    && let Some(remote) = tracked.first()
                {
                    repo_state.pr_push_remote.insert(gh_pr.number, remote.clone());
                }
                // Compare against any non-git remote that has this bookmark.
                let any_remote_matches_local = remote_targets
                    .range((bookmark, Remote::from_ref(""))..)
                    .take_while(|&((bm, _), _)| **bm == *bookmark)
                    .any(|(_, cid)| Some(cid) == local);
                if !any_remote_matches_local && local.is_some() {
                    repo_state.pr_needs_push.insert(gh_pr.number);
                }
            }
        }
    }

    // First pass: compute membership.
    {
        let _scope = tracing::info_span!("membership").entered();

        // Commits that are (or descend from) known-unmerged work: the tip of a non-merged PR's
        // local bookmark, or a commit whose trailer names an open PR. Merged content can't be
        // stacked on unmerged content, so none of these can be the tip of a merged PR — used to
        // reject stale trailers in `decide`. (This includes the unmerged tip itself: a stale
        // merged-PR trailer on an open PR's bookmark tip must not claim the open PR's commits.)
        // This needs ancestor info, so it's a separate parents-first pass (`jj_entries` is
        // reverse topo order) before the children-first membership pass. Immutable commits are
        // never marked: trunk history is merged by definition.
        let mut unmerged_or_above = HashSet::<&CommitId<str>>::new();
        for jj_entry in jj_entries.iter().rev() {
            if jj_entry.immutable {
                continue;
            }
            let cid = &*jj_entry.commit.commit_id;
            let is_unmerged_tip = cid_pr_tip
                .get(cid)
                .into_iter()
                .flatten()
                .any(|pr_num| prs.get(pr_num).is_some_and(|p| p.state != gh::PrState::Merged));
            let is_open_trailer = jj::parse_pr_trailer(&jj_entry.commit.description)
                .and_then(|pr_num| prs.get(&pr_num))
                .is_some_and(|p| p.state == gh::PrState::Open);
            let is_above = jj_entry
                .commit
                .parents
                .iter()
                .any(|parent| unmerged_or_above.contains(&**parent));
            if is_unmerged_tip || is_open_trailer || is_above {
                unmerged_or_above.insert(cid);
            }
        }
        // Map from each commit to its children (instead of parents).
        let mut cid_children = HashMap::<_, Vec<_>>::new();
        for jj_entry in jj_entries.iter() {
            for parent_cid in jj_entry.commit.parents.iter() {
                cid_children
                    .entry(&**parent_cid)
                    .or_default()
                    .push(&*jj_entry.commit.commit_id);
            }
        }

        // Traverse in reverse topological order (children to parents to `trunk()`).
        let mut already_found_prs = HashSet::new();
        for jj_entry in jj_entries.iter() {
            // Skip immutable commits that aren't trunk tip — these are historical/foreign
            // commits (e.g., other people's PRs fetched from origin) that shouldn't produce nodes.
            //
            // Note this also skips *our own* PRs whose bookmarks are untracked locally (e.g. created
            // from another clone): jj's default `immutable_heads()` includes
            // `untracked_remote_bookmarks()`. Deliberately out of scope — the fix is
            // `jj bookmark track <name>@<remote>` (see README "Known Limitations" and the
            // `hydro-untracked-local-*` fixture, where PR #3403 is absent for this reason).
            if jj_entry.immutable && !jj_entry.is_trunk_tip {
                continue;
            }

            let cid = &*jj_entry.commit.commit_id;
            let _cid_scope = tracing::info_span!("commit", %cid).entered();

            // At this point we gather all relevant information to decide what `Node` this should be:
            // - If the entry is the tip of `trunk()`
            // - The tip PR num, if this is the tip of a PR
            //   (or multiple if there are multiple PRs that have the same tip, although that is silly).
            // - All child `Node` types (and `NodeKey`s corresponding).
            // - The trailer PR num, if set.
            //
            // We also consider global info:
            // - If the trailer PR num has a local branch tracking it.
            // - If there is already a node for the PR.
            // - The PR state (e.g. merged) from GitHub data.
            //
            let is_trunk_tip = jj_entry.is_trunk_tip;
            let tip_pr_nums = cid_pr_tip.get(cid).map(Deref::deref).unwrap_or_default();
            let child_nodes = cid_children
                .get(cid)
                .into_iter() // Will be `None` at leaf children.
                .flatten()
                .filter_map(|&child_cid| {
                    let &child_nk = repo_state.commit_node.get(child_cid)?;
                    let child_node = repo_state.nodes.get(child_nk).unwrap();
                    Some((child_nk, child_node))
                })
                .collect::<SparseSecondaryMap<_, _>>();
            let trailer_pr_num = jj::parse_pr_trailer(&jj_entry.commit.description);
            let on_unmerged = unmerged_or_above.contains(cid);

            // Main logic triggered here: decide how to assign the node.
            let (node, node_key) = decide(
                is_trunk_tip,
                tip_pr_nums,
                child_nodes,
                trailer_pr_num,
                on_unmerged,
                &pr_local,
                &already_found_prs,
                prs,
            );

            // Insert or update
            {
                let _update_scope = tracing::info_span!("update", ?node, ?node_key).entered();
                let node_key = match (node, node_key) {
                    (None, None) => {
                        tracing::trace!("Commit appears to not belong to any node");
                        continue;
                    }
                    (None, Some(node_key)) => {
                        tracing::debug!("Assigning commit to existing");
                        node_key
                    }
                    (Some(new_node), None) => {
                        tracing::debug!("Assigning commit to new node");
                        if let Node::Pr(pr_num) = new_node {
                            let new = already_found_prs.insert(pr_num);
                            assert!(
                                new,
                                "bug: attempted to create a new PR node for an already-found PR: {}",
                                pr_num
                            );
                        }
                        repo_state.nodes.insert(new_node)
                    }
                    (Some(updated_node), Some(node_key)) => {
                        tracing::debug!("Assigning commit to existing and updating");
                        if let Node::Pr(pr_num) = updated_node {
                            assert!(
                                already_found_prs.contains(&pr_num),
                                "bug: attempted to update an *existing* node to be a *new* PR node: {}",
                                pr_num
                            );
                        }
                        repo_state.nodes[node_key] = updated_node;
                        node_key
                    }
                };
                repo_state.commit_node.insert(cid, node_key);
                if jj_entry.conflict {
                    repo_state.node_conflicted.insert(node_key, ());
                }
            }
        }
    }

    // Second pass: compute node DAG.
    {
        let _scope = tracing::info_span!("dag").entered();

        // Ensure all nodes have pred/succ entries.
        for nk in repo_state.nodes.keys() {
            repo_state.node_preds.entry(nk).unwrap().or_default();
            repo_state.node_succs.entry(nk).unwrap().or_default();
        }

        // Traverse in reverse topological order (children to parents to `trunk()`).
        for jj_entry in jj_entries.iter() {
            let cid = &*jj_entry.commit.commit_id;
            let _cid_scope = tracing::info_span!("commit", %cid).entered();

            let Some(&prev_nk) = repo_state.commit_node.get(cid) else {
                // This is a random commit not in any PRs, an branch off of the commits we actually care about.
                tracing::trace!("Skipping commit not in any PRs.");
                continue;
            };

            // If `jj_entries.get(prev_cid)` is `None`, then we should set `next_nk` to `trunk()`.
            let next_nks = jj_entry
                .commit
                .parents
                .iter()
                .map(|cid| repo_state.commit_node.get(&**cid).unwrap_or(&repo_state.root_node))
                .copied()
                .collect::<BTreeSet<_>>();

            for next_nk in next_nks {
                if prev_nk == next_nk {
                    // No self-references.
                    continue;
                }
                repo_state.node_preds.entry(prev_nk).unwrap().or_default().push(next_nk);
                repo_state.node_succs.entry(next_nk).unwrap().or_default().push(prev_nk);
            }
        }
    }

    // Third pass: topo sort and compute node_needs_sync.
    {
        let _scope = tracing::info_span!("topo_sync").entered();

        repo_state.topo_order = graph_algorithms::topo_sort(repo_state.nodes.keys(), |nk| {
            repo_state
                .node_preds
                .get(nk)
                .unwrap_or_else(|| panic!("bug: missing preds for node key {nk:?}"))
                .iter()
                .copied()
        })
        .unwrap_or_else(|cycle| {
            panic!(
                "bug: cycle detected in node DAG: {:?}",
                cycle
                    .iter()
                    .map(|&nk| repo_state.nodes.get(nk).unwrap())
                    .collect::<Vec<_>>()
            )
        });

        // Forward pass (parents before children) to propagate node_needs_sync.
        for &nk in repo_state.topo_order.iter() {
            // `needs_push`: local bookmark diverged from remote.
            // `needs_rebase`: a parent PR was merged, so this node (and all descendants)
            // will be rebased onto trunk.
            // `needs_base_update`: GitHub base branch doesn't match the DAG.
            // `is_queued`: PR is in GitHub's merge queue (frozen — see below).
            let (needs_push, needs_rebase, needs_base_update, is_queued, is_merged) = if let Some(Node::Pr(pr_num)) =
                repo_state.nodes.get(nk)
            {
                let gh_pr = prs.get(pr_num).expect("bug: PR node without GH PR data");
                if gh_pr.state == gh::PrState::Merged {
                    (false, false, false, false, true)
                } else {
                    let push = repo_state.pr_needs_push.contains(pr_num);
                    let rebase = repo_state.node_preds.get(nk).unwrap().iter().any(|&pred_nk| {
                            matches!(repo_state.nodes.get(pred_nk), Some(Node::Pr(parent_pr)) if prs.get(parent_pr).is_some_and(|p| p.state == gh::PrState::Merged))
                        });
                    // Base mismatch (only for open PRs — can't change base of closed PRs).
                    let base_update = gh_pr.state == gh::PrState::Open && {
                        let expected = repo_state.expected_base(nk, prs, default_branch);
                        gh_pr.base_ref_name != *expected
                    };
                    (push, rebase, base_update, gh_pr.is_queued(), false)
                }
            } else {
                (false, false, false, false, false)
            };

            // Merged PRs are never synced (only abandoned, or skipped with a warning), so they
            // must not inherit sync needs from their predecessors either. Their children don't
            // lose anything: a merged parent marks them `needs_rebase` directly.
            if is_merged {
                continue;
            }

            let inherited = repo_state
                .node_preds
                .get(nk)
                .unwrap()
                .iter()
                .any(|&pred_nk| repo_state.node_needs_sync.get(pred_nk).copied() == Some(true));

            // A PR in the merge queue is frozen: sync won't push it or update its base
            // (that would dequeue it), so its own push need is local-only and must not
            // cascade to children. A pending rebase still cascades (the rebase physically
            // moves all descendants), as does anything inherited from further up.
            let propagates = needs_rebase || inherited || (needs_push && !is_queued);

            if propagates || needs_push || needs_base_update {
                repo_state.node_needs_sync.insert(nk, propagates);
            }
        }
    }

    // Set node_current from the working copy entry.
    repo_state.node_current = jj_entries
        .iter()
        .find(|e| e.is_working_copy)
        .and_then(|e| repo_state.commit_node.get(&*e.commit.commit_id).copied());

    // Compute node_hidden: closed PRs without sync needs whose children are all hidden.
    // Reverse topo order = children before parents, so we know child visibility first.
    for &nk in repo_state.topo_order.iter().rev() {
        // Keep visible if there are pending sync actions.
        if repo_state.node_needs_sync.contains_key(nk) {
            continue;
        }
        // Only PR nodes can be hidden.
        let Some(Node::Pr(pr_id)) = repo_state.nodes.get(nk) else {
            continue;
        };
        // Only closed PRs are hidden.
        if !prs.get(pr_id).is_some_and(|p| p.state == gh::PrState::Closed) {
            continue;
        }
        // Keep visible if any child is visible.
        if repo_state
            .node_succs
            .get(nk)
            .into_iter()
            .flatten()
            .any(|&s| !repo_state.node_hidden.contains_key(s))
        {
            continue;
        }
        // Otherwise hide it.
        repo_state.node_hidden.insert(nk, ());
    }

    Ok(repo_state)
}

/// The main descision logic for assigning a commit to a `Node`.
///
/// Return value is `(new_node_value, existing_node_key)`, both options.
/// If the existing node key is `Some`, that key will be used, and possibly updated, in-place.
/// If the new node value is `Some`, that value will be used (inserted or updated based on key).
/// Returns `None` if the commit should be skipped.
#[expect(
    clippy::too_many_arguments,
    reason = "pure decision function over per-commit and global facts"
)]
fn decide(
    is_trunk_tip: bool,
    tip_pr_nums: &[PrNum],
    child_nodes: SparseSecondaryMap<NodeKey, &Node>,
    trailer_pr_num: Option<PrNum>,
    on_unmerged: bool,
    pr_local: &HashSet<PrNum>,
    already_found_prs: &HashSet<PrNum>,
    prs: &BTreeMap<PrNum, &GhPr>,
) -> (Option<Node>, Option<NodeKey>) {
    if is_trunk_tip {
        return (Some(Node::TrunkTip), None);
    }

    let (mut node, mut node_key) = match tip_pr_nums {
        // If no tip PR nums, inherit from the children.
        [] => decide_combine_child_nodes(child_nodes),
        // If single tip PR num, use it.
        &[single] => (Some(Node::Pr(single)), None),
        // If there are multiple, ambiguous.
        // (Cannot have multiple PRs with same PR num).
        multiple => (
            Some(Node::Ambiguous {
                branch_prs: multiple.iter().copied().collect(),
                trailer_prs: BTreeSet::new(),
            }),
            None,
        ),
    };
    // Finally, incorporate the trailer PR num.
    if let Some(trailer_pr_num) = trailer_pr_num {
        (node, node_key) = 'a: {
            // Ignore stale trailers: closed PRs with no local bookmark are dead.
            // The trailer will be overwritten by StampTrailer during sync.
            if !pr_local.contains(&trailer_pr_num)
                && prs.get(&trailer_pr_num).is_some_and(|p| p.state == gh::PrState::Closed)
            {
                break 'a (node, node_key);
            }

            // Ignore stale trailers: this commit is the tip of exactly one PR branch, but the
            // trailer names a *different* PR whose own branch exists locally at a *different*
            // commit. Bookmark boundaries are authoritative for PR membership, so the trailer
            // must be stale (e.g. the commit was stamped while part of the other PR's stack,
            // then a new bookmark/PR was created at it). StampTrailer will fix it during sync.
            if let &[tip_pr_num] = tip_pr_nums
                && tip_pr_num != trailer_pr_num
                && pr_local.contains(&trailer_pr_num)
            {
                tracing::debug!(
                    %tip_pr_num,
                    %trailer_pr_num,
                    "Ignoring stale trailer: commit is the tip of a different PR's branch, \
                    and the trailer PR's branch exists locally elsewhere",
                );
                break 'a (node, node_key);
            }

            // Special case: if the `trailer_pr_num` is set but the PR is not tracked locally, try to treat this as the tip
            // of a merged PR with a deleted branch (needs abandoning).
            if !pr_local.contains(&trailer_pr_num)
                && prs.get(&trailer_pr_num).is_some_and(|p| p.state == gh::PrState::Merged)
            {
                let _maybe_deleted_scope = tracing::info_span!("maybe_deleted", %trailer_pr_num).entered();
                tracing::debug!("Found trailer PR num for change which may be the tip of a deleted branch");

                if already_found_prs.contains(&trailer_pr_num) {
                    tracing::debug!("PR num is already tracked, ignoring");
                } else if on_unmerged {
                    // Merged content can't be (or sit on top of) unmerged work, so this trailer is
                    // stale (e.g. the commit was moved off the merged PR's stack onto another PR,
                    // or its description was reused). Don't claim it as the merged PR's tip; the
                    // real tip may be further down.
                    tracing::debug!("Commit is on/above unmerged work, not treating as tip of merged PR");
                } else if node.as_ref().is_some_and(|n| n.contains_pr(trailer_pr_num)) {
                    tracing::debug!("PR num was already found for this commit otherwise, ignoring");
                } else {
                    tracing::debug!("PR num is not tracked, treating as tip of PR");
                    break 'a (Some(Node::Pr(trailer_pr_num)), None);
                }
            }

            if let Some(node) = node {
                let (node, node_key) = match node {
                    Node::Root => unreachable!(),
                    Node::TrunkTip => unreachable!(),
                    Node::Pr(same_pr_num) if same_pr_num == trailer_pr_num => (node, node_key),
                    Node::Pr(other_pr_num) => (
                        Node::Ambiguous {
                            branch_prs: [other_pr_num].into(),
                            trailer_prs: [trailer_pr_num].into(),
                        },
                        None,
                    ),
                    Node::Ambiguous {
                        branch_prs,
                        mut trailer_prs,
                    } => {
                        trailer_prs.insert(trailer_pr_num);
                        (
                            Node::Ambiguous {
                                branch_prs,
                                trailer_prs,
                            },
                            node_key, // Update existing.
                        )
                    }
                };
                (Some(node), node_key)
            } else {
                // A trailer PR num alone is not enough to start a PR node.
                (
                    Some(Node::Ambiguous {
                        branch_prs: BTreeSet::new(),
                        trailer_prs: [trailer_pr_num].into(),
                    }),
                    None,
                )
            }
        };
    }
    (node, node_key)
}

/// [`decide`] helper for combining child nodes.
fn decide_combine_child_nodes(child_nodes: SparseSecondaryMap<NodeKey, &Node>) -> (Option<Node>, Option<NodeKey>) {
    // Merge multiple children together.
    let mut node_and_nk = None;
    #[expect(
        clippy::disallowed_methods,
        reason = "iteration order doesn't affect result — merging into sets"
    )]
    for (next_nk, &next_node) in child_nodes.iter() {
        let Some((prev_node, prev_nk)) = &mut node_and_nk else {
            // Simple/initial case: inherit from one child:
            node_and_nk = Some((next_node.clone(), Some(next_nk)));
            continue;
        };
        match (&*prev_node, next_node) {
            (Node::Root, _) | (_, &Node::Root) => unreachable!(),
            (Node::TrunkTip, _) | (_, &Node::TrunkTip) => unreachable!(),
            (&Node::Pr(pr_num_prev), &Node::Pr(pr_num_next)) if pr_num_prev == pr_num_next => {
                // Matches, keep current.
            }
            (&Node::Pr(pr_num_prev), &Node::Pr(pr_num_next)) => {
                *prev_node = Node::Ambiguous {
                    branch_prs: [pr_num_prev, pr_num_next].into(),
                    trailer_prs: BTreeSet::new(),
                };
                *prev_nk = None;
            }
            (
                &Node::Pr(pr_num),
                Node::Ambiguous {
                    branch_prs,
                    trailer_prs,
                },
            )
            | (
                Node::Ambiguous {
                    branch_prs,
                    trailer_prs,
                },
                &Node::Pr(pr_num),
            ) => {
                let mut branch_prs = branch_prs.clone();
                let same = !branch_prs.insert(pr_num);
                *prev_node = Node::Ambiguous {
                    branch_prs,
                    trailer_prs: if same { trailer_prs.clone() } else { BTreeSet::new() },
                };
                *prev_nk = same.then_some(next_nk);
            }
            (
                Node::Ambiguous {
                    branch_prs,
                    trailer_prs,
                },
                Node::Ambiguous {
                    branch_prs: branch_prs_next,
                    trailer_prs: trailer_prs_next,
                },
            ) => {
                let same = branch_prs == branch_prs_next;
                *prev_node = Node::Ambiguous {
                    branch_prs: branch_prs.iter().chain(branch_prs_next).copied().collect(),
                    trailer_prs: if same {
                        trailer_prs.iter().chain(trailer_prs_next).copied().collect()
                    } else {
                        BTreeSet::new()
                    },
                };
                *prev_nk = same.then_some(next_nk);
            }
        }
    }
    node_and_nk
        .map(|(node, node_key)| (Some(node), node_key))
        .unwrap_or((None, None))
}

// --- Sync status helpers ---

impl RepoState<'_> {
    /// Returns the expected GitHub base branch name for a node, derived from the DAG.
    /// If the parent is another open PR, returns its head_ref_name.
    /// Otherwise returns the default branch name (trunk).
    pub fn expected_base<'a>(
        &self,
        nk: NodeKey,
        prs: &'a BTreeMap<PrNum, &GhPr>,
        default_branch: &'a Bookmark<str>,
    ) -> &'a Bookmark<str> {
        let Some(preds) = self.node_preds.get(nk) else {
            return default_branch;
        };
        // If there's exactly one parent that is an open PR, use its branch.
        let parent_prs: Vec<_> = preds
            .iter()
            .filter_map(|&pred_nk| {
                if let Some(Node::Pr(parent_pr)) = self.nodes.get(pred_nk) {
                    prs.get(parent_pr)
                        .filter(|p| p.state == gh::PrState::Open)
                        .map(|p| &p.head_ref_name)
                } else {
                    None
                }
            })
            .collect();
        if let [single] = parent_prs.as_slice() {
            single
        } else {
            default_branch
        }
    }

    /// Whether a node is conflicted (content conflicts or bookmark conflicts).
    pub fn is_node_conflicted(&self, nk: NodeKey, prs: &BTreeMap<PrNum, &GhPr>) -> bool {
        if self.node_conflicted.contains_key(nk) {
            return true;
        }
        matches!(self.nodes.get(nk), Some(Node::Pr(pr_id)) if prs
            .get(pr_id)
            .is_some_and(|pr| self.bookmarks_blocking.contains(&*pr.head_ref_name)))
    }
}
pub fn extract_pr_nums(jj_entries: &[JjLogEntry]) -> Vec<PrNum> {
    let mut nums = BTreeSet::new();
    for entry in jj_entries {
        if let Some(pr_num) = jj::parse_pr_trailer(&entry.commit.description) {
            nums.insert(pr_num);
        }
    }
    nums.into_iter().collect()
}

// --- Rendering ---

/// Build the CI and review status indicator string for a PR.
///
/// Returns a string with a leading space containing CI and review status indicators.
fn ci_review_indicators(status: &gh::PrStatus) -> String {
    let mut parts = Vec::new();
    if let Some(cs) = status.checks_status {
        parts.push(crate::style::ci_status(cs));
    }
    parts.push(crate::style::review_status(status.review_decision));
    format!(" {}", parts.join(" "))
}

/// Don't wrap messages to fewer columns than this, even in very narrow
/// terminals; overflowing is better than unreadable one-word-per-line output.
const MIN_WRAP_WIDTH: usize = 20;

/// Word-wrap a row's message so it fits within `wrap_width` terminal columns,
/// accounting for the graph gutter width reported by the renderer for this
/// row. The renderer prefixes every message line with the gutter, so wrapped
/// continuation lines stay aligned inside the graph.
fn wrap_row_message(message: String, wrap_width: Option<usize>, graph_width: u64) -> String {
    let Some(term_width) = wrap_width else {
        return message;
    };
    let available = term_width.saturating_sub(graph_width as usize);
    if available < MIN_WRAP_WIDTH {
        return message;
    }
    crate::wrap::wrap_message(&message, available)
}

/// Options controlling graph rendering.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    /// Include nodes that would otherwise be hidden (e.g. merged/closed PRs).
    pub show_all: bool,
    /// Render oldest-first instead of newest-first.
    pub reversed: bool,
    /// Terminal width to word-wrap row messages to. `None` disables wrapping
    /// (e.g. when output is not a terminal).
    pub wrap_width: Option<usize>,
}

/// Render the PR DAG as a graph.
pub fn render_show(
    state: &RepoState<'_>,
    prs: &BTreeMap<PrNum, &GhPr>,
    pr_statuses: &BTreeMap<PrNum, gh::PrStatus>,
    options: RenderOptions,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let RenderOptions {
        show_all,
        reversed,
        wrap_width,
    } = options;
    let mut renderer = GraphRowRenderer::new()
        .output()
        .with_min_row_height(1)
        .build_box_drawing();

    let iter: Box<dyn Iterator<Item = &NodeKey>> = if reversed {
        Box::new(state.topo_order.iter())
    } else {
        Box::new(state.topo_order.iter().rev())
    };
    let edge_map = if reversed { &state.node_succs } else { &state.node_preds };

    for &node_key in iter {
        if !show_all && state.node_hidden.contains_key(node_key) {
            continue;
        }

        let parents = edge_map
            .get(node_key)
            .unwrap()
            .iter()
            .map(|&dag_node| Ancestor::Parent(dag_node))
            .collect::<Vec<_>>();

        let is_current = state.node_current == Some(node_key);

        let node = state.nodes.get(node_key).unwrap();
        let conflicted = state.is_node_conflicted(node_key, prs);
        let glyph = match (is_current, conflicted, node) {
            (true, true, _) => crate::style::glyph_current_conflicted(),
            (true, false, _) => crate::style::glyph_current(),
            (false, _, Node::Root) => crate::style::glyph_elided(),
            (false, _, Node::TrunkTip) => crate::style::glyph_immutable(),
            (false, true, Node::Pr(_)) => crate::style::glyph_conflicted(),
            (false, false, Node::Pr(_)) => crate::style::GLYPH_MUTABLE.to_owned(),
            (false, true, Node::Ambiguous { .. }) => crate::style::glyph_warning_conflicted(),
            (false, false, Node::Ambiguous { .. }) => crate::style::warn(crate::style::GLYPH_WARNING),
        };

        let message = match node {
            Node::Root => crate::style::root(),
            Node::TrunkTip => crate::style::trunk(),
            Node::Pr(pr_id) => {
                let gh_pr = prs.get(pr_id).unwrap();
                let sync_indicator = if state.node_needs_sync.contains_key(node_key) {
                    "*"
                } else {
                    ""
                };
                let ci_review = pr_statuses.get(pr_id).map(ci_review_indicators).unwrap_or_default();
                format!(
                    "{}{sync_indicator}  {}{ci_review}  {}\n{}",
                    crate::style::pr_num(*pr_id, Some(&gh_pr.url)),
                    crate::style::status(gh_pr),
                    crate::style::bookmark(&gh_pr.head_ref_name),
                    gh_pr.title,
                )
            }
            Node::Ambiguous {
                branch_prs,
                trailer_prs,
            } => {
                let sync_indicator = if state.node_needs_sync.contains_key(node_key) {
                    "*"
                } else {
                    ""
                };
                let mut parts: Vec<String> = Vec::new();
                if !branch_prs.is_empty() {
                    let pr_links: Vec<String> = branch_prs
                        .iter()
                        .map(|pr_id| {
                            let url = prs.get(pr_id).map(|p| p.url.as_str());
                            crate::style::pr_num(*pr_id, url)
                        })
                        .collect();
                    parts.push(format!("branches: {}", pr_links.join(", ")));
                }
                if !trailer_prs.is_empty() {
                    let trailer_strs: Vec<String> = trailer_prs
                        .iter()
                        .map(|pr_id| {
                            let url = prs.get(pr_id).map(|p| p.url.as_str());
                            crate::style::pr_num(*pr_id, url)
                        })
                        .collect();
                    parts.push(format!("trailers: {}", trailer_strs.join(", ")));
                }
                let line1 = format!(
                    "{}{sync_indicator} {}",
                    crate::style::warn("ambiguous"),
                    parts.join(", "),
                );
                let has_shared = branch_prs.len() > 1;
                let has_trailer_mismatch = !trailer_prs.is_subset(branch_prs);
                let line2 = match (has_shared, has_trailer_mismatch) {
                    (true, true) => {
                        crate::style::dim("(restructure PRs to resolve, and edit commit trailers to fix PR: tags)")
                    }
                    (true, false) => crate::style::dim("(restructure PRs to resolve — stack one on the other)"),
                    (false, true) => crate::style::dim("(edit commit description to fix PR: trailer)"),
                    // Same PR claimed by multiple sources (branch + orphan trailer, or multiple orphan trailers).
                    (false, false) => {
                        crate::style::dim("(multiple sources for same PR — abandon stale commits or restructure)")
                    }
                };
                format!("{line1}\n{line2}")
            }
        };

        let message = wrap_row_message(message, wrap_width, renderer.width(Some(&node_key), Some(&parents)));
        let row = renderer.next_row(node_key, parents, glyph, message);
        write!(out, "{row}")?;
    }

    Ok(())
}

pub fn render_log(
    state: &RepoState<'_>,
    prs: &BTreeMap<PrNum, &GhPr>,
    pr_statuses: &BTreeMap<PrNum, gh::PrStatus>,
    jj_entries: &[JjLogEntry],
    options: RenderOptions,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let RenderOptions {
        show_all,
        reversed,
        wrap_width,
    } = options;
    // Compute the set of entries that will actually be rendered (for edge filtering).
    let visible_entries: BTreeSet<&CommitId<str>> = jj_entries
        .iter()
        .filter(|e| {
            let cid = &*e.commit.commit_id;
            let node_key = state.commit_node.get(cid).copied();
            show_all || node_key.is_some_and(|nk| !state.node_hidden.contains_key(nk))
        })
        .map(|e| &*e.commit.commit_id)
        .collect();

    // Build child map for reversed edge lookup. In the forward case, parents are
    // already stored per-entry in `jj_entry.commit.parents`, but the inverse
    // (children) must be pre-computed. Only include children that will be rendered.
    let children_map: HashMap<&CommitId<str>, Vec<&CommitId<str>>> = if reversed {
        let mut map: HashMap<&CommitId<str>, Vec<&CommitId<str>>> = HashMap::new();
        for e in jj_entries {
            let cid = &*e.commit.commit_id;
            if !visible_entries.contains(cid) {
                continue;
            }
            for parent in &e.commit.parents {
                map.entry(&**parent).or_default().push(cid);
            }
        }
        map
    } else {
        HashMap::new()
    };

    let mut renderer = GraphRowRenderer::new()
        .output()
        .with_min_row_height(1)
        .build_box_drawing();

    let iter: Box<dyn Iterator<Item = &JjLogEntry>> = if reversed {
        Box::new(jj_entries.iter().rev())
    } else {
        Box::new(jj_entries.iter())
    };

    // Print root at the top in reversed mode.
    if reversed {
        let row = renderer.next_row(None, Vec::new(), crate::style::glyph_elided(), crate::style::root());
        write!(out, "{row}")?;
    }

    for jj_entry in iter {
        let cid = &*jj_entry.commit.commit_id;
        let _cid_scope = tracing::info_span!("commit", %cid).entered();

        let node_key = state.commit_node.get(cid).copied();
        if !show_all && node_key.is_none() {
            tracing::trace!("Skipping commit not in any PRs.");
            continue;
        };
        if !show_all && node_key.is_some_and(|nk| state.node_hidden.contains_key(nk)) {
            continue;
        }

        // Build the glyph.
        let node = node_key.map(|nk| state.nodes.get(nk).unwrap());
        let glyph = match (jj_entry.is_working_copy, jj_entry.conflict, node) {
            (true, true, _) => crate::style::glyph_current_conflicted(),
            (true, false, _) => crate::style::glyph_current(),
            (false, true, Some(Node::Ambiguous { .. })) => crate::style::glyph_warning_conflicted(),
            (false, true, _) => crate::style::glyph_conflicted(),
            (false, false, Some(Node::Root | Node::TrunkTip)) => crate::style::glyph_immutable(),
            (false, false, Some(Node::Ambiguous { .. })) => crate::style::warn(crate::style::GLYPH_WARNING),
            (false, false, Some(Node::Pr(_)) | None) => crate::style::GLYPH_MUTABLE.to_owned(),
        };

        // First line: change_id commit_id [bookmarks] [PR info]
        let mut line1_parts = vec![
            crate::style::change_id(&jj_entry.commit.change_id),
            crate::style::commit_id_short(cid),
        ];

        // Add bookmark labels.
        for bm in &jj_entry.local_bookmarks {
            line1_parts.push(crate::style::bookmark_label(&bm.name));
        }

        if let Some(node_key) = node_key {
            match state.nodes.get(node_key).unwrap() {
                Node::Root => {
                    panic!("bug: root node should not appear in jj entries");
                }
                Node::TrunkTip => {
                    line1_parts.push(crate::style::trunk());
                }
                Node::Pr(pr_id) => {
                    let gh_pr = prs.get(pr_id);
                    let sync_indicator = if state.node_needs_sync.contains_key(node_key) {
                        "*"
                    } else {
                        ""
                    };
                    let pr_str = if let Some(pr) = gh_pr {
                        let ci_review = pr_statuses.get(pr_id).map(ci_review_indicators).unwrap_or_default();
                        format!(
                            "{}{sync_indicator} {}{ci_review}",
                            crate::style::pr_num(*pr_id, Some(&pr.url)),
                            crate::style::status(pr),
                        )
                    } else {
                        format!("{}{sync_indicator}", crate::style::pr_num(*pr_id, None))
                    };
                    line1_parts.push(pr_str);
                }
                Node::Ambiguous {
                    branch_prs,
                    trailer_prs,
                } => {
                    let sync_indicator = if state.node_needs_sync.contains_key(node_key) {
                        "*"
                    } else {
                        ""
                    };
                    let mut parts: Vec<String> = Vec::new();
                    if !branch_prs.is_empty() {
                        let pr_strs: Vec<String> = branch_prs
                            .iter()
                            .map(|pr_id| {
                                let url = prs.get(pr_id).map(|p| p.url.as_str());
                                crate::style::pr_num(*pr_id, url)
                            })
                            .collect();
                        parts.push(pr_strs.join(", "));
                    }
                    if !trailer_prs.is_empty() {
                        let trailer_strs: Vec<String> = trailer_prs
                            .iter()
                            .map(|pr_id| {
                                let url = prs.get(pr_id).map(|p| p.url.as_str());
                                crate::style::pr_num(*pr_id, url)
                            })
                            .collect();
                        parts.push(format!("trailers: {}", trailer_strs.join(", ")));
                    }
                    let ambig = format!(
                        "{}{sync_indicator} {}{}{}",
                        crate::style::warn("ambiguous"),
                        crate::style::warn("["),
                        parts.join("; "),
                        crate::style::warn("]"),
                    );
                    line1_parts.push(ambig);
                }
            }
        } else {
            line1_parts.push(crate::style::dim("(no PR)"));
        }

        let line1 = line1_parts.join(" ");

        // Second line: description (with empty marker if applicable).
        let empty_prefix = if jj_entry.empty {
            format!("{} ", crate::style::empty_marker())
        } else {
            String::new()
        };
        let line2 = format!(
            "{empty_prefix}{}",
            crate::style::description_first_line(&jj_entry.commit.description)
        );

        let message = format!("{line1}\n{line2}");

        let edges = if reversed {
            children_map
                .get(cid)
                .into_iter()
                .flatten()
                .map(|&child_cid| Ancestor::Parent(visible_entries.contains(child_cid).then_some(child_cid)))
                .collect()
        } else {
            jj_entry
                .commit
                .parents
                .iter()
                .map(|cid| Ancestor::Parent(visible_entries.contains(&**cid).then_some(&**cid)))
                .collect()
        };

        let message = wrap_row_message(message, wrap_width, renderer.width(Some(&Some(cid)), Some(&edges)));
        let row = renderer.next_row(Some(cid), edges, glyph, message);
        write!(out, "{row}")?;
    }

    // Print root.
    if !reversed {
        let row = renderer.next_row(None, Vec::new(), crate::style::glyph_elided(), crate::style::root());
        write!(out, "{row}")?;
    }

    Ok(())
}

// --- Sync ---

use std::fmt;

use crate::gh;

#[derive(Debug)]
pub enum SyncAction<'a> {
    /// Stamp a missing `PR: #N` trailer on a commit.
    StampTrailer { change_id: &'a ChangeId<str>, pr: PrNum },
    /// Abandon commits of a merged PR and delete its bookmark if present.
    /// First rebases the merged commits onto trunk so that abandoning them
    /// reparents children to trunk while preserving other parent edges.
    AbandonMerged {
        /// Change IDs of all commits in this PR (stable across rewrites).
        change_ids: Vec<&'a ChangeId<str>>,
        pr: PrNum,
        bookmark: &'a Bookmark<str>,
        bookmark_exists: bool,
    },
    /// Remove redundant parent edges (a parent that is an ancestor of another
    /// parent) from all mutable merge commits above trunk. Planned whenever
    /// merged PRs are abandoned and any mutable merge commit exists, since
    /// abandoning reparents children to trunk and injects new trunk ancestry
    /// into all descendants — which can leave merge commits with redundant
    /// edges (e.g. a diamond child whose sibling parent already descends from
    /// the trunk tip). A content no-op; only edges are removed.
    SimplifyParents,
    /// Push bookmarks that differ from remote. One action per target remote; `remote` is
    /// `None` when unresolvable (legacy data), meaning jj's default push remote.
    Push {
        remote: Option<&'a Remote<str>>,
        bookmarks: Vec<(PrNum, &'a Bookmark<str>)>,
    },
    /// Update a PR's base branch on GitHub.
    UpdateBase {
        pr: PrNum,
        bookmark: &'a Bookmark<str>,
        new_base: &'a Bookmark<str>,
    },
}

impl fmt::Display for SyncAction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncAction::StampTrailer { change_id, pr } => {
                write!(f, "stamp {pr} trailer on {change_id:.12}")
            }
            SyncAction::AbandonMerged {
                pr,
                bookmark,
                bookmark_exists,
                ..
            } => {
                if *bookmark_exists {
                    write!(f, "abandon merged {pr} (delete {bookmark})")
                } else {
                    write!(f, "abandon merged {pr} ({bookmark} already deleted)")
                }
            }
            SyncAction::SimplifyParents => {
                write!(f, "simplify redundant parent edges of merge commits (if any)")
            }
            SyncAction::Push { remote, bookmarks } => {
                let details: Vec<_> = bookmarks.iter().map(|(pr, bm)| format!("{pr} ({bm})")).collect();
                match remote {
                    Some(remote) => write!(f, "push to {remote}: {}", details.join(", ")),
                    None => write!(f, "push: {}", details.join(", ")),
                }
            }
            SyncAction::UpdateBase { pr, bookmark, new_base } => {
                write!(f, "update {pr} ({bookmark}) base -> {new_base}")
            }
        }
    }
}

/// The result of planning a sync: actions to execute and warnings to display.
#[derive(Debug)]
pub struct SyncPlan<'a> {
    pub actions: Vec<SyncAction<'a>>,
    pub warnings: Vec<String>,
}

/// Plan sync actions. Returns Err if blocking issues exist.
pub fn plan_sync<'a>(
    state: &'a RepoState<'_>,
    prs: &'a BTreeMap<PrNum, &GhPr>,
    jj_entries: &'a [JjLogEntry],
    default_branch: &'a Bookmark<str>,
    // Merge commit OIDs that exist in the local repo (for stale trunk detection).
    // `None` means all merge commits are considered present (legacy behavior).
    existing_merge_commits: Option<&HashSet<CommitId>>,
) -> Result<SyncPlan<'a>> {
    // Block on unresolvable conflicted bookmarks.
    if !state.bookmarks_blocking.is_empty() {
        let names: Vec<_> = state.bookmarks_blocking.iter().map(|s| s.to_string()).collect();
        anyhow::bail!(
            "Conflicted bookmark(s): {}. Resolve with `jj bookmark` before syncing.",
            names.join(", ")
        );
    }

    let mut actions = Vec::new();
    let mut warnings = Vec::new();

    // Bookmark names that exist locally (for determining if we need to delete during abandon).
    let local_bookmark_names: HashSet<&Bookmark<str>> = jj_entries
        .iter()
        .flat_map(|e| e.local_bookmarks.iter().map(|bm| &*bm.name))
        .collect();

    // 1. Stamp missing trailers.
    for jj_entry in jj_entries {
        let cid = &*jj_entry.commit.commit_id;
        let Some(&nk) = state.commit_node.get(cid) else {
            continue;
        };
        let Some(Node::Pr(pr_num)) = state.nodes.get(nk) else {
            continue;
        };
        let existing_trailer = jj::parse_pr_trailer(&jj_entry.commit.description);
        if existing_trailer != Some(*pr_num) {
            actions.push(SyncAction::StampTrailer {
                change_id: &jj_entry.commit.change_id,
                pr: *pr_num,
            });
        }
    }

    // 2. Abandon merged PRs (rebase onto trunk first to preserve sibling parent edges).
    // Skip merged PRs whose merge commit isn't in the local repo (trunk is stale — needs fetch).
    // Skip merged PRs whose GitHub base isn't the default branch (merged elsewhere, not trunk).
    for &nk in state.topo_order.iter() {
        let Some(Node::Pr(pr_num)) = state.nodes.get(nk) else {
            continue;
        };
        let Some(gh_pr) = prs.get(pr_num) else { continue };
        if gh_pr.state != gh::PrState::Merged {
            continue;
        }
        // Skip PRs merged into a branch other than trunk: their content landed on that branch
        // (e.g. a stacked PR merged into its parent PR's branch), not necessarily in trunk.
        // Even if the base branch was later merged into trunk, we can't tell whether that
        // happened before or after this PR landed on it, so leave it to the user.
        // Checked before the stale-trunk check: the merge commit lives on the base branch, so
        // its absence locally says nothing about trunk staleness.
        if *gh_pr.base_ref_name != *default_branch {
            warnings.push(format!(
                "skip merged {} ({}) — merged into `{}`, not `{}`; refusing to abandon (abandon manually if its changes are in trunk)",
                pr_num, gh_pr.head_ref_name, gh_pr.base_ref_name, default_branch,
            ));
            continue;
        }
        // Skip if the merge commit isn't in the local repo (trunk is stale — needs fetch).
        if existing_merge_commits.is_some_and(|existing| {
            gh_pr
                .merge_commit_oid
                .as_deref()
                .is_some_and(|oid| !existing.contains(oid))
        }) {
            warnings.push(format!(
                "skip merged {} ({}) — trunk stale, run `jj git fetch`",
                pr_num, gh_pr.head_ref_name,
            ));
            continue;
        }
        // Collect commits in this node (tip first, since jj_entries is reverse topo order).
        let node_entries = jj_entries
            .iter()
            .filter(|e| state.commit_node.get(&*e.commit.commit_id) == Some(&nk))
            .collect::<Vec<_>>();
        if node_entries.is_empty() {
            continue;
        }
        let change_ids = node_entries.iter().map(|e| &*e.commit.change_id).collect::<Vec<_>>();
        actions.push(SyncAction::AbandonMerged {
            change_ids,
            pr: *pr_num,
            bookmark: &gh_pr.head_ref_name,
            bookmark_exists: local_bookmark_names.contains(&*gh_pr.head_ref_name),
        });
    }

    // 3. Simplify redundant parent edges after abandoning merged PRs.
    // Abandoning reparents children to trunk, injecting new trunk ancestry into
    // all descendants — which can leave merge commits with redundant parent
    // edges (e.g. a diamond child whose sibling parent already descends from
    // the trunk tip). Left alone, they would stay merge commits forever.
    // Sweep all mutable merge commits above trunk: `jj simplify-parents` does
    // the precise redundancy check itself and is a content no-op otherwise.
    //
    // The merge-commit check is deliberately coarse: it is a *necessary*
    // condition (any post-abandon merge is either a pre-existing mutable merge
    // or the child of an abandoned one), not a sufficient one — so the sweep
    // may turn out to be a no-op. Predicting actual redundancy at plan time
    // would mean simulating post-abandon ancestry, duplicating the check jj
    // performs authoritatively (and it would still be inexact for parents
    // below the trunk window). The gate only exists to skip a pointless
    // subprocess and plan-line in the common all-linear case, so erring on
    // the side of running the sweep is fine.
    if actions.iter().any(|a| matches!(a, SyncAction::AbandonMerged { .. }))
        && jj_entries.iter().any(|e| !e.immutable && e.commit.parents.len() >= 2)
    {
        actions.push(SyncAction::SimplifyParents);
    }

    // 4. Push — collect all PR bookmarks that need pushing, grouped by target remote.
    // A PR's bookmark must be pushed to the remote its head branch lives on (e.g. a
    // collaborator's fork when editing their PR), not blindly to the default remote —
    // `jj git push` would refuse to create a new, unrelated bookmark there.
    // Skip nodes that are conflicted or have a conflicted ancestor (can't push children
    // of a conflicted intermediate).
    // Also skip PRs in the merge queue: pushing to a queued PR's branch would dequeue it.
    // (Their children are *not* blocked — a queued PR's push need doesn't cascade, see `build`.)
    {
        // `None` (default remote) sorts first, then remotes alphabetically. Within a remote,
        // bookmarks stay in topological order.
        let mut push_by_remote = BTreeMap::<Option<&Remote<str>>, Vec<(PrNum, &Bookmark<str>)>>::new();
        let mut blocked_by_conflict: HashSet<NodeKey> = HashSet::new();
        for &nk in state.topo_order.iter() {
            let conflicted_self = state.node_conflicted.contains_key(nk);
            let conflicted_pred = state
                .node_preds
                .get(nk)
                .unwrap()
                .iter()
                .any(|pred_nk| blocked_by_conflict.contains(pred_nk));

            // Propagate blocked status from self & predecessors.
            if conflicted_self || conflicted_pred {
                blocked_by_conflict.insert(nk);
            }

            if !state.node_needs_sync.contains_key(nk) {
                continue;
            }
            let Some(Node::Pr(pr_num)) = state.nodes.get(nk) else {
                continue;
            };
            let Some(gh_pr) = prs.get(pr_num) else { continue };
            assert_ne!(
                gh::PrState::Merged,
                gh_pr.state,
                "bug: merged PR {pr_num} in node_needs_sync",
            );
            if conflicted_self {
                warnings.push(format!(
                    "skip push {} ({}) — has content conflicts",
                    pr_num, gh_pr.head_ref_name,
                ));
                continue;
            }
            if conflicted_pred {
                warnings.push(format!(
                    "skip push {} ({}) — ancestor has content conflicts",
                    pr_num, gh_pr.head_ref_name,
                ));
                continue;
            }
            if gh_pr.is_queued() {
                // Only warn if there is actually something to push; the node may be in
                // `node_needs_sync` for a base mismatch alone (handled in step 5).
                if state.pr_needs_push.contains(pr_num) {
                    warnings.push(format!(
                        "skip push {} ({}) — in merge queue (pushing would dequeue it)",
                        pr_num, gh_pr.head_ref_name,
                    ));
                }
                continue;
            }
            let remote = state.pr_push_remote.get(pr_num).map(|r| &**r);
            if state.pr_push_remote_untracked.contains(pr_num)
                && let Some(remote) = remote
            {
                warnings.push(format!(
                    "skip push {} ({}) — not tracked on {}, run `jj bookmark track {}@{}`",
                    pr_num, gh_pr.head_ref_name, remote, gh_pr.head_ref_name, remote,
                ));
                continue;
            }
            push_by_remote
                .entry(remote)
                .or_default()
                .push((*pr_num, &*gh_pr.head_ref_name));
        }
        // Warn about PR bookmarks that need pushing but whose *tip commit* landed in an
        // ambiguous node (e.g. conflicting `PR:` trailer) — those never form a `Node::Pr`,
        // so they are silently absent from `node_needs_sync`. Surface them instead of
        // skipping quietly.
        let local_bookmark_targets: HashMap<&Bookmark<str>, &CommitId<str>> = jj_entries
            .iter()
            .flat_map(|e| e.local_bookmarks.iter().map(|bm| (&*bm.name, &*e.commit.commit_id)))
            .collect();
        for gh_pr in prs.values() {
            if !state.pr_needs_push.contains(&gh_pr.number) {
                continue;
            }
            let Some(&tip_cid) = local_bookmark_targets.get(&*gh_pr.head_ref_name) else {
                continue;
            };
            let Some(&nk) = state.commit_node.get(tip_cid) else {
                continue;
            };
            if matches!(state.nodes.get(nk), Some(Node::Ambiguous { .. })) {
                warnings.push(format!(
                    "skip push {} ({}) — ambiguous PR assignment (run `jj pr show` for details)",
                    gh_pr.number, gh_pr.head_ref_name,
                ));
            }
        }
        for (remote, bookmarks) in push_by_remote {
            actions.push(SyncAction::Push { remote, bookmarks });
        }
    }

    // 5. Update GitHub base branches (open PRs only — can't change base of closed PRs).
    // Skip queued PRs: retargeting would dequeue them.
    for &nk in state.topo_order.iter() {
        if !state.node_needs_sync.contains_key(nk) {
            continue;
        }
        let Some(Node::Pr(pr_num)) = state.nodes.get(nk) else {
            continue;
        };
        let Some(gh_pr) = prs.get(pr_num) else { continue };
        assert_ne!(
            gh::PrState::Merged,
            gh_pr.state,
            "bug: merged PR {pr_num} in node_needs_sync",
        );
        if gh_pr.state != gh::PrState::Open {
            continue;
        }
        let expected = state.expected_base(nk, prs, default_branch);
        if gh_pr.base_ref_name == *expected {
            continue;
        }
        if gh_pr.is_queued() {
            warnings.push(format!(
                "skip base update {} ({}) — in merge queue",
                pr_num, gh_pr.head_ref_name,
            ));
            continue;
        }
        actions.push(SyncAction::UpdateBase {
            pr: *pr_num,
            bookmark: &gh_pr.head_ref_name,
            new_base: expected,
        });
    }

    Ok(SyncPlan { actions, warnings })
}

/// Execute planned sync actions.
///
/// A failed push to one remote (e.g. no write access to a collaborator's fork) does not
/// abort the remaining actions: the other remotes are still pushed and base branches still
/// updated, and all push failures are reported together at the end.
pub fn execute_sync(actions: &[SyncAction<'_>]) -> Result<()> {
    let mut push_failures = 0usize;
    for action in actions {
        match action {
            SyncAction::StampTrailer { change_id, pr } => {
                eprintln!(
                    "Stamping {} on {}",
                    crate::style::pr_num(*pr, None),
                    crate::style::change_id(change_id),
                );
                let rev = change_id.as_revset();
                let desc = jj::read_description(&rev)?;
                let new_desc = jj::set_pr_trailer(&desc, *pr);
                jj::describe_stdin(&rev, &new_desc)?;
            }
            SyncAction::AbandonMerged {
                change_ids,
                pr,
                bookmark,
                bookmark_exists,
            } => {
                if *bookmark_exists {
                    eprintln!(
                        "Abandoning merged {} (delete {})",
                        crate::style::pr_num(*pr, None),
                        crate::style::bookmark(bookmark),
                    );
                    jj::bookmark_delete(bookmark)?;
                } else {
                    eprintln!(
                        "Abandoning merged {} ({} already deleted)",
                        crate::style::pr_num(*pr, None),
                        crate::style::bookmark(bookmark),
                    );
                }
                // Rebase merged commits onto trunk first, then abandon.
                //
                // Why not just abandon directly? Because `jj abandon` reparents
                // children to the abandoned commit's *current* parents. If the
                // merged PR's root is based on an older trunk commit, children
                // would be reparented there instead of the current trunk tip.
                //
                // Why not rebase children directly onto trunk? Because that would
                // destroy other parent edges. If a child has two parents (this
                // merged PR + another open PR), rebasing the child onto trunk
                // would lose its relationship with the open PR.
                //
                // By rebasing the merged PR onto trunk and then abandoning,
                // `jj abandon` reparents children to trunk (the new parent of
                // the abandoned commits) while preserving the children's other
                // parent edges intact.
                //
                // We use change_ids for both steps (stable across rewrites).
                // The revset targets only this PR's commits (not ancestors from
                // other PRs that may still be open).
                let revset = crate::types::revset_union(change_ids.iter());
                jj::rebase(&format!("roots({revset})"), "trunk()")?;
                jj::abandon(&revset)?;
            }
            SyncAction::SimplifyParents => {
                eprintln!("Simplifying redundant parent edges of merge commits (if any)");
                // Abandoning merged PRs reparents children to trunk, injecting
                // new trunk ancestry into all descendants. That can make parent
                // edges of merge commits redundant (e.g. a diamond child whose
                // sibling parent already descends from the trunk tip, or a
                // deeper merge that pulled in an older trunk commit) — left
                // alone they'd stay merge commits forever. Sweep all mutable
                // merge commits above trunk: `jj simplify-parents` does the
                // precise check itself and is a content no-op — it only
                // removes a parent edge when that parent is an ancestor of
                // another parent.
                jj::simplify_parents_above_trunk()?;
            }
            SyncAction::Push { remote, bookmarks } => {
                eprintln!(
                    "Pushing {} bookmark(s){}: {}",
                    bookmarks.len(),
                    remote.map(|r| format!(" to {r}")).unwrap_or_default(),
                    bookmarks
                        .iter()
                        .map(|(_, b)| crate::style::bookmark(b))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
                let refs: Vec<&Bookmark<str>> = bookmarks.iter().map(|(_, s)| &**s).collect();
                if let Err(e) = jj::git_push_bookmarks(&refs, *remote) {
                    eprintln!("{}", crate::style::warn(&format!("{e:#}")));
                    push_failures += 1;
                }
            }
            SyncAction::UpdateBase { pr, bookmark, new_base } => {
                eprintln!(
                    "Updating {} ({}) base -> {}",
                    crate::style::pr_num(*pr, None),
                    crate::style::bookmark(bookmark),
                    crate::style::bookmark(new_base),
                );
                gh::edit_base(pr.get(), new_base)?;
            }
        }
    }
    // Each failure was already printed in full above; just summarize here.
    match push_failures {
        0 => Ok(()),
        1 => anyhow::bail!("1 push failed (see above)"),
        n => anyhow::bail!("{n} pushes failed (see above)"),
    }
}

// --- Create ---

use anyhow::Context;

/// Find the base branch for a bookmark by walking the parent graph.
/// Returns the head_ref_name of the nearest ancestor PR, or `default_branch` if none.
fn find_base_branch<'a>(
    state: &'a RepoState<'_>,
    prs: &'a BTreeMap<PrNum, &GhPr>,
    jj_entries: &[JjLogEntry],
    bookmark: &Bookmark<str>,
    default_branch: &'a Bookmark<str>,
) -> &'a Bookmark<str> {
    // Find the tip commit for this bookmark.
    let tip_cid = jj_entries.iter().find_map(|e| {
        e.local_bookmarks
            .iter()
            .any(|bm| *bm.name == *bookmark)
            .then_some(&*e.commit.commit_id)
    });
    let Some(tip_cid) = tip_cid else {
        return default_branch;
    };

    // Build a parent lookup from jj_entries.
    let parent_map: HashMap<&CommitId<str>, &[CommitId]> = jj_entries
        .iter()
        .map(|e| (&*e.commit.commit_id, e.commit.parents.as_slice()))
        .collect();

    // BFS up through parents looking for a commit owned by a different PR node.
    let tip_node = state.commit_node.get(tip_cid);
    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    if let Some(parents) = parent_map.get(tip_cid) {
        for p in *parents {
            queue.push_back(&**p);
        }
    }
    while let Some(cid) = queue.pop_front() {
        if !visited.insert(cid) {
            continue;
        }
        if let Some(&nk) = state.commit_node.get(cid) {
            // Skip if same node as the tip (same PR).
            if tip_node != Some(&nk) {
                if let Some(Node::Pr(pr_num)) = state.nodes.get(nk)
                    && let Some(gh_pr) = prs.get(pr_num)
                    && gh_pr.state != gh::PrState::Merged
                {
                    return &gh_pr.head_ref_name;
                }
                // Hit trunk/root/ambiguous — use default.
                return default_branch;
            }
        }
        if let Some(parents) = parent_map.get(cid) {
            for p in *parents {
                queue.push_back(&**p);
            }
        } else {
            // Parent not in entries — beyond revset, treat as trunk.
            return default_branch;
        }
    }
    default_branch
}

/// The planned actions for creating a new PR.
#[derive(Debug)]
pub struct CreatePlan<'a> {
    pub bookmark: &'a Bookmark<str>,
    pub base: &'a Bookmark<str>,
    pub title: &'a str,
    pub body: Cow<'a, str>,
    /// Change IDs of commits that will be stamped with the PR trailer.
    pub stamp_change_ids: Vec<&'a ChangeId<str>>,
    /// Owner of the repo the head branch is pushed to. `None` for same-repo PRs.
    pub head_owner: Option<&'a Owner<str>>,
    /// Owner of the upstream repo the PR targets. `None` if unresolvable.
    pub upstream_owner: Option<Owner>,
    /// Remote to push the bookmark to.
    pub push_remote: &'a Remote<str>,
}

impl fmt::Display for CreatePlan<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "push {}", self.bookmark)?;
        let upstream = self.upstream_owner.as_deref().map_or("?", |o| o.as_str());
        let head = if let Some(owner) = &self.head_owner {
            format!("{}:{}", owner, self.bookmark)
        } else {
            self.bookmark.to_string()
        };
        writeln!(
            f,
            "create PR: \"{}\" ({}:{} ← {}) [draft]",
            self.title, upstream, self.base, head,
        )?;
        if !self.stamp_change_ids.is_empty() {
            writeln!(f, "stamp trailer on {} commit(s)", self.stamp_change_ids.len())?;
        }
        Ok(())
    }
}

/// Plan the creation of a new PR for an existing bookmark. Pure — no side effects.
#[expect(clippy::too_many_arguments, reason = "will refactor into a struct later")]
pub fn plan_create<'a>(
    state: &'a RepoState<'_>,
    prs: &'a BTreeMap<PrNum, &GhPr>,
    jj_entries: &'a [JjLogEntry],
    default_branch: &'a Bookmark<str>,
    tracked_bookmarks: Option<&'a BTreeMap<Bookmark, BTreeSet<Remote>>>,
    remote_owners: &'a BTreeMap<Remote, Owner>,
    upstream_owner_fn: impl FnOnce() -> Result<Owner>,
    push_remote_config: Option<&'a Remote<str>>,
    bookmark: &'a str,
    title: Option<&'a str>,
    body: Option<&'a str>,
) -> Result<CreatePlan<'a>> {
    let bookmark = Bookmark::from_ref(bookmark);

    // Verify bookmark exists.
    let tip_entry = jj_entries
        .iter()
        .find(|e| e.local_bookmarks.iter().any(|bm| bm.name == *bookmark))
        .with_context(|| {
            format!(
                "bookmark '{}' not found — create it with `jj bookmark create {}`",
                bookmark, bookmark
            )
        })?;

    // Reject conflicted bookmarks.
    let bm = tip_entry
        .local_bookmarks
        .iter()
        .find(|bm| bm.name == *bookmark)
        .expect("bookmark must exist — already verified above");
    anyhow::ensure!(
        bm.target.len() == 1,
        "bookmark '{}' is conflicted — resolve with `jj bookmark set {}` before creating a PR",
        bookmark,
        bookmark,
    );

    // Verify no PR already exists for this bookmark.
    if let Some(existing) = prs.values().find(|pr| pr.head_ref_name == *bookmark) {
        anyhow::bail!(
            "bookmark '{}' already has {} — use `jj-pr sync` to update it",
            bookmark,
            existing.number,
        );
    }

    let mut base = find_base_branch(state, prs, jj_entries, bookmark, default_branch);

    let title = title.unwrap_or_else(|| tip_entry.commit.description.lines().next().unwrap_or("untitled"));
    let body = body.map(Cow::Borrowed).unwrap_or_else(|| {
        Cow::Owned(
            tip_entry
                .commit
                .description
                .lines()
                .skip(1)
                .filter(|line| {
                    let l = line.trim_start().to_ascii_lowercase();
                    !l.starts_with("co-authored-by:") && !l.starts_with("pr:")
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned(),
        )
    });

    // Walk backwards from tip to find commits that need stamping.
    // We can't use `state.commit_node` alone here because `state` was built before this PR existed — the node
    // assignments are stale for the new PR. However, `state` is still authoritative for *existing* PRs/trunk, so we
    // also use it as a hard boundary to avoid stamping commits that belong to another PR but happen to lack a trailer.
    //
    // Special case: claiming from an existing PR — if the tip commit currently belongs to an existing PR node, we are
    // claiming commits from that PR into a new one. In that case, commits belonging to the `claim_from_pr` should
    // be re-stamped with the new trailer.
    let claim_from_pr = state.commit_node.get(&*tip_entry.commit.commit_id).and_then(|&nk| {
        if let Node::Pr(pr_num) = state.nodes.get(nk)? {
            Some(*pr_num)
        } else {
            None
        }
    });

    let parent_map: HashMap<&CommitId<str>, &JjLogEntry> =
        jj_entries.iter().map(|e| (&*e.commit.commit_id, e)).collect();

    let mut stamp_change_ids = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(&*tip_entry.commit.commit_id);
    while let Some(cid) = queue.pop_front() {
        if !visited.insert(cid) {
            continue;
        }
        let Some(entry) = parent_map.get(cid) else {
            continue;
        };
        if entry.immutable {
            continue;
        }
        // Check if state already assigns this commit to another PR or trunk/root.
        if let Some(&nk) = state.commit_node.get(&*entry.commit.commit_id) {
            match &state.nodes[nk] {
                Node::Pr(pr) if claim_from_pr == Some(*pr) => {} // Claiming: re-stamp.
                Node::Pr(_) | Node::Root | Node::TrunkTip => continue,
                Node::Ambiguous { .. } => {} // May belong to the new PR.
            }
        }
        let existing = jj::parse_pr_trailer(&entry.commit.description);
        if existing.is_some() && existing != claim_from_pr {
            continue; // Has a trailer for a different PR — don't overwrite.
        }
        stamp_change_ids.push(&*entry.commit.change_id);
        for parent in &entry.commit.parents {
            queue.push_back(&**parent);
        }
    }

    // Resolve push remote and head owner.
    let bookmark_remotes = tracked_bookmarks.and_then(|tb| tb.get(bookmark));
    let (head_owner, push_remote) = match (bookmark_remotes, tracked_bookmarks) {
        (Some(remotes), _) if remotes.len() == 1 => {
            let remote = &**remotes.iter().next().unwrap();
            (remote_owners.get(remote).map(|ho| &**ho), remote)
        }
        (Some(remotes), _) if remotes.len() > 1 => {
            anyhow::bail!(
                "bookmark '{}' tracks multiple remotes ({}). Untrack one with `jj bookmark untrack`.",
                bookmark,
                remotes.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(", "),
            );
        }
        (_, None) => {
            // Legacy mode (no tracked_bookmarks data) — default to "origin".
            (None, REMOTE_ORIGIN)
        }
        _ => {
            // Not yet tracked — use git.push config to determine where to push.
            let remote = push_remote_config.with_context(|| {
                format!(
                    "bookmark '{}' is not tracked on any remote and `git.push` is not configured.\n\
                     Either run `jj bookmark track {}@<remote>` or set `jj config set --repo git.push \"<remote>\"`.",
                    bookmark, bookmark,
                )
            })?;
            let owner = remote_owners.get(remote).map(|o| &**o);
            (owner, remote)
        }
    };

    // Determine if this is a fork workflow by comparing head_owner against upstream.
    let mut plan_head_owner = None;
    let upstream_owner = if let Some(head_owner) = head_owner {
        let upstream_owner = (upstream_owner_fn)().ok();
        if upstream_owner.as_deref().is_some_and(|u| *u != *head_owner) {
            // Fork workflow — force base to default_branch.
            base = default_branch;
            plan_head_owner = Some(head_owner);
        }
        upstream_owner
    } else {
        // Can't resolve head owner from remote — same-repo workflow assumed.
        (upstream_owner_fn)().ok()
    };

    Ok(CreatePlan {
        bookmark,
        base,
        title,
        body,
        stamp_change_ids,
        head_owner: plan_head_owner,
        upstream_owner,
        push_remote,
    })
}

/// Execute a planned PR creation. Performs side effects: push, create PR, stamp trailers.
pub fn execute_create(plan: &CreatePlan<'_>) -> Result<()> {
    eprintln!("Pushing {}", crate::style::bookmark(plan.bookmark));
    jj::git_push_bookmark(plan.bookmark, plan.push_remote)?;

    let upstream = plan.upstream_owner.as_deref().map_or("?", |o| o.as_str());
    let head = if let Some(owner) = &plan.head_owner {
        format!("{}:{}", owner, crate::style::bookmark(plan.bookmark))
    } else {
        crate::style::bookmark(plan.bookmark)
    };
    eprintln!(
        "Creating PR: {} ({}:{} ← {}) [draft]",
        plan.title,
        upstream,
        crate::style::bookmark(plan.base),
        head,
    );
    let (pr_number, pr_url) = gh::create_pr(plan.bookmark, plan.base, plan.title, &plan.body, true, plan.head_owner)?;
    eprintln!("Created {}", crate::style::pr_num(pr_number, Some(&pr_url)));

    if !plan.stamp_change_ids.is_empty() {
        for change_id in &plan.stamp_change_ids {
            let rev = change_id.as_revset();
            let desc = jj::read_description(&rev)?;
            let new_desc = jj::set_pr_trailer(&desc, pr_number);
            jj::describe_stdin(&rev, &new_desc)?;
        }
        eprintln!(
            "Stamped {} on {} commit(s)",
            crate::style::pr_num(pr_number, None),
            plan.stamp_change_ids.len(),
        );
    }

    Ok(())
}
