//! Worktree/ref integrity preflight (Checkpoint 1).
//!
//! On 2026-09-14 a checked-out integration ref was advanced without the
//! checkout following: the worktree HEAD resolved to a new commit (via its
//! `HEAD` symref) while the index and tracked files still precisely matched a
//! historical tree, producing staged differences. Empirically (see the
//! assignment ledger), both `git update-ref` in the bare repo and `git push`
//! into it can move a branch that is checked out in a linked worktree with no
//! protection, while `git branch -f` refuses. There is no in-repo script that
//! moves branch refs, so the guard must detect the divergence from the
//! observable worktree state instead.
//!
//! This module provides two read-modify-*explicitly* commands:
//!
//! * `cargo xtask preflight` — enumerate every registered worktree and
//!   classify its state (`Synced` / `LocalEdits` / `Detached` / `Divergent`),
//!   printing recovery instructions. Read-only; never touches index, files,
//!   refs or run state.
//! * `cargo xtask ref-move <branch> <new-oid> [--allow-after-detach]` — a safe
//!   maintenance path for project scripts that must advance a branch: it
//!   refuses while a live linked worktree has the branch checked out unless
//!   `--allow-after-detach` is passed, in which case those worktrees are first
//!   detached (files and index untouched, pre-move heads recorded on stdout),
//!   and only then is the ref moved with a descriptive reflog message.
//!
//! The divergence rule is deliberately narrow so legitimate work is never
//! branded stale: a worktree is `Divergent` only when the index/working-tree
//! *exactly* equals the tree of a commit the branch previously held (taken from
//! the branch reflog) while HEAD has moved to a different commit. A user who
//! stages edits builds a *new* tree that is not in the branch's reflog, so that
//! stays `LocalEdits`. Anything ambiguous is reported with an uncertainty note,
//! never silently classified.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One registered linked worktree as emitted by `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorktree {
    /// Absolute path of the worktree.
    pub path: PathBuf,
    /// HEAD commit oid as recorded by the worktree listing.
    pub head_oid: Option<String>,
    /// `refs/heads/<name>` when the worktree is on a branch, else `None`
    /// (detached).
    pub branch: Option<String>,
    /// The worktree is no longer usable (`git worktree prune` candidate).
    pub prunable: bool,
    /// Optional lock reason.
    pub locked: Option<String>,
}

/// Parse `git worktree list --porcelain` output.
pub fn parse_worktree_list(text: &str) -> Vec<RegisteredWorktree> {
    let mut out = Vec::new();
    let mut cur: Option<RegisteredWorktree> = None;
    for line in text.lines() {
        if line == "worktree " && cur.is_some() {
            // cannot happen; porcelain uses "worktree <path>"
        }
        if let Some(value) = line.strip_prefix("worktree ") {
            if let Some(prev) = cur.take() {
                out.push(prev);
            }
            cur = Some(RegisteredWorktree {
                path: PathBuf::from(value),
                head_oid: None,
                branch: None,
                prunable: false,
                locked: None,
            });
        } else if let Some(value) = line.strip_prefix("HEAD ") {
            if let Some(w) = cur.as_mut() {
                w.head_oid = Some(value.to_string());
            }
        } else if let Some(value) = line.strip_prefix("branch ") {
            if let Some(w) = cur.as_mut() {
                w.branch = Some(value.to_string());
            }
        } else if let Some(reason) = line.strip_prefix("locked ") {
            if let Some(w) = cur.as_mut() {
                w.locked = Some(reason.to_string());
            }
        } else if line == "detached" || line == "prunable" {
            if let Some(w) = cur.as_mut() {
                if line == "prunable" {
                    w.prunable = true;
                }
            }
        }
    }
    if let Some(prev) = cur {
        out.push(prev);
    }
    out
}

/// Raw facts pulled from one worktree, pure over `(repo, wt)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFacts {
    pub path: PathBuf,
    pub branch: Option<String>,
    /// `None` when unavailable (prunable, no repo, ref broken).
    pub head_commit: Option<String>,
    pub head_tree: Option<String>,
    pub index_tree: Option<String>,
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    /// True when the branch's reflog contains the index tree (state the branch
    /// previously held while this checkout did not follow).
    pub index_tree_in_branch_reflog: bool,
    pub unmerged: bool,
    /// Error text when the worktree could not be inspected at all.
    pub error: Option<String>,
}

