# jj-pr

A CLI tool that syncs [Jujutsu (jj)](https://github.com/jj-vcs/jj) bookmarks with GitHub Pull Requests.

**Core philosophy:**
- **No hidden state** — everything is derived at runtime from `jj`, `gh`, and change description trailers like
  `PR: #1234`
- **jj owns structure** — the DAG of changes
- **GitHub owns presentation** — PR titles, descriptions, review state
- **Invalid states are first class** — ambiguities and inconsistencies are clearly displayed to you and don't halt your
  work — fix them when you feel like it

## Installation

```sh
cargo install --git https://github.com/hydro-project/jj-pr --locked
jj-pr util install-aliases
```
The second line installs `jj pr` as a subcommand alias into your user config.


### Dependencies

Requires `jj` (of course) and `gh` (GitHub CLI) on your PATH.

To install `jj`:
```sh
cargo install jj-cli --bin jj --locked
```

[To install `gh`, see here](https://cli.github.com/).


## Example Workflow

### 1. Fetch latest changes

```sh
jj git fetch
```

Note: `jj pr sync` fetches from all GitHub remotes automatically before planning (skip with `--no-fetch`).
Other commands (`show`, `log`, `create`) do not fetch — fetch first to view the latest remote state.

### 2. View the PR DAG

```sh
jj pr          # or: jj-pr show
```

```apl
○  PR #2804  Ready  mingwei/fix-inline-tasks
│  fix(dfir_rs): defer `_counter` task spawning via `Context::request_task` buffer
│ ○  PR #2746  Ready  mingwei/sqs-rebase
├─╯  feat(hydro_test): add example of AWS + SQS support
│ ◆  trunk()
├─╯
│ ○    PR #2812*  Draft  mingwei/delete-subgraph-id
│ ├─╮  refactor(dfir_rs): remove SubgraphId, simplify StateLifespan
│ │ ○  PR #2811*  Draft  mingwei/delete-schedule-subgraph-args
│ ○ │  PR #2810*  Draft  mingwei/delete-metrics-slotvec
│ ├─╯  refactor(dfir_rs): use slotmap SecondaryMap for metrics
│ ○  PR #2801*  Draft  mingwei/delete-state-api-usage
╭─┤  refactor(dfir_lang): operators capture local state
│ ○  PR #2798  Ready  mingwei/delete-intermediate-subgraph
├─╯  refactor(dfir_lang): remove intermediate subgraphs
~  (elided revisions)
```

PR numbers are clickable hyperlinks in supported terminals. A `*` after the PR number means there are pending actions
for that PR. PRs in GitHub's merge queue show `Queued#N` (N = position) instead of `Ready`; `jj pr sync` won't push
or retarget them, since that would kick them out of the queue.

If there are ambiguous commits, they show up as warnings with hints.
```apl
○  PR #2798*  Ready  mingwei/delete-intermediate-subgraph
│  refactor(dfir_lang): double-buffer defer_tick handoffs, remove intermediate subgraphs [ci-bench]
│ ○  PR #2801*  Draft  mingwei/delete-state-api-usage
├─╯  refactor(dfir_lang): operators capture local state instead of using the state API [ci-bench]
⚠  ambiguous branches: PR #2798, PR #2801, trailers: PR #2798
│  (restructure PRs to resolve — stack one on the other)
◆  trunk()
```

### 3. Diagnose and fix issues

Use `jj pr log` to see individual commits and their PR associations.
```sh
jj pr log          # commits associated with PRs
jj pr log --all    # include commits not in any PR
```

This is mainly useful for diagnosing ambiguous commits.
```apl
○  lqxnymrprnpl a6f5cee01ecb PR #2801* Draft
│  refactor(dfir_lang): add write_tick_end to OperatorWriteOutput, convert fold to inline state
│ ○  wnkkzpnlkwzt ca43c533b6f6 mingwei/delete-intermediate-subgraph sandbox-d11a1381-9aa3-49f8-abf1-16585609c8a6 PR #2798* Ready
├─╯  Address PR #2798 review comments: extract helper methods, fix stale comments
⚠  prupozyltvpz cf49be1b8fc8 ambiguous [PR #2798, PR #2801]
│  refactor(dfir_lang): double-buffer defer_tick handoffs, remove intermediate subgraphs
⚠  xqxnxvxoyltz 7a71c32b196c ambiguous [PR #2798, PR #2801]
│  test: add test_mutual_defer_tick reproducing as_code topo sort cycle
◆  trunk()
```

Fix ambiguities by restructuring with `jj` (e.g., `jj rebase` to stack one PR on the other, or `jj describe` to edit
"PR: #1234" trailers).

### 4. Sync with GitHub

```sh
jj pr sync
```

This first fetches from all GitHub remotes (skip with `--no-fetch`), then stamps missing trailers, rebases children of
merged PRs onto `trunk()`, abandons merged commits, pushes affected bookmarks, and updates GitHub base branches.
Each bookmark is pushed to the remote its PR's head branch lives on — so if you're editing a collaborator's PR from
their fork (added as a remote, with the bookmark tracked there), it goes back to their fork rather than to `origin`.
Bookmarks with content-conflicted commits are skipped automatically. You'll be prompted before any changes are applied
(the fetch runs before the prompt, but is undoable with `jj op undo` like any other jj operation).

```apl
  stamp #15 trailer on knynvqkoypsy
  stamp #14 trailer on olqtvyvtvzyq
  push to origin: #15 (my-feature-a)
Apply 3 action(s)? [Y/n]
Stamping PR #15 on knynvqkoypsy
Stamping PR #14 on olqtvyvtvzyq
Pushing 1 bookmark(s) to origin: my-feature-a
```

### 5. Create a new PR

```sh
jj bookmark create my-feature-b  # first create the bookmark in jj
jj pr create my-feature-b        # then create a draft PR for it
```

The base branch is auto-detected by walking the parent graph.
```sh
Pushing my-feature-b
Creating PR: feat: my new features (hydro-project:main ← my-feature-b) [draft]
Created PR #16
```

## How It Works

PR membership is determined from the jj DAG structure: each commit belongs to the PR whose bookmark is its nearest
descendant. Commits shared between multiple PRs become ambiguous nodes. Trailers (`PR: #1234`) are appended to change
descriptions as a safety net. See the `decide()` function in `pr_dag.rs` for the full membership algorithm.

See [DESIGN.md](DESIGN.md) for the full design rationale.

## Fork Workflows

If you push to a personal fork instead of the upstream repo:

1. Add your fork as a named remote:
```sh
jj git remote add fork https://github.com/YOUR_USERNAME/REPO.git
```

2. Configure jj to push to your fork by default:
```sh
jj config set --repo git.push "fork"
```
This tells `jj pr create` where to push bookmarks that aren't yet tracked on any remote.

3. Create bookmarks and PRs as normal:
```sh
jj bookmark create my-branch
jj pr create my-branch
```

`jj pr create` will automatically:
- Detect the fork by comparing the remote's GitHub owner against the upstream owner
- Push to the correct remote
- Pass `YOUR_USERNAME:branch` as the head ref so GitHub creates a cross-repo PR

The display shows both owners:
```
create PR: "my feature" (upstream-org:main ← your-username:my-branch) [draft]
```

## Known Limitations

- **No stacked PRs in fork workflows** — GitHub requires the base branch to exist on the upstream repo. Since intermediate branches only exist on your fork, all fork PRs target the default branch (e.g. `main`). Local DAG structure is preserved in jj but not reflected in GitHub's PR chain.
- **Multi-parent PRs target the default branch** — GitHub PRs can only have a single base branch. If a PR has multiple parents in the DAG, it targets the default branch instead of stacking.
- **One tracked remote per PR bookmark** — if a bookmark tracks multiple non-git remotes, `jj pr create` will error. Untrack one with `jj bookmark untrack`.
- **Multiple PRs sharing the same bookmark** — if you have e.g. an open and a closed/merged PR both using the same branch name, only one will be tracked.
- **Untracked bookmarks are invisible** — jj-pr only manages PRs whose bookmarks are *tracked* locally. A PR you
  created from another clone shows up here only as an untracked remote bookmark (e.g. `my-branch@origin`), which jj
  treats as immutable by default and jj-pr skips entirely — even if you've stacked new commits on top of it. To adopt
  it, run `jj bookmark track my-branch@origin`; it then becomes mutable and appears in `jj pr` like any other PR.
- Some other things, probably
