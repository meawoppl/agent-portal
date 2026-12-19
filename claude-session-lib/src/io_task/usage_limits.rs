use super::*;

pub(super) const USAGE_LIMIT_PREFIX: &str = "You've hit your ";
pub(super) const OUT_OF_USAGE_CREDITS_PREFIX: &str = "You're out of usage credits";
pub(super) const USAGE_LIMIT_CONTINUE_PROMPT: &str =
    "Continue from where you stopped before the Claude usage limit was reached.";

// Labels emitted by Claude's current quota formatter. Keep this explicit so
// normal assistant prose that happens to contain a reset time cannot schedule
// an automatic continuation.
pub(super) const USAGE_LIMIT_LABELS: &[&str] = &[
    "session limit",
    "weekly limit",
    "Opus limit",
    "Sonnet limit",
    "Fable 5 limit",
    "usage credit limit",
    "usage limit",
    "limit",
    "individual spend limit",
    "individual usage limit",
    "org's monthly spend limit",
    "monthly spend limit",
    "org's monthly usage limit",
];

/// Typed account-limit timestamps are authoritative, including dates beyond
/// tomorrow. The text parser exists only for transcripts from older CLIs.
pub(super) fn assistant_usage_limit(
    asst: &claude_codes::io::AssistantMessage,
) -> Option<(String, String)> {
    if asst.parent_tool_use_id.is_some() || asst.agent_id.is_some() {
        return None;
    }
    let texts: Vec<_> = asst
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    if matches!(
        asst.api_error.as_deref(),
        Some("usage_limit_reached" | "model_requires_usage_credits")
    ) {
        let epoch = asst
            .api_error_params
            .as_ref()
            .and_then(|params| params.rate_limit_info.as_ref())
            .and_then(|info| info.resets_at)
            .and_then(|seconds| i64::try_from(seconds).ok());
        if let Some(reset) = epoch.and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        {
            let source = if texts.is_empty() {
                "Claude usage limit reached".to_string()
            } else {
                texts.join("\n")
            };
            return Some((reset.to_rfc3339(), source));
        }
    } else if asst.api_error.is_some() {
        // Do not mistake a quoted legacy banner in another typed error for
        // an account limit.
        return None;
    }
    texts
        .into_iter()
        .find_map(|text| parse_usage_limit_reset(text).map(|reset| (reset, text.to_string())))
}

pub(super) fn parse_usage_limit_reset(text: &str) -> Option<String> {
    let text = text.trim();
    if !is_usage_limit_pause(text) {
        return None;
    }

    let after_resets = text.split("resets ").nth(1)?;
    let open = after_resets.find('(')?;
    let close = after_resets[open + 1..].find(')')? + open + 1;
    let time_text = after_resets[..open].trim();
    let tz_text = after_resets[open + 1..close].trim();

    let tz: Tz = tz_text.parse().ok()?;
    let reset_time = parse_limit_time(time_text)?;
    let now_utc = Utc::now();
    let now_local = now_utc.with_timezone(&tz);
    let mut date = now_local.date_naive();

    let local_dt = match tz.from_local_datetime(&date.and_time(reset_time)) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(earlier, _) => earlier,
        chrono::LocalResult::None => {
            date = date.succ_opt()?;
            match tz.from_local_datetime(&date.and_time(reset_time)) {
                chrono::LocalResult::Single(dt) => dt,
                chrono::LocalResult::Ambiguous(earlier, _) => earlier,
                chrono::LocalResult::None => return None,
            }
        }
    };

    let reset_utc = if local_dt.with_timezone(&Utc) <= now_utc {
        let next_date = date.succ_opt()?;
        match tz.from_local_datetime(&next_date.and_time(reset_time)) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(earlier, _) => earlier,
            chrono::LocalResult::None => return None,
        }
    } else {
        local_dt
    };

    Some(reset_utc.with_timezone(&Utc).to_rfc3339())
}

pub(super) fn is_usage_limit_pause(text: &str) -> bool {
    if text.starts_with(OUT_OF_USAGE_CREDITS_PREFIX) {
        return true;
    }
    let Some(rest) = text.strip_prefix(USAGE_LIMIT_PREFIX) else {
        return false;
    };
    let label = rest.split(" ·").next().unwrap_or(rest).trim();
    USAGE_LIMIT_LABELS.contains(&label)
}

pub(super) fn parse_limit_time(input: &str) -> Option<NaiveTime> {
    let lower = input.trim().to_ascii_lowercase();
    for fmt in ["%-I:%M%P", "%-I:%M %P"] {
        if let Ok(time) = NaiveTime::parse_from_str(&lower, fmt) {
            return Some(time);
        }
    }

    // Chrono's 12-hour parser requires a minute component even when the
    // format omits it. Claude also emits compact hour-only values such as
    // `5pm`, so normalize those explicitly instead of relying on `%-I%P`.
    let compact = lower.replace(' ', "");
    let (hour_text, is_pm) = compact
        .strip_suffix("am")
        .map(|hour| (hour, false))
        .or_else(|| compact.strip_suffix("pm").map(|hour| (hour, true)))?;
    if hour_text.contains(':') {
        return None;
    }
    let hour_12 = hour_text.parse::<u32>().ok()?;
    if !(1..=12).contains(&hour_12) {
        return None;
    }
    let hour_24 = match (hour_12, is_pm) {
        (12, false) => 0,
        (12, true) => 12,
        (hour, false) => hour,
        (hour, true) => hour + 12,
    };
    NaiveTime::from_hms_opt(hour_24, 0, 0)
}