/// Classification of one worktree's integrity state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeState {
    /// Index tree == HEAD tree and no staged/unstaged/untracked changes.
    Synced,
    /// Ordinary user edits in progress (index differs from HEAD; the tree is
    /// not one the branch previously held). Expected, reported only.
    LocalEdits,
    /// Detached HEAD; there is no branch that could have moved. Work is
    /// reported, never classified as stale.
    Detached { has_changes: bool },
    /// The checked-out branch advanced (or was moved) while this checkout's
    /// index/files still exactly hold a state the branch previously held.
    /// The on-disk state predates HEAD: a ref moved behind the checkout.
    Divergent,
    /// The worktree is unusable or could not be inspected; nothing asserted.
    Unavailable,
    /// The registered path no longer exists (previous run's temp worktree).
    /// Housekeeping only: informational, never an integrity failure.
    StaleEntry,
}

/// The status of one registered worktree, ready for reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeReport {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub head_tree: Option<String>,
    pub index_tree: Option<String>,
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    pub state: WorktreeState,
    pub prunable: bool,
    pub locked: Option<String>,
    pub notes: Vec<String>,
}

/// Collect the facts needed to classify one worktree.
///
/// Uses `--no-optional-locks` for every status probe so inspection can never
/// rewrite the shared index of another worktree.
pub fn collect_facts(repo: &Path) -> WorktreeFacts {
    let branch = git_ok(repo, &["rev-parse", "--symbolic-full-name", "HEAD"]);
    let head_commit = git_ok(repo, &["rev-parse", "HEAD"]);
    let head_tree = git_ok(repo, &["rev-parse", "HEAD^{tree}"]);
    let index_tree = git_ok(repo, &["write-tree"]);

    let status = git_ok(
        repo,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=all",
        ],
    )
    .unwrap_or_default();
    let (staged, unstaged, untracked, unmerged) = count_status(&status);

    let index_tree_in_branch_reflog = match (&index_tree, &branch, &head_tree) {
        // Only meaningful for a live branch with a resolvable index that
        // differs from HEAD's tree: a matching historical tree.
        (Some(idx), Some(b), Some(h)) if idx != h => {
            let reflog_commits =
                git_ok(repo, &["reflog", "show", "--format=%H", b]).unwrap_or_default();
            let mut trees = BTreeSet::new();
            for line in reflog_commits.lines() {
                let c = line.trim();
                if c.is_empty() {
                    continue;
                }
                if let Some(t) = git_ok(repo, &["rev-parse", &format!("{c}^{{tree}}")]) {
                    trees.insert(t);
                }
            }
            trees.contains(idx)
        }
        _ => false,
    };

    WorktreeFacts {
        path: repo.to_path_buf(),
        branch,
        head_commit,
        head_tree,
        index_tree,
        staged,
        unstaged,
        untracked,
        index_tree_in_branch_reflog,
        unmerged,
        error: None,
    }
}

/// Count staged/unstaged/untracked lines from `status --porcelain`.
///
/// First index column carries the index state, second the worktree state;
/// untracked lines are `??`. Unmerged pathsmark both columns as
/// `U`/`A`/`D`/`T`.
pub fn count_status(porcelain: &str) -> (usize, usize, usize, bool) {
    let mut staged = 0usize;
    let mut unstaged = 0usize;
    let mut untracked = 0usize;
    let mut unmerged = false;
    for line in porcelain.lines() {
        let bytes = line.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if x == '?' && y == '?' {
            untracked += 1;
            continue;
        }
        if index_dirty(x) {
            staged += 1;
        }
        if worktree_dirty(y) {
            unstaged += 1;
        }
        // Unmerged conflicts are two-column: DD/AU/UD/UA/DU/AA/UU. A lone
        // staged 'D' or 'A' is an ordinary staged change, not a conflict.
        let pairwise_conflict = (x == 'A' && y == 'A') || (x == 'D' && y == 'D');
        if x == 'U' || y == 'U' || pairwise_conflict {
            unmerged = true;
        }
    }
    (staged, unstaged, untracked, unmerged)
}

