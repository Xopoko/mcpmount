// Modified in mcpmount, a project based on openai/mcpfs.
use super::*;
use tokio::sync::oneshot;

fn resource(n: u64) -> Resource {
    Resource {
        uri: format!("test://cache/{n}"),
        digest: None,
        expected_size: None,
    }
}

fn data(bytes: &[u8]) -> Data {
    Data {
        bytes: bytes.into(),
        mime: None,
        ttl: TTL,
        digest: [0; 32],
        fetched: FetchTime::now(),
    }
}

#[tokio::test]
async fn waiter_can_fill_cache_after_an_inflight_error() {
    let cache = Cache::default();
    let item = resource(1);
    let fail = async {
        tokio::task::yield_now().await;
        anyhow::bail!("temporary failure")
    };
    let (first, retry) = tokio::join!(biased;
        cache.get(&item, fail),
        cache.get(&item, async { Ok(data(b"contents")) })
    );
    assert!(first.is_err());
    let hit = cache
        .get(&item, async { anyhow::bail!("unexpected miss") })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&retry.unwrap().bytes, &hit.bytes));
}

#[tokio::test]
async fn dropping_all_waiters_removes_the_pending_read() {
    let cache = Cache::default();
    let item = resource(1);
    let mut first = Box::pin(cache.get(&item, std::future::pending()));
    let mut second = Box::pin(cache.get(&item, std::future::pending()));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    drop(first);
    assert!(cache.state.lock().unwrap().pending.contains_key(&item));
    assert!(futures::poll!(&mut second).is_pending());
    drop(second);
    assert!(cache.state.lock().unwrap().pending.is_empty());
}

#[tokio::test]
async fn uri_invalidation_detaches_pending_reads_and_preserves_unrelated_entries() {
    let cache = Cache::default();
    let plain = resource(1);
    let other = resource(2);
    let verified = Resource {
        digest: Some("sha256:verified".into()),
        ..plain.clone()
    };
    for item in [&plain, &other] {
        cache.get(item, async { Ok(data(b"warm")) }).await.unwrap();
    }
    let (start, started) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let old = {
        let cache = cache.clone();
        let verified = verified.clone();
        tokio::spawn(async move {
            cache
                .get(&verified, async {
                    start.send(()).unwrap();
                    finished.await?;
                    Ok(data(b"old"))
                })
                .await
                .unwrap()
        })
    };
    started.await.unwrap();
    cache.invalidate(&plain.uri);
    assert_eq!(
        &*cache
            .get(&other, async { anyhow::bail!("unrelated miss") })
            .await
            .unwrap()
            .bytes,
        b"warm"
    );
    assert_eq!(
        &*cache
            .get(&plain, async { Ok(data(b"new plain")) })
            .await
            .unwrap()
            .bytes,
        b"new plain"
    );
    cache
        .get(&verified, async { Ok(data(b"new")) })
        .await
        .unwrap();
    finish.send(()).unwrap();
    assert_eq!(&*old.await.unwrap().bytes, b"old");
    assert_eq!(
        &*cache
            .get(&verified, async { anyhow::bail!("unexpected miss") })
            .await
            .unwrap()
            .bytes,
        b"new"
    );
}

#[test]
fn read_interests_keep_only_recent_cacheable_uris() {
    let cache = Cache::default();
    let mut interests = cache.track_reads();
    for n in 0..MAX_WATCHED as u64 {
        cache.record_read(&resource(n).uri, &data(b"cached"));
    }
    assert!(interests.has_changed().unwrap());
    assert_eq!(interests.borrow_and_update().len(), MAX_WATCHED);
    // A hit refreshes recency without waking the watcher when membership is unchanged.
    let first = resource(0);
    cache.record_read(&first.uri, &data(b"cached"));
    assert!(!interests.has_changed().unwrap());
    cache.record_read(
        &resource(99).uri,
        &Data {
            ttl: Duration::ZERO,
            ..data(b"transient")
        },
    );
    assert!(!interests.has_changed().unwrap());
    let newest = resource(100);
    cache.record_read(&newest.uri, &data(b"cached"));
    let recent = interests.borrow_and_update();
    assert_eq!(recent.len(), MAX_WATCHED);
    assert_eq!(recent.front().unwrap().as_ref(), resource(2).uri);
    assert_eq!(recent[MAX_WATCHED - 2].as_ref(), first.uri);
    assert_eq!(recent.back().unwrap().as_ref(), newest.uri);
}

#[test]
fn entry_and_byte_limits_evict_least_recently_used_payloads() {
    let mut state = State::default();
    let now = Instant::now();
    for n in 0..=MAX_ENTRIES as u64 {
        state.insert(resource(n), &data(b"x"), now + Duration::from_nanos(n));
    }
    assert!(state.cached(&resource(0), now).is_none());
    assert!(state.cached(&resource(1), now).is_some());
    let full = Data {
        bytes: vec![0; MAX_BYTES].into(),
        ..data(b"")
    };
    state.insert(resource(0), &full, now);
    assert!(state.cached(&resource(1), now).is_none());
    let oversized = Data {
        bytes: vec![0; MAX_BYTES + 1].into(),
        ..data(b"")
    };
    state.insert(resource(1), &oversized, now);
    assert!(state.cached(&resource(1), now).is_none());
    assert!(state.cached(&resource(0), now).is_some());
    assert!(state.cached(&resource(0), now + TTL).is_none());
    assert_eq!(state.ready_bytes, 0);
}
