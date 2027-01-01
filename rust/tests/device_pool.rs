//! Device pool contract tests: Go-compatible persistence, LRU selection,
//! concurrent access, and registration against a mock upstream.

mod common;

use common::{pool_json, MockReply, MockUpstream, TempDir};
use fqapi_core::device::{DevicePool, MIN_POOL_SIZE};

/// From rust/testdata/device_vectors.json: a registerkey response payload that
/// decrypts to `SECRETKEY_16byte` under the reference implementation.
const REGISTERKEY_INPUT_B64: &str =
    "ABEiM0RVZneImaq7zN3u//NnA1PPLklvy0VWJ2Qnd45A/zarUCjsToTdr+Zm34ab";
const REGISTERKEY_HEX: &str = "5345435245544B45595F313662797465";

#[tokio::test]
async fn loads_the_go_compatible_pool_json() {
    let dir = TempDir::new("pool-load");
    let path = dir.write("device_pool.json", &pool_json(3));

    let pool = DevicePool::new(&path).await.expect("pool loads");
    assert_eq!(pool.count().await, 3);

    let device = pool.get_by_id("0000000000000002").await.expect("device 2");
    assert_eq!(device.secret_key, format!("{:032x}", 2));
    assert_eq!(device.cdid, "cdid-2");
    assert_eq!(device.platform, "android");
    // Unknown ids are reported, not silently replaced.
    assert!(pool.get_by_id("missing").await.is_err());
}

#[tokio::test]
async fn missing_and_corrupt_pool_files_start_empty() {
    let dir = TempDir::new("pool-empty");
    let missing = dir.join("missing.json");
    let pool = DevicePool::new(&missing).await.expect("pool");
    assert_eq!(pool.count().await, 0);

    let corrupt = dir.write("corrupt.json", "{not json");
    let pool = DevicePool::new(&corrupt).await.expect("pool");
    assert_eq!(pool.count().await, 0);
}

#[tokio::test]
async fn get_rotates_through_the_least_recently_used_device() {
    let dir = TempDir::new("pool-lru");
    // pool_json orders last_used ascending, so device 0 is the LRU first.
    let path = dir.write("device_pool.json", &pool_json(5));
    let pool = DevicePool::new(&path).await.expect("pool");

    for expected in [0usize, 1, 2] {
        let device = pool.get().await.expect("device");
        assert_eq!(
            device.device_id,
            common::fixture_device_id(expected),
            "LRU rotation step {expected}"
        );
    }
}

#[tokio::test]
async fn concurrent_gets_do_not_corrupt_the_pool_file() {
    let dir = TempDir::new("pool-concurrent");
    let path = dir.write("device_pool.json", &pool_json(5));
    let pool = DevicePool::new(&path).await.expect("pool");

    let mut handles = Vec::new();
    for _ in 0..8 {
        let pool = pool.clone();
        handles.push(tokio::spawn(async move {
            pool.get().await.map(|d| d.device_id)
        }));
    }
    for handle in handles {
        assert!(handle.await.expect("join").is_ok(), "concurrent get failed");
    }

    // Usage counters are written back at most every 30s; a structural save
    // commits whatever the concurrent picks left in memory.
    pool.refill(0).await.expect("flush usage counters");

    // The file must still be valid Go-compatible JSON with every device intact.
    let text = std::fs::read_to_string(&path).expect("pool file");
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON after races");
    let devices = parsed["android"].as_array().expect("android array");
    assert_eq!(devices.len(), 5, "no device may be lost");
    for device in devices {
        assert!(device["use_count"].as_i64().unwrap_or(0) >= 1);
        assert!(!device["device_id"].as_str().unwrap_or("").is_empty());
    }
    assert!(parsed["last_update"].is_string());
}

