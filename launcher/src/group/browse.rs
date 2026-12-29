use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde::Serialize;
use shared::api::{AgentSessionInfo, GroupLane, WorkingGroupInfo, WorkingGroupListResponse};
use uuid::Uuid;

use crate::message;

/// A launcher may belong to someone other than the calling session. Keep the
/// bound token paired with its own Portal, including when that Portal denies
/// a scoped worker access to account-wide project data.
fn credentials() -> Result<(String, String)> {
    match (
        std::env::var("PORTAL_SESSION_BACKEND").ok(),
        std::env::var("PORTAL_SESSION_TOKEN").ok(),
    ) {
        (Some(backend), Some(token)) if !backend.is_empty() && !token.is_empty() => Ok((
            shared::urls::ws_to_http(&backend)
                .trim_end_matches('/')
                .to_owned(),
            token,
        )),
        (None, None) => message::api_base(),
        _ => bail!("Incomplete Portal session credentials"),
    }
}

async fn groups(client: &Client, base: &str, token: &str) -> Result<Vec<WorkingGroupInfo>> {
    let response = message::request_with_retry(true, || {
        client
            .get(format!("{base}/api/groups"))
            .bearer_auth(token)
            .send()
    })
    .await?;
    let mut groups = response
        .json::<WorkingGroupListResponse>()
        .await
        .context("invalid working group list")?
        .groups;
    groups.sort_by_cached_key(|group| (group.name.to_lowercase(), group.id));
    Ok(groups)
}

#[derive(Serialize)]
struct Project<'a> {
    id: Uuid,
    name: &'a str,
    goal: Option<&'a str>,
}

impl<'a> From<&'a WorkingGroupInfo> for Project<'a> {
    fn from(group: &'a WorkingGroupInfo) -> Self {
        Self {
            id: group.id,
            name: &group.name,
            goal: group.goal.as_deref(),
        }
    }
}

pub(super) async fn list(json: bool) -> Result<()> {
    let (base, token) = credentials()?;
    let projects = groups(&Client::new(), &base, &token).await?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&projects.iter().map(Project::from).collect::<Vec<_>>())?
        );
    } else if projects.is_empty() {
        println!("No accessible working groups.");
    } else {
        for group in projects {
            println!(
                "{}  {}  {}",
                group.id,
                group.name,
                group.goal.as_deref().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn named<'a>(groups: &'a [WorkingGroupInfo], target: &str) -> Result<&'a WorkingGroupInfo> {
    if let Ok(id) = target.parse::<Uuid>() {
        if let Some(group) = groups.iter().find(|g| g.id == id) {
            return Ok(group);
        }
    }
    let mut matches = groups.iter().filter(|g| g.name == target);
    let first = matches
        .next()
        .ok_or_else(|| anyhow!("No accessible group matches '{target}'"))?;
    if matches.next().is_some() {
        bail!("Multiple groups are named '{target}'. Use a UUID from agent-portal group list.");
    }
    Ok(first)
}

#[derive(Serialize)]
struct Member<'a> {
    #[serde(flatten)]
    lane: &'a GroupLane,
    session_name: Option<&'a str>,
    activity: Option<&'a str>,
    connected: Option<bool>,
    awaiting_permission: Option<bool>,
}

#[derive(Serialize)]
struct Overview<'a> {
    #[serde(flatten)]
    project: Project<'a>,
    members: Vec<Member<'a>>,
}

pub(super) async fn show(target: Option<&str>, json: bool) -> Result<()> {
    let (base, token) = credentials()?;
    let client = Client::new();
    let groups = groups(&client, &base, &token).await?;
    let group = if let Some(target) = target {
        named(&groups, target)?
    } else {
        let id: Uuid = message::current_session_id(&client, &base, &token)
            .await?
            .parse()?;
        groups.iter().find(|g| g.lanes.iter().any(|l| l.session_id == id))
            .context("This session is outside a working group. Use agent-portal group list to choose one.")?
    };
    let sessions = message::fetch_sessions(&client, &base, &token).await?;
    let members = group
        .lanes
        .iter()
        .map(|lane| {
            let session: Option<&AgentSessionInfo> =
                sessions.sessions.iter().find(|s| s.id == lane.session_id);
            Member {
                lane,
                session_name: session.map(|s| s.session_name.as_str()),
                activity: session.map(message::session_activity_label),
                connected: session.map(message::session_is_connected),
                awaiting_permission: session.map(|s| s.awaiting_permission),
            }
        })
        .collect();
    let overview = Overview {
        project: group.into(),
        members,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&overview)?);
        return Ok(());
    }
    println!("{}  {}", group.name, group.id);
    if let Some(goal) = &group.goal {
        println!("{goal}");
    }
    for m in overview.members {
        let state = if m.connected == Some(false) {
            "offline"
        } else if m.awaiting_permission == Some(true) {
            "awaiting approval"
        } else {
            m.activity.unwrap_or("unknown")
        };
        println!(
            "{}  {}  {}  {state}",
            m.lane.role.as_str(),
            m.session_name.unwrap_or("(unavailable)"),
            m.lane.session_id
        );
        for (label, value, updated) in [
            ("Status", &m.lane.status_line, &m.lane.status_updated_at),
            ("Summary", &m.lane.summary, &m.lane.summary_updated_at),
        ] {
            if let Some(value) = value {
                let time = updated
                    .as_ref()
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default();
                println!("  {label}{time}: {value}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_names_require_id() {
        let make = || WorkingGroupInfo {
            id: Uuid::new_v4(),
            name: "A".into(),
            goal: None,
            summarizer_model: None,
            lanes: vec![],
        };
        let groups = [make(), make()];
        assert!(named(&groups, "A").is_err());
        assert_eq!(
            named(&groups, &groups[1].id.to_string()).unwrap().id,
            groups[1].id
        );
        assert!(named(&groups, "unknown").is_err());
    }
}
