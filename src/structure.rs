//! Directory structure evolution tracking.
//!
//! Captures how the project's folder structure changes during a session —
//! new directories, removed directories, and file moves — using git rename
//! detection. Scores whether those structural changes survived to HEAD, and
//! aggregates across sessions to surface "reorganisation waste" patterns.

use crate::model::{DirChanges, FileMove, SessionRecord};
use anyhow::Result;
use git2::{
    Delta, DiffFindOptions, DiffOptions, ObjectType, Oid, Repository, TreeWalkMode, TreeWalkResult,
};
use std::collections::BTreeSet;
use std::path::Path;

// ── Cross-session summary ─────────────────────────────────────────────────────

pub struct StructuralEvolution {
    /// Sessions that had at least one structural change.
    pub sessions_with_changes: usize,
    /// Net directory count change across all sessions (added minus removed).
    pub net_dirs: i64,
    /// Total file moves across all sessions.
    pub total_moves: usize,
    /// Sessions where structural changes were later reverted (moves to paths
    /// that no longer exist at HEAD, or dirs added then removed).
    pub reverted_sessions: usize,
    /// Most-churned directories (added or removed across multiple sessions).
    pub hot_dirs: Vec<(String, usize)>,
}

/// Aggregate structural changes across a slice of scored sessions.
///
/// `retention_check`: callback that returns `true` if a given file path still
/// exists at HEAD. Abstracted so callers can pass either a real git check or a
/// test stub.
pub fn evolution_summary(
    sessions: &[SessionRecord],
    retention_check: &dyn Fn(&str, &str) -> bool,
) -> StructuralEvolution {
    let mut sessions_with_changes = 0usize;
    let mut net_dirs: i64 = 0;
    let mut total_moves = 0usize;
    let mut reverted_sessions = 0usize;
    let mut dir_churn: std::collections::BTreeMap<String, usize> = Default::default();

    for s in sessions {
        let dc = &s.dir_changes;
        if dc.is_empty() {
            continue;
        }
        sessions_with_changes += 1;
        net_dirs += dc.dirs_added.len() as i64;
        net_dirs -= dc.dirs_removed.len() as i64;
        total_moves += dc.files_moved.len();

        for d in &dc.dirs_added {
            *dir_churn.entry(d.clone()).or_default() += 1;
        }
        for d in &dc.dirs_removed {
            *dir_churn.entry(d.clone()).or_default() += 1;
        }

        // Count as reverted if any moved file's destination no longer exists.
        let cwd = &s.cwd;
        let any_reverted = dc.files_moved.iter().any(|m| !retention_check(cwd, &m.to))
            || dc.dirs_added.iter().any(|d| !retention_check(cwd, d));
        if any_reverted {
            reverted_sessions += 1;
        }
    }

    let mut hot_dirs: Vec<(String, usize)> =
        dir_churn.into_iter().filter(|(_, n)| *n > 1).collect();
    hot_dirs.sort_by(|a, b| b.1.cmp(&a.1));
    hot_dirs.truncate(10);

    StructuralEvolution {
        sessions_with_changes,
        net_dirs,
        total_moves,
        reverted_sessions,
        hot_dirs,
    }
}

// ── Git capture ───────────────────────────────────────────────────────────────

