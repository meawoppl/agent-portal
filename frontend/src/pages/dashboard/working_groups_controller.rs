//! Working-groups state, focus coordination, and dialog callbacks for the dashboard.

use super::page_state::{DashboardSessionAction, DashboardSessionState};
use super::types::PortalSession;
use super::working_groups::{use_working_groups, GroupDialog};
use crate::portal_client::SessionKey;
use shared::api::WorkingGroupInfo;
use std::rc::Rc;
use uuid::Uuid;
use yew::prelude::*;

pub(super) struct WorkingGroupsController {
    pub groups: Rc<Vec<WorkingGroupInfo>>,
    pub open_group: Option<WorkingGroupInfo>,
    pub group_view: bool,
    pub group_lead: Option<SessionKey>,
    pub group_dialog: UseStateHandle<Option<GroupDialog>>,
    pub editing_group: Option<Option<WorkingGroupInfo>>,
    pub on_open_group: Callback<Option<Uuid>>,
    pub on_select_rail_session: Callback<usize>,
    pub on_open_worker: Callback<SessionKey>,
    pub on_group_saved: Callback<Option<Uuid>>,
}

/// Working groups controller. An open group shows its lead's already-mounted
/// session view beside a card per worker. Opening a card, or focusing any
/// session other than the lead, leaves the group view.
#[hook]
pub(super) fn use_working_groups_controller(
    groups_on: bool,
    active_sessions: &[PortalSession],
    session_state: UseReducerHandle<DashboardSessionState>,
    on_select_session: Callback<usize>,
) -> WorkingGroupsController {
    let working_groups = use_working_groups(groups_on);
    let open_group_id = use_state(|| None::<Uuid>);
    let group_dialog = use_state(|| None::<GroupDialog>);
    let open_group = groups_on
        .then(|| {
            working_groups
                .groups
                .iter()
                .find(|g| Some(g.id) == *open_group_id)
                .cloned()
        })
        .flatten();
    let group_view = open_group.is_some();
    let group_lead: Option<SessionKey> = open_group
        .as_ref()
        .and_then(|group| group.lead())
        .map(|lane| SessionKey::home(lane.session_id))
        .filter(|key| active_sessions.iter().any(|s| s.key == *key));

    // Opening a group focuses its lead once the lead is listed; a lead just
    // launched from the group dialog is only listed after the next poll.
    let focus_lead_pending = use_mut_ref(|| false);
    let group_open_count = use_state(|| 0u32);
    {
        let session_state = session_state.clone();
        let pending = focus_lead_pending.clone();
        let on_select = on_select_session.clone();
        let active_sessions = active_sessions.to_vec();
        let leadless = open_group.as_ref().is_some_and(|g| g.lead().is_none());
        use_effect_with(
            (group_lead, leadless, *group_open_count),
            move |(lead, leadless, _)| {
                if *leadless {
                    pending.replace(false);
                }
                if let Some(lead) = lead {
                    session_state.dispatch(DashboardSessionAction::Activate(*lead));
                    if pending.replace(false) && session_state.focused_id != Some(*lead) {
                        if let Some(index) = active_sessions.iter().position(|s| s.key == *lead) {
                            on_select.emit(index);
                        }
                    }
                }
            },
        );
    }

    // Focusing anything but the lead (the rail, keyboard nav, a card) shows
    // that session in the normal view.
    {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        use_effect_with(session_state.focused_id, move |focused| {
            if open_group_id.is_some() && !*pending.borrow() && *focused != group_lead {
                open_group_id.set(None);
            }
        });
    }

    let on_open_group = {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        let group_open_count = group_open_count.clone();
        Callback::from(move |id: Option<Uuid>| {
            *pending.borrow_mut() = id.is_some();
            open_group_id.set(id);
            group_open_count.set(group_open_count.wrapping_add(1));
        })
    };

    let on_select_rail_session = {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        Callback::from(move |index: usize| {
            pending.replace(false);
            open_group_id.set(None);
            on_select_session.emit(index);
        })
    };

    let on_open_worker = {
        let active_sessions = active_sessions.to_vec();
        let on_select = on_select_rail_session.clone();
        Callback::from(move |key: SessionKey| {
            if let Some(index) = active_sessions.iter().position(|s| s.key == key) {
                on_select.emit(index);
            }
        })
    };

    // A group deleted in another tab returns its editor to the manager.
    let editing_group = match *group_dialog {
        Some(GroupDialog::Create) => Some(None),
        Some(GroupDialog::Edit(id)) => working_groups
            .groups
            .iter()
            .find(|g| g.id == id)
            .cloned()
            .map(Some),
        _ => None,
    };

    let on_group_saved = {
        let group_dialog = group_dialog.clone();
        let refresh = working_groups.refresh.clone();
        let on_open_group = on_open_group.clone();
        Callback::from(move |saved: Option<Uuid>| {
            let deleted_open_group =
                matches!(*group_dialog, Some(GroupDialog::Edit(id)) if Some(id) == *open_group_id);
            group_dialog.set(None);
            refresh.emit(());
            if saved.is_some() || deleted_open_group {
                on_open_group.emit(saved);
            }
        })
    };

    WorkingGroupsController {
        groups: working_groups.groups,
        open_group,
        group_view,
        group_lead,
        group_dialog,
        editing_group,
        on_open_group,
        on_select_rail_session,
        on_open_worker,
        on_group_saved,
    }
}
