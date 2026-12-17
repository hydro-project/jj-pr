# JJ-PR Design (v3)

## Overview

jj-pr maps a Jujutsu (jj) change graph onto GitHub Pull Requests.

Core philosophy:
- **No hidden state** — everything is derived at runtime from `jj`, `gh`, and commit trailers
- **jj owns structure** (DAG of changes)
- **GitHub owns presentation** (PR titles, descriptions, review state)
- **Robust to invalid states** — ambiguities and inconsistencies are surfaced as `Ambiguous` nodes with user-facing hints, rather than hard errors. Internal invariant violations (e.g., DAG cycles) panic with `bug:` messages.

## Data Model

### Inputs

Three readonly data sources, loaded once per invocation:

1. **`jj_entries: Vec<JjLogEntry>`** — raw commit data from `jj log` over `trunk().. | trunk()`, including commit/change IDs, parents, descriptions, local/remote bookmarks, and trunk membership.
2. **`prs: BTreeMap<PrNum, GhPr>`** — GitHub PR metadata from `gh pr list --state all`, including number, head/base ref names, state (Open/Closed/Merged), draft status, merge queue entry (state + position, if queued), URL, and title.
3. **`default_branch: String`** — the GitHub repo's default branch name from `gh repo view`, used as the base for top-level PRs.

### RepoState

The unified derived view, built once from the three inputs. Immutable after construction.

```
RepoState:
  nodes:                Map<NodeKey, Node>       -- all nodes in the DAG
  root_node:            NodeKey                  -- synthetic boundary below trunk
  node_preds:           Map<NodeKey, [NodeKey]>  -- node -> parent nodes
  node_succs:           Map<NodeKey, [NodeKey]>  -- node -> child nodes
  topo_order:           [NodeKey]                -- topological order (parents before children)
  commit_node:          Map<CommitId, NodeKey>   -- commit -> owning node
  pr_needs_push:        Set<PrNum>               -- PRs with local != remote bookmark (per-bookmark remote)
  pr_push_remote:       Map<PrNum, Remote>       -- remote each PR's bookmark is pushed to (absent = jj default)
  pr_push_remote_untracked: Set<PrNum>           -- PRs whose bookmark isn't tracked on pr_push_remote (push skipped)
  node_needs_sync:      Map<NodeKey, bool>       -- nodes needing sync; true = propagates
  bookmarks_blocking:   Set<String>              -- conflicted bookmarks that block sync
```

### Node

Each node represents a contiguous group of commits in the DAG:

```rust
pub enum Node {
    Root,                    // synthetic boundary below trunk
    TrunkTip,                // tip of trunk()
    Pr(PrNum),               // a single PR
    Ambiguous {              // commits with unclear ownership
        branch_prs: BTreeSet<PrNum>,
        trailer_prs: BTreeSet<PrNum>,
    },
}
```

## PR Membership

### Algorithm

PR membership is computed from bookmark positions and the jj DAG in a single reverse-topological pass (children → parents):

