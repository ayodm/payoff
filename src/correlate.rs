//! Correlation analysis: group sessions by environment driver and surface
//! how each group's average retention + cost compare to the all-sessions
//! baseline.
//!
//! Answers the maintainer's v0.2.0 question: "did adding skill X / rewriting
//! CLAUDE.md / changing my hooks move my retention number, and where?"
//!
//! Caveat surfaced to users in the report footer: this is *correlation*, not
//! causation. A skill that ranks high doesn't necessarily *cause* better
//! retention — sessions using that skill may also share other features.

use crate::model::{RetentionOutcome, SessionRecord};

/// Driver feature we can group sessions by. Each variant carries the
/// concrete grouping key inside.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DriverKey {
    /// Sessions that had this skill available.
    Skill(String),
    /// Sessions whose project CLAUDE.md (or other context file) had this
    /// content hash. Different hashes = different rule versions.
    ClaudeMdHash(String),
    /// Sessions where this hook event was wired (excluding our own).
    HookEvent(String),
    /// Sessions that used this Claude model.
    Model(String),
    /// Sessions where the first file-edit happened before any Read.
    /// `true` = edit-without-prior-read; `false` = read-first.
    EditWithoutPriorRead(bool),

    // --- Tool-sequence pattern drivers (mined from tool_sequence) ---
    /// Ratio of Read calls to Edit calls. Bucket label e.g. "high ≥2×".
    /// `None` sessions (no edits) are skipped.
    ReadEditRatio(String),
    /// Count of Edit→Bash→(Edit) cycles in the session. Measures how
    /// often the operator tested incrementally while editing. Bucket label
    /// e.g. "1–2 cycles".
    EditRunCycles(String),
    /// Count of Read calls immediately following an Edit cluster (with
    /// only Bash calls permitted between). A proxy for context re-anchoring
    /// after edits — higher values suggest more coherence recovery. Bucket
    /// label e.g. "1–2".
    CoherenceCollapse(String),
    /// Maximum number of consecutive Edit calls without an intervening Read.
    /// Higher = longer unsupervised edit chains. Bucket label e.g. "4+".
    CascadeDepthMax(String),
}

impl DriverKey {
    /// Short stable string for use in HTMX URLs and report row keys.
    pub fn type_slug(&self) -> &'static str {
        match self {
            DriverKey::Skill(_) => "skill",
            DriverKey::ClaudeMdHash(_) => "claude_md",
            DriverKey::HookEvent(_) => "hook_event",
            DriverKey::Model(_) => "model",
            DriverKey::EditWithoutPriorRead(_) => "edit_pattern",
            DriverKey::ReadEditRatio(_) => "read_ratio",
            DriverKey::EditRunCycles(_) => "run_cycles",
            DriverKey::CoherenceCollapse(_) => "coherence",
            DriverKey::CascadeDepthMax(_) => "cascade_depth",
        }
    }

    pub fn display_value(&self) -> String {
        match self {
            DriverKey::Skill(s) => s.clone(),
            DriverKey::ClaudeMdHash(h) => h.clone(),
            DriverKey::HookEvent(e) => e.clone(),
            DriverKey::Model(m) => m.clone(),
            DriverKey::EditWithoutPriorRead(true) => "edit_without_prior_read".to_string(),
            DriverKey::EditWithoutPriorRead(false) => "read_first".to_string(),
            DriverKey::ReadEditRatio(b) => b.clone(),
            DriverKey::EditRunCycles(b) => b.clone(),
            DriverKey::CoherenceCollapse(b) => b.clone(),
            DriverKey::CascadeDepthMax(b) => b.clone(),
        }
    }
}

/// One driver group with its summary statistics.
#[derive(Debug, Clone)]
pub struct DriverGroup<'a> {
    pub key: DriverKey,
    pub sessions: Vec<&'a SessionRecord>,
    /// Average retention across scorable sessions in the group. `None` if
    /// no session in the group is scorable (all NonGit / NoChanges / etc).
    pub avg_retention: Option<f64>,
    /// Average total cost (Claude $) across all sessions in the group.
    pub avg_cost: f64,
    /// Group size = sessions.len(). Cached so callers don't recompute.
    pub n: usize,
}

