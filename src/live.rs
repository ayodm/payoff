//! `payoff status --live` — mid-session waste temperature.
//!
//! Reads the current session's transcript JSONL directly (no session-end
//! needed) and prints a compact view: files edited so far, tool-pattern
//! signals, cost, and historical context from the hot-file index.
//!
//! Finding the active session: scan `sessions/*.json` for records with
//! `started_at` set and `ended_at` unset, pick the most recently modified
//! file. Falls back to the newest closed session if all are closed, so
//! the command is still useful right after a session ends.

use crate::hotfiles::{HotFileEntry, HotFileIndex};
use crate::model::SessionRecord;
use crate::transcript::TranscriptStats;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::fs;
use std::path::Path;

pub fn run(session_id: Option<&str>) -> Result<()> {
    let record = match session_id {
        Some(id) => {
            let path = crate::paths::session_file(id)?;
            load_session(&path).with_context(|| format!("no session found for id {id}"))?
        }
        None => find_live_session()?.ok_or_else(|| {
            anyhow::anyhow!(
                "No active session found.\n\
                 Make sure payoff hooks are installed (`payoff install`) and a \
                 Claude Code session has started."
            )
        })?,
    };

    let transcript_path = record.transcript_path.as_deref();
    let stats = match transcript_path {
        Some(p) if Path::new(p).exists() => Some(
            crate::transcript::parse(Path::new(p))
                .with_context(|| format!("parsing transcript {p}"))?,
        ),
        Some(p) => {
            eprintln!("[payoff] transcript not yet written at {p}; showing session metadata only");
            None
        }
        None => None,
    };

    let hotfiles = crate::hotfiles::load();
    print_live(&record, stats.as_ref(), &hotfiles);
    Ok(())
}

/// Find the best candidate for the currently-active session.
///
/// Priority: open sessions (no `ended_at`) sorted by `started_at` descending.
/// If none are open, falls back to the most recently-modified closed session so
/// the command is still useful right after a session ends.
fn find_live_session() -> Result<Option<SessionRecord>> {
    let sessions_dir = crate::paths::sessions_dir()?;
    if !sessions_dir.exists() {
        return Ok(None);
    }

    let mut open: Vec<(DateTime<Utc>, SessionRecord)> = Vec::new();
    let mut closed: Vec<(std::time::SystemTime, SessionRecord)> = Vec::new();

    for entry in fs::read_dir(&sessions_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(record) = load_session(&path) else {
            continue;
        };
        if record.ended_at.is_none() {
            if let Some(started) = record.started_at {
                open.push((started, record));
            }
        } else {
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                closed.push((modified, record));
            }
        }
    }

    if !open.is_empty() {
        open.sort_by(|a, b| b.0.cmp(&a.0));
        return Ok(Some(open.remove(0).1));
    }

    // Fallback: most recently modified closed session.
    if !closed.is_empty() {
        closed.sort_by(|a, b| b.0.cmp(&a.0));
        return Ok(Some(closed.remove(0).1));
    }

    Ok(None)
}

fn load_session(path: &Path) -> Option<SessionRecord> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