1. Collect PR bookmark tip commits (local bookmark name matches a GitHub PR's `headRefName`).
2. For each commit, the `decide()` function determines its node based on:
   - Whether it's the trunk tip
   - Whether it's the tip of one or more PR bookmarks
   - What node(s) its children belong to (inherited downward)
   - Its `PR: #N` trailer, if any
3. Commits with a single clear owner join that PR's node.
4. Commits with multiple possible owners become `Ambiguous` nodes.
5. Commits with a trailer for a PR that has no local bookmark (e.g., merged and branch deleted) use the trailer as the primary source.

### Node DAG

A second pass computes edges between nodes. If a commit's parent belongs to a different node, an edge is added. Parents not in any node map to `root_node`.

A third pass topologically sorts the node DAG (panics on cycle — would be a bug) and computes `needs_sync` via forward propagation.

### Examples

**Simple stack:**
```
trunk <- a <- b (feat-b, PR #2) <- c (feat-c, PR #1)
```
- PR #1 owns `{c}`, PR #2 owns `{a, b}`.

**Diamond (ambiguous):**
```
trunk <- xyz <- a1 (feat-a, PR #1)
            <- b1 (feat-b, PR #2)
```
- PR #1 owns `{a1}`, PR #2 owns `{b1}`, `xyz` is ambiguous.

## Trailers

Trailers (`PR: #N`) in commit descriptions serve two roles:

1. **Validation** — when bookmarks exist, trailers are written by the tool to match graph membership. Mismatches produce `Ambiguous` nodes.
2. **Recovery** — when a PR is merged and its branch deleted, the trailer is the primary source for identifying the merged PR's commits.

## needs_sync

Computed during `build()` via a single forward pass over the topo order. A node is in `needs_sync` if:

- It's a non-Merged PR that needs push (local ≠ remote bookmark target)
- It has a merged parent (needs rebase)
- Its GitHub base branch doesn't match the expected base from the DAG
- Any of its ancestor nodes is in `needs_sync` (transitive propagation)

Merged PR nodes are never in `needs_sync` — they are the trigger for sync actions on their descendants, not targets themselves.

PRs in GitHub's **merge queue** (`GhPr::merge_queue` is `Some`) are *frozen*: `sync` will neither push them nor
retarget their base, since either would remove them from the queue. A queued PR can still be in `needs_sync` (so the
`*` indicator reveals unpushed local changes), but its own push need does **not** propagate to children — children sync
only for their own reasons (own divergence, own base mismatch, or a merged ancestor whose rebase moves them anyway).

Nodes in `needs_sync` display a `*` indicator in both `show` and `log` views.

## Commands

### `jj-pr` / `jj-pr show`

Renders the node DAG as a graph. Shows PR number, state (Draft/Ready/Queued#N/Closed/Merged), bookmark name, title, and `*` sync indicator. `Queued#N` replaces Draft/Ready for PRs in the merge queue (N = queue position; blue while pending, green once `MERGEABLE`, red if `UNMERGEABLE`). Ambiguous nodes show context-sensitive hints:
- Shared commits → "restructure PRs"
- Wrong trailer → "edit commit description"
- Both → mentions both fixes

### `jj-pr log`

Renders individual jj commits with their PR associations. Shows change ID, commit ID, bookmarks, PR info, and `*` sync indicator. `--all` includes commits not associated with any PR.

### `jj-pr sync`

Reconciles local + remote state. Before planning, fetches from all GitHub remotes (those in `remote_owners`) in a
single `jj git fetch --remote ...` call, so the plan is computed against fresh remote refs rather than a stale local
mirror. If no GitHub remotes are recognized, falls back to a plain `jj git fetch` (honoring the `git.fetch` config).
Skippable with `--no-fetch`. Actions in order:

1. **Stamp missing trailers** — for commits owned by a PR node whose description lacks the correct `PR: #N` trailer. Uses `change_id` (stable across rewrites) for `jj describe`.
2. **Rebase children of merged PRs** — `jj rebase -s <bookmark>+ -d trunk()` for each merged PR with children.
3. **Abandon merged PR commits** — `jj abandon <bookmark>`.
4. **Push** — one `jj git push --remote <remote> --bookmark ...` per target remote, for all affected bookmarks (Open and Closed, not Merged or in the merge queue — queued PRs are skipped with a warning). Each PR's bookmark is pushed to the remote its head branch lives on (`RepoState::pr_push_remote`, resolved from the PR's `headRepoOwner` via `remote_owners`, falling back to the bookmark's tracked remote) — e.g. a collaborator's PR that you're editing goes to their fork remote, not `origin`. If the bookmark isn't tracked on that remote, the push is skipped with a `jj bookmark track <bm>@<remote>` hint (`jj git push` would refuse to create a new remote bookmark). A push failure on one remote (e.g. no write access to a fork) doesn't abort the rest: remaining remotes are still pushed and base branches updated, and all push errors are reported together at the end.
5. **Update GitHub base branches** — `gh pr edit --base` for PRs whose base doesn't match the DAG (again skipping queued PRs with a warning).

Blocks if `bookmarks_blocking` is non-empty. Supports `--dry-run` and `[Y/n]` confirmation (skippable with `-y`).
Note: the automatic fetch runs before planning, i.e. before the confirmation prompt and even under `--dry-run`
(otherwise the dry-run plan would differ from the real one); it is undoable via the op log.

### `jj-pr create <bookmark>`

Creates a new draft PR for an existing bookmark:

1. Verify bookmark exists and has no existing PR.
2. Walk parent graph to determine base branch (nearest ancestor PR's bookmark, or `default_branch`). Base is forced to `default_branch` for fork workflows or if the PR has multiple parents in the DAG.
3. Resolve push remote from the bookmark's tracked remote (falls back to `git.push` config).
4. Push (`jj git push --bookmark <name> --remote <remote>`).
5. Create draft PR (`gh pr create --head OWNER:branch --draft`).
6. Stamp `PR: #N` trailers on owned commits.

Title defaults to the first line of the tip commit's description. Override with `-t`.

## Project Structure

```
src/
├── main.rs              # CLI entry, loads inputs, dispatches commands
├── cli.rs               # clap argument definitions
├── jj.rs                # jj CLI interaction, trailer parsing
├── gh.rs                # GitHub CLI interaction, PrNum newtype
├── pr_dag.rs            # Core: RepoState, build, rendering, sync, create
├── graph_algorithms.rs  # Generic topo sort and DFS
├── style.rs             # Terminal styling (ANSI colors, OSC 8 hyperlinks)
├── ui.rs                # Confirmation prompts
└── tests.rs             # Snapshot tests (insta)
```

## Key Design Decisions

- **SlotMap-based DAG** — nodes are arena-allocated with `SlotMap<NodeKey, Node>`, edges in `SecondaryMap`. This avoids lifetime issues and allows O(1) node lookup.
- **No hidden state files** — everything derived from `jj` + `gh` + trailers at runtime. No `.jj-pr/` directory or config.
- **Ambiguous instead of error** — invalid states (shared commits, wrong trailers) produce `Ambiguous` nodes with user-facing hints rather than hard errors.
- **Merged PRs excluded from needs_sync** — they trigger actions on descendants but are not sync targets themselves. Enforced by `assert!` in plan_sync.
- **Closed treated as Open** — closed PRs are pushed and have bases updated, since the user may re-open them.
- **Queued PRs are frozen** — pushing to or retargeting a PR in GitHub's merge queue removes it from the queue, so sync skips both (with warnings) and doesn't let the queued PR's own push need cascade to children. Children of a queued PR are otherwise left alone: the existing merged-parent flow handles them once the queue lands the parent.
- **`default_branch` from GitHub** — uses `gh repo view` to get the actual default branch name instead of hardcoding `main`.