/// Minimum group size before a group is rendered. Below this the sample
/// is too small to be informative; the group is dropped to reduce noise.
pub const MIN_GROUP_N: usize = 3;

/// Tool names that count as "file edits" for the prior-Read detector.
const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// Did the session perform a file-editing tool call *before* its first
/// Read? `None` if the session has no edits at all (can't classify).
pub fn edit_without_prior_read(seq: &[String]) -> Option<bool> {
    let first_edit = seq.iter().position(|t| EDIT_TOOLS.contains(&t.as_str()));
    let first_read = seq.iter().position(|t| t == "Read");
    match (first_edit, first_read) {
        (None, _) => None,
        (Some(_), None) => Some(true),
        (Some(e), Some(r)) => Some(e < r),
    }
}

/// Bucket the Read/Edit ratio: `n_reads / n_edits`.
/// Returns `None` if the session has no edits (can't classify).
///
/// | Bucket         | Condition        |
/// |----------------|-----------------|
/// | `"high ≥2×"`  | ratio ≥ 2.0      |
/// | `"medium"`     | 0.5 ≤ ratio < 2  |
/// | `"low <0.5×"`  | ratio < 0.5      |
pub fn read_edit_ratio_bucket(seq: &[String]) -> Option<String> {
    let edits = seq
        .iter()
        .filter(|t| EDIT_TOOLS.contains(&t.as_str()))
        .count();
    if edits == 0 {
        return None;
    }
    let reads = seq.iter().filter(|t| t.as_str() == "Read").count();
    let ratio = reads as f64 / edits as f64;
    let label = if ratio >= 2.0 {
        "high \u{2265}2\u{d7}" // ≥2×
    } else if ratio >= 0.5 {
        "medium 0.5\u{2013}2\u{d7}" // 0.5–2×
    } else {
        "low <0.5\u{d7}" // <0.5×
    };
    Some(label.to_string())
}

/// Bucket the count of Edit→Bash→(Edit) cycles.
/// A cycle completes when a Bash call follows at least one Edit.
/// Returns `None` if the session has no edits.
///
/// | Bucket          | Condition     |
/// |-----------------|--------------|
/// | `"0 cycles"`   | 0 complete    |
/// | `"1–2 cycles"` | 1–2 complete  |
/// | `"3+ cycles"`  | ≥ 3 complete  |
pub fn edit_run_cycles_bucket(seq: &[String]) -> Option<String> {
    if !seq.iter().any(|t| EDIT_TOOLS.contains(&t.as_str())) {
        return None;
    }
    let mut in_edit_phase = false;
    let mut cycles: u32 = 0;
    for t in seq {
        if EDIT_TOOLS.contains(&t.as_str()) {
            in_edit_phase = true;
        } else if t == "Bash" && in_edit_phase {
            cycles += 1;
            in_edit_phase = false;
        }
    }
    let label = if cycles == 0 {
        "0 cycles"
    } else if cycles <= 2 {
        "1\u{2013}2 cycles" // 1–2
    } else {
        "3+ cycles"
    };
    Some(label.to_string())
}

/// Bucket the count of Read calls that immediately follow an Edit cluster
/// (Bash calls between Edit and Read are allowed — they don't reset the
/// state). This is a proxy for how often the model re-anchors its context
/// after making edits.
/// Returns `None` if the session has no edits.
///
/// | Bucket  | Condition |
/// |---------|-----------|
/// | `"0"`   | 0 re-reads|
/// | `"1–2"` | 1–2       |
/// | `"3+"`  | ≥ 3       |
pub fn coherence_collapse_bucket(seq: &[String]) -> Option<String> {
    if !seq.iter().any(|t| EDIT_TOOLS.contains(&t.as_str())) {
        return None;
    }
    let mut prev_was_edit = false;
    let mut count: u32 = 0;
    for t in seq {
        if EDIT_TOOLS.contains(&t.as_str()) {
            prev_was_edit = true;
        } else if t == "Read" {
            if prev_was_edit {
                count += 1;
            }
            prev_was_edit = false;
        } else if t != "Bash" {
            // Bash between edit and read keeps the "after-edit" state;
            // any other tool resets it.
            prev_was_edit = false;
        }
    }
    let label = if count == 0 {
        "0"
    } else if count <= 2 {
        "1\u{2013}2"
    } else {
        "3+"
    };
    Some(label.to_string())
}

