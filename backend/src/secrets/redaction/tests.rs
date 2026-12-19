use super::*;
fn rules(values: &[&str]) -> Redactor {
    Redactor::build(
        1,
        values
            .iter()
            .map(|v| (Uuid::new_v4(), SecretValue((*v).into()), None))
            .collect(),
    )
    .unwrap()
}
#[test]
fn exact_encoded_json_and_repeated_redaction_are_safe() {
    let rules = rules(&["secret-value+/=", "redact", "hello world"]);
    let encoded = base64::engine::general_purpose::STANDARD.encode("secret-value+/=");
    let input = format!("secret-value+/= {encoded} hello%20world");
    let sanitized = rules.redact_str(&input);
    // URL decoding deliberately masks the entire semantic field: an
    // encoded occurrence can have different byte offsets from plaintext.
    assert_eq!(sanitized, MASK);
    assert_eq!(rules.redact_str(&sanitized), sanitized);
    let mut json: serde_json::Value =
        serde_json::from_str(r#"{"tool":{"result":"secret\u002dvalue+/="}}"#).unwrap();
    rules.redact_json(&mut json);
    assert_eq!(json["tool"]["result"], MASK);
}
#[test]
fn longest_overlapping_match_is_not_partially_disclosed() {
    let rules = rules(&["abcd", "abcdef", "bc"]);
    assert_eq!(
        rules.redact_str("prefix abcdef suffix"),
        format!("prefix {MASK} suffix")
    );
}
#[test]
fn oversize_records_fail_closed() {
    let rules = rules(&["needle"]);
    assert_eq!(rules.redact_str(&"a".repeat(MAX_CONTENT_BYTES + 1)), MASK);
}
#[test]
fn debug_never_formats_patterns() {
    assert!(!format!("{:?}", rules(&["private-value"])).contains("private-value"));
}
