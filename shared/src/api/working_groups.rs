//! Working groups: a lead session that tasks a set of worker sessions.
//!
//! A group belongs to one user and holds sessions that user owns. At most one
//! lane is the lead, shown as the group's conversation; the workers are shown
//! as cards. Each lane carries a one-line status, which the session's agent
//! can set with `agent-portal group status`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A worker currently waiting for human approval. Prompt contents stay in its session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupBlocker {
    pub session_id: Uuid,
    pub session_name: String,
}

/// Longest group name, in characters.
pub const MAX_GROUP_NAME_LEN: usize = 120;

/// Longest group goal, in characters.
pub const MAX_GROUP_GOAL_LEN: usize = 2000;

/// Longest lane status line, in characters. Longer lines are cut, not refused,
/// so an agent's shell call never fails on length.
pub const MAX_GROUP_STATUS_LEN: usize = 80;

/// Most lanes one group may hold.
pub const MAX_GROUP_LANES: usize = 16;

/// Model the summarizer uses unless the group names another.
pub const DEFAULT_SUMMARIZER_MODEL: &str = "haiku";

/// Longest summarizer model name, in characters.
pub const MAX_SUMMARIZER_MODEL_LEN: usize = 64;

/// Longest card summary, in characters.
pub const MAX_GROUP_SUMMARY_LEN: usize = 320;

/// Most lines a card summary keeps.
pub const MAX_GROUP_SUMMARY_LINES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneRole {
    /// Coordinates the others; shown first and wider.
    Lead,
    Worker,
}

impl LaneRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Worker => "worker",
        }
    }
}

impl std::str::FromStr for LaneRole {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "lead" => Ok(Self::Lead),
            "worker" => Ok(Self::Worker),
            _ => Err(()),
        }
    }
}

/// One session's place in a group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupLane {
    pub session_id: Uuid,
    pub role: LaneRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_line: Option<String>,
    /// UTC ISO-8601 timestamp of the last status change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_updated_at: Option<String>,
    /// The summarizer's latest few lines on this lane's work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// UTC ISO-8601 timestamp of the last summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkingGroupInfo {
    pub id: Uuid,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Model that summarizes the worker lanes for their cards; `None` turns
    /// the summarizer off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer_model: Option<String>,
    /// Lanes in display order.
    pub lanes: Vec<GroupLane>,
}

impl WorkingGroupInfo {
    pub fn lead(&self) -> Option<&GroupLane> {
        self.lanes.iter().find(|lane| lane.role == LaneRole::Lead)
    }
}

/// `GET /api/groups`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkingGroupListResponse {
    pub groups: Vec<WorkingGroupInfo>,
}

/// A lane as the client asks for it; order is display order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneAssignment {
    pub session_id: Uuid,
    pub role: LaneRole,
}

/// `POST /api/groups`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateWorkingGroupRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default)]
    pub lanes: Vec<LaneAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer_model: Option<String>,
    /// Ask the lead to begin work when delivering its group membership reminder.
    #[serde(default)]
    pub brief_lead: bool,
}

/// `PATCH /api/groups/{id}`. `lanes`, when present, replaces the group's
/// membership and order; a session that stays keeps its status line.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateWorkingGroupRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `Some("")` clears the goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<Vec<LaneAssignment>>,
    /// `Some("")` turns the summarizer off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer_model: Option<String>,
}

/// `POST /api/agent/sessions/{id}/group-status`. `None` clears the line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupStatusRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

/// The stored form of a status line: the first line only, trimmed, cut to
/// [`MAX_GROUP_STATUS_LEN`] characters with a trailing ellipsis. Blank
/// becomes `None`.
pub fn normalize_status_line(line: &str) -> Option<String> {
    let first = line.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return None;
    }
    if first.chars().count() <= MAX_GROUP_STATUS_LEN {
        return Some(first.to_string());
    }
    let mut cut: String = first.chars().take(MAX_GROUP_STATUS_LEN - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    Some(cut)
}

