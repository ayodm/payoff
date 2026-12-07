//! Retention scoring via libgit2.
//!
//! The model: a session's value is proxied by how much of its diff still
//! exists in HEAD. For each file the session modified, we blame the file at
//! HEAD and count lines whose final-touching commit is the session's range
//! of commits. Lines a later commit has touched count as "not retained" — that's
//! the signal we want (further edits to the same line means the code didn't
//! land cleanly).
//!
//! Merge-commit handling: when sha_after is a merge commit (GitHub PR merge),
//! git blame never attributes lines to the merge commit itself — it uses the
//! actual content commits within the merge. We therefore walk sha_before..sha_after
//! and check against the full set of commit OIDs in that range. This correctly
//! handles both direct commits and PR-merged branches.
//!
//! Failure modes are surfaced explicitly via `RetentionOutcome` rather than
//! collapsed into a single number, so the report can distinguish "wasted" from
//! "unmeasurable" from "rebased away."

use crate::model::{RetentionOutcome, SessionRecord};
use anyhow::Result;
use git2::{BlameOptions, DiffOptions, Oid, Repository};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::model::{FileDiff, WastePinpoint};
use std::path::PathBuf;

pub fn score(session: &SessionRecord) -> Result<RetentionOutcome> {
    let cwd = Path::new(&session.cwd);
    let repo = match Repository::discover(cwd) {
        Ok(r) => r,
        Err(_) => return Ok(RetentionOutcome::NonGit),
    };

    let sha_after = match &session.git_sha_after {
        Some(s) => s,
        None => return Ok(RetentionOutcome::NoChanges),
    };

    // Session ended without a commit — sha_before == sha_after, no history to
    // score against. Uncommitted working-tree changes aren't retention-trackable.
    if Some(sha_after) == session.git_sha_before.as_ref() {
        return Ok(RetentionOutcome::NoChanges);
    }

    let after_oid = match Oid::from_str(sha_after) {
        Ok(o) => o,
        Err(_) => return Ok(RetentionOutcome::Rebased),
    };

    // Is sha_after still reachable from HEAD? If a rebase/squash dropped it,
    // we can't measure retention via blame.
    let head_oid = match repo.head().and_then(|r| r.peel_to_commit()) {
        Ok(c) => c.id(),
        Err(_) => return Ok(RetentionOutcome::NonGit),
    };
    if head_oid != after_oid {
        let reachable = repo
            .graph_descendant_of(head_oid, after_oid)
            .unwrap_or(false);
        if !reachable {
            return Ok(RetentionOutcome::Rebased);
        }
    }

    if session.file_diffs.is_empty() {
        return Ok(RetentionOutcome::NoChanges);
    }

    let session_oids = session_commit_oids(
        &repo,
        session.git_sha_before.as_deref().unwrap_or(""),
        after_oid,
    );

    let mut total_added = 0u32;
    let mut total_surviving = 0u32;

    for (path, diff) in &session.file_diffs {
        total_added = total_added.saturating_add(diff.lines_added);
        let surviving = blame_surviving_lines(&repo, path, &session_oids, diff.lines_added)?;
        total_surviving = total_surviving.saturating_add(surviving);
    }

    if total_added == 0 {
        return Ok(RetentionOutcome::NoChanges);
    }

    let rate = total_surviving as f64 / total_added as f64;
    Ok(RetentionOutcome::Scored(rate.clamp(0.0, 1.0)))
}

/// Collect every commit OID reachable from `sha_after` but not from `sha_before`.
/// This is the set of commits the session introduced — including any commits
/// inside a merge (PR merge commits don't show up in git blame, but their
/// parents do).
fn session_commit_oids(repo: &Repository, sha_before: &str, sha_after: Oid) -> HashSet<Oid> {
    let mut oids = HashSet::new();
    let before_oid = match Oid::from_str(sha_before) {
        Ok(o) => o,
        Err(_) => return oids,
    };
    let mut revwalk = match repo.revwalk() {
        Ok(r) => r,
        Err(_) => return oids,
    };
    if revwalk.push(sha_after).is_err() || revwalk.hide(before_oid).is_err() {
        return oids;
    }
    for oid in revwalk.flatten() {
        oids.insert(oid);
    }
    oids
}

