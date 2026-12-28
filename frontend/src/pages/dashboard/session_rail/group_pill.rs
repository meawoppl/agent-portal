use super::sparkline::{render_group_sparkline, ActivityRef};
use super::{pill, SessionKey};
use shared::api::WorkingGroupInfo;
use std::collections::HashSet;
use uuid::Uuid;
use yew::prelude::*;

/// One slot in the rail. Members of a working group have a single shared
/// slot even if their hosts and individual hide settings differ.
pub(super) enum RailEntry {
    Session(usize),
    Group {
        group_index: usize,
        /// The lead first, followed by workers in lane order.
        members: Vec<usize>,
        /// A group stays in the visible section while any member is visible.
        anchor: Option<usize>,
    },
}

impl RailEntry {
    pub fn anchor(&self) -> Option<usize> {
        match self {
            Self::Session(i) => Some(*i),
            Self::Group { anchor, .. } => *anchor,
        }
    }

    pub fn members(&self) -> &[usize] {
        match self {
            Self::Session(i) => std::slice::from_ref(i),
            Self::Group { members, .. } => members,
        }
    }
}

pub(super) fn rail_entries(
    sessions: &[Option<SessionKey>],
    hidden: &HashSet<SessionKey>,
    groups: &[WorkingGroupInfo],
) -> (Vec<RailEntry>, Vec<RailEntry>) {
    use std::collections::HashMap;

    let eligible: HashMap<_, _> = sessions
        .iter()
        .enumerate()
        .filter_map(|(i, key)| key.map(|k| (k, i)))
        .collect();
    let visible = |i: usize| sessions[i].is_some_and(|key| !hidden.contains(&key));
    let mut claimed = HashSet::new();
    let mut entries = Vec::new();
    let mut ordered_groups: Vec<_> = groups.iter().enumerate().collect();
    ordered_groups.sort_by_cached_key(|(_, group)| (group.name.to_lowercase(), group.id));
    for (group_index, group) in ordered_groups {
        let mut lanes: Vec<_> = group.lanes.iter().collect();
        lanes.sort_by_key(|lane| lane.role != shared::api::LaneRole::Lead);
        let members: Vec<_> = lanes
            .iter()
            .filter_map(|l| eligible.get(&SessionKey::home(l.session_id)).copied())
            .collect();
        let anchor = members
            .iter()
            .copied()
            .find(|i| visible(*i))
            .or_else(|| members.first().copied());
        claimed.extend(members.iter().copied());
        entries.push(RailEntry::Group {
            group_index,
            members,
            anchor,
        });
    }
    entries.extend(
        sessions
            .iter()
            .enumerate()
            .filter(|(i, key)| key.is_some() && !claimed.contains(i))
            .map(|(i, _)| RailEntry::Session(i)),
    );
    entries
        .into_iter()
        .partition(|entry| entry.anchor().is_none_or(visible))
}

#[derive(Properties, PartialEq)]
pub(super) struct GroupPillProps {
    pub id: Uuid,
    pub name: String,
    pub members: Vec<(SessionKey, shared::AgentType)>,
    pub approvals: std::collections::HashMap<SessionKey, String>,
    pub down: std::collections::HashMap<SessionKey, String>,
    pub focused: bool,
    pub hidden: bool,
    pub awaiting: bool,
    pub working: bool,
    pub broadcast_sender: bool,
    pub broadcast_receiver: bool,
    pub nav_mode: bool,
    pub display_number: usize,
    pub activity: ActivityRef,
    pub render_time: f64,
    pub on_open: Callback<Option<Uuid>>,
}

#[function_component(GroupPill)]
pub(super) fn group_pill(props: &GroupPillProps) -> Html {
    let onclick = {
        let id = props.id;
        let open = props.on_open.clone();
        Callback::from(move |_: MouseEvent| open.emit(Some(id)))
    };
    let count = props.members.len();
    let count_label = if count == 1 {
        "1 session".to_string()
    } else {
        format!("{count} sessions")
    };
    let mut description = format!("{} · {count_label}", props.name);
    for (key, _) in &props.members {
        if let Some(name) = props.approvals.get(key) {
            description.push_str(&format!(" · {name}: needs your approval"));
        }
        if let Some(reason) = props.down.get(key) {
            description.push_str(" · ");
            description.push_str(reason);
        }
    }
    html! {
        <button type="button"
            class={classes!("session-pill", "working-group-pill", props.focused.then_some("focused"),
                props.hidden.then_some("hidden"), props.awaiting.then_some("awaiting"), props.working.then_some("session-working"),
                props.nav_mode.then_some("nav-mode"), props.broadcast_sender.then_some("broadcast-sender"),
                props.broadcast_receiver.then_some("broadcast-receiver"))}
            title={description.clone()}
            aria-label={format!("Open working group {description}")}
            data-rail-group={props.id.to_string()}
            data-session-key={props.members.first().map(|(key, _)| key.to_string())}
            {onclick}
        >
            { pill::group_watermark(props.members.iter().map(|(key, agent)| (*agent, props.down.contains_key(key), props.approvals.contains_key(key)))) }
            { pill::broadcast_effect() }
            if props.nav_mode && props.display_number < 9 {
                <span class="pill-number">{ props.display_number + 1 }</span>
            }
            <span class="pill-name">
                <span class="pill-session-name">{ &props.name }</span>
                <span class="pill-repo">{ count_label }</span>
            </span>
            { render_group_sparkline(&props.activity, props.members.iter().map(|(key,_)| *key), props.render_time) }
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portal_client::ConnId;
    use shared::api::{GroupLane, LaneRole};

    fn group(lanes: &[(SessionKey, LaneRole)]) -> WorkingGroupInfo {
        WorkingGroupInfo {
            id: Uuid::new_v4(),
            name: "Group".into(),
            goal: None,
            summarizer_model: None,
            lanes: lanes
                .iter()
                .map(|(key, role)| GroupLane {
                    session_id: key.id,
                    role: *role,
                    status_line: None,
                    status_updated_at: None,
                    summary: None,
                    summary_updated_at: None,
                })
                .collect(),
        }
    }

    #[test]
    fn group_claims_only_home_members_and_stays_visible_with_a_hidden_lead() {
        let lead = SessionKey::home(Uuid::new_v4());
        let worker = SessionKey::home(Uuid::new_v4());
        let linked = SessionKey {
            conn: ConnId::linked(1),
            id: lead.id,
        };
        let sessions = [Some(lead), None, Some(worker), Some(linked)];
        let mut groups = [
            group(&[(worker, LaneRole::Worker), (lead, LaneRole::Lead)]),
            group(&[]),
        ];
        groups[0].name = "alpha".into();
        groups[1].name = "Bravo".into();
        groups.swap(0, 1);
        let (visible, hidden) = rail_entries(&sessions, &HashSet::from([lead]), &groups);
        assert!(hidden.is_empty());
        assert_eq!(visible.len(), 3);
        assert_eq!(visible[0].members(), &[0, 2]);
        assert_eq!(visible[0].anchor(), Some(2));
        assert!(visible[1].members().is_empty());
        assert_eq!(visible[2].members(), &[3]);

        let (visible, hidden) = rail_entries(&sessions, &HashSet::from([lead, worker]), &groups);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].members(), &[0, 2]);
        assert_eq!(hidden[0].anchor(), Some(0));
        assert_eq!(visible.len(), 2);
    }
}
