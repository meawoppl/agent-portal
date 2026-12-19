use super::*;

#[tokio::test]
async fn streaming_reuses_success_but_expiry_and_idle_force_validation() {
    let mut cache = OutboundAuthorization::default();
    let start = std::time::Instant::now();
    let calls = std::cell::Cell::new(0);
    let validate = || async {
        calls.set(calls.get() + 1);
        Ok::<_, ()>(())
    };
    for _ in 0..1000 {
        cache.check(start, false, validate).await.unwrap();
    }
    assert_eq!(calls.get(), 1);
    cache
        .check(start + LINKED_RECHECK_INTERVAL, false, validate)
        .await
        .unwrap();
    assert_eq!(calls.get(), 2);
    cache
        .check(start + LINKED_RECHECK_INTERVAL, true, validate)
        .await
        .unwrap();
    assert_eq!(calls.get(), 3);
}

#[tokio::test]
async fn failed_forced_check_invalidates_previous_success() {
    let mut cache = OutboundAuthorization::default();
    let now = std::time::Instant::now();
    cache
        .check(now, false, || async { Ok::<_, ()>(()) })
        .await
        .unwrap();
    assert!(cache.check(now, true, || async { Err(()) }).await.is_err());
    assert!(cache.check(now, false, || async { Err(()) }).await.is_err());
}
