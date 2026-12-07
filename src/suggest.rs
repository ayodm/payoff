//! `payoff suggest` — reads captured waste pinpoints and emits ranked CLAUDE.md
//! rules targeting the most costly repeated-waste patterns.
//!
//! Works entirely from data in `~/.claude/payoff/`. Never writes to any CLAUDE.md.

use crate::model::{PinpointSeverity, SessionRecord};
use crate::report::load_sessions_since;
use crate::storage::load_archive_since;
use anyhow::Result;
use std::collections::HashMap;

pub fn run(since: &str, project: Option<&str>) -> Result<()> {
    let cutoff = crate::report::parse_since(since)?;
    let mut sessions = load_sessions_since(cutoff)?;
    sessions.extend(load_archive_since(cutoff)?);

    if let Some(proj) = project {
        sessions.retain(|s| s.project.as_deref() == Some(proj));
    }

    let entries = aggregate_pinpoints(&sessions);
    let output = render_suggestions(since, &entries, &sessions);
    print!("{output}");
    Ok(())
}

/// Per-session data for one file across the window.
pub struct SessionPoint {
    pub edits: u32,
    pub retention: f64,
    #[allow(dead_code)]
    pub severity: PinpointSeverity,
    /// Edit+Write / Read ratio from this session's tool_sequence.
    pub edit_read_ratio: f64,
}

/// All sessions that produced a waste pinpoint for the same file.
pub struct FileEntry {
    pub file: String,
    pub points: Vec<SessionPoint>,
}

impl FileEntry {
    pub fn session_count(&self) -> usize {
        self.points.len()
    }

    pub fn avg_edits(&self) -> f64 {
        let sum: u32 = self.points.iter().map(|p| p.edits).sum();
        sum as f64 / self.points.len() as f64
    }

    pub fn avg_retention(&self) -> f64 {
        let sum: f64 = self.points.iter().map(|p| p.retention).sum();
        sum / self.points.len() as f64
    }

    /// Higher = worse. Primary sort key.
    pub fn waste_score(&self) -> f64 {
        self.avg_edits() * (1.0 - self.avg_retention())
    }

    pub fn has_zero_retention(&self) -> bool {
        self.points.iter().any(|p| p.retention < 0.01)
    }

    pub fn avg_edit_read_ratio(&self) -> f64 {
        let sum: f64 = self.points.iter().map(|p| p.edit_read_ratio).sum();
        sum / self.points.len() as f64
    }

    pub fn has_multi_edit_session(&self) -> bool {
        self.points.iter().any(|p| p.edits >= 3)
    }
}

pub enum Rule {
    DoNotRecreate,
    ReadFullyFirst,
    Checkpoint,
    ReadFirst,
}

pub fn select_rule(entry: &FileEntry) -> Rule {
    if entry.has_zero_retention() {
        Rule::DoNotRecreate
    } else if entry.avg_edit_read_ratio() > 2.0 {
        Rule::ReadFullyFirst
    } else if entry.has_multi_edit_session() && entry.avg_edits() >= 3.0 {
        Rule::Checkpoint
    } else {
        Rule::ReadFirst
    }
}

fn edit_read_ratio(seq: &[String]) -> f64 {
    let edits = seq
        .iter()
        .filter(|t| {
            t.as_str() == "Edit"
                || t.as_str() == "Write"
                || t.as_str() == "MultiEdit"
                || t.as_str() == "NotebookEdit"
        })
        .count();
    let reads = seq.iter().filter(|t| t.as_str() == "Read").count();
    edits as f64 / reads.max(1) as f64
}

fn aggregate_pinpoints(sessions: &[SessionRecord]) -> Vec<FileEntry> {
    let mut by_file: HashMap<String, FileEntry> = HashMap::new();

    for session in sessions {
        let pinpoints = match crate::git_history::pinpoint_waste(session) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pinpoints.is_empty() {
            continue;
        }

        let ratio = edit_read_ratio(&session.tool_sequence);

        for pinpoint in pinpoints {
            let entry = by_file
                .entry(pinpoint.file.clone())
                .or_insert_with(|| FileEntry {
                    file: pinpoint.file.clone(),
                    points: Vec::new(),
                });
            entry.points.push(SessionPoint {
                edits: pinpoint.edits,
                retention: pinpoint.retention,
                severity: pinpoint.severity,
                edit_read_ratio: ratio,
            });
        }
    }

    let mut entries: Vec<FileEntry> = by_file
        .into_values()
        .filter(|e| e.session_count() >= 2)
        .collect();

    entries.sort_by(|a, b| b.waste_score().partial_cmp(&a.waste_score()).unwrap());
    entries.truncate(10);
    entries
}

pub fn render_suggestions(
    since: &str,
    entries: &[FileEntry],
    sessions: &[SessionRecord],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# payoff suggest — top waste patterns (last {since})\n"
    ));
    out.push_str("# Paste the relevant rules into your project CLAUDE.md.\n");

    let struct_rules = crate::structure::suggest_rules(sessions);

    if entries.is_empty() && struct_rules.is_empty() {
        out.push_str("#\n");
        out.push_str("# Not enough repeated waste patterns found yet.\n");
        out.push_str("# Need ≥ 2 sessions with pinpoints on the same file.\n");
        return out;
    }

    // Structural rules first — they're project-wide, not file-specific.
    if !struct_rules.is_empty() {
        out.push_str("\n## Structure\n");
        for rule in &struct_rules {
            out.push_str(&format!("{}\n", rule.claude_md_text()));
        }
    }

    let high: Vec<&FileEntry> = entries.iter().filter(|e| e.waste_score() >= 5.0).collect();
    let medium: Vec<&FileEntry> = entries.iter().filter(|e| e.waste_score() < 5.0).collect();

    if !high.is_empty() {
        out.push_str("\n## High priority (waste score ≥ 5.0)\n");
        for entry in &high {
            out.push_str(&format_entry(entry));
        }
    }
    if !medium.is_empty() {
        out.push_str("\n## Medium priority (waste score < 5.0)\n");
        for entry in &medium {
            out.push_str(&format_entry(entry));
        }
    }

    out
}