/// Compute structural changes between two commits using libgit2.
///
/// Uses rename-detection (50% similarity threshold) to distinguish file moves
/// from unrelated delete+add pairs. Excluded paths (from config) are filtered
/// out so generated-file churn doesn't pollute the structural signal.
pub fn diff_structure(repo: &Repository, sha_before: &str, sha_after: &str) -> Result<DirChanges> {
    let exclude = crate::config::load().unwrap_or_default().exclude.paths;

    let before_oid = Oid::from_str(sha_before)?;
    let after_oid = Oid::from_str(sha_after)?;
    let before_tree = repo.find_commit(before_oid)?.tree()?;
    let after_tree = repo.find_commit(after_oid)?.tree()?;

    // Collect all directories in each tree snapshot.
    let mut dirs_before = BTreeSet::new();
    let mut dirs_after = BTreeSet::new();
    collect_tree_dirs(repo, &before_tree, &mut dirs_before);
    collect_tree_dirs(repo, &after_tree, &mut dirs_after);

    // Remove excluded dirs from both sets.
    dirs_before.retain(|d| !crate::git_history::is_excluded(d, &exclude));
    dirs_after.retain(|d| !crate::git_history::is_excluded(d, &exclude));

    // Build diff with rename detection.
    let mut opts = DiffOptions::new();
    let mut diff =
        repo.diff_tree_to_tree(Some(&before_tree), Some(&after_tree), Some(&mut opts))?;

    let mut find_opts = DiffFindOptions::new();
    find_opts
        .renames(true)
        .renames_from_rewrites(true)
        .copies(false);
    diff.find_similar(Some(&mut find_opts))?;

    let mut files_moved: Vec<FileMove> = Vec::new();
    let mut files_added: u32 = 0;
    let mut files_deleted: u32 = 0;

    for i in 0..diff.deltas().count() {
        let delta = match diff.get_delta(i) {
            Some(d) => d,
            None => continue,
        };
        // Skip binary files and excluded paths.
        if delta.flags().contains(git2::DiffFlags::BINARY) {
            continue;
        }
        let new_path = delta
            .new_file()
            .path()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        let old_path = delta
            .old_file()
            .path()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        if crate::git_history::is_excluded(new_path, &exclude)
            || crate::git_history::is_excluded(old_path, &exclude)
        {
            continue;
        }

        match delta.status() {
            Delta::Renamed | Delta::Copied => {
                if !old_path.is_empty() && !new_path.is_empty() {
                    files_moved.push(FileMove {
                        from: old_path.to_string(),
                        to: new_path.to_string(),
                    });
                }
            }
            Delta::Added => files_added += 1,
            Delta::Deleted => files_deleted += 1,
            _ => {}
        }
    }

    let dirs_added: Vec<String> = dirs_after.difference(&dirs_before).cloned().collect();
    let dirs_removed: Vec<String> = dirs_before.difference(&dirs_after).cloned().collect();

    Ok(DirChanges {
        dirs_added,
        dirs_removed,
        files_moved,
        files_added,
        files_deleted,
    })
}

/// Walk a git tree and collect all directory paths (non-recursively — the walk
/// is pre-order so each sub-directory is visited as an entry of its parent).
fn collect_tree_dirs(repo: &Repository, tree: &git2::Tree, out: &mut BTreeSet<String>) {
    let _ = tree.walk(TreeWalkMode::PreOrder, |root, entry| {
        if entry.kind() == Some(ObjectType::Tree) {
            let name = entry.name().unwrap_or("");
            let path = if root.is_empty() {
                name.to_string()
            } else {
                format!("{}{}", root, name)
            };
            out.insert(path);
        }
        TreeWalkResult::Ok
    });
    // Suppress the unused-result warning; we can't propagate errors from the
    // tree walk callback.
    let _ = repo;
}

// ── Retention check ───────────────────────────────────────────────────────────

/// Returns `true` if `path` exists in the HEAD tree of the repo at `cwd`.
/// Used to test whether structural changes (dir additions, file moves) survived.
pub fn path_exists_at_head(cwd: &str, path: &str) -> bool {
    try_path_exists_at_head(cwd, path).unwrap_or(false)
}

fn try_path_exists_at_head(cwd: &str, path: &str) -> Result<bool> {
    let repo = Repository::discover(cwd)?;
    let head_tree = repo.head()?.peel_to_tree()?;
    Ok(head_tree.get_path(Path::new(path)).is_ok())
}

// ── Suggest rules ─────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
pub enum StructuralRule {
    /// File moves were repeatedly reverted — stop reorganising.
    AvoidFileMoves,
    /// New directories were repeatedly removed — don't create dirs prematurely.
    AvoidPrematureDirs,
    /// High proportion of work is structural churn — stabilise first.
    StabiliseBeforeEditing,
}

impl StructuralRule {
    pub fn claude_md_text(&self) -> &'static str {
        match self {
            StructuralRule::AvoidFileMoves => {
                "- Do not move or rename files unless the user explicitly requests it; \
                 previous reorganisations were reverted."
            }
            StructuralRule::AvoidPrematureDirs => {
                "- Do not create new top-level directories speculatively; \
                 premature directory creation was repeatedly undone."
            }
            StructuralRule::StabiliseBeforeEditing => {
                "- Agree on the final file structure before making edits; \
                 structural churn has been the primary source of waste in this project."
            }
        }
    }
}

