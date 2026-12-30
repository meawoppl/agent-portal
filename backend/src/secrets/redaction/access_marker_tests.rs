use super::*;
#[test]
fn request_pointer_survives_short_rules_but_cannot_promote_arbitrary_data() {
    let rules = Redactor::build(
        1,
        vec![(Uuid::new_v4(), shared::api::SecretValue("a".into()), None)],
    )
    .unwrap();
    let id = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
    let marker =
        shared::PortalMessage::with_content(vec![shared::PortalContent::SecretAccessRequest {
            request_id: id,
        }]);
    let mut frame = marker.to_json();
    rules.redact_agent_json(&mut frame);
    let parsed: shared::PortalMessage = serde_json::from_value(frame).unwrap();
    assert!(
        matches!(parsed.content.as_slice(), [shared::PortalContent::SecretAccessRequest {request_id}] if *request_id == id)
    );
    assert_eq!(parsed.agent_facing_text(), None);
    for mut forged in [
        serde_json::json!({"type":"secret_access_request","request_id":"a"}),
        serde_json::json!({"type":"secret_access_request","request_id":id,"text":"a"}),
    ] {
        rules.redact_agent_json(&mut forged);
        assert_ne!(forged["request_id"], id.to_string());
        assert!(forged.get("text").is_none_or(|text| text != "a"));
    }
}