/// Count blame hunks whose final commit is anywhere in `session_oids`. Capped at
/// `capped_at` so a file edited in a later session can't inflate the count
/// past what the session actually added.
///
/// Using the full OID set (rather than just sha_after) correctly handles merge
/// commits: git blame attributes lines to content commits, never to the merge
/// commit itself, so a session that ends with a PR merge would otherwise score 0%.
fn blame_surviving_lines(
    repo: &Repository,
    file_path: &str,
    session_oids: &HashSet<Oid>,
    capped_at: u32,
) -> Result<u32> {
    let repo_workdir = match repo.workdir() {
        Some(p) => p,
        None => return Ok(0), // bare repo
    };
    let abs = Path::new(file_path);
    let rel: &Path = if abs.is_absolute() {
        match abs.strip_prefix(repo_workdir) {
            Ok(r) => r,
            Err(_) => return Ok(0), // outside repo
        }
    } else {
        abs
    };

    let mut opts = BlameOptions::new();
    opts.track_copies_same_file(true);
    let blame = match repo.blame_file(rel, Some(&mut opts)) {
        Ok(b) => b,
        Err(_) => return Ok(0), // file no longer exists at HEAD
    };

    let mut count: u32 = 0;
    for hunk in blame.iter() {
        if session_oids.contains(&hunk.final_commit_id()) {
            count = count.saturating_add(hunk.lines_in_hunk() as u32);
        }
    }
    Ok(count.min(capped_at))
}

/// Per-file retention rate. For each file in `session.file_diffs`, returns
/// the fraction of the session's added lines whose final-touching commit is
/// still `sha_after`. Empty map if the session can't be scored (non-git,
/// rebased, no commit).
pub fn score_per_file(session: &SessionRecord) -> Result<BTreeMap<String, f64>> {
    let mut out = BTreeMap::new();
    let cwd = Path::new(&session.cwd);
    let repo = match Repository::discover(cwd) {
        Ok(r) => r,
        Err(_) => return Ok(out),
    };
    let sha_after = match &session.git_sha_after {
        Some(s) => s,
        None => return Ok(out),
    };
    if Some(sha_after) == session.git_sha_before.as_ref() {
        return Ok(out);
    }
    let after_oid = match Oid::from_str(sha_after) {
        Ok(o) => o,
        Err(_) => return Ok(out),
    };
    let head_oid = match repo.head().and_then(|r| r.peel_to_commit()) {
        Ok(c) => c.id(),
        Err(_) => return Ok(out),
    };
    if head_oid != after_oid
        && !repo
            .graph_descendant_of(head_oid, after_oid)
            .unwrap_or(false)
    {
        return Ok(out);
    }

    let session_oids = session_commit_oids(
        &repo,
        session.git_sha_before.as_deref().unwrap_or(""),
        after_oid,
    );

    for (path, diff) in &session.file_diffs {
        if diff.lines_added == 0 {
            continue;
        }
        let surviving = blame_surviving_lines(&repo, path, &session_oids, diff.lines_added)?;
        let rate = surviving as f64 / diff.lines_added as f64;
        out.insert(path.clone(), rate.clamp(0.0, 1.0));
    }
    Ok(out)
}

/// Walk (transcript edits ∪ git diff files) and surface ranked WastePinpoints.
/// This is the pinpoint-waste signal the operator wants in the report.
pub fn pinpoint_waste(session: &SessionRecord) -> Result<Vec<WastePinpoint>> {
    let exclude = crate::config::load().unwrap_or_default().exclude.paths;

    let per_file_retention = score_per_file(session)?;
    let workdir = repo_workdir(&session.cwd);

    let edit_files: std::collections::BTreeSet<&String> = session
        .per_file_edits
        .keys()
        .chain(session.file_diffs.keys())
        .filter(|f| !is_excluded(f, &exclude))
        .collect();

    let mut out: Vec<WastePinpoint> = Vec::new();
    for file in edit_files {
        let edits = session.per_file_edits.get(file).copied().unwrap_or(0);
        let lines_added = session
            .file_diffs
            .get(file)
            .map(|d| d.lines_added)
            .unwrap_or(0);
        // Match the per-file retention key (which uses repo-relative paths
        // from blame) against the file path the transcript gave us (which is
        // usually absolute).
        let normalized = normalize_path(&workdir, file);
        let retention = per_file_retention
            .get(&normalized)
            .or_else(|| per_file_retention.get(file))
            .copied()
            .unwrap_or(1.0);
        if let Some(p) = WastePinpoint::classify(
            &session.session_id,
            session.project.as_deref(),
            file,
            edits,
            lines_added,
            retention,
        ) {
            out.push(p);
        }
    }
    out.sort_by(|a, b| b.waste_score().partial_cmp(&a.waste_score()).unwrap());
    Ok(out)
}

