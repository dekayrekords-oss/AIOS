//! Provenance metadata recorded with **every** harness run.
//!
//! Gate D requires that a failed run retains exact branch/commit/dirty-state
//! evidence. That evidence is captured once per process, embedded in the
//! per-run manifest written by [`crate::run::RunContext`], printed in the run
//! report, and written next to every preserved serial log as a `.log.meta`
//! sidecar.
//!
//! `git` is invoked read-only. `status` is called with `--no-optional-locks`
//! so probing the tree can never refresh (and therefore rewrite) the index —
//! this repository has several worktrees with uncommitted work and touching
//! shared git state is unacceptable.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// Where the probe should look for a git repository.
pub fn repo_root() -> std::path::PathBuf {
    crate::build::project_root()
}

/// The git provenance of the tree under test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitState {
    /// `git rev-parse --abbrev-ref HEAD`, or `None` outside a repository.
    pub branch: Option<String>,
    /// Full commit hash, or `None` outside a repository.
    pub commit: Option<String>,
    /// Abbreviated commit hash, or `None` outside a repository.
    pub short_commit: Option<String>,
    /// `true` when the **build inputs** differ from `commit`.
    ///
    /// Scoped to [`crate::provenance::build_input_pathspecs`] — the same list
    /// `source_digest` hashes — because the flag's only job is to answer "is
    /// this artifact built from exactly the commit it names?". It used to be a
    /// whole-tree `git status --porcelain`, which could not answer that from a
    /// worktree that keeps its own evidence: the 2026-09-24 battery read
    /// `git_dirty=1` at every stage while `source_digest` did not move over 5,
    /// 8 and 27 untracked entries (ledger section 8.2). Whole-tree dirt is one
    /// command away for anyone who wants it: `git status --porcelain`.
    pub dirty: bool,
    /// `false` when no git repository could be probed at all.
    pub available: bool,
}

impl GitState {
    /// Render the state as `key=value` lines for a manifest or sidecar.
    pub fn to_text(&self) -> String {
        format!(
            "git_branch={}\ngit_commit={}\ngit_short_commit={}\ngit_dirty={}\n",
            self.branch.as_deref().unwrap_or("unknown"),
            self.commit.as_deref().unwrap_or("unknown"),
            self.short_commit.as_deref().unwrap_or("unknown"),
            if self.dirty { "1" } else { "0" },
        )
    }

    /// Human readable one-liner, e.g. `feature/harness-ci@232d17e (dirty)`.
    pub fn describe(&self) -> String {
        if !self.available {
            return "git: unavailable".to_string();
        }
        let commit = self.short_commit.clone().unwrap_or_else(|| "?".to_string());
        let branch = self
            .branch
            .clone()
            .unwrap_or_else(|| "detached".to_string());
        if self.dirty {
            format!("{branch}@{commit} (dirty)")
        } else {
            format!("{branch}@{commit}")
        }
    }

    /// Parse the `key=value` form produced by [`GitState::to_text`].
    pub fn from_text(text: &str) -> Option<Self> {
        let mut branch = None;
        let mut commit = None;
        let mut short_commit = None;
        let mut dirty = false;

        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "git_branch" => branch = non_unknown(value),
                "git_commit" => commit = non_unknown(value),
                "git_short_commit" => short_commit = non_unknown(value),
                "git_dirty" => dirty = value == "1" || value == "true",
                _ => {}
            }
        }

        Some(Self {
            available: commit.is_some(),
            branch,
            commit,
            short_commit,
            dirty,
        })
    }
}

fn non_unknown(value: &str) -> Option<String> {
    if value.is_empty() || value == "unknown" {
        None
    } else {
        Some(value.to_string())
    }
}

/// Probe the git state of the tree under test.
///
/// The result is cached for the lifetime of the process: a harness run never
/// spans a commit, and the probe shells out to `git`.
pub fn git_state() -> &'static GitState {
    static STATE: OnceLock<GitState> = OnceLock::new();
    STATE.get_or_init(|| probe(&repo_root()))
}

