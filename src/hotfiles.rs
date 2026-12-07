//! Hot-file index: `~/.claude/payoff/hotfiles.json`.
//!
//! Written at SessionEnd. Maps (project, file_path) → aggregated retention +
//! severity signal across all sessions that have touched the file. Enables
//! sub-millisecond lookup for canary signal features without re-scanning
//! session history.
//!
//! Format: `{ "<project>": { "<file>": HotFileEntry, … }, … }`.
//! An empty-string project key holds files from sessions with no project set.
//!
//! The index is a best-effort cache: absence or corruption degrades to an
//! empty index, which self-heals on the next SessionEnd.

use crate::model::{PinpointSeverity, SessionRecord, WastePinpoint};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Aggregated signal for one `(project, file)` pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotFileEntry {
    /// Sessions that included edits to this file.
    pub sessions_seen: u32,
    /// Rolling average retention across scored sessions (`None` if no session
    /// has yet produced a scorable retention for this file — e.g. non-git,
    /// pending, or no lines added).
    pub avg_retention: Option<f64>,
    /// Most recent waste severity classified for this file. `None` if the file
    /// has been seen but always retained cleanly.
    pub last_severity: Option<PinpointSeverity>,
    /// Timestamp of the last session that touched this file.
    pub last_seen: DateTime<Utc>,
}

/// Full index: project key → (repo-relative file path → entry).
pub type HotFileIndex = BTreeMap<String, BTreeMap<String, HotFileEntry>>;