fn repo_workdir(cwd: &str) -> Option<PathBuf> {
    Repository::discover(cwd)
        .ok()
        .and_then(|r| r.workdir().map(|p| p.to_path_buf()))
}

fn normalize_path(root: &Option<PathBuf>, file: &str) -> String {
    if let Some(r) = root {
        if let Ok(stripped) = Path::new(file).strip_prefix(r) {
            return stripped.to_string_lossy().to_string();
        }
    }
    file.to_string()
}

/// Returns `true` if `path` matches any of the exclude patterns.
///
/// Each pattern is tested as a path-component substring: a pattern matches if
/// any `/`-delimited component of the path equals it exactly, OR if the path
/// contains the pattern preceded by a `/` or at the start. This avoids false
/// positives like `"vendor"` matching `src/event_handler.rs` while still
/// catching `vendor/foo/bar.go` and `ios/Pods/Alamofire/...`.
pub fn is_excluded(path: &str, patterns: &[String]) -> bool {
    for pat in patterns {
        // Match as an exact path component.
        for component in path.split('/') {
            if component == pat.as_str() {
                return true;
            }
        }
        // Also match dot-prefixed patterns as substrings (e.g. ".gradle" inside
        // "android/.gradle/wrapper") since those can't collide with real names.
        if pat.starts_with('.') && path.contains(pat.as_str()) {
            return true;
        }
    }
    false
}

/// Capture per-file diff sizes between two commits. Used by the SessionEnd hook
/// to populate `SessionRecord::file_diffs`.
///
/// Binary files and paths matching `exclude.paths` in the user config are
/// silently skipped — they produce meaningless line counts and pollute waste
/// pinpoints with generated / vendor content.
pub fn diff_files(
    repo: &Repository,
    sha_before: &str,
    sha_after: &str,
) -> Result<BTreeMap<String, FileDiff>> {
    let exclude = crate::config::load().unwrap_or_default().exclude.paths;

    let before_oid = Oid::from_str(sha_before)?;
    let after_oid = Oid::from_str(sha_after)?;
    let before_tree = repo.find_commit(before_oid)?.tree()?;
    let after_tree = repo.find_commit(after_oid)?.tree()?;
    let mut opts = DiffOptions::new();
    let diff = repo.diff_tree_to_tree(Some(&before_tree), Some(&after_tree), Some(&mut opts))?;

    let mut out: BTreeMap<String, FileDiff> = BTreeMap::new();

    // Walk deltas + accumulate line counts via foreach.
    // Binary files are skipped in the file callback; excluded paths are skipped
    // in the line callback (we still need to walk to know the path).
    diff.foreach(
        &mut |delta, _| {
            // Skip binary files — their line counts are meaningless.
            !delta.flags().contains(git2::DiffFlags::BINARY)
        },
        None,
        None,
        Some(&mut |delta, _hunk, line| {
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .and_then(|p| p.to_str())
                .map(|s| s.to_string());
            if let Some(path) = path {
                if !is_excluded(&path, &exclude) {
                    let entry = out.entry(path).or_default();
                    match line.origin() {
                        '+' => entry.lines_added = entry.lines_added.saturating_add(1),
                        '-' => entry.lines_removed = entry.lines_removed.saturating_add(1),
                        _ => {}
                    }
                }
            }
            true
        }),
    )?;

    Ok(out)
}

