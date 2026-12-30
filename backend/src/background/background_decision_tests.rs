use super::is_archive_fresh;
use chrono::{NaiveDate, NaiveDateTime};

fn dt(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, m, d)
        .unwrap()
        .and_hms_opt(h, 0, 0)
        .unwrap()
}

#[test]
fn is_archive_fresh_matches_ensure_guard() {
    let last = dt(2026, 1, 9, 10);
    assert!(!is_archive_fresh(None, last));
    assert!(!is_archive_fresh(Some(dt(2026, 1, 8, 0)), last));
    assert!(is_archive_fresh(Some(last), last));
    assert!(is_archive_fresh(Some(dt(2026, 1, 10, 0)), last));
}