/// The stored form of a card summary: blank lines dropped, each line trimmed,
/// at most [`MAX_GROUP_SUMMARY_LINES`] lines and [`MAX_GROUP_SUMMARY_LEN`]
/// characters, cut with a trailing ellipsis. Blank becomes `None`.
pub fn normalize_summary(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let truncated_lines = lines.len() > MAX_GROUP_SUMMARY_LINES;
    let joined = lines
        .into_iter()
        .take(MAX_GROUP_SUMMARY_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if joined.is_empty() {
        return None;
    }
    if joined.chars().count() <= MAX_GROUP_SUMMARY_LEN && !truncated_lines {
        return Some(joined);
    }
    let mut cut: String = joined.chars().take(MAX_GROUP_SUMMARY_LEN - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    Some(cut)
}

/// Lanes a client may ask for: no duplicates, at most one lead, at most
/// [`MAX_GROUP_LANES`].
pub fn validate_lanes(lanes: &[LaneAssignment]) -> Result<(), &'static str> {
    if lanes.len() > MAX_GROUP_LANES {
        return Err("too many lanes in one group");
    }
    if lanes.iter().filter(|l| l.role == LaneRole::Lead).count() > 1 {
        return Err("a group has at most one lead");
    }
    let mut seen = std::collections::HashSet::new();
    if !lanes.iter().all(|l| seen.insert(l.session_id)) {
        return Err("a session appears twice in the group");
    }
    Ok(())
}

/// A summarizer model name as stored: trimmed, blank meaning off. It is
/// passed to an agent CLI as a `--model` value, so only name characters are
/// accepted.
pub fn validate_summarizer_model(model: &str) -> Result<Option<String>, &'static str> {
    let model = model.trim();
    if model.is_empty() {
        return Ok(None);
    }
    if model.chars().count() > MAX_SUMMARIZER_MODEL_LEN {
        return Err("summarizer model name is too long");
    }
    let valid = !model.starts_with('-')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '[' | ']'));
    if !valid {
        return Err("summarizer model name has unexpected characters");
    }
    Ok(Some(model.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_keep_a_few_trimmed_lines_under_the_limit() {
        assert_eq!(normalize_summary(" \n\n "), None);
        assert_eq!(
            normalize_summary("  Writing tests \n\n  Blocked on review ").as_deref(),
            Some("Writing tests\nBlocked on review")
        );
        let many = "a\nb\nc\nd\ne";
        assert_eq!(normalize_summary(many).as_deref(), Some("a\nb\nc\nd…"));
        let long = normalize_summary(&"x".repeat(1000)).unwrap();
        assert_eq!(long.chars().count(), MAX_GROUP_SUMMARY_LEN);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn summarizer_models_are_plain_names() {
        assert_eq!(validate_summarizer_model("  "), Ok(None));
        assert_eq!(
            validate_summarizer_model(" claude-haiku-5-5 "),
            Ok(Some("claude-haiku-5-5".into()))
        );
        assert!(validate_summarizer_model("--dangerously-skip-permissions").is_err());
        assert!(validate_summarizer_model("haiku; rm -rf").is_err());
        assert!(validate_summarizer_model(&"a".repeat(65)).is_err());
    }

    #[test]
    fn status_lines_keep_one_trimmed_line_and_cut_at_the_limit() {
        assert_eq!(normalize_status_line("  \n"), None);
        assert_eq!(
            normalize_status_line("  migrating 3/7 \nmore detail").as_deref(),
            Some("migrating 3/7")
        );
        let long = "é".repeat(100);
        let cut = normalize_status_line(&long).unwrap();
        assert_eq!(cut.chars().count(), MAX_GROUP_STATUS_LEN);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn lanes_reject_duplicates_and_a_second_lead() {
        let lane = |role| LaneAssignment {
            session_id: Uuid::new_v4(),
            role,
        };
        assert!(validate_lanes(&[lane(LaneRole::Lead), lane(LaneRole::Worker)]).is_ok());
        assert!(validate_lanes(&[lane(LaneRole::Lead), lane(LaneRole::Lead)]).is_err());
        let twice = lane(LaneRole::Worker);
        assert!(validate_lanes(&[twice.clone(), twice]).is_err());
        let many: Vec<_> = (0..=MAX_GROUP_LANES)
            .map(|_| lane(LaneRole::Worker))
            .collect();
        assert!(validate_lanes(&many[..16]).is_ok());
        assert!(validate_lanes(&many).is_err());
    }

    #[test]
    fn roles_round_trip_through_their_strings() {
        for role in [LaneRole::Lead, LaneRole::Worker] {
            assert_eq!(role.as_str().parse::<LaneRole>(), Ok(role));
        }
    }
}