/// Aggregate totals for the report.
pub fn aggregate_totals(file_diffs: &BTreeMap<String, FileDiff>) -> (u32, u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for d in file_diffs.values() {
        added = added.saturating_add(d.lines_added);
        removed = removed.saturating_add(d.lines_removed);
    }
    (added, removed, file_diffs.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Quadrant, RetentionOutcome};
    use std::fs;
    use tempfile::TempDir;

    /// Init a repo, commit `initial.txt`, return the repo's path + initial sha.
    fn init_repo_with_file(content: &str) -> (TempDir, Repository, Oid) {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join("initial.txt"), content).unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("initial.txt")).unwrap();
        index.write().unwrap();
        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        drop(tree);
        drop(index);
        (dir, repo, oid)
    }

    fn add_commit(repo: &Repository, path: &str, content: &str, msg: &str) -> Oid {
        let workdir = repo.workdir().unwrap().to_path_buf();
        fs::write(workdir.join(path), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(path)).unwrap();
        index.write().unwrap();
        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();

        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&parent])
            .unwrap()
    }

    fn mk_session(
        cwd: &Path,
        before: Oid,
        after: Oid,
        file_diffs: Vec<(&str, u32)>,
    ) -> SessionRecord {
        let mut s = SessionRecord {
            session_id: "t1".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            git_sha_before: Some(before.to_string()),
            git_sha_after: Some(after.to_string()),
            ..Default::default()
        };
        for (p, added) in file_diffs {
            s.file_diffs.insert(
                p.to_string(),
                FileDiff {
                    lines_added: added,
                    lines_removed: 0,
                },
            );
        }
        s
    }

    #[test]
    fn nongit_dir_is_unmeasurable() {
        let dir = TempDir::new().unwrap();
        let s = SessionRecord {
            cwd: dir.path().to_string_lossy().into_owned(),
            git_sha_after: Some("abc123".into()),
            ..Default::default()
        };
        let outcome = score(&s).unwrap();
        assert!(matches!(outcome, RetentionOutcome::NonGit));
    }

    #[test]
    fn no_commit_during_session_is_no_changes() {
        let (dir, _repo, before) = init_repo_with_file("a\n");
        let mut s = mk_session(dir.path(), before, before, vec![]);
        s.git_sha_after = Some(before.to_string());
        let outcome = score(&s).unwrap();
        assert!(matches!(outcome, RetentionOutcome::NoChanges));
    }

    #[test]
    fn session_with_untouched_file_scores_full_retention() {
        let (dir, repo, before) = init_repo_with_file("a\n");
        let after = add_commit(&repo, "new.txt", "x\ny\nz\n", "session");
        let s = mk_session(dir.path(), before, after, vec![("new.txt", 3)]);
        let outcome = score(&s).unwrap();
        match outcome {
            RetentionOutcome::Scored(r) => assert!((r - 1.0).abs() < 1e-6, "got {r}"),
            other => panic!("expected Scored, got {other:?}"),
        }
    }

    #[test]
    fn later_commit_replacing_lines_drops_retention() {
        let (dir, repo, before) = init_repo_with_file("a\n");
        let after = add_commit(&repo, "new.txt", "x\ny\nz\n", "session");
        // A later commit rewrites the file entirely.
        add_commit(&repo, "new.txt", "completely\ndifferent\n", "rewrite");
        let s = mk_session(dir.path(), before, after, vec![("new.txt", 3)]);
        let outcome = score(&s).unwrap();
        match outcome {
            RetentionOutcome::Scored(r) => assert!(r < 0.01, "expected ~0, got {r}"),
            other => panic!("expected Scored, got {other:?}"),
        }
    }

    #[test]
    fn quadrant_classification_via_score() {
        // Synthesize: kept + cheap → QuickWin
        let q = crate::model::classify(Some(RetentionOutcome::Scored(0.9)), 0.10);
        assert_eq!(q, Quadrant::QuickWin);
    }

    #[test]
    fn diff_files_captures_per_file_adds() {
        let (dir, repo, before) = init_repo_with_file("a\n");
        let after = add_commit(&repo, "new.txt", "x\ny\nz\n", "session");
        let m = diff_files(&repo, &before.to_string(), &after.to_string()).unwrap();
        let entry = m.get("new.txt").unwrap();
        assert_eq!(entry.lines_added, 3);
        let _ = dir;
    }

    /// Simulate a PR merge: the session's sha_after is a merge commit created
    /// by merging a feature branch. git blame never attributes lines to the
    /// merge commit itself — lines show up under the branch's content commit.
    /// The retention scorer must walk the full sha_before..sha_after range.
    #[test]
    fn merge_commit_sha_after_still_scores_correctly() {
        let (dir, repo, before) = init_repo_with_file("a\n");

        // Simulate a feature branch: one content commit on top of `before`.
        let feature = add_commit(&repo, "new.txt", "x\ny\nz\n", "feature: add new.txt");

        // Create a merge commit. GitHub PR merges have main as first parent and
        // the feature tip as second. HEAD is currently at `feature`; we write
        // the merge as a non-HEAD commit to avoid the "current tip is not first
        // parent" guard, then update HEAD ourselves.
        let base_commit = repo.find_commit(before).unwrap();
        let feat_commit = repo.find_commit(feature).unwrap();
        let tree = feat_commit.tree().unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        // parents: [base (main), feature] — standard GitHub merge commit order
        let merge_oid = repo
            .commit(
                None, // don't update any ref yet
                &sig,
                &sig,
                "Merge pull request #1 from feature",
                &tree,
                &[&base_commit, &feat_commit],
            )
            .unwrap();
        // Advance HEAD to the merge commit so the reachability check passes.
        repo.find_reference("HEAD")
            .unwrap()
            .resolve()
            .unwrap()
            .set_target(merge_oid, "test merge")
            .unwrap();

        // sha_after is the merge commit, not the feature commit.
        let s = mk_session(dir.path(), before, merge_oid, vec![("new.txt", 3)]);
        let outcome = score(&s).unwrap();
        match outcome {
            RetentionOutcome::Scored(r) => {
                assert!(
                    (r - 1.0).abs() < 1e-6,
                    "merge commit: expected full retention, got {r}"
                )
            }
            other => panic!("expected Scored, got {other:?}"),
        }
    }

    // --- is_excluded ---

    fn pats(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn excluded_by_exact_component() {
        assert!(is_excluded(
            "node_modules/lodash/index.js",
            &pats(&["node_modules"])
        ));
        assert!(is_excluded(
            "vendor/github.com/pkg/foo.go",
            &pats(&["vendor"])
        ));
        assert!(is_excluded(
            "ios/Pods/Alamofire/source.swift",
            &pats(&["Pods"])
        ));
    }

    #[test]
    fn not_excluded_when_pattern_is_substring_of_component() {
        // "vendor" should NOT match "event_handler.rs" or "vendor_ext/foo"
        assert!(!is_excluded("src/event_handler.rs", &pats(&["vendor"])));
        assert!(!is_excluded("src/vendor_ext/foo.go", &pats(&["vendor"])));
    }

    #[test]
    fn dot_prefix_pattern_matches_anywhere() {
        assert!(is_excluded(
            "android/.gradle/wrapper/gradle.jar",
            &pats(&[".gradle"])
        ));
        assert!(is_excluded(
            "flutter/.dart_tool/pkg.json",
            &pats(&[".dart_tool"])
        ));
    }

    #[test]
    fn source_file_not_excluded() {
        let defaults = crate::config::ExcludeConfig::default().paths;
        assert!(!is_excluded("src/main.rs", &defaults));
        assert!(!is_excluded("lib/app/home_screen.dart", &defaults));
        assert!(!is_excluded(
            "app/controllers/user_controller.rb",
            &defaults
        ));
        assert!(!is_excluded("src/views/index.html", &defaults));
    }

    #[test]
    fn generated_dirs_excluded_by_default() {
        let defaults = crate::config::ExcludeConfig::default().paths;
        assert!(is_excluded("node_modules/react/index.js", &defaults));
        assert!(is_excluded("target/debug/payoff", &defaults));
        assert!(is_excluded("dist/bundle.js", &defaults));
        assert!(is_excluded("ios/Pods/Alamofire/source.swift", &defaults));
        assert!(is_excluded("android/.gradle/wrapper/jar", &defaults));
        assert!(is_excluded("__pycache__/foo.pyc", &defaults));
        assert!(is_excluded("vendor/golang.org/pkg/foo.go", &defaults));
    }
}
