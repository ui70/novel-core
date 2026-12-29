use super::*;
use crate::{
    admin::{
        alerts::Warnings,
        router,
        tests::{admin, login, post_request, value},
    },
    auth::instance_dir_key,
    config::ServerConfig,
    instances::InstanceRegistry,
};
use axum::{
    body::Body,
    http::{header, Request},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn reading(count: usize, t: PoolTelemetry) -> PoolReading {
    PoolReading {
        key: "a".repeat(32),
        count,
        last_seen: 1000,
        telemetry: t,
        encrypted: true,
    }
}

#[test]
fn unknown_is_not_empty_and_only_sustained_active_shortages_alert() {
    let mut sampler = Sampler::default();
    let t = PoolTelemetry::default();
    let (first, counts) = sampler.collect(1000, VecDeque::new(), vec![reading(0, t)]);
    assert_eq!(first.rows[0].state, "unknown");
    assert_eq!(counts.low, 0);
    assert!(sampler.pending.is_empty());
    let running = PoolTelemetry {
        refill_started: 1,
        refilling: true,
        ..t
    };
    let (starting, _) = sampler.collect(1005, VecDeque::new(), vec![reading(0, running)]);
    assert_eq!(starting.rows[0].state, "refilling");
    let failed = PoolTelemetry {
        refill_started: 1,
        refill_finished: 1,
        refill_failures: 1,
        ..t
    };
    for (time, count, empty, low) in [
        (1064, 0, false, false),
        (1065, 0, true, false),
        (1185, 2, false, true),
        (1301, 2, false, false),
        (1310, MIN_POOL_SIZE, false, false),
    ] {
        let (s, _) = sampler.collect(time, VecDeque::new(), vec![reading(count, failed)]);
        assert_eq!(s.alarms, Some([empty, low, false, false, false]));
    }
    for kind in [
        "low",
        "empty",
        "refill_start",
        "refill_end",
        "refill_failed",
        "recovered",
    ] {
        assert_eq!(
            sampler.pending.iter().filter(|e| e.kind == kind).count(),
            1,
            "{kind}"
        );
    }
}

#[test]
fn empty_pool_remains_abnormal_during_refill_and_is_counted_once() {
    let mut sampler = Sampler::default();
    let running = PoolTelemetry {
        refill_started: 1,
        refilling: true,
        ..Default::default()
    };
    sampler.collect(1000, VecDeque::new(), vec![reading(0, running)]);
    let (s, counts) = sampler.collect(1060, VecDeque::new(), vec![reading(0, running)]);
    assert_eq!(s.alarms, Some([true, false, false, false, false]));
    assert_eq!(s.rows[0].state, "refilling");
    assert!(s.rows[0].empty && s.rows[0].refilling);
    assert_eq!((counts.abnormal, counts.refilling), (1, 1));
    let report = json!(s.checks(1060)).to_string();
    assert!(report.contains("空池 1 个") && report.contains("补充中 1 个"));
    let failed = PoolTelemetry {
        saving_failed: true,
        ..running
    };
    let (s, counts) = sampler.collect(1065, VecDeque::new(), vec![reading(0, failed)]);
    assert!(s.rows[0].empty && s.rows[0].saving_failed);
    assert_eq!(counts.abnormal, 1);
    let (s, counts) = sampler.collect(1070, VecDeque::new(), vec![reading(2, running)]);
    assert!(!s.rows[0].empty && s.rows[0].low);
    assert_eq!(counts.abnormal, 0);
}

#[test]
fn simultaneous_faults_and_write_recovery_are_observed_without_exposing_keys() {
    let mut sampler = Sampler::default();
    let failed = PoolTelemetry {
        save_failures: 1,
        saving_failed: true,
        ..Default::default()
    };
    let changes = ["b", "c"].map(|id| PoolChange {
        key: id.repeat(32),
        kind: "load_failed",
        time: 1000,
    });
    let (s, _) = sampler.collect(1000, changes.into(), vec![reading(5, failed)]);
    assert_eq!(s.alarms, Some([false, false, false, true, false]));
    let (s, counts) = sampler.collect(1030, VecDeque::new(), vec![reading(5, failed)]);
    assert_eq!(s.alarms, Some([false, false, true, true, true]));
    assert_eq!((counts.loaded, counts.abnormal), (1, 3));
    let report = json!(s.checks(1031)).to_string();
    assert!(!report.contains(&"a".repeat(32)));
    assert!(report.contains("存储异常 1 个"));
    let saved = PoolTelemetry {
        last_saved_at: 1040,
        saving_failed: false,
        ..failed
    };
    let (s, _) = sampler.collect(1040, VecDeque::new(), vec![reading(5, saved)]);
    assert_eq!(s.alarms, Some([false, false, false, true, false]));
    assert_eq!(
        sampler
            .pending
            .iter()
            .filter(|e| e.kind == "save_failed")
            .count(),
        1
    );
    assert_eq!(sampler.pending.back().unwrap().kind, "recovered");
}

#[tokio::test]
async fn load_failure_recovery_eviction_and_authenticated_pool_views() {
    let dir = std::env::temp_dir().join(format!("pool-admin-{}", rand::random::<u64>()));
    let mut cfg = ServerConfig::for_test("test-only");
    cfg.data_dir = dir.clone();
    cfg.max_instances = 1;
    let registry = Arc::new(InstanceRegistry::for_test(dir.clone(), 1, None));
    let id = "1".repeat(32);
    let key = instance_dir_key(&id);
    let path = registry.paths_for(&id);
    std::fs::create_dir_all(&path.root).unwrap();
    std::fs::write(&path.config_dir, "blocked").unwrap();
    let mut app = AppState::new(registry.clone(), cfg, CancellationToken::new());
    let c = Control::open(&app).await.unwrap();
    assert_eq!(registry.limit(), 1);
    app.control = Some(c.clone());
    let mut sampler = Sampler::default();
    let mut warnings = Warnings::default();
    assert!(registry.get_or_create(&id).await.is_err());
    sampler.sample(&app, &c).await;
    warnings.check(&c).await;
    assert_eq!(c.pools.read().unwrap().rows[0].state, "load_failed");
    std::fs::remove_file(&path.config_dir).unwrap();
    registry.get_or_create(&id).await.unwrap();
    sampler.sample(&app, &c).await;
    warnings.check(&c).await;
    let history = c.store.alert_history().await.unwrap();
    let states: Vec<_> = history["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["kind"] == "设备池加载")
        .map(|v| v["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["resolved", "firing"]);
    registry.get_or_create(&"2".repeat(32)).await.unwrap();
    assert!(!registry.contains(&id));
    sampler.sample(&app, &c).await;
    let panel = router(app, admin()).unwrap();
    let get = |path: &str, cookie: &str| {
        panel.clone().oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(
        get("/api/pools", "").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let cookie = login(&panel).await;
    for path in [
        "/api/pools/history?hours=2",
        "/api/pools/events?hours=1&page=0",
        "/api/pools/events?hours=1&page=1&kind=invalid",
    ] {
        assert_eq!(
            get(path, &cookie).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    let events = value(
        get(
            &format!("/api/pools/events?hours=1&page=1&key={key}"),
            &cookie,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(events["total"], 4);
    assert_eq!(events["items"][0]["kind"], "unloaded");
    assert!(!events.to_string().contains(&id));
    let report = value(
        panel
            .clone()
            .oneshot(post_request("/api/pools/diagnostics", "{}", &cookie))
            .await
            .unwrap(),
    )
    .await;
    assert!(report["checks"].as_array().unwrap().len() >= 6);
    assert!(!report.to_string().contains(&key));
    assert_eq!(registry.len(), 1);
    assert!(!registry.contains(&id));
    drop(panel);
    drop(c);
    std::fs::remove_dir_all(dir).unwrap();
}