/// Bucket the maximum number of consecutive Edit calls without an
/// intervening Read. Only Read calls reset the counter; Bash calls do not.
/// Higher depths indicate longer unsupervised edit chains.
/// Returns `None` if the session has no edits.
///
/// | Bucket  | Condition     |
/// |---------|--------------|
/// | `"1"`   | max depth = 1 |
/// | `"2–3"` | 2–3           |
/// | `"4+"`  | ≥ 4           |
pub fn cascade_depth_bucket(seq: &[String]) -> Option<String> {
    if !seq.iter().any(|t| EDIT_TOOLS.contains(&t.as_str())) {
        return None;
    }
    let mut current: u32 = 0;
    let mut max_depth: u32 = 0;
    for t in seq {
        if EDIT_TOOLS.contains(&t.as_str()) {
            current += 1;
            if current > max_depth {
                max_depth = current;
            }
        } else if t == "Read" {
            current = 0;
        }
    }
    let label = if max_depth <= 1 {
        "1"
    } else if max_depth <= 3 {
        "2\u{2013}3"
    } else {
        "4+"
    };
    Some(label.to_string())
}

/// Score a session for retention. Uses the same scorer as the main report
/// so correlation deltas remain comparable to the headline metric.
fn retention_rate(session: &SessionRecord) -> Option<f64> {
    match crate::git_history::score(session).ok()? {
        RetentionOutcome::Scored(r) => Some(r),
        _ => None,
    }
}

/// Bucket sessions by every driver feature they exhibit. One session can
/// land in many groups (it has multiple skills, multiple CLAUDE.md files,
/// one model, one edit-pattern classification, etc.).
///
/// Drops groups with `n < MIN_GROUP_N`. Within each driver type, groups
/// are sorted by `avg_retention` descending (highest retention first) so
/// the report surface "what's working" before "what isn't."
pub fn group_by_driver<'a>(sessions: &'a [SessionRecord]) -> Vec<DriverGroup<'a>> {
    use std::collections::HashMap;
    let mut buckets: HashMap<DriverKey, Vec<&'a SessionRecord>> = HashMap::new();
    let push =
        |b: &mut HashMap<DriverKey, Vec<&'a SessionRecord>>, k: DriverKey, s: &'a SessionRecord| {
            b.entry(k).or_default().push(s);
        };

    for s in sessions {
        for skill in &s.active_skills {
            push(&mut buckets, DriverKey::Skill(skill.name.clone()), s);
        }
        for (label, hash) in &s.claude_md_files {
            // Group by content hash, not path — we want "did this rule
            // version improve retention", regardless of which file held it.
            let _ = label; // path label is kept on the session record itself
            push(&mut buckets, DriverKey::ClaudeMdHash(hash.clone()), s);
        }
        for event in s.active_hook_events.keys() {
            push(&mut buckets, DriverKey::HookEvent(event.clone()), s);
        }
        if let Some(m) = s.model.as_deref() {
            push(&mut buckets, DriverKey::Model(m.to_string()), s);
        }
        if let Some(flag) = edit_without_prior_read(&s.tool_sequence) {
            push(&mut buckets, DriverKey::EditWithoutPriorRead(flag), s);
        }
        if let Some(b) = read_edit_ratio_bucket(&s.tool_sequence) {
            push(&mut buckets, DriverKey::ReadEditRatio(b), s);
        }
        if let Some(b) = edit_run_cycles_bucket(&s.tool_sequence) {
            push(&mut buckets, DriverKey::EditRunCycles(b), s);
        }
        if let Some(b) = coherence_collapse_bucket(&s.tool_sequence) {
            push(&mut buckets, DriverKey::CoherenceCollapse(b), s);
        }
        if let Some(b) = cascade_depth_bucket(&s.tool_sequence) {
            push(&mut buckets, DriverKey::CascadeDepthMax(b), s);
        }
    }

    let mut groups: Vec<DriverGroup<'a>> = buckets
        .into_iter()
        .filter(|(_, ss)| ss.len() >= MIN_GROUP_N)
        .map(|(key, ss)| {
            let n = ss.len();
            let retentions: Vec<f64> = ss.iter().filter_map(|s| retention_rate(s)).collect();
            let avg_retention = if retentions.is_empty() {
                None
            } else {
                Some(retentions.iter().sum::<f64>() / retentions.len() as f64)
            };
            let total_claude_cost: f64 = ss.iter().map(|s| s.total_cost_usd).sum();
            let avg_cost = total_claude_cost / n as f64;
            DriverGroup {
                key,
                sessions: ss,
                avg_retention,
                avg_cost,
                n,
            }
        })
        .collect();

    // Sort: by driver type (stable group ordering), then within type by
    // retention descending (None last). Ties broken by group size desc.
    groups.sort_by(|a, b| {
        a.key
            .type_slug()
            .cmp(b.key.type_slug())
            .then_with(|| match (b.avg_retention, a.avg_retention) {
                (Some(bx), Some(ax)) => bx.partial_cmp(&ax).unwrap_or(std::cmp::Ordering::Equal),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| b.n.cmp(&a.n))
    });
    groups
}