/// Load the index from disk. Returns an empty index on any read or parse error.
pub fn load() -> HotFileIndex {
    let path = match crate::paths::hotfiles_json() {
        Ok(p) => p,
        Err(_) => return BTreeMap::new(),
    };
    if !path.exists() {
        return BTreeMap::new();
    }
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Save the index atomically (write to `.tmp`, then rename).
pub fn save(index: &HotFileIndex) -> Result<()> {
    let path = crate::paths::hotfiles_json()?;
    // Ensure the parent directory exists (data_dir may not have been created yet
    // if this is the first payoff write after a fresh install).
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let serialized = serde_json::to_string(index)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &serialized).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Update the index with data from a completed session. Best-effort: errors
/// are logged to stderr but never propagated (preserving the fail-soft contract
/// for all SessionEnd operations).
pub fn update_from_session(record: &SessionRecord) {
    if let Err(err) = try_update(record) {
        eprintln!("[payoff] hotfiles update failed: {err:#}");
    }
}

fn try_update(record: &SessionRecord) -> Result<()> {
    if record.per_file_edits.is_empty() {
        return Ok(());
    }

    // One git-blame pass for all files the session touched.
    let per_file_retention = crate::git_history::score_per_file(record)?;

    // Repo workdir for normalising absolute transcript paths → repo-relative.
    let workdir = git2::Repository::discover(&record.cwd)
        .ok()
        .and_then(|r| r.workdir().map(|p| p.to_path_buf()));

    let mut index = load();
    update_index(
        &mut index,
        record,
        &per_file_retention,
        workdir.as_deref(),
        Utc::now(),
    );
    save(&index)
}

/// Pure index-update step: upserts one entry per edited file into `index`.
///
/// Separated from I/O so it can be unit-tested without git or env vars.
///
/// - `per_file_retention`: repo-relative path → retention rate, from `score_per_file`.
/// - `workdir`: repo root, used to normalise absolute transcript paths to
///   repo-relative keys that match `per_file_retention`.
/// - `now`: caller-supplied timestamp (makes tests deterministic).
pub fn update_index(
    index: &mut HotFileIndex,
    record: &SessionRecord,
    per_file_retention: &BTreeMap<String, f64>,
    workdir: Option<&Path>,
    now: DateTime<Utc>,
) {
    if record.per_file_edits.is_empty() {
        return;
    }
    let project_key = record.project.as_deref().unwrap_or("").to_string();
    let proj_map = index.entry(project_key).or_default();

    for (file, &edits) in &record.per_file_edits {
        // Normalise: strip the repo workdir prefix so the key is portable and
        // matches what git blame / score_per_file returns.
        let key = match workdir {
            Some(root) => Path::new(file)
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| file.clone()),
            None => file.clone(),
        };

        // Look up retention under the normalised key first, then original.
        let retention = per_file_retention
            .get(&key)
            .or_else(|| per_file_retention.get(file.as_str()))
            .copied();

        let lines_added = record
            .file_diffs
            .get(&key)
            .or_else(|| record.file_diffs.get(file.as_str()))
            .map(|d| d.lines_added)
            .unwrap_or(0);

        let severity = retention.and_then(|r| {
            WastePinpoint::classify(
                &record.session_id,
                record.project.as_deref(),
                &key,
                edits,
                lines_added,
                r,
            )
            .map(|p| p.severity)
        });

        let entry = proj_map.entry(key).or_insert_with(|| HotFileEntry {
            sessions_seen: 0,
            avg_retention: None,
            last_severity: None,
            last_seen: now,
        });

        entry.sessions_seen += 1;
        entry.last_seen = now;

        if let Some(r) = retention {
            // Rolling average: (prev × (n-1) + r) / n
            let n = entry.sessions_seen as f64;
            entry.avg_retention = Some(match entry.avg_retention {
                None => r,
                Some(prev) => (prev * (n - 1.0) + r) / n,
            });
        }

        // Always overwrite severity — "last seen" is the most actionable signal.
        if severity.is_some() {
            entry.last_severity = severity;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FileDiff, SessionRecord};
    use chrono::TimeZone;
    use std::fs;
    use tempfile::TempDir;

    // Serialise env-var-touching tests within this module to prevent
    // CLAUDE_CONFIG_DIR races with other modules' tests running in parallel.

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn session(id: &str, project: Option<&str>) -> SessionRecord {
        SessionRecord {
            session_id: id.to_string(),
            project: project.map(|s| s.to_string()),
            cwd: "/no/such/path".to_string(),
            ..Default::default()
        }
    }

    fn with_edit(mut r: SessionRecord, file: &str, edits: u32) -> SessionRecord {
        r.per_file_edits.insert(file.to_string(), edits);
        r
    }

    fn with_diff(mut r: SessionRecord, file: &str, lines_added: u32) -> SessionRecord {
        r.file_diffs.insert(
            file.to_string(),
            FileDiff {
                lines_added,
                lines_removed: 0,
            },
        );
        r
    }

    // --- update_index (pure, no I/O) ---

    #[test]
    fn first_session_creates_entry() {
        let mut idx = HotFileIndex::new();
        let r = with_edit(session("s1", Some("proj")), "src/main.rs", 2);
        update_index(&mut idx, &r, &BTreeMap::new(), None, fixed_now());

        let entry = &idx["proj"]["src/main.rs"];
        assert_eq!(entry.sessions_seen, 1);
        assert!(entry.avg_retention.is_none()); // no retention data provided
        assert!(entry.last_severity.is_none());
    }

    #[test]
    fn second_session_increments_count() {
        let mut idx = HotFileIndex::new();
        let r = with_edit(session("s1", Some("p")), "f.rs", 1);
        update_index(&mut idx, &r, &BTreeMap::new(), None, fixed_now());
        let r2 = with_edit(session("s2", Some("p")), "f.rs", 1);
        update_index(&mut idx, &r2, &BTreeMap::new(), None, fixed_now());

        assert_eq!(idx["p"]["f.rs"].sessions_seen, 2);
    }

    #[test]
    fn rolling_average_first_value() {
        let mut idx = HotFileIndex::new();
        let r = with_edit(session("s1", Some("p")), "f.rs", 1);
        let mut ret = BTreeMap::new();
        ret.insert("f.rs".to_string(), 0.8_f64);
        update_index(&mut idx, &r, &ret, None, fixed_now());

        let avg = idx["p"]["f.rs"].avg_retention.unwrap();
        assert!((avg - 0.8).abs() < 1e-9, "got {avg}");
    }

    #[test]
    fn rolling_average_across_two_sessions() {
        // 0.8 then 0.4 → avg = 0.6
        let mut idx = HotFileIndex::new();
        let mut ret = BTreeMap::new();

        ret.insert("f.rs".to_string(), 0.8);
        update_index(
            &mut idx,
            &with_edit(session("s1", Some("p")), "f.rs", 1),
            &ret,
            None,
            fixed_now(),
        );

        ret.insert("f.rs".to_string(), 0.4);
        update_index(
            &mut idx,
            &with_edit(session("s2", Some("p")), "f.rs", 1),
            &ret,
            None,
            fixed_now(),
        );

        let avg = idx["p"]["f.rs"].avg_retention.unwrap();
        assert!((avg - 0.6).abs() < 1e-9, "got {avg}");
    }

    #[test]
    fn severity_set_for_waste_pinpoint() {
        // 6 edits + 0% retention on a 10-line file → SEVERE
        let mut idx = HotFileIndex::new();
        let r = with_diff(with_edit(session("s1", Some("p")), "f.rs", 6), "f.rs", 10);
        let mut ret = BTreeMap::new();
        ret.insert("f.rs".to_string(), 0.0);
        update_index(&mut idx, &r, &ret, None, fixed_now());

        assert_eq!(
            idx["p"]["f.rs"].last_severity,
            Some(PinpointSeverity::Severe)
        );
    }

    #[test]
    fn no_severity_when_file_retained() {
        let mut idx = HotFileIndex::new();
        let r = with_diff(with_edit(session("s1", Some("p")), "f.rs", 10), "f.rs", 50);
        let mut ret = BTreeMap::new();
        ret.insert("f.rs".to_string(), 0.95); // retained
        update_index(&mut idx, &r, &ret, None, fixed_now());

        assert!(idx["p"]["f.rs"].last_severity.is_none());
    }

    #[test]
    fn empty_project_key_when_no_project() {
        let mut idx = HotFileIndex::new();
        let r = with_edit(session("s1", None), "f.rs", 1);
        update_index(&mut idx, &r, &BTreeMap::new(), None, fixed_now());

        assert!(idx.contains_key(""), "expected empty-string project key");
    }

    #[test]
    fn workdir_normalises_absolute_path() {
        let mut idx = HotFileIndex::new();
        let mut r = session("s1", Some("p"));
        r.per_file_edits.insert("/repo/src/main.rs".to_string(), 1);
        let mut ret = BTreeMap::new();
        ret.insert("src/main.rs".to_string(), 0.9);
        update_index(&mut idx, &r, &ret, Some(Path::new("/repo")), fixed_now());

        // Key stored under normalised path, retention correctly matched.
        let entry = &idx["p"]["src/main.rs"];
        assert_eq!(entry.sessions_seen, 1);
        assert!((entry.avg_retention.unwrap() - 0.9).abs() < 1e-9);
    }

    #[test]
    fn no_op_when_per_file_edits_empty() {
        // try_update exits early; update_index is never called.
        // Test the guard in update_index directly: empty per_file_edits → nothing written.
        let mut idx = HotFileIndex::new();
        let r = session("s1", Some("p")); // per_file_edits is empty by default
        update_index(&mut idx, &r, &BTreeMap::new(), None, fixed_now());
        assert!(idx.is_empty());
    }

    // --- save / load (env-var, serialised) ---

    #[test]
    fn save_and_load_roundtrip() {
        let _g = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new().unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", dir.path());

        let mut index: HotFileIndex = BTreeMap::new();
        let mut proj = BTreeMap::new();
        proj.insert(
            "src/main.rs".to_string(),
            HotFileEntry {
                sessions_seen: 3,
                avg_retention: Some(0.75),
                last_severity: Some(PinpointSeverity::Iterated),
                last_seen: fixed_now(),
            },
        );
        index.insert("myproject".to_string(), proj);

        save(&index).unwrap();
        let loaded = load();

        let entry = &loaded["myproject"]["src/main.rs"];
        assert_eq!(entry.sessions_seen, 3);
        assert!((entry.avg_retention.unwrap() - 0.75).abs() < 1e-9);
        assert_eq!(entry.last_severity, Some(PinpointSeverity::Iterated));

        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }

    #[test]
    fn load_returns_empty_when_file_absent() {
        let _g = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new().unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", dir.path());
        assert!(load().is_empty());
        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }

    #[test]
    fn load_returns_empty_on_corrupt_json() {
        let _g = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new().unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", dir.path());
        let path = crate::paths::hotfiles_json().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not valid json").unwrap();
        assert!(load().is_empty());
        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }
}
