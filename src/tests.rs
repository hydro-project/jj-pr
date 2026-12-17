use std::collections::{BTreeMap, BTreeSet};

use super::InputData;
use crate::gh::{CheckStatus, GhPr, MergeQueueEntry, MergeQueueEntryState, PrNum, PrStatus, ReviewDecision};
use crate::jj::{JjBookmark, JjCommit, JjLogEntry, JjRemoteBookmark};
use crate::pr_dag;
use crate::types::{Bookmark, ChangeId, CommitId, Owner, REMOTE_ORIGIN, Remote};

fn render_show(input: &InputData, show_all: bool, reversed: bool) -> String {
    render_show_wrapped(input, &BTreeMap::new(), show_all, reversed, None)
}

fn render_show_with_statuses(
    input: &InputData,
    pr_statuses: &BTreeMap<PrNum, PrStatus>,
    show_all: bool,
    reversed: bool,
) -> String {
    render_show_wrapped(input, pr_statuses, show_all, reversed, None)
}

fn render_show_wrapped(
    input: &InputData,
    pr_statuses: &BTreeMap<PrNum, PrStatus>,
    show_all: bool,
    reversed: bool,
    wrap_width: Option<usize>,
) -> String {
    crate::style::set_force_color(true);
    let prs = input.prs_map();
    let state = pr_dag::build(
        &input.jj_entries,
        &prs,
        &input.default_branch,
        input.tracked_bookmarks.as_ref(),
        &input.remote_owners,
    )
    .unwrap();
    let mut buf = Vec::new();
    pr_dag::render_show(
        &state,
        &prs,
        pr_statuses,
        pr_dag::RenderOptions {
            show_all,
            reversed,
            wrap_width,
        },
        &mut buf,
    )
    .unwrap();
    String::from_utf8(buf).unwrap()
}

fn render_log(input: &InputData, show_all: bool, reversed: bool) -> String {
    render_log_wrapped(input, show_all, reversed, None)
}

fn render_log_wrapped(input: &InputData, show_all: bool, reversed: bool, wrap_width: Option<usize>) -> String {
    crate::style::set_force_color(true);
    let prs = input.prs_map();
    let state = pr_dag::build(
        &input.jj_entries,
        &prs,
        &input.default_branch,
        input.tracked_bookmarks.as_ref(),
        &input.remote_owners,
    )
    .unwrap();
    let pr_statuses = BTreeMap::<PrNum, PrStatus>::new();
    let mut buf = Vec::new();
    pr_dag::render_log(
        &state,
        &prs,
        &pr_statuses,
        &input.jj_entries,
        pr_dag::RenderOptions {
            show_all,
            reversed,
            wrap_width,
        },
        &mut buf,
    )
    .unwrap();
    String::from_utf8(buf).unwrap()
}

fn plan_sync(input: &InputData) -> String {
    let prs = input.prs_map();
    let state = pr_dag::build(
        &input.jj_entries,
        &prs,
        &input.default_branch,
        input.tracked_bookmarks.as_ref(),
        &input.remote_owners,
    )
    .unwrap();
    match pr_dag::plan_sync(
        &state,
        &prs,
        &input.jj_entries,
        &input.default_branch,
        input.existing_merge_commits.as_ref(),
    ) {
        Ok(plan) => {
            let mut lines: Vec<String> = plan.warnings.clone();
            lines.extend(plan.actions.iter().map(|a| a.to_string()));
            lines.join("\n")
        }
        Err(e) => format!("ERROR: {e}"),
    }
}

fn plan_create(input: &InputData, bookmark: &str) -> String {
    let prs = input.prs_map();
    let state = pr_dag::build(
        &input.jj_entries,
        &prs,
        &input.default_branch,
        input.tracked_bookmarks.as_ref(),
        &BTreeMap::new(),
    )
    .unwrap();
    let upstream = Owner::from("test");
    match pr_dag::plan_create(
        &state,
        &prs,
        &input.jj_entries,
        &input.default_branch,
        input.tracked_bookmarks.as_ref(),
        &input.remote_owners,
        || Ok(upstream.clone()),
        None,
        bookmark,
        None,
        None,
    ) {
        Ok(plan) => plan.to_string(),
        Err(e) => format!("ERROR: {e}"),
    }
}

// --- File-based fixture tests ---

#[test]
fn fixture_files() {
    insta::glob!("fixtures/*.json.gz", |path| {
        let file = std::fs::File::open(path).unwrap();
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut json = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut json).unwrap();
        let f: InputData = serde_json::from_str(&json).expect("failed to parse fixture JSON");
        insta::assert_snapshot!("show", render_show(&f, false, false));
        insta::assert_snapshot!("show-all", render_show(&f, true, false));
        insta::assert_snapshot!("log", render_log(&f, false, false));
        insta::assert_snapshot!("log-all", render_log(&f, true, false));
        insta::assert_snapshot!("sync", plan_sync(&f));
    });
}

// --- Fixture helpers ---

fn entry(cid: &str, chid: &str, parents: &[&str], desc: &str, bookmarks: &[&str], is_trunk_tip: bool) -> JjLogEntry {
    JjLogEntry {
        commit: JjCommit {
            commit_id: CommitId::from(cid),
            change_id: ChangeId::from(chid),
            parents: parents.iter().copied().map(CommitId::from).collect(),
            description: desc.to_owned(),
        },
        local_bookmarks: bookmarks
            .iter()
            .map(|&name| JjBookmark {
                name: Bookmark::from(name),
                target: vec![Some(CommitId::from(cid))],
            })
            .collect(),
        remote_bookmarks: vec![],
        immutable: is_trunk_tip,
        is_trunk_tip,
        empty: false,
        is_working_copy: false,
        conflict: false,
    }
}