/// Derive CLAUDE.md rules from a session slice. Returns rules whose threshold
/// is met (≥2 qualifying sessions), sorted by signal strength (most impactful first).
pub fn suggest_rules(sessions: &[SessionRecord]) -> Vec<StructuralRule> {
    let mut move_reverts = 0usize;
    let mut premature_dirs = 0usize;
    let mut high_churn_sessions = 0usize;

    for s in sessions {
        let dc = &s.dir_changes;
        // Reverted moves: destination no longer exists at HEAD.
        if dc
            .files_moved
            .iter()
            .any(|m| !path_exists_at_head(&s.cwd, &m.to))
        {
            move_reverts += 1;
        }
        // Premature dirs: dirs added then later removed.
        if dc
            .dirs_added
            .iter()
            .any(|d| !path_exists_at_head(&s.cwd, d))
        {
            premature_dirs += 1;
        }
        // High structural churn: >50% of changes were structural.
        if dc.reorg_fraction().unwrap_or(0.0) > 0.5 {
            high_churn_sessions += 1;
        }
    }

    let mut rules = Vec::new();
    if move_reverts >= 2 {
        rules.push(StructuralRule::AvoidFileMoves);
    }
    if premature_dirs >= 2 {
        rules.push(StructuralRule::AvoidPrematureDirs);
    }
    if high_churn_sessions >= 2 && rules.is_empty() {
        // Only emit the generic churn rule if there's no more specific signal.
        rules.push(StructuralRule::StabiliseBeforeEditing);
    }
    rules
}

// ── Live-view helpers ─────────────────────────────────────────────────────────

/// Derive which directories are being touched in the current session from
/// the transcript's `per_file_edits` paths. No git I/O required.
pub fn touched_dirs_from_edits(
    per_file_edits: &std::collections::BTreeMap<String, u32>,
) -> Vec<(String, u32)> {
    let mut dir_edits: std::collections::BTreeMap<String, u32> = Default::default();
    for (file, &count) in per_file_edits {
        let parent = Path::new(file)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("(root)");
        *dir_edits.entry(parent.to_string()).or_default() += count;
    }
    let mut result: Vec<(String, u32)> = dir_edits.into_iter().collect();
    result.sort_by(|a, b| b.1.cmp(&a.1));
    result
}