fn format_entry(entry: &FileEntry) -> String {
    let file = &entry.file;
    let filename = std::path::Path::new(file)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(file.as_str());

    let n = entry.session_count();
    let avg_edits = entry.avg_edits();
    let avg_ret_pct = entry.avg_retention() * 100.0;
    let ratio = entry.avg_edit_read_ratio();

    let stats = format!(
        "{n} session{s} · avg {avg_edits:.0} edits · avg {avg_ret_pct:.0}% retention · Edit/Read ratio {ratio:.1}×",
        s = if n == 1 { "" } else { "s" }
    );

    let rule = select_rule(entry);
    let rule_text = render_rule(&rule, file, filename);

    format!("\n# {file}\n# {stats}\n{rule_text}\n")
}

fn render_rule(rule: &Rule, file: &str, filename: &str) -> String {
    match rule {
        Rule::DoNotRecreate => format!(
            "> Do not recreate `{filename}` — changes to it were fully reverted in multiple sessions.\n\
             > Check git log before touching `{file}`."
        ),
        Rule::ReadFullyFirst => format!(
            "> Read `{file}` in full before making any edits.\n\
             > High Edit/Read ratio suggests edits were made without full context."
        ),
        Rule::Checkpoint => format!(
            "> After each edit to `{file}`, run the relevant tests before continuing.\n\
             > This file has been edited multiple times per session without changes sticking."
        ),
        Rule::ReadFirst => format!(
            "> Always read `{file}` in full before editing.\n\
             > Low retention across multiple sessions suggests missed context."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(
        retention: f64,
        edits: u32,
        edit_read_ratio: f64,
        n_sessions: usize,
    ) -> FileEntry {
        FileEntry {
            file: "src/foo.rs".to_string(),
            points: (0..n_sessions)
                .map(|_| SessionPoint {
                    edits,
                    retention,
                    severity: PinpointSeverity::Severe,
                    edit_read_ratio,
                })
                .collect(),
        }
    }

    #[test]
    fn waste_score_is_edits_times_loss() {
        let e = make_entry(0.2, 5, 1.0, 2);
        assert!(
            (e.waste_score() - 4.0).abs() < 1e-6,
            "got {}",
            e.waste_score()
        );
    }

    #[test]
    fn zero_retention_picks_do_not_recreate() {
        let e = make_entry(0.0, 5, 1.0, 2);
        assert!(matches!(select_rule(&e), Rule::DoNotRecreate));
    }

    #[test]
    fn high_ratio_picks_read_fully_first() {
        let e = make_entry(0.3, 5, 3.0, 2);
        assert!(matches!(select_rule(&e), Rule::ReadFullyFirst));
    }

    #[test]
    fn multi_edit_picks_checkpoint() {
        let e = make_entry(0.4, 4, 1.5, 2);
        assert!(matches!(select_rule(&e), Rule::Checkpoint));
    }

    #[test]
    fn low_edits_picks_read_first() {
        let e = make_entry(0.3, 1, 1.5, 2);
        assert!(matches!(select_rule(&e), Rule::ReadFirst));
    }

    #[test]
    fn not_enough_data_when_no_entries() {
        let out = render_suggestions("30d", &[], &[]);
        assert!(out.contains("Not enough repeated waste patterns"));
    }

    #[test]
    fn high_priority_section_appears_above_threshold() {
        let e = make_entry(0.05, 8, 1.0, 2);
        // waste_score = 8 * 0.95 = 7.6 ≥ 5.0
        let entries = vec![e];
        let out = render_suggestions("30d", &entries, &[]);
        assert!(out.contains("High priority"), "got: {out}");
        assert!(!out.contains("Medium priority"), "got: {out}");
    }

    #[test]
    fn medium_priority_section_below_threshold() {
        let e = make_entry(0.4, 4, 1.5, 2);
        // waste_score = 4 * 0.6 = 2.4 < 5.0
        let entries = vec![e];
        let out = render_suggestions("30d", &entries, &[]);
        assert!(out.contains("Medium priority"), "got: {out}");
        assert!(!out.contains("High priority"), "got: {out}");
    }

    #[test]
    fn since_label_appears_in_header() {
        let out = render_suggestions("14d", &[], &[]);
        assert!(out.contains("last 14d"), "got: {out}");
    }

    #[test]
    fn edit_read_ratio_floor_at_one_read() {
        let seq: Vec<String> = vec!["Edit".into(), "Edit".into(), "Bash".into()];
        let ratio = super::edit_read_ratio(&seq);
        // 2 edits, 0 reads → denominator clamped to 1 → ratio = 2.0
        assert!((ratio - 2.0).abs() < 1e-6, "got {ratio}");
    }

    #[test]
    fn edit_read_ratio_balanced() {
        let seq: Vec<String> = vec!["Read".into(), "Edit".into(), "Read".into(), "Edit".into()];
        let ratio = super::edit_read_ratio(&seq);
        // 2 edits / 2 reads = 1.0
        assert!((ratio - 1.0).abs() < 1e-6, "got {ratio}");
    }
}