fn with_remote(mut e: JjLogEntry, name: &str) -> JjLogEntry {
    e.remote_bookmarks.push(JjRemoteBookmark {
        name: Bookmark::from(name),
        remote: Some(REMOTE_ORIGIN.to_owned()),
        target: vec![Some(e.commit.commit_id.clone())],
    });
    e
}

fn with_empty(mut e: JjLogEntry) -> JjLogEntry {
    e.empty = true;
    e
}

fn with_working_copy(mut e: JjLogEntry) -> JjLogEntry {
    e.is_working_copy = true;
    e
}

fn with_git_remote(mut e: JjLogEntry, name: &str) -> JjLogEntry {
    e.remote_bookmarks.push(JjRemoteBookmark {
        name: Bookmark::from(name),
        remote: Some(Remote::from("git")),
        target: vec![Some(e.commit.commit_id.clone())],
    });
    e
}

fn gh_pr(number: u64, head: &str, base: &str) -> GhPr {
    use crate::gh::PrState;
    GhPr {
        number: PrNum::new(number).unwrap(),
        head_ref_name: Bookmark::from(head),
        base_ref_name: Bookmark::from(base),
        state: PrState::Open,
        is_draft: true,
        url: format!("https://github.com/test/repo/pull/{number}"),
        title: format!("PR #{number}"),
        merge_commit_oid: None,
        head_repo_owner: None,
        merge_queue: None,
    }
}

fn gh_pr_merged(number: u64, head: &str, base: &str) -> GhPr {
    use crate::gh::PrState;
    GhPr {
        number: PrNum::new(number).unwrap(),
        head_ref_name: Bookmark::from(head),
        base_ref_name: Bookmark::from(base),
        state: PrState::Merged,
        is_draft: false,
        url: format!("https://github.com/test/repo/pull/{number}"),
        title: format!("PR #{number}"),
        merge_commit_oid: Some(CommitId::from(format!("merge_commit_{number}"))),
        head_repo_owner: None,
        merge_queue: None,
    }
}

fn gh_pr_closed(number: u64, head: &str, base: &str) -> GhPr {
    use crate::gh::PrState;
    GhPr {
        number: PrNum::new(number).unwrap(),
        head_ref_name: Bookmark::from(head),
        base_ref_name: Bookmark::from(base),
        state: PrState::Closed,
        is_draft: false,
        url: format!("https://github.com/test/repo/pull/{number}"),
        title: format!("PR #{number}"),
        merge_commit_oid: None,
        head_repo_owner: None,
        merge_queue: None,
    }
}

fn fixture(
    entries: Vec<JjLogEntry>,
    prs: Vec<GhPr>,
    tracked_bookmarks: Option<BTreeMap<Bookmark, BTreeSet<Remote>>>,
) -> InputData {
    InputData {
        jj_entries: entries,
        prs,
        default_branch: Bookmark::from("main"),
        tracked_bookmarks,
        existing_merge_commits: None, // Legacy: all merge commits considered present.
        remote_owners: BTreeMap::new(),
    }
}

// --- Snapshot tests ---