#[tokio::test]
async fn refill_registers_a_device_and_decrypts_its_secret_key() {
    let upstream = MockUpstream::start(|recorded| match recorded.path.as_str() {
        "/service/2/device_register/" => MockReply::json(serde_json::json!({
            "device_id_str": "7276663560427471412",
            "install_id_str": "7276663560427471000",
        })),
        "/reading/crypt/registerkey" => MockReply::json(serde_json::json!({
            "data": { "key": REGISTERKEY_INPUT_B64 },
        })),
        _ => MockReply::status(200),
    })
    .await;

    let dir = TempDir::new("pool-refill");
    let pool = DevicePool::with_mock_origin(dir.join("device_pool.json"), upstream.origin.clone())
        .await
        .expect("pool");

    // The registration flow intentionally waits 2s after app_alert_check;
    // this is the one test that pays that cost.
    pool.refill(1).await.expect("refill");
    assert_eq!(pool.count().await, 1);

    let device = pool
        .get_by_id("7276663560427471412")
        .await
        .expect("new device");
    assert_eq!(
        device.secret_key, REGISTERKEY_HEX,
        "the registerkey response must decrypt to the reference secret key"
    );
    assert_eq!(device.install_id, "7276663560427471000");
    assert_eq!(device.status, "active");

    // Registration really hit the mock endpoints in order.
    let paths: Vec<String> = upstream.requests().iter().map(|r| r.path.clone()).collect();
    assert!(paths.contains(&"/service/2/device_register/".to_string()));
    assert!(paths.contains(&"/reading/crypt/registerkey".to_string()));
    upstream.shutdown();
}

#[tokio::test]
async fn a_retired_pool_refuses_further_writes() {
    let dir = TempDir::new("pool-retired");
    let path = dir.write("device_pool.json", &pool_json(5));
    let pool = DevicePool::new(&path).await.expect("pool");

    // Simulate the new core having written its own state.
    let marker = "{\"android\":[],\"last_update\":\"new-core\"}";
    std::fs::write(&path, marker).expect("overwrite");

    pool.retire().await;
    assert!(pool.is_retired());

    // Every path that would persist (get -> save) must leave the file alone.
    let device = pool
        .get()
        .await
        .expect("the retired pool is still readable");
    assert!(!device.device_id.is_empty());
    assert_eq!(
        std::fs::read_to_string(&path).expect("pool file"),
        marker,
        "a retired pool must not overwrite the new instance's device state"
    );
}

/// A pool whose `secret_key`s are all empty - the state a failing `registerKey`
/// leaves behind, since `register()` still returns `Ok` in that case.
fn empty_key_pool_json(count: usize) -> String {
    let devices: Vec<serde_json::Value> = (0..count)
        .map(|i| {
            serde_json::json!({
                "device_id": common::fixture_device_id(i),
                "install_id": format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
                "secret_key": "",
                "platform": "android",
                "status": "active",
                "created_time": "2026-01-01 00:00:00",
                "last_used": format!("2026-01-01 00:00:{i:02}"),
                "use_count": i,
                "cdid": format!("cdid-{i}"),
            })
        })
        .collect();
    serde_json::json!({ "android": devices, "last_update": "2026-01-01 00:00:00" }).to_string()
}

/// A mock upstream whose `registerKey` never yields a key, so every
/// registration comes back with an empty `secret_key`.
async fn register_key_fails_upstream() -> MockUpstream {
    MockUpstream::start(|recorded| match recorded.path.as_str() {
        "/service/2/device_register/" => MockReply::json(serde_json::json!({
            "device_id_str": "7276663560427471412",
            "install_id_str": "7276663560427471000",
        })),
        "/reading/crypt/registerkey" => MockReply::status(500),
        _ => MockReply::status(200),
    })
    .await
}

#[tokio::test]
async fn a_registration_without_a_secret_key_does_not_take_a_pool_slot() {
    let upstream = register_key_fails_upstream().await;
    let dir = TempDir::new("pool-empty-key-refill");
    let pool = DevicePool::with_mock_origin(dir.join("device_pool.json"), upstream.origin.clone())
        .await
        .expect("pool");

    let err = pool
        .refill(1)
        .await
        .expect_err("the degradation must be reported, not hidden");
    assert!(err.contains("no secret key"), "unexpected error: {err}");
    assert_eq!(
        pool.count().await,
        0,
        "a device that cannot decrypt must not occupy a pool slot"
    );
    upstream.shutdown();
}

#[tokio::test]
async fn get_never_delivers_a_device_without_a_secret_key() {
    let upstream = register_key_fails_upstream().await;
    let dir = TempDir::new("pool-empty-key-get");
    let path = dir.write("device_pool.json", &empty_key_pool_json(MIN_POOL_SIZE));
    let pool = DevicePool::with_mock_origin(path, upstream.origin.clone())
        .await
        .expect("pool");

    let err = pool
        .get()
        .await
        .expect_err("an unusable device must not be handed to a caller");
    assert!(err.contains("no secret key"), "unexpected error: {err}");
    assert_eq!(
        pool.count().await,
        MIN_POOL_SIZE,
        "the failed replacement is put back so the pool is no worse off"
    );
    upstream.shutdown();
}