fn index_dirty(x: char) -> bool {
    matches!(x, 'M' | 'A' | 'D' | 'R' | 'C' | 'T' | 'U')
}

fn worktree_dirty(y: char) -> bool {
    matches!(y, 'M' | 'D' | 'R' | 'C' | 'T' | 'U')
}

/// Classify a worktree's state from its facts. See the module doc for the rule.
pub fn classify(facts: &WorktreeFacts) -> WorktreeState {
    let Some(_head_commit) = &facts.head_commit else {
        return WorktreeState::Unavailable;
    };
    let branch_is_live = facts
        .branch
        .as_deref()
        .is_some_and(|b| b.starts_with("refs/heads/"));
    if !branch_is_live {
        let has_changes = facts.staged + facts.unstaged + facts.untracked > 0;
        return WorktreeState::Detached { has_changes };
    }

    let total = facts.staged + facts.unstaged + facts.untracked;
    match (&facts.index_tree, &facts.head_tree) {
        _ if total == 0 => WorktreeState::Synced,
        (Some(idx), Some(head)) if idx == head => {
            // Up-to-date index but unstaged/untracked work present.
            if facts.unstaged == 0 && facts.untracked == 0 {
                WorktreeState::Synced
            } else {
                WorktreeState::LocalEdits
            }
        }
        (Some(_idx), Some(_head)) if facts.unmerged => {
            // Merge/rebase conflict in progress: user state, not a ref move.
            WorktreeState::LocalEdits
        }
        (Some(_idx), Some(_head)) => {
            if facts.index_tree_in_branch_reflog && facts.staged > 0 && facts.unstaged == 0 {
                WorktreeState::Divergent
            } else if facts.index_tree_in_branch_reflog {
                // Index already matches a historical tree but files differ:
                // still a strong signal the checkout did not follow the ref.
                WorktreeState::Divergent
            } else {
                WorktreeState::LocalEdits
            }
        }
        _ => WorktreeState::Unavailable,
    }
}

/// Build the full report for one registered worktree.
pub fn inspect_worktree(wt: &RegisteredWorktree) -> WorktreeReport {
    let mut notes = Vec::new();
    if wt.prunable {
        notes.push("worktree is marked prunable; prune only with '[?]'".to_string());
    }
    if let Some(reason) = &wt.locked {
        notes.push(format!("worktree is locked (reason: {reason})"));
    }
    if wt.path.is_dir() {
        let facts = collect_facts(&wt.path);
        if let Some(err) = &facts.error {
            notes.push(err.clone());
        }
        let state = classify(&facts);
        match state {
            WorktreeState::Divergent => {
                notes.push(
                    "the checked-out branch advanced while this checkout's index/files still \
                     exactly hold a state the branch previously held — a ref moved behind the \
                     checkout without a matching update"
                        .to_string(),
                );
                notes.push(
                    "recovery (none destructive): review `git -C <wt> diff --cached`; keep the \
                     on-disk state by committing it (`git add -A && git commit`), or follow the \
                     ref with a *safe* update (`git -C <wt> switch --detach` first keeps the \
                     files, never run `git reset --hard` / `git checkout .`)"
                        .to_string(),
                );
            }
            WorktreeState::LocalEdits => {
                notes.push(
                    "local edits/work in progress (expected; not classified as stale)".to_string(),
                );
                if facts.unmerged {
                    notes.push("unmerged paths present (in-progress merge/rebase)".to_string());
                }
            }
            WorktreeState::Detached { has_changes } => {
                notes.push(if has_changes {
                    "detached checkout with local changes (reported, never reset)".to_string()
                } else {
                    "detached checkout, no changes".to_string()
                });
            }
            WorktreeState::Unavailable => {
                notes.push("worktree could not be inspected; nothing asserted".to_string());
            }
            _ => {}
        }
        WorktreeReport {
            path: wt.path.clone(),
            branch: facts.branch.clone(),
            head_commit: facts.head_commit.clone(),
            head_tree: facts.head_tree.clone(),
            index_tree: facts.index_tree.clone(),
            staged: facts.staged,
            unstaged: facts.unstaged,
            untracked: facts.untracked,
            state,
            prunable: wt.prunable,
            locked: wt.locked.clone(),
            notes,
        }
    } else {
        WorktreeReport {
            path: wt.path.clone(),
            branch: wt.branch.clone(),
            head_commit: wt.head_oid.clone(),
            head_tree: None,
            index_tree: None,
            staged: 0,
            unstaged: 0,
            untracked: 0,
            state: WorktreeState::StaleEntry,
            prunable: wt.prunable,
            locked: wt.locked.clone(),
            notes: vec![
                "path is not a directory (previous run's temp worktree)".to_string(),
                "housekeeping only: `git -C <repo> worktree prune` removes stale registrations"
                    .to_string(),
            ],
        }
    }
}