#[test]
fn single_pr() {
    let f = fixture(
        vec![
            with_remote(
                entry("c2", "ch2", &["c1"], "feat\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("c1", "ch1", &["c2_parent"], "first\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("single_pr_show", render_show(&f, true, false));
    insta::assert_snapshot!("single_pr_log", render_log(&f, false, false));
    insta::assert_snapshot!("single_pr_sync", plan_sync(&f));
}

#[test]
fn current_change() {
    // @ is on the tip commit of PR #2 in a stack.
    let f = fixture(
        vec![
            with_working_copy(with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            )),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("current_change_show", render_show(&f, true, false));
    insta::assert_snapshot!("current_change_log", render_log(&f, false, false));
}

#[test]
fn stacked_prs() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("stacked_prs_show", render_show(&f, true, false));
    insta::assert_snapshot!("stacked_prs_show_reversed", render_show(&f, true, true));
    insta::assert_snapshot!("stacked_prs_log", render_log(&f, false, false));
    insta::assert_snapshot!("stacked_prs_log_reversed", render_log(&f, false, true));
    insta::assert_snapshot!("stacked_prs_sync", plan_sync(&f));
}

/// Regression test: reversed log with non-PR siblings of trunk should not produce
/// dangling graph edges. The non-PR commits (wip1, wip2) are children of trunk but
/// have no PR association, so they get filtered when show_all=false. In reversed mode,
/// trunk's children_map must not include these filtered commits.
#[test]
fn log_reversed_with_non_pr_siblings() {
    let f = fixture(
        vec![
            entry("wip2", "chwip2", &["trunk"], "unrelated wip 2\n", &[], false),
            entry("wip1", "chwip1", &["trunk"], "unrelated wip 1\n", &[], false),
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("log_reversed_non_pr_siblings", render_log(&f, false, true));
    insta::assert_snapshot!("log_non_pr_siblings", render_log(&f, false, false));
}

#[test]
fn diamond_ambiguous() {
    let f = fixture(
        vec![
            with_remote(entry("a1", "cha1", &["xyz"], "a\n", &["feat-a"], false), "feat-a"),
            with_remote(entry("b1", "chb1", &["xyz"], "b\n", &["feat-b"], false), "feat-b"),
            entry("xyz", "chxyz", &["trunk"], "shared\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!("diamond_ambiguous_show", render_show(&f, true, false));
    insta::assert_snapshot!("diamond_ambiguous_log", render_log(&f, true, false));
}

#[test]
fn merged_parent() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "child\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            entry("a1", "cha1", &["trunk"], "parent\n\nPR: #1\n", &["feat-a"], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr_merged(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("merged_parent_show", render_show(&f, true, false));
    insta::assert_snapshot!("merged_parent_sync", plan_sync(&f));
}

/// Diamond where one leg merged: PR #3 depends on merged PR #1 and open PR #2.
/// Abandoning #1 reparents c1 to trunk; if its other parent (b1) also descends
/// from trunk, the trunk edge would be redundant, leaving c1 a merge commit
/// forever. The plan includes a simplify-parents sweep after the abandon.
#[test]
fn diamond_merged_parent() {
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "chc1", &["a1", "b1"], "c\n\nPR: #3\n", &["feat-c"], false),
                "feat-c",
            ),
            with_remote(
                entry("b1", "chb1", &["trunk"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_merged(1, "feat-a", "main"),
            gh_pr(2, "feat-b", "main"),
            gh_pr(3, "feat-c", "feat-a"),
        ],
        None,
    );
    insta::assert_snapshot!("diamond_merged_parent_show", render_show(&f, true, false));
    insta::assert_snapshot!("diamond_merged_parent_sync", plan_sync(&f));
}

/// A merged PR with a *descendant* (not direct child) merge commit: e1 merges
/// c1 (stacked on merged a1) with an older trunk commit (not in the log
/// window). Abandoning #1 reparents c1 to the trunk tip, which makes e1's
/// old-trunk edge redundant — the simplify-parents sweep covers it even
/// though it is a grandchild of the merged commits.
#[test]
fn merged_parent_descendant_merge() {
    let f = fixture(
        vec![
            with_remote(
                entry("e1", "che1", &["c1", "oldtrunk"], "e\n\nPR: #3\n", &["feat-e"], false),
                "feat-e",
            ),
            with_remote(
                entry("c1", "chc1", &["a1"], "c\n\nPR: #2\n", &["feat-c"], false),
                "feat-c",
            ),
            entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_merged(1, "feat-a", "main"),
            gh_pr(2, "feat-c", "feat-a"),
            gh_pr(3, "feat-e", "feat-c"),
        ],
        None,
    );
    insta::assert_snapshot!("merged_parent_descendant_merge_sync", plan_sync(&f));
}

#[test]
fn needs_push() {
    let f = fixture(
        vec![
            entry("c2", "ch2", &["c1"], "update\n\nPR: #1\n", &["feat"], false),
            with_remote(entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &[], false), "feat"),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("needs_push_show", render_show(&f, true, false));
    insta::assert_snapshot!("needs_push_sync", plan_sync(&f));
}

#[test]
fn stale_trailer_at_branch_tip() {
    // Regression test (see hydro-pr-sync-not-pushing fixture): a commit is the tip of
    // PR #2's branch (feat-b) but carries a stale `PR: #1` trailer left over from when it
    // was part of PR #1's stack. PR #1 is open with its own local branch elsewhere
    // (a descendant). The bookmark boundary must win: the commit belongs to PR #2,
    // sync should re-stamp the trailer and push feat-b.
    let f = fixture(
        vec![
            with_remote(
                entry("a1", "cha1", &["b1"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            // Tip of feat-b (PR #2), but stale trailer says PR #1. Remote is behind (at b0).
            entry("b1", "chb1", &["b0"], "b more\n\nPR: #1\n", &["feat-b"], false),
            with_remote(entry("b0", "chb0", &["trunk"], "b\n\nPR: #2\n", &[], false), "feat-b"),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "feat-b"), gh_pr(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!("stale_trailer_at_branch_tip_show", render_show(&f, true, false));
    insta::assert_snapshot!("stale_trailer_at_branch_tip_sync", plan_sync(&f));
}

#[test]
fn no_push_when_only_git_remote() {
    // Bookmark has @git but no @origin — not tracked on origin, should NOT push.
    let f = InputData {
        jj_entries: vec![
            with_git_remote(
                entry("c2", "ch2", &["c1"], "update\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![gh_pr(1, "feat", "main")],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(BTreeMap::new()),
        existing_merge_commits: None,   // Not tracked on origin.
        remote_owners: BTreeMap::new(), // Legacy.
    };
    insta::assert_snapshot!("no_push_when_only_git_remote", plan_sync(&f));
}

#[test]
fn needs_push_tracked_but_no_origin_in_revset() {
    // Bookmark is tracked on origin but @origin commit is outside the revset
    // (e.g. after amending). Should still detect push needed.
    let f = InputData {
        jj_entries: vec![
            with_git_remote(
                entry("c2", "ch2", &["c1"], "update\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![gh_pr(1, "feat", "main")],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some([(Bookmark::from("feat"), [REMOTE_ORIGIN.to_owned()].into())].into()), /* Tracked on origin. */
        existing_merge_commits: None,
        remote_owners: BTreeMap::new(), // Legacy.
    };
    insta::assert_snapshot!("needs_push_tracked_but_no_origin_in_revset", plan_sync(&f));
}

#[test]
fn push_to_pr_head_remote() {
    // Regression test (see hydro-user-remote-pr fixture): we're editing a collaborator's PR
    // whose head branch lives on *their* fork, which we have as remote `collab` and track the
    // bookmark on. Sync must push that bookmark to `collab`, not to the default remote —
    // `jj git push` refuses to create a new `feat-theirs@origin` bookmark there. Our own PR
    // still goes to origin, so the plan has one push action per remote.
    let mut theirs = gh_pr(2, "feat-theirs", "main");
    theirs.head_repo_owner = Some(Owner::from("collab"));
    let mut ours = gh_pr(1, "feat-ours", "main");
    ours.head_repo_owner = Some(Owner::from("us"));
    let f = InputData {
        jj_entries: vec![
            // Their PR, amended locally: `feat-theirs@collab` is outside the revset.
            with_git_remote(
                entry("c2", "ch2", &["trunk"], "theirs\n\nPR: #2\n", &["feat-theirs"], false),
                "feat-theirs",
            ),
            with_git_remote(
                entry("c1", "ch1", &["trunk"], "ours\n\nPR: #1\n", &["feat-ours"], false),
                "feat-ours",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![ours, theirs],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(
            [
                (Bookmark::from("feat-ours"), [REMOTE_ORIGIN.to_owned()].into()),
                (Bookmark::from("feat-theirs"), [Remote::from("collab")].into()),
            ]
            .into(),
        ),
        existing_merge_commits: None,
        remote_owners: [
            (REMOTE_ORIGIN.to_owned(), Owner::from("us")),
            (Remote::from("collab"), Owner::from("collab")),
        ]
        .into(),
    };
    insta::assert_snapshot!("push_to_pr_head_remote", plan_sync(&f));
}

#[test]
fn push_to_pr_head_remote_untracked() {
    // Same as `push_to_pr_head_remote`, but the collaborator's bookmark is only tracked on
    // `origin`, not on their fork remote `collab`. `jj git push --remote collab` would refuse
    // to create a new remote bookmark, so sync must skip it with a `jj bookmark track` hint
    // rather than planning a push that is guaranteed to fail. Our own PR still gets pushed.
    let mut theirs = gh_pr(2, "feat-theirs", "main");
    theirs.head_repo_owner = Some(Owner::from("collab"));
    let mut ours = gh_pr(1, "feat-ours", "main");
    ours.head_repo_owner = Some(Owner::from("us"));
    let f = InputData {
        jj_entries: vec![
            with_git_remote(
                entry("c2", "ch2", &["trunk"], "theirs\n\nPR: #2\n", &["feat-theirs"], false),
                "feat-theirs",
            ),
            with_git_remote(
                entry("c1", "ch1", &["trunk"], "ours\n\nPR: #1\n", &["feat-ours"], false),
                "feat-ours",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![ours, theirs],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(
            [
                (Bookmark::from("feat-ours"), [REMOTE_ORIGIN.to_owned()].into()),
                (Bookmark::from("feat-theirs"), [REMOTE_ORIGIN.to_owned()].into()),
            ]
            .into(),
        ),
        existing_merge_commits: None,
        remote_owners: [
            (REMOTE_ORIGIN.to_owned(), Owner::from("us")),
            (Remote::from("collab"), Owner::from("collab")),
        ]
        .into(),
    };
    insta::assert_snapshot!("push_to_pr_head_remote_untracked", plan_sync(&f));
}

#[test]
fn base_mismatch() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "main")], // wrong base for #2
        None,
    );
    insta::assert_snapshot!("base_mismatch_show", render_show(&f, true, false));
    insta::assert_snapshot!("base_mismatch_sync", plan_sync(&f));
}

#[test]
fn closed_pr_base_mismatch_skips_update() {
    // Closed PR #2 stacked on #1 with wrong base — should NOT get a base update.
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr_closed(2, "feat-b", "main")], // wrong base, but closed
        None,
    );
    insta::assert_snapshot!("closed_pr_base_mismatch_sync", plan_sync(&f));
}

#[test]
fn nothing_to_sync() {
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("nothing_to_sync", plan_sync(&f));
}

#[test]
fn merge_child() {
    // PR #3 merges PR #1 and PR #2.
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "chc1", &["a1", "b1"], "merge\n", &["feat-c"], false),
                "feat-c",
            ),
            with_remote(entry("a1", "cha1", &["trunk"], "a\n", &["feat-a"], false), "feat-a"),
            with_remote(entry("b1", "chb1", &["trunk"], "b\n", &["feat-b"], false), "feat-b"),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr(1, "feat-a", "main"),
            gh_pr(2, "feat-b", "main"),
            gh_pr(3, "feat-c", "feat-a"),
        ],
        None,
    );
    insta::assert_snapshot!("merge_child_show", render_show(&f, true, false));
    insta::assert_snapshot!("merge_child_log", render_log(&f, false, false));
}

#[test]
fn empty_and_no_description() {
    // Tests all four combinations of empty/non-empty × description/no-description.
    let f = fixture(
        vec![
            with_remote(
                entry("c4", "ch4", &["c3"], "has desc\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            with_empty(entry("c3", "ch3", &["c2"], "empty with desc\n\nPR: #1\n", &[], false)),
            entry("c2", "ch2", &["c1"], "\n\nPR: #1\n", &[], false),
            with_empty(entry("c1", "ch1", &["trunk"], "\n\nPR: #1\n", &[], false)),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("empty_and_no_description_log", render_log(&f, false, false));
}

#[test]
fn conflicted_bookmark_merged_pr_with_null() {
    // Merged PR whose local bookmark is conflicted: [local_commit, base_commit, null].
    // This happens when the remote branch was deleted (squash-merge) while the local
    // side was rebased. Should auto-resolve by deleting the bookmark and abandoning.
    let mut tip = entry(
        "local",
        "ch_local",
        &["trunk"],
        "my change\n\nPR: #1\n",
        &["feat"],
        false,
    );
    // Set up conflicted target: [local_commit, base_commit, null]
    tip.local_bookmarks[0].target = vec![Some(CommitId::from("local")), Some(CommitId::from("base")), None];
    let f = fixture(
        vec![tip, entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true)],
        vec![gh_pr_merged(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("conflicted_merged_null_show", render_show(&f, true, false));
    insta::assert_snapshot!("conflicted_merged_null_sync", plan_sync(&f));
}

#[test]
fn conflicted_bookmark_open_pr_blocks_sync() {
    // Open PR with conflicted bookmark should still block sync.
    let mut tip = entry(
        "local",
        "ch_local",
        &["trunk"],
        "my change\n\nPR: #1\n",
        &["feat"],
        false,
    );
    tip.local_bookmarks[0].target = vec![Some(CommitId::from("local")), Some(CommitId::from("base")), None];
    let f = fixture(
        vec![tip, entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true)],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("conflicted_open_show", render_show(&f, true, false));
    insta::assert_snapshot!("conflicted_open_log", render_log(&f, false, false));
    insta::assert_snapshot!("conflicted_open_blocks_sync", plan_sync(&f));
}

#[test]
fn conflicted_working_copy() {
    // Conflicted commit that is also the working copy should show red @.
    let mut tip = entry(
        "local",
        "ch_local",
        &["trunk"],
        "my change\n\nPR: #1\n",
        &["feat"],
        false,
    );
    tip.conflict = true;
    tip.is_working_copy = true;
    let f = fixture(
        vec![tip, entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true)],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("conflicted_working_copy_show", render_show(&f, true, false));
    insta::assert_snapshot!("conflicted_working_copy_log", render_log(&f, false, false));
}

#[test]
fn conflicted_bookmark_no_null_blocks_sync() {
    // Conflicted bookmark without null (both sides point to commits) should block sync
    // even for merged PRs.
    let mut tip = entry(
        "local",
        "ch_local",
        &["trunk"],
        "my change\n\nPR: #1\n",
        &["feat"],
        false,
    );
    tip.local_bookmarks[0].target = vec![
        Some(CommitId::from("local")),
        Some(CommitId::from("base")),
        Some(CommitId::from("remote")),
    ];
    let f = fixture(
        vec![tip, entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true)],
        vec![gh_pr_merged(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("conflicted_no_null_blocks_sync", plan_sync(&f));
}

#[test]
fn ci_review_status_indicators() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    let statuses = BTreeMap::from([
        (
            PrNum::new(1).unwrap(),
            PrStatus {
                review_decision: Some(ReviewDecision::Approved),
                checks_status: Some(CheckStatus::Pass),
            },
        ),
        (
            PrNum::new(2).unwrap(),
            PrStatus {
                review_decision: Some(ReviewDecision::ChangesRequested),
                checks_status: Some(CheckStatus::Fail),
            },
        ),
    ]);
    insta::assert_snapshot!(
        "ci_review_status_show",
        render_show_with_statuses(&f, &statuses, true, false)
    );
}

// --- Merge queue ---

fn gh_pr_queued(number: u64, head: &str, base: &str, state: MergeQueueEntryState, position: u64) -> GhPr {
    GhPr {
        is_draft: false,
        merge_queue: Some(MergeQueueEntry { state, position }),
        ..gh_pr(number, head, base)
    }
}

#[test]
fn merge_queue_show() {
    // Four independent PRs in each queue entry state, so the labels/colors can be eyeballed.
    use MergeQueueEntryState::*;
    let f = fixture(
        vec![
            with_remote(
                entry("d1", "chd1", &["trunk"], "d\n\nPR: #4\n", &["feat-d"], false),
                "feat-d",
            ),
            with_remote(
                entry("c1", "chc1", &["trunk"], "c\n\nPR: #3\n", &["feat-c"], false),
                "feat-c",
            ),
            with_remote(
                entry("b1", "chb1", &["trunk"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_queued(1, "feat-a", "main", Queued, 3),
            gh_pr_queued(2, "feat-b", "main", AwaitingChecks, 2),
            gh_pr_queued(3, "feat-c", "main", Mergeable, 1),
            gh_pr_queued(4, "feat-d", "main", Unmergeable, 4),
        ],
        None,
    );
    insta::assert_snapshot!("merge_queue_show", render_show(&f, true, false));
    insta::assert_snapshot!("merge_queue_log", render_log(&f, true, false));
    // Nothing diverged, nothing to do.
    insta::assert_snapshot!("merge_queue_sync_noop", plan_sync(&f));
}

#[test]
fn merge_queue_frozen_parent_does_not_cascade() {
    // Queued PR #1 has a local commit (a2) not on the remote. Normally `needs_push` would
    // cascade to child #2. Since #1 is frozen (pushing would dequeue it), #2 — which is
    // itself in sync with its remote — must NOT be pushed, and #1's push is skipped with a warning.
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a2"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            entry("a2", "cha2", &["a1"], "a fixup\n\nPR: #1\n", &["feat-a"], false),
            with_remote(entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &[], false), "feat-a"),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_queued(1, "feat-a", "main", MergeQueueEntryState::AwaitingChecks, 1),
            gh_pr(2, "feat-b", "feat-a"),
        ],
        None,
    );
    insta::assert_snapshot!("merge_queue_frozen_parent_show", render_show(&f, true, false));
    insta::assert_snapshot!("merge_queue_frozen_parent_sync", plan_sync(&f));
}

#[test]
fn merge_queue_child_syncs_for_own_reasons() {
    // Queued PR #1 has a base mismatch (GitHub says `other`, DAG says `main`) — skipped
    // with a warning. Child #2 has its own unpushed commit (b2) and a stale trailer: those
    // still go through (stamp + push), because #2's needs are its own.
    let f = fixture(
        vec![
            entry("b2", "chb2", &["b1"], "b more\n", &["feat-b"], false),
            with_remote(entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &[], false), "feat-b"),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_queued(1, "feat-a", "other", MergeQueueEntryState::Queued, 2),
            gh_pr(2, "feat-b", "feat-a"),
        ],
        None,
    );
    insta::assert_snapshot!("merge_queue_child_own_reasons_show", render_show(&f, true, false));
    insta::assert_snapshot!("merge_queue_child_own_reasons_sync", plan_sync(&f));
}

#[test]
fn merge_queue_merged_grandparent_still_cascades() {
    // Merged PR #1 <- queued PR #2 <- open PR #3. The merged parent triggers a rebase of
    // #2 and everything above it onto trunk; that rebase physically moves #3 too, so #3
    // must still be flagged (and pushed) even though #2 is frozen.
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "chc1", &["b1"], "c\n\nPR: #3\n", &["feat-c"], false),
                "feat-c",
            ),
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_merged(1, "feat-a", "main"),
            gh_pr_queued(2, "feat-b", "main", MergeQueueEntryState::AwaitingChecks, 1),
            gh_pr(3, "feat-c", "feat-b"),
        ],
        None,
    );
    insta::assert_snapshot!("merge_queue_merged_grandparent_show", render_show(&f, true, false));
    insta::assert_snapshot!("merge_queue_merged_grandparent_sync", plan_sync(&f));
}

#[test]
fn create_new_pr() {
    // Bookmark "feat" with two unstamped commits, no existing PR.
    let f = fixture(
        vec![
            entry("c2", "ch2", &["c1"], "second commit\n", &["feat"], false),
            entry("c1", "ch1", &["trunk"], "first commit\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![],
        None,
    );
    insta::assert_snapshot!("create_new_pr", plan_create(&f, "feat"));
}

#[test]
fn create_stacked_pr() {
    // Bookmark "feat-b" stacked on existing PR #1 ("feat-a").
    let f = fixture(
        vec![
            entry("b1", "chb1", &["a1"], "child\n", &["feat-b"], false),
            with_remote(
                entry("a1", "cha1", &["trunk"], "parent\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main")],
        None,
    );
    insta::assert_snapshot!("create_stacked_pr", plan_create(&f, "feat-b"));
}

#[test]
fn create_intermediate_pr() {
    // Scenario: main <- a <- b <- c with PR #1 at feat-c owning all three.
    // User creates bookmark feat-b at b and runs `jj-pr create feat-b`.
    // Expected: new PR should claim a and b, re-stamping their trailers from #1 to the new PR.
    // PR #1 should only own c.
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "chc1", &["b1"], "commit c\n\nPR: #1\n", &["feat-c"], false),
                "feat-c",
            ),
            entry("b1", "chb1", &["a1"], "commit b\n\nPR: #1\n", &["feat-b"], false),
            entry("a1", "cha1", &["trunk"], "commit a\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-c", "main")],
        None,
    );
    insta::assert_snapshot!("create_intermediate_pr", plan_create(&f, "feat-b"));
}

#[test]
fn create_intermediate_pr_sync_after() {
    // After creating intermediate PR #2 at feat-b, verify sync fixes the base of PR #1.
    // Simulates state AFTER create executed: a and b have PR: #2 trailers, c has PR: #1.
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "chc1", &["b1"], "commit c\n\nPR: #1\n", &["feat-c"], false),
                "feat-c",
            ),
            with_remote(
                entry("b1", "chb1", &["a1"], "commit b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            entry("a1", "cha1", &["trunk"], "commit a\n\nPR: #2\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-c", "main"), gh_pr(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!("create_intermediate_pr_show", render_show(&f, true, false));
    insta::assert_snapshot!("create_intermediate_pr_sync_after", plan_sync(&f));
}

#[test]
fn create_already_exists() {
    // Bookmark "feat" already has PR #1 — should error.
    let f = fixture(
        vec![
            with_remote(
                entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat", "main")],
        None,
    );
    insta::assert_snapshot!("create_already_exists", plan_create(&f, "feat"));
}

#[test]
fn create_conflicted_bookmark_rejected() {
    // Conflicted bookmark should be rejected by plan_create.
    let mut tip = entry("c1", "ch1", &["trunk"], "feat\n", &["feat"], false);
    tip.local_bookmarks[0].target = vec![
        Some(CommitId::from("c1")),
        Some(CommitId::from("other")),
        Some(CommitId::from("remote")),
    ];
    let f = fixture(
        vec![tip, entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true)],
        vec![],
        None,
    );
    insta::assert_snapshot!("create_conflicted_bookmark", plan_create(&f, "feat"));
}

#[test]
fn create_fork_workflow() {
    // Fork workflow: bookmark tracked on "fork" remote owned by "my-fork-org".
    // Upstream is "upstream-org". Base should be forced to default_branch.
    use crate::types::Remote;

    let f = InputData {
        jj_entries: vec![
            entry("c2", "ch2", &["c1"], "child commit\n", &["feat-b"], false),
            entry("c1", "ch1", &["trunk"], "parent\n\nPR: #1\n", &["feat-a"], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![gh_pr(1, "feat-a", "main")],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(
            [
                (Bookmark::from("feat-a"), [Remote::from("fork")].into()),
                (Bookmark::from("feat-b"), [Remote::from("fork")].into()),
            ]
            .into(),
        ),
        existing_merge_commits: None,
        remote_owners: [(Remote::from("fork"), Owner::from("my-fork-org"))].into(),
    };

    let prs = f.prs_map();
    let state = pr_dag::build(
        &f.jj_entries,
        &prs,
        &f.default_branch,
        f.tracked_bookmarks.as_ref(),
        &f.remote_owners,
    )
    .unwrap();
    let upstream = Owner::from("upstream-org");
    let plan = pr_dag::plan_create(
        &state,
        &prs,
        &f.jj_entries,
        &f.default_branch,
        f.tracked_bookmarks.as_ref(),
        &f.remote_owners,
        || Ok(upstream.clone()),
        None,
        "feat-b",
        None,
        None,
    )
    .unwrap();

    // Base should be forced to "main" (not "feat-a") because it's a fork workflow.
    assert_eq!(plan.base.as_str(), "main");
    assert_eq!(plan.head_owner.unwrap().as_str(), "my-fork-org");
    assert_eq!(plan.upstream_owner.unwrap().as_str(), "upstream-org");
    assert_eq!(plan.push_remote.as_str(), "fork");
}

#[test]
fn create_body_strips_trailers() {
    // Verify Co-authored-by and PR trailers are removed from default body.
    let f = fixture(
        vec![
            entry(
                "c1",
                "ch1",
                &["trunk"],
                "title line\n\nBody text here.\n\nCo-authored-by: Alice <a@b.com>\nPR: #99\n",
                &["feat"],
                false,
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![],
        None,
    );
    let prs = f.prs_map();
    let state = pr_dag::build(
        &f.jj_entries,
        &prs,
        &f.default_branch,
        f.tracked_bookmarks.as_ref(),
        &f.remote_owners,
    )
    .unwrap();
    let upstream = Owner::from("test");
    let plan = pr_dag::plan_create(
        &state,
        &prs,
        &f.jj_entries,
        &f.default_branch,
        f.tracked_bookmarks.as_ref(),
        &f.remote_owners,
        || Ok(upstream.clone()),
        None,
        "feat",
        None,
        None,
    )
    .unwrap();
    assert_eq!(plan.body, "Body text here.");
}

#[test]
fn bookmark_name_collision_no_remote() {
    // User has a local bookmark "fix-typo" that coincidentally matches someone else's PR.
    // No remote tracking, no trailer. Should NOT plan a push (not our PR).
    let f = InputData {
        jj_entries: vec![
            entry("c1", "ch1", &["trunk"], "my unrelated work\n", &["fix-typo"], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![gh_pr(42, "fix-typo", "main")],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(BTreeMap::new()),
        existing_merge_commits: None,   // No bookmarks tracked.
        remote_owners: BTreeMap::new(), // Legacy.
    };
    insta::assert_snapshot!("bookmark_name_collision_no_remote", plan_sync(&f));
}

#[test]
fn stale_trunk_skips_abandon() {
    // PR #1 is merged but its merge commit is NOT in the local repo (trunk stale).
    // Should warn and skip the abandon, not prompt for action.
    let f = InputData {
        jj_entries: vec![
            with_remote(
                entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![gh_pr_merged(1, "feat", "main")],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: None,
        existing_merge_commits: Some(std::collections::HashSet::new()), // Empty = nothing fetched.
        remote_owners: BTreeMap::new(),                                 // Legacy.
    };
    insta::assert_snapshot!("stale_trunk_skips_abandon", plan_sync(&f));
}

/// A merged PR identified only by a `PR:` trailer (branch deleted) on a commit that sits on top
/// of an *open* PR must not be claimed as that merged PR's tip: merged content can't be stacked
/// on unmerged content, so the commit is likely unrelated work with a stale trailer. It shows as
/// an ambiguous trailer and nothing is abandoned.
#[test]
fn merged_on_open_refuses_abandon() {
    let f = fixture(
        vec![
            entry("c1", "chc1", &["a1"], "new work\n\nPR: #2\n", &[], false),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr_merged(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!("merged_on_open_refuses_abandon_show", render_show(&f, true, false));
    insta::assert_snapshot!("merged_on_open_refuses_abandon", plan_sync(&f));
}

/// A stale `PR:` trailer naming a merged PR (branch deleted) on the *bookmark tip* of an open PR
/// must not let the merged PR claim the open PR's commits — otherwise sync would abandon the
/// whole open PR. Regression test for a PR #88 review comment.
#[test]
fn merged_trailer_on_open_tip_not_abandoned() {
    let f = fixture(
        vec![
            with_remote(
                entry("a2", "cha2", &["a1"], "a tip\n\nPR: #2\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("a1", "cha1", &["trunk"], "a\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr_merged(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!(
        "merged_trailer_on_open_tip_not_abandoned_show",
        render_show(&f, true, false)
    );
    insta::assert_snapshot!("merged_trailer_on_open_tip_not_abandoned_sync", plan_sync(&f));
}

/// Diamond where both legs merged and their branches were deleted (from the hydro crash): open
/// #3 merges #1 and #2; a stale `PR: #2` trailer sits on new work *above* #3's tip. The real #2
/// commits must be found below the merge (not the stale commit above #3), and #2 must not inherit
/// #3's sync needs.
#[test]
fn diamond_both_merged_stale_trailer_above() {
    let f = fixture(
        vec![
            entry("d1", "chd1", &["c2"], "new work\n\nPR: #2\n", &[], false),
            with_remote(
                entry("c2", "chc2", &["c1"], "c tip\n\nPR: #3\n", &["feat-c"], false),
                "feat-c",
            ),
            entry("c1", "chc1", &["a1", "b2"], "merge\n\nPR: #3\n", &[], false),
            entry("b2", "chb2", &["b1"], "b tip\n\nPR: #2\n", &[], false),
            entry("b1", "chb1", &["trunk"], "b\n\nPR: #2\n", &[], false),
            entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![
            gh_pr_merged(1, "feat-a", "main"),
            gh_pr_merged(2, "feat-b", "main"),
            gh_pr(3, "feat-c", "main"),
        ],
        None,
    );
    insta::assert_snapshot!(
        "diamond_both_merged_stale_trailer_above_show",
        render_show(&f, true, false)
    );
    insta::assert_snapshot!("diamond_both_merged_stale_trailer_above_sync", plan_sync(&f));
}

/// A chain of merged PRs directly on trunk is abandoned in full.
#[test]
fn merged_chain_abandons() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr_merged(1, "feat-a", "main"), gh_pr_merged(2, "feat-b", "main")],
        None,
    );
    insta::assert_snapshot!("merged_chain_abandons", plan_sync(&f));
}

/// A stacked PR merged into its (still open) parent PR's branch rather than trunk: its
/// content is not in trunk, so it must not be abandoned.
#[test]
fn merged_into_open_parent_branch_refuses_abandon() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr_merged(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("merged_into_open_parent_branch_refuses_abandon", plan_sync(&f));
}

/// Stacked PR #2 merged into #1's branch, and #1 merged into trunk. #1 is abandoned as usual,
/// but #2 is skipped: we can't tell whether it landed on `feat-a` before or after `feat-a`
/// was merged into trunk.
#[test]
fn merged_into_merged_parent_branch_refuses_abandon() {
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr_merged(1, "feat-a", "main"), gh_pr_merged(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("merged_into_merged_parent_branch_refuses_abandon", plan_sync(&f));
}

#[test]
fn closed_pr_hidden_by_default() {
    // Closed leaf PR #2 should be hidden; open PR #1 stays visible.
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr(1, "feat-a", "main"), gh_pr_closed(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("closed_pr_hidden_show", render_show(&f, false, false));
    insta::assert_snapshot!("closed_pr_hidden_log", render_log(&f, false, false));
    // With --all, closed PR is visible.
    insta::assert_snapshot!("closed_pr_visible_show", render_show(&f, true, false));
    insta::assert_snapshot!("closed_pr_visible_log", render_log(&f, true, false));
}

#[test]
fn closed_pr_with_open_child_stays_visible() {
    // Closed PR #1 has open child PR #2 — should NOT be hidden.
    let f = fixture(
        vec![
            with_remote(
                entry("b1", "chb1", &["a1"], "b\n\nPR: #2\n", &["feat-b"], false),
                "feat-b",
            ),
            with_remote(
                entry("a1", "cha1", &["trunk"], "a\n\nPR: #1\n", &["feat-a"], false),
                "feat-a",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![gh_pr_closed(1, "feat-a", "main"), gh_pr(2, "feat-b", "feat-a")],
        None,
    );
    insta::assert_snapshot!("closed_pr_with_open_child_show", render_show(&f, false, false));
    insta::assert_snapshot!("closed_pr_with_open_child_log", render_log(&f, false, false));
}

#[test]
fn foreign_pr_bookmark_collision() {
    // Another user's PR from their fork has headRefName "main" which collides
    // with our local "main" bookmark. Should be completely ignored.
    use crate::gh::PrState;
    let f = InputData {
        jj_entries: vec![
            with_remote(
                entry("c1", "ch1", &["trunk"], "our work\n\nPR: #2\n", &["feat"], false),
                "feat",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![
            // Foreign PR: someone else pushed from their fork's "main"
            GhPr {
                number: PrNum::new(1).unwrap(),
                head_ref_name: Bookmark::from("main"),
                base_ref_name: Bookmark::from("main"),
                state: PrState::Merged,
                is_draft: false,
                url: "https://github.com/test/repo/pull/1".to_owned(),
                title: "Foreign PR".to_owned(),
                merge_commit_oid: Some(CommitId::from("merge1")),
                head_repo_owner: Some(Owner::from("someone-else")),
                merge_queue: None,
            },
            gh_pr(2, "feat", "main"),
        ],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some(
            [
                (Bookmark::from("main"), [REMOTE_ORIGIN.to_owned()].into()),
                (Bookmark::from("feat"), [REMOTE_ORIGIN.to_owned()].into()),
            ]
            .into(),
        ),
        existing_merge_commits: None,
        remote_owners: [(REMOTE_ORIGIN.to_owned(), Owner::from("us"))].into(),
    };
    // Should only show our PR #2, not the foreign PR #1.
    insta::assert_snapshot!("foreign_pr_collision_show", render_show(&f, true, false));
    insta::assert_snapshot!("foreign_pr_collision_sync", plan_sync(&f));
}

#[test]
#[tracing_test::traced_test]
fn duplicate_remote_owner_warns() {
    // Two remotes pointing to the same owner should produce a warning when a PR triggers the lookup.
    use crate::gh::PrState;
    use crate::types::Remote;
    let f = InputData {
        jj_entries: vec![
            with_remote(
                entry("c1", "ch1", &["trunk"], "feat\n\nPR: #1\n", &["feat"], false),
                "feat",
            ),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        prs: vec![GhPr {
            number: PrNum::new(1).unwrap(),
            head_ref_name: Bookmark::from("feat"),
            base_ref_name: Bookmark::from("main"),
            state: PrState::Open,
            is_draft: false,
            url: "https://github.com/test/repo/pull/1".to_owned(),
            title: "PR #1".to_owned(),
            merge_commit_oid: None,
            head_repo_owner: Some(Owner::from("same-org")),
            merge_queue: None,
        }],
        default_branch: Bookmark::from("main"),
        tracked_bookmarks: Some([(Bookmark::from("feat"), [Remote::from("origin")].into())].into()),
        existing_merge_commits: None,
        remote_owners: [
            (Remote::from("origin"), Owner::from("same-org")),
            (Remote::from("upstream"), Owner::from("same-org")),
        ]
        .into(),
    };
    let prs = f.prs_map();
    let result = pr_dag::build(
        &f.jj_entries,
        &prs,
        &f.default_branch,
        f.tracked_bookmarks.as_ref(),
        &f.remote_owners,
    );
    assert!(result.is_ok());

    assert!(logs_contain("has multiple remotes, using the first"));
}

// --- Word wrapping ---

fn long_title_fixture() -> InputData {
    let mut pr = gh_pr(1, "feat", "main");
    pr.title = "This is an extremely long pull request title that will definitely exceed the width of a normal \
                terminal window"
        .to_owned();
    fixture(
        vec![
            with_remote(
                entry(
                    "c2",
                    "ch2",
                    &["c1"],
                    "a somewhat long first line of the commit description that also needs wrapping\n\nPR: #1\n",
                    &["feat"],
                    false,
                ),
                "feat",
            ),
            entry("c1", "ch1", &["c2_parent"], "first\n\nPR: #1\n", &[], false),
            entry("trunk", "chtrunk", &[], "trunk\n", &["main"], true),
        ],
        vec![pr],
        None,
    )
}

#[test]
fn show_wraps_long_pr_title() {
    let f = long_title_fixture();
    insta::assert_snapshot!(render_show_wrapped(&f, &BTreeMap::new(), false, false, Some(60)));
    // Without a terminal width, output is not wrapped.
    insta::assert_snapshot!(render_show_wrapped(&f, &BTreeMap::new(), false, false, None));
    // Too narrow to wrap sensibly: fall back to no wrapping.
    insta::assert_snapshot!(render_show_wrapped(&f, &BTreeMap::new(), false, false, Some(15)));
}

#[test]
fn log_wraps_long_description() {
    let f = long_title_fixture();
    insta::assert_snapshot!(render_log_wrapped(&f, false, false, Some(60)));
}