#[tokio::test]
async fn concurrent_gets_on_a_degraded_pool_stay_safe() {
    // `get()` on a pool whose selected device has no secret key retires that
    // device and re-registers it, which leaves the pool empty for the duration
    // of the call. A concurrent `get()` used to index `devices[0]` on that
    // emptied vec and panic; neither call may return the unusable device
    // either. Registration is made to fail here so the check stays fast - the
    // point is the invariant, not a reproduction of one interleaving.
    let upstream = MockUpstream::start(|_| MockReply::status(500)).await;
    let dir = TempDir::new("pool-empty-key-race");
    let path = dir.write("device_pool.json", &empty_key_pool_json(1));
    let pool = DevicePool::with_mock_origin(path, upstream.origin.clone())
        .await
        .expect("pool");

    let (a, b, c, d) = tokio::join!(pool.get(), pool.get(), pool.get(), pool.get());
    for device in [a, b, c, d].into_iter().flatten() {
        assert!(
            !device.secret_key.is_empty(),
            "get() must never return a device that cannot decrypt"
        );
    }
    upstream.shutdown();
}

#[tokio::test]
async fn cold_failure_is_shared_and_immediate_retries_do_not_register_again() {
    let upstream = MockUpstream::start(|_| MockReply::status(503)).await;
    let dir = TempDir::new("cold-backoff");
    let pool = DevicePool::with_mock_origin(dir.join("pool.json"), upstream.origin.clone())
        .await
        .unwrap();
    let (a, b, c) = tokio::join!(pool.get(), pool.get(), pool.get());
    for result in [a, b, c] {
        assert!(result.unwrap_err().contains("device_register: HTTP 503"));
    }
    assert!(pool.get().await.unwrap_err().contains("retry_after="));
    assert_eq!(upstream.requests().len(), 1);
    assert_eq!(pool.status().await["ready"], 0);
    tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
    assert!(pool.get().await.is_err());
    assert_eq!(upstream.requests().len(), 2);
    upstream.shutdown();
}

#[tokio::test]
async fn incomplete_oldest_never_masks_a_ready_device_or_a_pin_miss() {
    let upstream = MockUpstream::start(|_| MockReply::status(503)).await;
    let dir = TempDir::new("mixed-history");
    let mut seed: serde_json::Value = serde_json::from_str(&pool_json(5)).unwrap();
    seed["android"][0]["secret_key"] = serde_json::json!("");
    let file = dir.write("pool.json", &seed.to_string());
    let pool = DevicePool::with_mock_origin(file, upstream.origin.clone())
        .await
        .unwrap();
    assert!(pool.get_by_id(common::FIRST_DEVICE_ID).await.is_err());
    assert_eq!(pool.get().await.unwrap().device_id, "0000000000000001");
    let status = pool.status().await;
    assert_eq!(status["ready"], 4);
    assert_eq!(status["pending_repair"], 1);
    assert_eq!(status["android_count"], 5);
    upstream.shutdown();
}

#[tokio::test]
async fn first_success_replaces_placeholder_without_filling_the_entire_pool() {
    let upstream = MockUpstream::start(|r| match r.path.as_str() {
        "/service/2/device_register/" => MockReply::json(serde_json::json!({
            "device_id_str": "7276663560427471412","install_id_str":"7276663560427471000"
        })),
        "/reading/crypt/registerkey" => {
            MockReply::json(serde_json::json!({"data":{"key":REGISTERKEY_INPUT_B64}}))
        }
        _ => MockReply::status(200),
    })
    .await;
    let dir = TempDir::new("cold-start");
    let file = dir.write("pool.json", &empty_key_pool_json(1));
    let pool = DevicePool::with_mock_origin(&file, upstream.origin.clone())
        .await
        .unwrap();
    let dev = pool.get().await.unwrap();
    assert_eq!(dev.secret_key, REGISTERKEY_HEX);
    assert_eq!(pool.count().await, 1);
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|r| r.path == "/service/2/device_register/")
            .count(),
        1
    );
    let reopened = DevicePool::with_mock_origin(file, upstream.origin.clone())
        .await
        .unwrap();
    assert_eq!(
        reopened.get_by_id(&dev.device_id).await.unwrap().secret_key,
        REGISTERKEY_HEX
    );
    upstream.shutdown();
}

