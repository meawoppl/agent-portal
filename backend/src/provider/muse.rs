//! Validate a bounded Muse envelope before preserving structural fields.
pub(crate) fn known_payload(tag: &str, payload: &serde_json::Value) -> bool {
    use muse_codes::MusePayload;
    matches!(MusePayload::from_parts(tag, payload.clone()), Ok(payload) if !matches!(payload, MusePayload::Unknown { .. }))
}
