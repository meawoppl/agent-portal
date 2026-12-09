//! Working groups: a set of sessions shown side by side as lanes.
//!
//! A group belongs to one user and holds sessions that user owns. At most one
//! lane is the lead. Each lane carries a one-line status that the session's
//! agent sets with `agent-portal group status`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Longest group name, in characters.
pub const MAX_GROUP_NAME_LEN: usize = 120;

/// Longest group goal, in characters.
pub const MAX_GROUP_GOAL_LEN: usize = 2000;

/// Longest lane status line, in characters. Longer lines are cut, not refused,
/// so an agent's shell call never fails on length.
pub const MAX_GROUP_STATUS_LEN: usize = 80;

/// Most lanes one group may hold.
pub const MAX_GROUP_LANES: usize = 8;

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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkingGroupInfo {
    pub id: Uuid,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Lanes in display order.
    pub lanes: Vec<GroupLane>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(validate_lanes(&many).is_err());
    }

    #[test]
    fn roles_round_trip_through_their_strings() {
        for role in [LaneRole::Lead, LaneRole::Worker] {
            assert_eq!(role.as_str().parse::<LaneRole>(), Ok(role));
        }
    }
}