fn print_live(record: &SessionRecord, stats: Option<&TranscriptStats>, hotfiles: &HotFileIndex) {
    let session_short = &record.session_id[..record.session_id.len().min(8)];
    let project = record.project.as_deref().unwrap_or("(no project)");
    let branch = record.branch.as_deref().unwrap_or("?");
    let age = record.started_at.map(|s| {
        let secs = (Utc::now() - s).num_seconds().max(0) as u64;
        format_duration(secs)
    });

    let status_tag = if record.ended_at.is_some() {
        " [closed]"
    } else {
        ""
    };

    println!(
        "payoff live  ·  session {}  ·  {}/{}  ·  {}{}",
        session_short,
        project,
        branch,
        age.as_deref().unwrap_or("?"),
        status_tag,
    );

    // ── Files edited ────────────────────────────────────────────────────────
    let per_file_edits = stats
        .map(|s| &s.per_file_edits)
        .unwrap_or(&record.per_file_edits);

    if per_file_edits.is_empty() {
        println!("\nNo file edits recorded yet.");
    } else {
        println!("\nFiles edited:");
        let mut files: Vec<_> = per_file_edits.iter().collect();
        files.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (file, &edits) in &files {
            let short = strip_prefix(file, record.project.as_deref());
            let warn = if edits >= 5 {
                "  ⚠ high edit count"
            } else {
                ""
            };
            println!(
                "  {:<45} {} edit{}{}",
                short,
                edits,
                if edits == 1 { "" } else { "s" },
                warn
            );
        }
    }

    // ── Tool pattern signals ─────────────────────────────────────────────────
    let seq = stats
        .map(|s| s.tool_sequence.as_slice())
        .unwrap_or(record.tool_sequence.as_slice());

    if !seq.is_empty() {
        println!("\nTool pattern:");
        if let Some(bucket) = crate::correlate::read_edit_ratio_bucket(seq) {
            let flag = if bucket.starts_with("low") {
                "  ← edits outpacing reads"
            } else {
                ""
            };
            println!("  Read/Edit ratio:  {bucket}{flag}");
        }
        if let Some(bucket) = crate::correlate::edit_run_cycles_bucket(seq) {
            let flag = if bucket.starts_with("3+") {
                "  ← frequent iterate cycles"
            } else {
                ""
            };
            println!("  Edit→run cycles:  {bucket}{flag}");
        }
        if let Some(bucket) = crate::correlate::coherence_collapse_bucket(seq) {
            let flag = if bucket == "3+" {
                "  ← frequent context re-anchoring"
            } else {
                ""
            };
            println!("  Coherence reads:  {bucket}{flag}");
        }
        if let Some(bucket) = crate::correlate::cascade_depth_bucket(seq) {
            let flag = if bucket == "4+" {
                "  ← long unsupervised edit chains"
            } else {
                ""
            };
            println!("  Cascade depth:    {bucket}{flag}");
        }
        if crate::correlate::edit_without_prior_read(seq) == Some(true) {
            println!("  ⚠ First Edit preceded no Read — blind edit detected");
        }
    }

    // ── Cost / token summary ─────────────────────────────────────────────────
    let cost = stats
        .map(|s| s.total_cost_usd)
        .unwrap_or(record.total_cost_usd);
    let tool_calls: u32 = stats
        .map(|s| s.tool_calls.values().sum())
        .unwrap_or_else(|| record.tool_calls.values().sum());
    let turns = stats.map(|s| s.turn_count).unwrap_or(record.turn_count);

    if cost > 0.0 || tool_calls > 0 || turns > 0 {
        println!(
            "\nCost so far: ${:.4}  ·  {} tool call{}  ·  {} turn{}",
            cost,
            tool_calls,
            if tool_calls == 1 { "" } else { "s" },
            turns,
            if turns == 1 { "" } else { "s" },
        );
    }

    // ── Directory structure ───────────────────────────────────────────────────
    let touched = crate::structure::touched_dirs_from_edits(per_file_edits);
    if touched.len() > 1 {
        println!("\nDirectories touched:");
        for (dir, edits) in &touched {
            println!(
                "  {:<45} {} edit{}",
                dir,
                edits,
                if *edits == 1 { "" } else { "s" }
            );
        }
    }
    if !record.dir_changes.is_empty() {
        println!(
            "\nStructural changes (vs session start):  {}",
            crate::structure::one_line_summary(&record.dir_changes)
        );
        for m in &record.dir_changes.files_moved {
            println!("  moved  {}  →  {}", m.from, m.to);
        }
        for d in &record.dir_changes.dirs_added {
            println!("  new dir  {}", d);
        }
        for d in &record.dir_changes.dirs_removed {
            println!("  removed dir  {}", d);
        }
    }

    // ── Hot-file history ─────────────────────────────────────────────────────
    let proj_index = record
        .project
        .as_deref()
        .and_then(|p| hotfiles.get(p))
        .or_else(|| hotfiles.get(""));

    if !per_file_edits.is_empty() {
        println!("\nHot-file history:");
        let files: Vec<_> = {
            let mut f: Vec<_> = per_file_edits.iter().collect();
            f.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            f
        };
        for (file, _) in &files {
            let short = strip_prefix(file, record.project.as_deref());
            let entry = proj_index.and_then(|m| m.get(file.as_str()).or_else(|| m.get(short)));
            match entry {
                None => println!("  {:<45} (new — no history)", short),
                Some(e) => println!("  {:<45} {}", short, format_hotfile_entry(e)),
            }
        }
    }
}

fn format_hotfile_entry(e: &HotFileEntry) -> String {
    let retention = match e.avg_retention {
        Some(r) => format!("avg {:.0}% retention", r * 100.0),
        None => "no retention data".to_string(),
    };
    let sessions = format!(
        "{} session{}",
        e.sessions_seen,
        if e.sessions_seen == 1 { "" } else { "s" }
    );
    let severity = match &e.last_severity {
        Some(s) => format!("  · last: {:?}", s),
        None => String::new(),
    };
    format!("{}  ·  {}{}", retention, sessions, severity)
}

fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Strip an absolute path down to something readable.
/// If it starts with the project name (last segment of cwd), trim that prefix.
fn strip_prefix<'a>(path: &'a str, project: Option<&'a str>) -> &'a str {
    // Try stripping an absolute path prefix ending in the project name.
    if let Some(proj) = project {
        // Walk backwards looking for "/<proj>/"
        let needle = format!("/{proj}/");
        if let Some(pos) = path.rfind(&needle) {
            return &path[pos + needle.len()..];
        }
        // Maybe it IS the project root.
        let needle2 = format!("/{proj}");
        if path == needle2 {
            return proj;
        }
    }
    // Strip leading slash as a last resort.
    path.trim_start_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_seconds() {
        assert_eq!(format_duration(45), "45s");
    }

    #[test]
    fn format_duration_minutes() {
        assert_eq!(format_duration(90), "1m");
        assert_eq!(format_duration(3599), "59m");
    }

    #[test]
    fn format_duration_hours() {
        assert_eq!(format_duration(3661), "1h1m");
    }

    #[test]
    fn strip_prefix_absolute() {
        assert_eq!(
            strip_prefix("/home/user/myproject/src/main.rs", Some("myproject")),
            "src/main.rs"
        );
    }

    #[test]
    fn strip_prefix_no_project() {
        assert_eq!(
            strip_prefix("/home/user/src/main.rs", None),
            "home/user/src/main.rs"
        );
    }

    #[test]
    fn strip_prefix_no_match() {
        assert_eq!(
            strip_prefix("/other/path/file.rs", Some("myproject")),
            "other/path/file.rs"
        );
    }
}