#[tokio::test]
async fn ambiguous_rotation_shares_backoff_and_keeps_the_original_pin() {
    let upstream = MockUpstream::start(|_| MockReply::status(503)).await;
    let dir = TempDir::new("rotation-backoff");
    let path = dir.write("pool.json", &pool_json(1));
    let pool = DevicePool::with_mock_origin(path, upstream.origin.clone())
        .await
        .unwrap();
    let id = common::FIRST_DEVICE_ID;
    let (a, b) = tokio::join!(pool.replace_failed(id), pool.replace_failed(id));
    assert!(a.is_err() && b.is_err());
    assert_eq!(upstream.requests().len(), 1);
    assert!(pool.get_by_id(id).await.is_ok());
    upstream.shutdown();
}

#[tokio::test]
async fn cancelling_registration_does_not_start_a_second_immediate_attempt() {
    use std::time::Duration;
    let upstream = MockUpstream::start_with_delay(
        |_| MockReply::status(503),
        |_| Some(Duration::from_secs(10)),
    )
    .await;
    let dir = TempDir::new("cancel-backoff");
    let pool = DevicePool::with_mock_origin(dir.join("pool.json"), upstream.origin.clone())
        .await
        .unwrap();
    let task = tokio::spawn({
        let pool = pool.clone();
        async move { pool.get().await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while upstream.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(pool.get().await.unwrap_err().contains("retry_after="));
    assert_eq!(upstream.requests().len(), 1);
    upstream.shutdown();
}

#[tokio::test]
async fn registration_follows_same_origin_but_never_replays_identity_to_another_origin() {
    let other = MockUpstream::start(|_| MockReply::status(200)).await;
    let target = other.origin.clone();
    let upstream = MockUpstream::start(move |req| {
        let next = match req.path.as_str() {
            common::DEVICE_REGISTER_PATH => "/moved".to_string(),
            "/moved" => format!("{target}/cross-origin"),
            _ => return MockReply::status(404),
        };
        MockReply {
            status: 307,
            headers: vec![("Location".to_string(), next)],
            body: Vec::new(),
        }
    })
    .await;
    let dir = TempDir::new("registration-redirect");
    let pool = DevicePool::with_mock_origin(dir.join("pool.json"), upstream.origin.clone())
        .await
        .unwrap();
    assert_eq!(pool.get().await.unwrap_err(), "device_register: HTTP 307");
    let requests = upstream.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, "/moved");
    assert!(other.requests().is_empty());
}

#[tokio::test]
async fn key_registration_rate_limit_is_reported_once_and_never_cached_as_a_device() {
    let upstream = MockUpstream::start(|req| match req.path.as_str() {
        "/reading/crypt/registerkey" => MockReply {
            status: 429,
            headers: Vec::new(),
            body: b"private-response".to_vec(),
        },
        _ => common::identity_setup_reply(req).unwrap_or_else(|| MockReply::status(200)),
    })
    .await;
    let dir = TempDir::new("registration-rate-limit");
    let pool = DevicePool::with_mock_origin(dir.join("pool.json"), upstream.origin.clone())
        .await
        .unwrap();
    assert_eq!(
        pool.get().await.unwrap_err(),
        "registered device has no secret key: register_key: HTTP 429"
    );
    assert_eq!(pool.ready_count().await, 0);
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|r| r.path == "/reading/crypt/registerkey")
            .count(),
        1
    );
}

#[tokio::test]
async fn invalid_registration_ids_stop_before_follow_up_requests() {
    for (device, install) in [("0", "123"), ("123", "45&extra=private")] {
        let upstream = MockUpstream::start(move |_| {
            MockReply::json(serde_json::json!({
                "device_id_str": device,
                "install_id_str": install,
            }))
        })
        .await;
        let dir = TempDir::new("invalid-registration-id");
        let pool = DevicePool::with_mock_origin(dir.join("pool.json"), upstream.origin.clone())
            .await
            .unwrap();
        assert_eq!(
            pool.get().await.unwrap_err(),
            "device_register: bad response: invalid device identity"
        );
        assert_eq!(upstream.requests().len(), 1);
        assert_eq!(pool.ready_count().await, 0);
        assert!(!pool
            .get_by_id("private")
            .await
            .unwrap_err()
            .contains("private"));
        assert!(!pool
            .get_excluding("private")
            .await
            .unwrap_err()
            .contains("private"));
        upstream.shutdown();
    }
}