/// Describe a `DirChanges` summary in one line.
pub fn one_line_summary(dc: &DirChanges) -> String {
    let mut parts = Vec::new();
    if !dc.dirs_added.is_empty() {
        parts.push(format!(
            "{} dir{} added",
            dc.dirs_added.len(),
            if dc.dirs_added.len() == 1 { "" } else { "s" }
        ));
    }
    if !dc.dirs_removed.is_empty() {
        parts.push(format!(
            "{} dir{} removed",
            dc.dirs_removed.len(),
            if dc.dirs_removed.len() == 1 { "" } else { "s" }
        ));
    }
    if !dc.files_moved.is_empty() {
        parts.push(format!(
            "{} file{} moved",
            dc.files_moved.len(),
            if dc.files_moved.len() == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        format!("{} added / {} deleted", dc.files_added, dc.files_deleted)
    } else {
        parts.join("  ·  ")
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SessionRecord;
    use std::collections::BTreeMap;

    fn session_with_changes(dc: DirChanges) -> SessionRecord {
        SessionRecord {
            cwd: "/no/such/path".to_string(),
            dir_changes: dc,
            ..Default::default()
        }
    }

    fn dc_with_move(from: &str, to: &str) -> DirChanges {
        DirChanges {
            files_moved: vec![FileMove {
                from: from.to_string(),
                to: to.to_string(),
            }],
            ..Default::default()
        }
    }

    fn dc_with_dirs(added: &[&str], removed: &[&str]) -> DirChanges {
        DirChanges {
            dirs_added: added.iter().map(|s| s.to_string()).collect(),
            dirs_removed: removed.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    // --- DirChanges helpers ---

    #[test]
    fn is_empty_on_default() {
        assert!(DirChanges::default().is_empty());
    }

    #[test]
    fn reorg_fraction_none_when_empty() {
        assert!(DirChanges::default().reorg_fraction().is_none());
    }

    #[test]
    fn reorg_fraction_all_plain() {
        let dc = DirChanges {
            files_added: 4,
            files_deleted: 1,
            ..Default::default()
        };
        let f = dc.reorg_fraction().unwrap();
        assert!((f - 0.0).abs() < 1e-9, "got {f}");
    }

    #[test]
    fn reorg_fraction_all_structural() {
        let dc = dc_with_dirs(&["src/new"], &[]);
        let f = dc.reorg_fraction().unwrap();
        assert!((f - 1.0).abs() < 1e-9, "got {f}");
    }

    #[test]
    fn reorg_fraction_mixed() {
        let dc = DirChanges {
            dirs_added: vec!["src/new".to_string()],
            files_added: 3,
            ..Default::default()
        };
        // 1 structural / 4 total = 0.25
        let f = dc.reorg_fraction().unwrap();
        assert!((f - 0.25).abs() < 1e-9, "got {f}");
    }

    // --- one_line_summary ---

    #[test]
    fn one_line_summary_plain_files() {
        let dc = DirChanges {
            files_added: 3,
            files_deleted: 1,
            ..Default::default()
        };
        assert_eq!(one_line_summary(&dc), "3 added / 1 deleted");
    }

    #[test]
    fn one_line_summary_dirs() {
        let dc = dc_with_dirs(&["src/new", "src/other"], &["src/old"]);
        let s = one_line_summary(&dc);
        assert!(s.contains("2 dirs added"));
        assert!(s.contains("1 dir removed"));
    }

    #[test]
    fn one_line_summary_moves() {
        let dc = dc_with_move("src/old.rs", "src/new.rs");
        assert!(one_line_summary(&dc).contains("1 file moved"));
    }

    // --- touched_dirs_from_edits ---

    #[test]
    fn touched_dirs_groups_by_parent() {
        let mut edits = BTreeMap::new();
        edits.insert("src/main.rs".to_string(), 3);
        edits.insert("src/lib.rs".to_string(), 1);
        edits.insert("tests/integration.rs".to_string(), 2);
        let dirs = touched_dirs_from_edits(&edits);
        let src = dirs.iter().find(|(d, _)| d == "src").map(|(_, c)| *c);
        let tests = dirs.iter().find(|(d, _)| d == "tests").map(|(_, c)| *c);
        assert_eq!(src, Some(4));
        assert_eq!(tests, Some(2));
    }

    #[test]
    fn touched_dirs_root_files() {
        let mut edits = BTreeMap::new();
        edits.insert("Cargo.toml".to_string(), 1);
        let dirs = touched_dirs_from_edits(&edits);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].0, "(root)");
    }

    // --- evolution_summary ---

    #[test]
    fn evolution_summary_empty_sessions() {
        let ev = evolution_summary(&[], &|_, _| true);
        assert_eq!(ev.sessions_with_changes, 0);
        assert_eq!(ev.net_dirs, 0);
        assert_eq!(ev.total_moves, 0);
    }

    #[test]
    fn evolution_summary_counts_net_dirs() {
        let sessions = vec![
            session_with_changes(dc_with_dirs(&["src/a", "src/b"], &[])),
            session_with_changes(dc_with_dirs(&[], &["src/a"])),
        ];
        let ev = evolution_summary(&sessions, &|_, _| true);
        assert_eq!(ev.sessions_with_changes, 2);
        assert_eq!(ev.net_dirs, 1); // +2 then -1
    }

    #[test]
    fn evolution_summary_counts_reverted() {
        let sessions = vec![
            session_with_changes(dc_with_move("a.rs", "b.rs")),
            session_with_changes(dc_with_move("x.rs", "y.rs")),
        ];
        // Pretend nothing exists at HEAD → all reverted.
        let ev = evolution_summary(&sessions, &|_, _| false);
        assert_eq!(ev.reverted_sessions, 2);
    }

    // --- suggest_rules ---

    #[test]
    fn suggest_rules_no_signal_empty() {
        let rules = suggest_rules(&[]);
        assert!(rules.is_empty());
    }

    #[test]
    fn suggest_rules_below_threshold() {
        // Only one reverted move — below the 2-session threshold.
        let rules = suggest_rules(&[session_with_changes(dc_with_move("a.rs", "b.rs"))]);
        // path_exists_at_head("/no/such/path", "b.rs") = false (no repo)
        // so the condition fires but count < 2
        assert!(rules.is_empty());
    }
}