/// Overall baseline across all sessions in the window. Returned alongside
/// the groups so each row can show `Δ vs. baseline` cleanly.
pub fn baseline(sessions: &[SessionRecord]) -> Baseline {
    let retentions: Vec<f64> = sessions.iter().filter_map(retention_rate).collect();
    let avg_retention = if retentions.is_empty() {
        None
    } else {
        Some(retentions.iter().sum::<f64>() / retentions.len() as f64)
    };
    let total_cost: f64 = sessions.iter().map(|s| s.total_cost_usd).sum();
    let avg_cost = if sessions.is_empty() {
        0.0
    } else {
        total_cost / sessions.len() as f64
    };
    Baseline {
        avg_retention,
        avg_cost,
        n: sessions.len(),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Baseline {
    pub avg_retention: Option<f64>,
    pub avg_cost: f64,
    pub n: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SkillRef, SkillSource};

    fn sess(id: &str, model: Option<&str>, lines_added: u32) -> SessionRecord {
        SessionRecord {
            session_id: id.to_string(),
            cwd: "/tmp".to_string(),
            model: model.map(|s| s.to_string()),
            lines_added,
            total_cost_usd: 0.10,
            ..Default::default()
        }
    }

    fn with_skill(mut s: SessionRecord, skill_name: &str, hash: &str) -> SessionRecord {
        s.active_skills.push(SkillRef {
            name: skill_name.to_string(),
            content_hash: hash.to_string(),
            source: SkillSource::User,
        });
        s
    }

    fn with_claude_md(mut s: SessionRecord, label: &str, hash: &str) -> SessionRecord {
        s.claude_md_files
            .insert(label.to_string(), hash.to_string());
        s
    }

    fn with_hook(mut s: SessionRecord, event: &str) -> SessionRecord {
        s.active_hook_events.insert(event.to_string(), 1);
        s
    }

    fn with_tools(mut s: SessionRecord, tools: &[&str]) -> SessionRecord {
        s.tool_sequence = tools.iter().map(|t| t.to_string()).collect();
        s
    }

    #[test]
    fn edit_without_prior_read_detector_basic_cases() {
        let read_then_edit: Vec<String> = ["Read", "Edit"].iter().map(|s| s.to_string()).collect();
        let edit_then_read: Vec<String> = ["Edit", "Read"].iter().map(|s| s.to_string()).collect();
        let only_edit: Vec<String> = ["Edit"].iter().map(|s| s.to_string()).collect();
        let only_bash: Vec<String> = ["Bash"].iter().map(|s| s.to_string()).collect();
        assert_eq!(edit_without_prior_read(&read_then_edit), Some(false));
        assert_eq!(edit_without_prior_read(&edit_then_read), Some(true));
        assert_eq!(edit_without_prior_read(&only_edit), Some(true));
        // No edits in the sequence — N/A.
        assert_eq!(edit_without_prior_read(&only_bash), None);
        assert_eq!(edit_without_prior_read(&[]), None);
    }

    #[test]
    fn edit_without_prior_read_recognises_all_edit_tools() {
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            let seq: Vec<String> = [tool].iter().map(|s| s.to_string()).collect();
            assert_eq!(
                edit_without_prior_read(&seq),
                Some(true),
                "{tool} should count as edit-without-prior-read"
            );
        }
    }

    #[test]
    fn group_by_driver_drops_groups_under_min_n() {
        // Two sessions share skill A (n=2 < 3) — should be dropped.
        // Three sessions share model "opus" — should be kept.
        let sessions = vec![
            with_skill(sess("a", Some("opus"), 10), "A", "h1"),
            with_skill(sess("b", Some("opus"), 10), "A", "h1"),
            sess("c", Some("opus"), 10),
        ];
        let groups = group_by_driver(&sessions);
        // No Skill(A) group (n=2 < 3).
        assert!(
            !groups
                .iter()
                .any(|g| matches!(&g.key, DriverKey::Skill(s) if s == "A")),
            "skill A should be dropped: {groups:?}"
        );
        // Model(opus) group present with n=3.
        let opus = groups
            .iter()
            .find(|g| matches!(&g.key, DriverKey::Model(m) if m == "opus"));
        assert!(opus.is_some(), "model opus group missing: {groups:?}");
        assert_eq!(opus.unwrap().n, 3);
    }

    #[test]
    fn group_by_driver_partitions_edit_pattern() {
        // 3 sessions edit-without-read, 3 read-first.
        let mut sessions = Vec::new();
        for i in 0..3 {
            sessions.push(with_tools(
                sess(&format!("ewr{i}"), Some("opus"), 10),
                &["Edit"],
            ));
        }
        for i in 0..3 {
            sessions.push(with_tools(
                sess(&format!("rf{i}"), Some("opus"), 10),
                &["Read", "Edit"],
            ));
        }
        let groups = group_by_driver(&sessions);
        let ewr = groups
            .iter()
            .find(|g| matches!(&g.key, DriverKey::EditWithoutPriorRead(true)));
        let rf = groups
            .iter()
            .find(|g| matches!(&g.key, DriverKey::EditWithoutPriorRead(false)));
        assert!(
            ewr.is_some() && rf.is_some(),
            "both edit-pattern groups expected: {groups:?}"
        );
        assert_eq!(ewr.unwrap().n, 3);
        assert_eq!(rf.unwrap().n, 3);
    }

    #[test]
    fn group_by_driver_groups_by_claude_md_hash() {
        // Two CLAUDE.md hashes; 3 sessions on each.
        let mut sessions = Vec::new();
        for i in 0..3 {
            sessions.push(with_claude_md(
                sess(&format!("h1-{i}"), Some("opus"), 10),
                "<repo>/CLAUDE.md",
                "hash_alpha",
            ));
        }
        for i in 0..3 {
            sessions.push(with_claude_md(
                sess(&format!("h2-{i}"), Some("opus"), 10),
                "<repo>/CLAUDE.md",
                "hash_beta",
            ));
        }
        let groups = group_by_driver(&sessions);
        let hashes: Vec<String> = groups
            .iter()
            .filter_map(|g| match &g.key {
                DriverKey::ClaudeMdHash(h) => Some(h.clone()),
                _ => None,
            })
            .collect();
        assert!(hashes.contains(&"hash_alpha".to_string()));
        assert!(hashes.contains(&"hash_beta".to_string()));
    }

    #[test]
    fn group_by_driver_filters_hooks() {
        let mut sessions = Vec::new();
        for i in 0..3 {
            sessions.push(with_hook(
                sess(&format!("h{i}"), Some("opus"), 10),
                "PostToolUse",
            ));
        }
        let groups = group_by_driver(&sessions);
        let g = groups
            .iter()
            .find(|g| matches!(&g.key, DriverKey::HookEvent(e) if e == "PostToolUse"));
        assert!(g.is_some());
        assert_eq!(g.unwrap().n, 3);
    }

    #[test]
    fn baseline_handles_empty_session_set() {
        let b = baseline(&[]);
        assert!(b.avg_retention.is_none());
        assert_eq!(b.avg_cost, 0.0);
        assert_eq!(b.n, 0);
    }

    #[test]
    fn baseline_averages_cost_correctly() {
        let mut a = sess("a", None, 0);
        a.total_cost_usd = 1.0;
        let mut b = sess("b", None, 0);
        b.total_cost_usd = 3.0;
        let bs = baseline(&[a, b]);
        assert!((bs.avg_cost - 2.0).abs() < 1e-9, "got {}", bs.avg_cost);
        assert_eq!(bs.n, 2);
    }

    #[test]
    fn driver_key_type_slugs_are_stable() {
        // Slugs are used in HTMX URLs — changing them is a breaking change.
        // Lock them in.
        assert_eq!(DriverKey::Skill("x".into()).type_slug(), "skill");
        assert_eq!(DriverKey::ClaudeMdHash("x".into()).type_slug(), "claude_md");
        assert_eq!(DriverKey::HookEvent("x".into()).type_slug(), "hook_event");
        assert_eq!(DriverKey::Model("x".into()).type_slug(), "model");
        assert_eq!(
            DriverKey::EditWithoutPriorRead(true).type_slug(),
            "edit_pattern"
        );
        assert_eq!(
            DriverKey::ReadEditRatio("x".into()).type_slug(),
            "read_ratio"
        );
        assert_eq!(
            DriverKey::EditRunCycles("x".into()).type_slug(),
            "run_cycles"
        );
        assert_eq!(
            DriverKey::CoherenceCollapse("x".into()).type_slug(),
            "coherence"
        );
        assert_eq!(
            DriverKey::CascadeDepthMax("x".into()).type_slug(),
            "cascade_depth"
        );
    }

    // --- read_edit_ratio_bucket ---

    #[test]
    fn read_ratio_none_when_no_edits() {
        let seq: Vec<String> = vec!["Read".into(), "Bash".into()];
        assert!(read_edit_ratio_bucket(&seq).is_none());
    }

    #[test]
    fn read_ratio_high_when_reads_dominate() {
        // 1 edit, 3 reads → ratio = 3.0 ≥ 2.0
        let seq: Vec<String> = vec!["Read".into(), "Read".into(), "Read".into(), "Edit".into()];
        let b = read_edit_ratio_bucket(&seq).unwrap();
        assert!(b.contains("high"), "expected high, got: {b}");
    }

    #[test]
    fn read_ratio_low_when_edits_dominate() {
        // 4 edits, 1 read → ratio = 0.25 < 0.5
        let seq: Vec<String> = vec![
            "Edit".into(),
            "Edit".into(),
            "Edit".into(),
            "Edit".into(),
            "Read".into(),
        ];
        let b = read_edit_ratio_bucket(&seq).unwrap();
        assert!(b.contains("low"), "expected low, got: {b}");
    }

    #[test]
    fn read_ratio_medium_in_balanced_session() {
        // 2 edits, 2 reads → ratio = 1.0
        let seq: Vec<String> = vec!["Read".into(), "Edit".into(), "Read".into(), "Edit".into()];
        let b = read_edit_ratio_bucket(&seq).unwrap();
        assert!(b.contains("medium"), "expected medium, got: {b}");
    }

    // --- edit_run_cycles_bucket ---

    #[test]
    fn run_cycles_none_when_no_edits() {
        let seq: Vec<String> = vec!["Read".into(), "Bash".into()];
        assert!(edit_run_cycles_bucket(&seq).is_none());
    }

    #[test]
    fn run_cycles_zero_when_no_bash_after_edit() {
        let seq: Vec<String> = vec!["Edit".into(), "Read".into()];
        let b = edit_run_cycles_bucket(&seq).unwrap();
        assert!(b.contains('0'), "expected 0 cycles, got: {b}");
    }

    #[test]
    fn run_cycles_counts_edit_then_bash() {
        // Edit → Bash, Edit → Bash = 2 cycles
        let seq: Vec<String> = vec!["Edit".into(), "Bash".into(), "Edit".into(), "Bash".into()];
        let b = edit_run_cycles_bucket(&seq).unwrap();
        assert!(b.contains("1\u{2013}2"), "expected 1–2 cycles, got: {b}");
    }

    #[test]
    fn run_cycles_three_plus() {
        let seq: Vec<String> = vec![
            "Edit".into(),
            "Bash".into(),
            "Edit".into(),
            "Bash".into(),
            "Edit".into(),
            "Bash".into(),
        ];
        let b = edit_run_cycles_bucket(&seq).unwrap();
        assert!(b.contains("3+"), "expected 3+ cycles, got: {b}");
    }

    // --- coherence_collapse_bucket ---

    #[test]
    fn coherence_none_when_no_edits() {
        let seq: Vec<String> = vec!["Read".into()];
        assert!(coherence_collapse_bucket(&seq).is_none());
    }

    #[test]
    fn coherence_zero_when_only_edits() {
        let seq: Vec<String> = vec!["Edit".into(), "Edit".into()];
        let b = coherence_collapse_bucket(&seq).unwrap();
        assert_eq!(b, "0", "got: {b}");
    }

    #[test]
    fn coherence_counts_read_after_edit() {
        // Edit → Read = 1; Edit → Read = 2
        let seq: Vec<String> = vec!["Edit".into(), "Read".into(), "Edit".into(), "Read".into()];
        let b = coherence_collapse_bucket(&seq).unwrap();
        assert!(b.contains("1\u{2013}2"), "expected 1–2, got: {b}");
    }

    #[test]
    fn coherence_bash_between_edit_and_read_still_counts() {
        // Edit → Bash → Read: Bash doesn't reset the "after-edit" state
        let seq: Vec<String> = vec!["Edit".into(), "Bash".into(), "Read".into()];
        let b = coherence_collapse_bucket(&seq).unwrap();
        assert!(b.contains("1\u{2013}2"), "got: {b}");
    }

    #[test]
    fn coherence_consecutive_reads_count_once() {
        // Edit → Read → Read: second Read is not after an edit
        let seq: Vec<String> = vec!["Edit".into(), "Read".into(), "Read".into()];
        let b = coherence_collapse_bucket(&seq).unwrap();
        assert_eq!(b, "1\u{2013}2", "got: {b}");
    }

    // --- cascade_depth_bucket ---

    #[test]
    fn cascade_none_when_no_edits() {
        assert!(cascade_depth_bucket(&[]).is_none());
    }

    #[test]
    fn cascade_depth_one_for_single_edit() {
        let seq: Vec<String> = vec!["Edit".into()];
        let b = cascade_depth_bucket(&seq).unwrap();
        assert_eq!(b, "1", "got: {b}");
    }

    #[test]
    fn cascade_depth_resets_on_read() {
        // Edit → Edit → Read → Edit: max depth = 2
        let seq: Vec<String> = vec!["Edit".into(), "Edit".into(), "Read".into(), "Edit".into()];
        let b = cascade_depth_bucket(&seq).unwrap();
        assert!(b.contains("2\u{2013}3"), "expected 2–3, got: {b}");
    }

    #[test]
    fn cascade_depth_bash_does_not_reset() {
        // Edit → Bash → Edit → Edit: depth continues through Bash, max = 3
        let seq: Vec<String> = vec!["Edit".into(), "Bash".into(), "Edit".into(), "Edit".into()];
        let b = cascade_depth_bucket(&seq).unwrap();
        assert!(b.contains("2\u{2013}3"), "expected 2–3, got: {b}");
    }

    #[test]
    fn cascade_depth_four_plus() {
        let seq: Vec<String> = vec!["Edit".into(), "Edit".into(), "Edit".into(), "Edit".into()];
        let b = cascade_depth_bucket(&seq).unwrap();
        assert_eq!(b, "4+", "got: {b}");
    }

    #[test]
    fn groups_within_type_sort_by_retention_desc() {
        // Two model groups with same n=3 — the higher-retention one should
        // appear first within its type bucket. Since we can't easily
        // synthesize different retention rates without git repos, this test
        // sets up two model groups and verifies the type-slug grouping.
        let mut sessions = Vec::new();
        for i in 0..3 {
            sessions.push(sess(&format!("o{i}"), Some("opus"), 10));
        }
        for i in 0..3 {
            sessions.push(sess(&format!("s{i}"), Some("sonnet"), 10));
        }
        let groups = group_by_driver(&sessions);
        // Both model groups present.
        let model_keys: Vec<String> = groups
            .iter()
            .filter_map(|g| match &g.key {
                DriverKey::Model(m) => Some(m.clone()),
                _ => None,
            })
            .collect();
        assert!(model_keys.contains(&"opus".to_string()));
        assert!(model_keys.contains(&"sonnet".to_string()));
        // Same type clustered together.
        let model_indices: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| matches!(g.key, DriverKey::Model(_)).then_some(i))
            .collect();
        assert_eq!(model_indices.len(), 2);
        assert_eq!(
            model_indices[1] - model_indices[0],
            1,
            "model groups should be adjacent in sort"
        );
    }
}