/// The probe itself, kept free of ambient state so it can be tested.
pub fn probe(root: &Path) -> GitState {
    let commit = git(root, &["rev-parse", "HEAD"]);
    let Some(commit) = commit.filter(|c| !c.is_empty()) else {
        return GitState::default();
    };

    GitState {
        branch: git(root, &["rev-parse", "--abbrev-ref", "HEAD"]),
        short_commit: git(root, &["rev-parse", "--short", "HEAD"]),
        commit: Some(commit),
        dirty: git(root, &status_args())
            .map(|out| !out.trim().is_empty())
            .unwrap_or(false),
        available: true,
    }
}

/// `git status` arguments that limit the probe to the build inputs.
///
/// `--` then separates flags from pathspecs; with no pathspec at all git would
/// fall back to the whole-tree meaning this stamp no longer has.
fn status_args() -> Vec<&'static str> {
    let mut args = vec!["--no-optional-locks", "status", "--porcelain", "--"];
    args.extend(crate::provenance::build_input_pathspecs());
    args
}

/// Run `git <args>` in `root`, returning `None` on any failure.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
git_branch=feature/harness-ci
git_commit=232d17eaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
git_short_commit=232d17e
git_dirty=1
";

    #[test]
    fn text_round_trips() {
        let state = GitState::from_text(SAMPLE).expect("parse");
        assert_eq!(state.branch.as_deref(), Some("feature/harness-ci"));
        assert_eq!(state.short_commit.as_deref(), Some("232d17e"));
        assert!(state.dirty);
        assert!(state.available);
        assert_eq!(
            state,
            GitState::from_text(&state.to_text()).expect("reparse")
        );
    }

    #[test]
    fn clean_state_round_trips() {
        let state = GitState {
            branch: Some("main".to_string()),
            commit: Some("a".repeat(40)),
            short_commit: Some("abcdef1".to_string()),
            dirty: false,
            available: true,
        };
        let text = state.to_text();
        assert!(text.contains("git_dirty=0"));
        assert_eq!(state, GitState::from_text(&text).expect("reparse"));
        assert_eq!(state.describe(), "main@abcdef1");
    }

    #[test]
    fn dirty_is_marked_in_the_description() {
        let state = GitState {
            branch: Some("main".to_string()),
            commit: Some("a".repeat(40)),
            short_commit: Some("abcdef1".to_string()),
            dirty: true,
            available: true,
        };
        assert_eq!(state.describe(), "main@abcdef1 (dirty)");
    }

    #[test]
    fn missing_git_is_represented_not_panicking() {
        let state = GitState::default();
        assert!(!state.available);
        assert_eq!(state.describe(), "git: unavailable");
        assert!(state.to_text().contains("git_commit=unknown"));
        assert!(
            !GitState::from_text(&state.to_text())
                .expect("parse")
                .available
        );
    }

    #[test]
    fn unknown_values_parse_back_to_none() {
        let state = GitState::from_text("git_branch=unknown\ngit_commit=unknown\n").unwrap();
        assert_eq!(state.branch, None);
        assert_eq!(state.commit, None);
        assert!(!state.available);
    }

    #[test]
    fn probe_of_a_non_repository_is_unavailable() {
        // `/` is not a git repository on any supported host.
        let state = probe(Path::new("/"));
        assert!(
            !state.available,
            "expected no git repository at /, got {state:?}"
        );
    }

    #[test]
    fn probe_of_the_real_tree_finds_a_commit() {
        let state = git_state();
        assert!(
            state.available,
            "no git state for {}",
            repo_root().display()
        );
        let commit = state.commit.as_deref().unwrap_or_default();
        assert!(
            commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()),
            "unexpected commit: {commit:?}"
        );
        assert!(state.short_commit.is_some());
    }

    #[test]
    fn describe_is_stable_across_calls() {
        assert_eq!(git_state().describe(), git_state().describe());
    }

    /// The stamp and the digest must watch the same set, in both directions.
    ///
    /// Written as a pair of assertions per step rather than one, because the
    /// defect this pins was the two disagreeing: an untracked evidence file
    /// moved the stamp and not the digest, and a source edit moves both.
    #[test]
    fn dirty_stamp_watches_exactly_what_the_digest_hashes() {
        let root = temp_tree("dirty-scope");
        write(&root, "kernel/src/lib.rs", b"pub fn k() {}\n");
        write(&root, "Cargo.toml", b"[workspace]\n");
        write(&root, "docs/LEDGER.md", b"# ledger\n");
        write(&root, ".gitignore", b"**/target\n");
        commit_tree(&root);

        let committed = probe(&root);
        assert!(committed.available, "probe found no repository");
        assert!(!committed.dirty, "a freshly committed tree reads clean");
        let base = crate::provenance::source_digest(&root).expect("digest");

        // (1) the lane's own evidence: outside both, so neither moves.
        let with_evidence = {
            write(&root, "artifacts/lane-run/evidence.log", b"verdict=PASS\n");
            crate::provenance::source_digest(&root).expect("digest")
        };
        assert_eq!(with_evidence, base, "evidence must not enter the digest");
        assert!(
            !probe(&root).dirty,
            "untracked evidence under artifacts/ is not build-input dirt"
        );

        // (2) a tracked file the artifact is not built from: same reading.
        write(&root, "docs/LEDGER.md", b"# ledger, rewritten\n");
        assert_eq!(
            crate::provenance::source_digest(&root).expect("digest"),
            base,
            "docs/ must not enter the digest"
        );
        assert!(
            !probe(&root).dirty,
            "docs/ is not a build input, so it must not stamp the tree dirty"
        );

        // (3) untracked *inside* a build input: the digest walk sees it (it
        // walks directories, not the index), so the stamp has to as well.
        write(&root, "kernel/src/extra.rs", b"pub fn e() {}\n");
        assert_ne!(
            crate::provenance::source_digest(&root).expect("digest"),
            base,
            "a new source file must move the digest"
        );
        assert!(
            probe(&root).dirty,
            "a new source file must stamp the tree dirty -- that coupling is the point"
        );

        // (4) the same, under a *multi-segment* build input: the pathspec has
        // to watch the subtree, not a first component named `drivers`.
        write(
            &root,
            "drivers/virtio-block/src/extra.rs",
            b"pub fn e() {}\n",
        );
        assert!(
            probe(&root).dirty,
            "a nested build input must stamp the tree dirty"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// A new digest input must be a watched pathspec too.
    ///
    /// `collect_source_files` on a real tree only proves the list is
    /// *consistent* for the directories that exist; this proves it for the
    /// consts, which is the half that fails silently when somebody adds
    /// `storage/nfs` to one list and not the other.
    #[test]
    fn every_digest_input_is_a_dirty_pathspec() {
        let specs = crate::provenance::build_input_pathspecs();
        assert_eq!(
            specs.len(),
            crate::provenance::BUILD_INPUT_DIRS.len() + crate::provenance::BUILD_INPUT_FILES.len(),
            "the pathspec list must be exactly the digest inputs, neither more nor less"
        );
        for entry in crate::provenance::BUILD_INPUT_DIRS
            .iter()
            .chain(crate::provenance::BUILD_INPUT_FILES.iter())
        {
            assert!(specs.contains(entry), "{entry} is hashed but not watched");
        }
        // A hashed file belongs to a pathspec when its relpath *starts* with
        // that pathspec, not merely when its first component matches: the
        // multi-segment build inputs (`drivers/virtio-block`, `storage/*`,
        // `tools/mkdisk`) are hashed under their whole prefix, and a `git
        // status` pathspec watches them by the same prefix relation.
        for (rel, _) in crate::provenance::collect_source_files(&repo_root()).expect("walk") {
            assert!(
                specs
                    .iter()
                    .any(|spec| rel == *spec || rel.starts_with(&format!("{spec}/"))),
                "{rel} is hashed by source_digest but outside the dirty stamp's pathspecs"
            );
        }
    }

    // -- fixture helpers, the same shape provenance.rs's identity tests use --

    fn temp_tree(name: &str) -> std::path::PathBuf {
        let dir = crate::run::temp_base().join(format!(
            "aios-metadata-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create tree");
        dir
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        std::fs::write(path, bytes).expect("write");
    }

    fn git_cmd(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_tree(root: &Path) {
        git_cmd(root, &["init", "-q"]);
        git_cmd(root, &["config", "user.email", "t@t"]);
        git_cmd(root, &["config", "user.name", "t"]);
        git_cmd(root, &["config", "commit.gpgsign", "false"]);
        git_cmd(root, &["add", "-A"]);
        git_cmd(root, &["commit", "-q", "-m", "c1"]);
    }
}
