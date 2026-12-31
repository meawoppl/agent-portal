use super::*;
fn rules(values: &[&str]) -> Redactor {
    Redactor::build(
        1,
        values
            .iter()
            .map(|value| (Uuid::new_v4(), SecretValue((*value).into()), None))
            .collect(),
    )
    .unwrap()
}
#[test]
fn numeric_boolean_and_null_values_cannot_bypass_semantic_redaction() {
    for secret in ["123456", "true", "false", "null"] {
        let rules = rules(&[secret]);
        assert_eq!(
            rules.redact_content(secret),
            serde_json::to_string(MASK).unwrap()
        );
        let mut nested: serde_json::Value =
            serde_json::from_str(&format!("{{\"value\":{secret}}}")).unwrap();
        rules.redact_json(&mut nested);
        assert_eq!(nested["value"], MASK);
    }
    let rules = rules(&["123456"]);
    assert_eq!(rules.redact_content("42"), "42");
}
#[test]
fn mixed_case_url_escapes_mask_whole_field_with_bounded_decoding() {
    let rules = rules(&["a/b?c"]);
    for encoded in [
        "a%2fb%3fc",
        "a%2Fb%3fc",
        "prefix a%2fb%3Fc suffix",
        "a%2fb%3fc%FF",
    ] {
        assert_eq!(rules.redact_str(encoded), MASK);
        assert!(rules.contains_bytes(encoded.as_bytes()));
        assert!(!rules.matching_version_ids(encoded).is_empty());
    }
    assert_eq!(rules.redact_str("safe%20content"), "safe%20content");
}
#[test]
fn split_stream_fragments_are_suppressed_but_completed_snapshots_survive() {
    let rules = rules(&["secret"]);
    for fragment in ["sec", "ret"] {
        let mut claude = serde_json::json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":fragment}}});
        rules.redact_json(&mut claude);
        assert_eq!(claude["event"]["delta"]["text"], MASK);
        assert_eq!(claude["event"]["delta"]["type"], "text_delta");
        let mut codex = serde_json::json!({"method":"item/agentMessage/delta","params":{"itemId":"stable","delta":fragment}});
        rules.redact_json(&mut codex);
        assert_eq!(codex["params"]["delta"], MASK);
        assert_eq!(codex["params"]["itemId"], "stable");
    }
    let mut tool = serde_json::json!({"type":"input_json_delta","partial_json":"{\"token\":\"sec"});
    rules.redact_json(&mut tool);
    assert_eq!(tool["partial_json"], MASK);
    let mut complete = serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":"safe answer and secret"}});
    rules.redact_json(&mut complete);
    assert_eq!(complete["item"]["text"], format!("safe answer and {MASK}"));
    let empty = Redactor::build(0, vec![]).unwrap();
    let mut fragment = serde_json::json!({"type":"text_delta","text":"safe"});
    empty.redact_json(&mut fragment);
    assert_eq!(fragment["text"], "safe");
}
#[test]
fn node_and_depth_budgets_reject_heap_amplification_before_value_allocation() {
    let many = format!(
        "[{}]",
        std::iter::repeat_n("0", MAX_JSON_NODES + 1)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert!(matches!(
        validate_json_budget(many.as_bytes()),
        Err(AppError::PayloadTooLarge(_))
    ));
    let deep = format!(
        "{}0{}",
        "[".repeat(MAX_JSON_DEPTH + 1),
        "]".repeat(MAX_JSON_DEPTH + 1)
    );
    assert!(matches!(
        validate_json_budget(deep.as_bytes()),
        Err(AppError::PayloadTooLarge(_))
    ));
    assert!(validate_json_budget(br#"{"safe":[1,true,null,"hello"]}"#).is_ok());
    assert!(validate_json_budget(br#"{"invalid":}"#).is_err());
    assert_eq!(rules(&["needle"]).redact_content(&many), MASK);
}
#[test]
fn personal_rules_never_censor_unconsented_other_owners_or_hide_org_matches() {
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let personal_id = Uuid::new_v4();
    let rules = Redactor::build(
        1,
        vec![
            (personal_id, SecretValue("abcdef".into()), Some(owner)),
            (Uuid::new_v4(), SecretValue("abc".into()), None),
        ],
    )
    .unwrap();
    assert_eq!(rules.scoped_for(owner).redact_str("abcdef"), MASK);
    assert_eq!(
        rules.scoped_for(other).redact_str("abcdef"),
        format!("{MASK}def")
    );
    assert!(!rules
        .scoped_for(other)
        .matching_version_ids("abcdef")
        .contains(&personal_id));
    let low =
        Redactor::build(1, vec![(personal_id, SecretValue("1".into()), Some(owner))]).unwrap();
    assert_eq!(low.scoped_for(other).redact_str("12345"), "12345");
    assert!(low.scoped_for(other).is_empty());
    assert!(low.organization_only().is_empty());
    let mut untouched = serde_json::json!({"type":"text_delta","text":"1"});
    low.scoped_for(other).redact_json(&mut untouched);
    assert_eq!(untouched["text"], "1");
    assert_eq!(
        low.scoped_for(owner).redact_str("12345"),
        format!("{MASK}2345")
    );
}
#[test]
fn explicit_reader_catalog_retains_scope_without_cross_user_rule_leakage() {
    let owner = Uuid::new_v4();
    let reader = Uuid::new_v4();
    let other = Uuid::new_v4();
    let version = Uuid::new_v4();
    let rules = Redactor::build(
        1,
        vec![
            (version, SecretValue("shared-value".into()), Some(owner)),
            (version, SecretValue("shared-value".into()), Some(reader)),
        ],
    )
    .unwrap();
    for user in [owner, reader] {
        assert_eq!(rules.scoped_for(user).redact_str("shared-value"), MASK);
    }
    assert_eq!(
        rules.scoped_for(other).redact_str("shared-value"),
        "shared-value"
    );
    assert_eq!(
        rules.matching_version_ids("shared-value"),
        BTreeSet::from([version])
    );
}
#[test]
fn timestamps_and_uuids_are_masked_only_when_the_whole_value_is_a_secret() {
    // A short secret that matches part of a timestamp or id must not break it.
    let short = rules(&["37551"]);
    let mut frame = serde_json::json!({
        "type": "ClaudeOutput",
        "meta": {
            "message_id": "0a37551f-1111-4222-8333-444455556666",
            "created_at": "2026-12-31T21:25:15.837551",
        },
        "reply_at": "2026-12-31T21:25:15.837551+00:00",
        "text": "code 37551 here",
    });
    short.redact_json(&mut frame);
    assert_eq!(frame["meta"]["created_at"], "2026-12-31T21:25:15.837551");
    assert_eq!(
        frame["meta"]["message_id"],
        "0a37551f-1111-4222-8333-444455556666"
    );
    assert_eq!(frame["reply_at"], "2026-12-31T21:25:15.837551+00:00");
    // Ordinary text is still redacted.
    assert_eq!(frame["text"], format!("code {MASK} here"));

    // A secret that is itself a whole UUID or timestamp stays hidden.
    let key = "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b";
    let whole = rules(&[key, "2026-01-02T03:04:05"]);
    let mut frame = serde_json::json!({"message_id": key, "created_at": "2026-01-02T03:04:05"});
    whole.redact_json(&mut frame);
    assert_eq!(frame["message_id"], MASK);
    assert_eq!(frame["created_at"], MASK);
    // Outside server metadata, substrings are still masked.
    let mut agent = serde_json::json!({"request_id": "0a37551f-1111-4222-8333-444455556666"});
    short.redact_json(&mut agent);
    assert_ne!(agent["request_id"], "0a37551f-1111-4222-8333-444455556666");
}
#[test]
fn numbers_are_masked_when_they_are_a_secret_not_when_they_contain_one() {
    let rules = rules(&["37551"]);
    let mut frame = serde_json::json!({
        "usage": {"output_tokens": 1375512, "duration_ms": 37551},
        "text": "pin 37551",
    });
    rules.redact_json(&mut frame);
    // A larger number that merely contains the digits stays a number.
    assert_eq!(frame["usage"]["output_tokens"], 1375512);
    // A number equal to the secret is masked.
    assert_eq!(frame["usage"]["duration_ms"], MASK);
    // Text is still masked wherever the digits occur.
    assert_eq!(frame["text"], format!("pin {MASK}"));
}
