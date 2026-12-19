use super::*;

#[test]
fn streaming_reuses_success_but_expiry_and_idle_force_validation() {
    let mut cache = OutboundAuthorization::default();
    let start = std::time::Instant::now();
    let calls = std::cell::Cell::new(0);
    let validate = || {
        calls.set(calls.get() + 1);
        Ok::<_, ()>(())
    };
    for _ in 0..1000 {
        cache.check(start, false, validate).unwrap();
    }
    assert_eq!(calls.get(), 1);
    cache
        .check(start + LINKED_RECHECK_INTERVAL, false, validate)
        .unwrap();
    assert_eq!(calls.get(), 2);
    cache
        .check(start + LINKED_RECHECK_INTERVAL, true, validate)
        .unwrap();
    assert_eq!(calls.get(), 3);
}

#[test]
fn failed_forced_check_invalidates_previous_success() {
    let mut cache = OutboundAuthorization::default();
    let now = std::time::Instant::now();
    cache.check(now, false, || Ok::<_, ()>(())).unwrap();
    assert!(cache.check(now, true, || Err(())).is_err());
    assert!(cache.check(now, false, || Err(())).is_err());
}