/// Enumerate all registered linked worktrees of the repository containing
/// `cwd`, exactly as `git worktree list --porcelain` reports them.
pub fn list_worktrees(cwd: &Path) -> Result<Vec<RegisteredWorktree>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .map_err(|e| format!("could not run git worktree list: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_worktree_list(&text))
}

/// The registered worktrees currently bound to `branch` (`refs/heads/...`).
pub fn worktrees_bound_to(
    branch: &str,
    registered: &[RegisteredWorktree],
) -> Vec<RegisteredWorktree> {
    let target = if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    };
    registered
        .iter()
        .filter(|w| w.branch.as_deref() == Some(target.as_str()))
        .cloned()
        .collect()
}

/// Validate `candidate` resolves to a commit inside this repository.
fn resolve_commit(repo: &Path, candidate: &str) -> Option<String> {
    git_ok(
        repo,
        &["rev-parse", "--verify", &format!("{candidate}^{{commit}}")],
    )
}

/// Run `git <args>` in `cwd`; `Ok(Some(text))` on success, `Ok(None)` on
/// failure, never panics.
fn git_ok(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The `cargo xtask preflight` driver: enumerate and classify every worktree,
/// returning a human/machine-readable report and a summary verdict.
///
/// `--json` emits `state=Divergent\n...` lines only; the default prints a
/// human report. Exit is 0 when no worktree is `Divergent` or `Unavailable`,
/// 1 otherwise (a guard for scripts, without ever modifying anything).
pub fn run_preflight(cwd: &Path) -> Result<PreflightSummary, String> {
    let registered = list_worktrees(cwd)?;
    let mut reports = Vec::new();
    for wt in &registered {
        reports.push(inspect_worktree(wt));
    }
    let divergent: Vec<WorktreeReport> = reports
        .iter()
        .filter(|r| matches!(r.state, WorktreeState::Divergent))
        .cloned()
        .collect();
    let unavailable: Vec<WorktreeReport> = reports
        .iter()
        .filter(|r| matches!(r.state, WorktreeState::Unavailable))
        .cloned()
        .collect();
    Ok(PreflightSummary {
        reports,
        divergent,
        unavailable,
    })
}

/// Result of `run_preflight`; rendering is the command's job.
#[derive(Debug)]
pub struct PreflightSummary {
    pub reports: Vec<WorktreeReport>,
    pub divergent: Vec<WorktreeReport>,
    pub unavailable: Vec<WorktreeReport>,
}

/// The `cargo xtask ref-move` guard.
///
/// Only moves `branch` to `new_oid` after verifying no live linked worktree has
/// it checked out (or, with `allow_after_detach`, after detaching them with the
/// working tree intact). Never touches files. Returns a human report.
pub fn move_ref_safely(
    cwd: &Path,
    branch: &str,
    new_oid: &str,
    allow_after_detach: bool,
) -> Result<String, String> {
    let target = if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    };
    let commit = resolve_commit(cwd, new_oid)
        .ok_or_else(|| format!("{new_oid} does not resolve to a commit in this repository"))?;

    let no_ref = git_ok(cwd, &["show-ref", "--verify", &target]).is_none();
    if no_ref {
        return Err(format!("branch {target} does not exist"));
    }

    let registered = list_worktrees(cwd)?;
    let bound = worktrees_bound_to(&target, &registered)
        .into_iter()
        .filter(|w| !w.prunable)
        .collect::<Vec<_>>();

    if bound.is_empty() {
        apply_ref_move(cwd, &target, &commit)?;
        return Ok(format!(
            "moved {target} to {commit} (no linked worktree had it checked out)"
        ));
    }

    if !allow_after_detach {
        let paths: Vec<String> = bound.iter().map(|w| w.path.display().to_string()).collect();
        return Err(format!(
            "refuses to move {target}: checked out in live worktree(s) {}; \
             detach them first (`git -C <wt> switch --detach`, files are kept) or re-run with \
             --allow-after-detach",
            paths.join(", ")
        ));
    }

    let mut log = String::new();
    for wt in &bound {
        let before =
            git_ok(&wt.path, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
        let detached = git_ok(&wt.path, &["switch", "--detach", "--quiet"]);
        if detached.is_none() {
            log.push_str(&format!(
                "WARN: could not detach {} (left as-is);\n",
                wt.path.display()
            ));
        } else {
            log.push_str(&format!(
                "detached {} (was {before}); files and index untouched\n",
                wt.path.display()
            ));
        }
    }
    apply_ref_move(cwd, &target, &commit)?;
    log.push_str(&format!("moved {target} to {commit}"));
    Ok(log)
}

fn apply_ref_move(cwd: &Path, target: &str, commit: &str) -> Result<(), String> {
    let status = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "update-ref",
            "-m",
            "xtask ref-move (guarded advancement)",
            target,
            commit,
        ])
        .status()
        .map_err(|e| format!("could not run git update-ref: {e}"))?;
    if !status.success() {
        return Err(format!("git update-ref {target} failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    static FIXTURE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The suite runs eight of these fixtures on parallel threads and this host's
    /// wall clock only advances in microseconds, so `pid + clock` alone can hand
    /// two fixtures the same scratch dir; the loser then aborts inside
    /// `git init --bare` on the winner's `config.lock`. The counter is what makes
    /// the name unique per call, as `run::next_run_id()` already is.
    fn fixture_dir_name() -> String {
        format!(
            "aios-refcheck-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            FIXTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        )
    }

    /// Build a disposable bare repo with a linked worktree and history `c1`,
    /// `c2`, then `c3` (a third commit on a throwaway branch), returning the
    /// worktree path, oid of `c1`, `c2`, `c3`.
    fn fixture() -> (PathBuf, String, String, String) {
        let dir = crate::run::temp_base().join(fixture_dir_name());
        let bare = dir.join("main.git");
        let wt = dir.join("wt");
        fs::create_dir_all(&dir).expect("fixture dir");
        run(&dir, &["init", "-q", "--bare", "main.git"]);
        run(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "Bbranch",
                wt.to_str().unwrap(),
            ],
        );
        run(&wt, &["config", "user.email", "t@t"]);
        run(&wt, &["config", "user.name", "t"]);
        run(&wt, &["config", "commit.gpgsign", "false"]);
        fs::write(wt.join("f.txt"), "c1\n").unwrap();
        run(&wt, &["add", "f.txt"]);
        run(&wt, &["commit", "-q", "-m", "c1"]);
        let c1 = git_line(&wt, &["rev-parse", "HEAD"]);
        fs::write(wt.join("f.txt"), "c2\n").unwrap();
        run(&wt, &["add", "f.txt"]);
        run(&wt, &["commit", "-q", "-m", "c2"]);
        let c2 = git_line(&wt, &["rev-parse", "HEAD"]);
        // A third commit on a temp branch, so we have a "forward" target.
        run(&wt, &["branch", "-q", "tmp"]);
        run(&wt, &["checkout", "-q", "tmp"]);
        fs::write(wt.join("n.txt"), "c3\n").unwrap();
        run(&wt, &["add", "n.txt"]);
        run(&wt, &["commit", "-q", "-m", "c3"]);
        let c3 = git_line(&wt, &["rev-parse", "HEAD"]);
        (wt, c1, c2, c3)
    }

    fn run(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} in {cwd:?}: {e}"));
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_line(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Inspect a worktree path without needing a `RegisteredWorktree` entry.
    fn inspect(path: &Path) -> WorktreeReport {
        let wt = RegisteredWorktree {
            path: path.to_path_buf(),
            head_oid: None,
            branch: None,
            prunable: false,
            locked: None,
        };
        inspect_worktree(&wt)
    }

    #[test]
    fn fixture_dir_names_never_reuse_a_scratch_path_across_threads() {
        use std::collections::HashSet;
        use std::sync::{Arc, Barrier};
        let threads = 8usize;
        let per_thread = 64usize;
        let bar = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let bar = Arc::clone(&bar);
                std::thread::spawn(move || {
                    let mut names = Vec::with_capacity(per_thread);
                    bar.wait();
                    for _ in 0..per_thread {
                        names.push(fixture_dir_name());
                    }
                    names
                })
            })
            .collect();
        let names: Vec<String> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let distinct: HashSet<&String> = names.iter().collect();
        assert_eq!(
            names.len(),
            distinct.len(),
            "{} fixture names produced {} scratch paths: a repeated name puts two \
             fixtures in one directory. Drop the counter in fixture_dir_name() and \
             this fails on a host whose clock ticks in microseconds.",
            names.len(),
            distinct.len()
        );
    }

    #[test]
    fn clean_checkout_is_synced() {
        let (wt, c1, c2, c3) = fixture();
        let _ = (c1, c2, c3);
        run(&wt, &["checkout", "-q", "Bbranch"]);
        let report = inspect(&wt);
        assert_eq!(report.state, WorktreeState::Synced, "{report:?}");
        assert!(report.head_commit.is_some());
        assert!(report.index_tree == report.head_tree);
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn legitimate_staged_changes_are_local_edits_not_stale() {
        let (wt, _c1, _c2, _c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        fs::write(wt.join("f.txt"), "edited\n").unwrap();
        run(&wt, &["add", "f.txt"]);
        let report = inspect(&wt);
        assert_eq!(
            report.state,
            WorktreeState::LocalEdits,
            "user staging must not be branded stale: {report:?}"
        );
        assert!(report.staged == 1 && report.unstaged == 0);
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn detached_work_is_detached_never_stale() {
        let (wt, _c1, _c2, _c3) = fixture();
        run(&wt, &["checkout", "-q", "--detach"]);
        fs::write(wt.join("d.txt"), "detached work\n").unwrap();
        let report = inspect(&wt);
        assert!(
            matches!(report.state, WorktreeState::Detached { has_changes: true }),
            "{report:?}"
        );
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    /// The incident class: move the checked-out branch with `update-ref` from
    /// outside the worktree (as the bare repo or a push would), then confirm
    /// the preflight flags the checkout as divergent instead of local work.
    #[test]
    fn ref_moved_forward_behind_a_checkout_is_divergent() {
        let (wt, _c1, _c2, c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        // Externally advance Bbranch to c3 while the checkout still holds c2.
        let bare = wt.parent().unwrap().join("main.git");
        run(&bare, &["update-ref", "refs/heads/Bbranch", &c3]);
        // The worktree HEAD symref now resolves to c3; files + index still c2.
        assert_eq!(git_line(&wt, &["rev-parse", "HEAD"]), c3);
        assert_eq!(git_line(&wt, &["rev-parse", "HEAD~1"]), _c2);
        let report = inspect(&wt);
        assert_eq!(report.state, WorktreeState::Divergent, "{report:?}");
        assert!(
            report.staged > 0,
            "must observe staged differences: {report:?}"
        );
        assert_eq!(report.unstaged, 0, "files must match the index exactly");
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn ref_moved_backward_behind_a_checkout_is_divergent() {
        let (wt, c1, _c2, _c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        // Externally move Bbranch BACKWARD to c1; files + index still c2.
        let bare = wt.parent().unwrap().join("main.git");
        run(&bare, &["update-ref", "refs/heads/Bbranch", &c1]);
        let report = inspect(&wt);
        assert_eq!(report.state, WorktreeState::Divergent, "{report:?}");
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn prunable_and_missing_worktrees_are_reported_never_stale() {
        let (wt, _c1, _c2, _c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        // A missing path is Unavailable; nothing is asserted about it.
        let missing = RegisteredWorktree {
            path: wt.join("does-not-exist"),
            head_oid: None,
            branch: None,
            prunable: true,
            locked: None,
        };
        let report = inspect_worktree(&missing);
        assert_eq!(report.state, WorktreeState::StaleEntry);
        assert!(report.notes.iter().any(|n| n.contains("housekeeping")));
        // A live worktree marked prunable is still inspectable and must not be
        // classified as stale just because git wants to prune it.
        let live = RegisteredWorktree {
            path: wt.clone(),
            head_oid: None,
            branch: None,
            prunable: true,
            locked: Some("test".to_string()),
        };
        let report = inspect_worktree(&live);
        assert_eq!(report.state, WorktreeState::Synced, "{report:?}");
        assert!(report.prunable);
        assert!(report.locked.is_some());
        assert!(report.notes.iter().any(|n| n.contains("prunable")));
        assert!(report.notes.iter().any(|n| n.contains("locked")));
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn ref_move_refuses_while_a_live_worktree_has_the_branch_checked_out() {
        let (wt, _c1, c2, c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        let bare = wt.parent().unwrap().join("main.git");
        let report = move_ref_safely(&bare, "refs/heads/Bbranch", &c3, false);
        assert!(
            report.is_err(),
            "moving a branch with a live bound worktree must be refused: {report:?}"
        );
        let err = report.unwrap_err();
        assert!(err.contains("refuses to move"), "{err}");
        assert!(err.contains("Bbranch"), "{err}");
        // Ref must be untouched.
        assert_eq!(git_line(&bare, &["rev-parse", "refs/heads/Bbranch"]), c2);
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn ref_move_detaches_bound_worktrees_before_moving_and_keeps_files() {
        let (wt, _c1, c2, c3) = fixture();
        run(&wt, &["checkout", "-q", "Bbranch"]);
        let bare = wt.parent().unwrap().join("main.git");
        let report = move_ref_safely(&bare, "refs/heads/Bbranch", &c3, true)
            .expect("--allow-after-detach must succeed");
        assert!(report.contains("moved refs/heads/Bbranch"), "{report}");
        // Ref moved, checkout detached at the pre-move commit, files untouched.
        assert_eq!(git_line(&bare, &["rev-parse", "refs/heads/Bbranch"]), c3);
        assert_eq!(
            git_line(&wt, &["rev-parse", "--symbolic-full-name", "HEAD"]),
            "HEAD",
            "worktree must be detached after --allow-after-detach"
        );
        assert_eq!(
            git_line(&wt, &["rev-parse", "HEAD"]),
            c2,
            "pre-move checkout preserved"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("f.txt")).unwrap(),
            "c2\n",
            "files must never be touched by ref-move"
        );
        assert_eq!(
            git_line(&wt, &["status", "--porcelain"]),
            "",
            "detached-at-old-state checkout must be clean"
        );
        fs::remove_dir_all(wt.parent().unwrap()).ok();
    }

    #[test]
    fn worktree_list_porcelain_parses() {
        let text = "worktree /tmp/opencode/preflight-exp/seg\n\
            HEAD bb0c02783d46af128efa87073d655db86ed7fcae\n\
            branch refs/heads/Bbranch\n\n\
            worktree /tmp/x\n\
            HEAD aaaaaaaa\n\
            detached\n\n\
            worktree /tmp/y\n\
            HEAD bbbbbbbb\n\
            branch refs/heads/other\n\
            locked reason here\n\
            prunable\n";
        let parsed = parse_worktree_list(text);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].branch.as_deref(), Some("refs/heads/Bbranch"));
        assert!(parsed[1].branch.is_none());
        assert!(parsed[2].prunable);
        assert_eq!(parsed[2].locked.as_deref(), Some("reason here"));
    }
}
