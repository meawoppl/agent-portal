//! Work-queue (edit stack) dispatch decisions.

use super::activity::{latest_turn_activity, ActivityTag, TurnActivity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditStackDispatch {
    Busy,
    Drained,
    Send(uuid::Uuid),
}

/// Awaiting input means idle, not busy. Keep no-activity distinct so a fresh
/// session can receive its first queued prompt even before a turn terminates.
/// The work-queue buttons and Send All drain use the same dispatch decision.
pub(crate) fn edit_stack_dispatch(
    messages: impl DoubleEndedIterator<Item = impl AsRef<str>>,
    agent_type: shared::AgentType,
    items: &[shared::api::EditStackItem],
    has_active_item: bool,
    has_permission: bool,
    has_pending_send: bool,
) -> EditStackDispatch {
    if has_active_item
        || has_permission
        || has_pending_send
        || latest_turn_activity(messages, agent_type) == Some(TurnActivity::Working)
    {
        return EditStackDispatch::Busy;
    }
    match items.iter().find(|item| item.status == "pending") {
        Some(item) => EditStackDispatch::Send(item.id),
        None => EditStackDispatch::Drained,
    }
}

/// Settle the active edit-stack turn only on a terminal activity signal.
/// Diagnostic notices leave the active item and Send all mode unchanged.
pub(crate) fn reconcile_edit_stack_activity(
    active: &mut Option<(uuid::Uuid, uuid::Uuid)>,
    send_all: &mut bool,
    tag: ActivityTag,
) -> Option<(uuid::Uuid, &'static str)> {
    let status = match tag {
        ActivityTag::Result => "completed",
        ActivityTag::Error => "failed",
        _ => return None,
    };
    if tag == ActivityTag::Error {
        // Send All can be armed while another turn is still running. A
        // failure must pause it even when that turn has no local queue item.
        *send_all = false;
    }
    let (item_id, _) = active.take()?;
    Some((item_id, status))
}

#[cfg(test)]
mod tests {
    use super::super::classify_output_msg_type;
    use super::*;

    #[test]
    fn nonterminal_codex_notices_preserve_the_active_edit_stack_turn_and_send_all() {
        let hook = r#"{"type":"hook/completed","params":{"threadId":"thread","run":{"eventName":"preToolUse","status":"blocked","executionMode":"sync","handlerType":"command","sourcePath":"/hook","scope":"turn"}}}"#;
        let retry = r#"{"type":"error","message":"Retrying connection","willRetry":true}"#;
        let terminal = r#"{"type":"error","message":"Request failed","willRetry":false}"#;
        let item = uuid::Uuid::new_v4();
        let prompt = uuid::Uuid::new_v4();
        let mut active = Some((item, prompt));
        let mut send_all = true;
        for notice in [hook, retry] {
            let tag = classify_output_msg_type(notice);
            assert_eq!(tag, ActivityTag::System);
            assert_eq!(
                reconcile_edit_stack_activity(&mut active, &mut send_all, tag),
                None
            );
            assert_eq!(active, Some((item, prompt)));
            assert!(send_all);
        }
        let tag = classify_output_msg_type(terminal);
        assert_eq!(tag, ActivityTag::Error);
        assert_eq!(
            reconcile_edit_stack_activity(&mut active, &mut send_all, tag),
            Some((item, "failed"))
        );
        assert!(active.is_none());
        assert!(!send_all);

        active = Some((item, prompt));
        send_all = true;
        let completed = classify_output_msg_type(r#"{"type":"turn.completed"}"#);
        assert_eq!(
            reconcile_edit_stack_activity(&mut active, &mut send_all, completed),
            Some((item, "completed"))
        );
        assert!(active.is_none());
        assert!(send_all);
    }
}

#[cfg(test)]
mod edit_stack_dispatch_tests {
    use super::super::{classify_output_msg_type, reconcile_pending_sends};
    use super::*;
    use crate::components::renderers::message::RenderedMessage;

    fn item() -> shared::api::EditStackItem {
        shared::api::EditStackItem {
            id: uuid::Uuid::new_v4(),
            session_id: uuid::Uuid::nil(),
            created_by: uuid::Uuid::nil(),
            created_by_name: None,
            title: "queued work".into(),
            body: "do this".into(),
            source: None,
            context: None,
            image_data_url: None,
            image_url: None,
            status: "pending".into(),
            created_at: String::new(),
            updated_at: String::new(),
            sent_at: None,
            sent_client_msg_id: None,
        }
    }

    #[test]
    fn send_all_dispatches_first_work_holds_during_execution_and_advances_on_completion() {
        let mut items = vec![item(), item()];
        let mut history = Vec::<String>::new();
        let agent = shared::AgentType::Codex;
        assert_eq!(
            edit_stack_dispatch(history.iter(), agent, &items, false, false, false),
            EditStackDispatch::Send(items[0].id)
        );
        let mut active = Some((items[0].id, uuid::Uuid::new_v4()));
        let mut send_all = true;
        items[0].status = "sent".into();
        history.push(r#"{"type":"turn.started"}"#.into());
        assert_eq!(
            edit_stack_dispatch(history.iter(), agent, &items, true, false, false),
            EditStackDispatch::Busy
        );
        // Even without a local active-item marker, provider work blocks dispatch.
        assert_eq!(
            edit_stack_dispatch(history.iter(), agent, &items, false, false, false),
            EditStackDispatch::Busy
        );
        let completed = r#"{"type":"turn.completed","status":"completed"}"#;
        history.push(completed.into());
        assert_eq!(
            reconcile_edit_stack_activity(
                &mut active,
                &mut send_all,
                classify_output_msg_type(completed)
            ),
            Some((items[0].id, "completed"))
        );
        assert!(send_all);
        assert_eq!(
            edit_stack_dispatch(
                history.iter(),
                agent,
                &items,
                active.is_some(),
                false,
                false
            ),
            EditStackDispatch::Send(items[1].id)
        );
        items[1].status = "completed".into();
        assert_eq!(
            edit_stack_dispatch(history.iter(), agent, &items, false, false, false),
            EditStackDispatch::Drained
        );
    }

    #[test]
    fn permission_and_unconfirmed_input_still_block_an_idle_queue() {
        let items = [item()];
        let history = [r#"{"type":"turn.completed"}"#];
        for (active, permission, pending_send) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                edit_stack_dispatch(
                    history.iter(),
                    shared::AgentType::Codex,
                    &items,
                    active,
                    permission,
                    pending_send
                ),
                EditStackDispatch::Busy
            );
        }
        let noise = [r#"{"type":"system","subtype":"init","session_id":"s"}"#];
        assert_eq!(
            edit_stack_dispatch(
                noise.iter(),
                shared::AgentType::Claude,
                &items,
                false,
                false,
                false
            ),
            EditStackDispatch::Send(items[0].id)
        );
    }

    #[test]
    fn failed_and_throttled_turns_pause_send_all_but_allow_explicit_manual_resume() {
        let claude_failure = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"session_id":"s","total_cost_usd":0,"errors":["usage limit"],"api_error_status":429}"#;
        for (agent, failed) in [
            (shared::AgentType::Claude, claude_failure),
            (
                shared::AgentType::Codex,
                r#"{"type":"turn.failed","error":{"message":"failed"}}"#,
            ),
            (
                shared::AgentType::Codex,
                r#"{"type":"turn.completed","status":"failed"}"#,
            ),
            (
                shared::AgentType::Codex,
                r#"{"type":"turn.completed","status":"interrupted"}"#,
            ),
        ] {
            let items = [item()];
            let active_id = uuid::Uuid::new_v4();
            let mut active = Some((active_id, uuid::Uuid::new_v4()));
            let mut send_all = true;
            let tag = classify_output_msg_type(failed);
            assert_eq!(tag, ActivityTag::Error);
            let mut pending = vec![RenderedMessage::new(
                r#"{"type":"user","content":"queued"}"#.into(),
                None,
            )];
            reconcile_pending_sends(&mut pending, tag, failed);
            assert!(
                pending.is_empty(),
                "failed terminal still settles a legacy unconfirmed echo"
            );
            assert_eq!(
                reconcile_edit_stack_activity(&mut active, &mut send_all, tag),
                Some((active_id, "failed"))
            );
            assert!(
                !send_all,
                "the drain must remain paused after terminal failure/throttle"
            );
            send_all = true;
            assert_eq!(
                reconcile_edit_stack_activity(&mut active, &mut send_all, tag),
                None
            );
            assert!(
                !send_all,
                "an external failed turn must pause an armed queue too"
            );
            assert_eq!(
                edit_stack_dispatch(
                    [failed].iter(),
                    agent,
                    &items,
                    active.is_some(),
                    false,
                    false
                ),
                EditStackDispatch::Send(items[0].id),
                "an explicit Send next can resume from a stopped turn"
            );
        }
    }
}
