use super::*;
use std::fs;
use std::path::PathBuf;

const A: &str = "11111111111111111111111111111111";
const B: &str = "22222222222222222222222222222222";

#[tokio::test]
async fn records_stop_and_interruption_without_counting_downtime() {
    let dir = Temp::new();
    let store = dir.open();
    let first = store.begin_run("one").await.unwrap();
    store.heartbeat(first).await.unwrap();
    store.end_run(first, true).await.unwrap();
    let second = store.begin_run("two").await.unwrap();
    drop(store);
    let db = Connection::open(dir.0.join("admin.sqlite3")).unwrap();
    db.execute(
        "UPDATE service_runs SET started_at=100,last_seen=160 WHERE id=?1",
        [second],
    )
    .unwrap();
    drop(db);
    let store = dir.open();
    let third = store.begin_run("three").await.unwrap();
    let runs = store.restarts().await.unwrap();
    assert_eq!(runs["items"][0]["status"], "running");
    assert_eq!(runs["items"][1]["status"], "interrupted");
    assert_eq!(runs["items"][1]["duration_secs"], 60);
    assert_eq!(runs["items"][2]["status"], "clean");
    store.end_run(third, false).await.unwrap();
    assert_eq!(
        store.restarts().await.unwrap()["items"][0]["status"],
        "failed"
    );
}

#[tokio::test]
async fn baseline_is_stable_and_revision_failure_never_changes_settings() {
    let dir = Temp::new();
    let store = dir.open();
    store
        .ensure_baseline(json!({"value":1}), false)
        .await
        .unwrap();
    store
        .ensure_baseline(json!({"value":1}), false)
        .await
        .unwrap();
    assert_eq!(
        store.versions().await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    store
        .ensure_baseline(json!({"value":2}), false)
        .await
        .unwrap();
    assert_eq!(
        store.versions().await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let db = Connection::open(dir.0.join("admin.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_revision BEFORE INSERT ON settings_versions
        BEGIN SELECT RAISE(ABORT,'test failure'); END;",
    )
    .unwrap();
    assert!(store
        .write_version(json!({"value":3}), true, None, None)
        .await
        .is_err());
    assert!(store.settings().await.unwrap().is_none());
    assert_eq!(
        store.versions().await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("novel-admin-db-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn policy() -> Policy {
    Policy {
        key: A.into(),
        note: "中文测试_UID%".into(),
        banned: true,
        rps: Some(3),
        burst: Some(10),
    }
}

fn total(history: &Value, field: &str) -> u64 {
    history["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[field].as_u64().unwrap())
        .sum()
}

#[tokio::test]
async fn outbound_traffic_is_scoped_and_independent_of_media() {
    let dir = Temp::new();
    let store = dir.open();
    const SEARCH: &str = "/api/v1/search";
    const MEDIA: &str = "/src/*";
    store.traffic_add(Some(A), SEARCH, 20);
    store.traffic_add(Some(A), SEARCH, 15);
    store.traffic_add(Some(A), MEDIA, 40);
    store.traffic_add(Some(B), SEARCH, 1);
    store.traffic_add(None, SEARCH, 9);
    store.traffic_add(Some("not-a-key"), SEARCH, 1);
    store.traffic_add(Some(B), MEDIA, 0);
    store.media(A, 40);
    let report = store.traffic(7, None).await.unwrap();
    assert_eq!(report["total_bytes"], 86);
    assert_eq!(report["dates"].as_array().unwrap().len(), 7);
    assert_eq!(
        report["routes"],
        json!([{"route":SEARCH,"bytes":46},{"route":MEDIA,"bytes":40}])
    );
    assert_eq!(
        report["instances"],
        json!([{"key":A,"bytes":75},{"key":null,"bytes":10},{"key":B,"bytes":1}])
    );
    assert_eq!(
        total(&store.history(None, 1).await.unwrap(), "media_bytes"),
        40
    );
    assert!(store.traffic(7, Some("")).await.is_err());
    assert!(store.traffic(2, None).await.is_err());
    drop(store);
    let reopened = dir.open();
    let only_a = reopened.traffic(30, Some(A)).await.unwrap();
    assert_eq!(only_a["total_bytes"], 75);
    assert_eq!(only_a["instances"], json!([{"key":A,"bytes":75}]));
    assert_eq!(
        only_a["routes"],
        json!([{"route":MEDIA,"bytes":40},{"route":SEARCH,"bytes":35}])
    );
}

#[tokio::test]
async fn utc_buckets_and_rankings_enforce_boundaries() {
    let dir = Temp::new();
    let store = dir.open();
    let today = unix_now_secs().div_euclid(86400);
    store.run(Flush::None,move |db|{
        for offset in [0,1,6,7,29,30] {
            db.execute("INSERT INTO traffic VALUES (?1,?2,'search',100)",params![today-offset,A])?;
        }
        for i in 1..=52 {
            db.execute("INSERT INTO traffic VALUES (?1,?2,'search',?3)",params![today,format!("{i:032x}"),i])?;
        }
        db.execute("INSERT INTO alert_events(time,kind,message,state) VALUES(1,'test','old','resolved')",[])?;
        Ok(())
    }).await.unwrap();
    drop(store);
    let store = dir.open();
    let daily = store.traffic(1, Some(A)).await.unwrap();
    assert_eq!(daily["total_bytes"], 100);
    assert_eq!(
        daily["dates"][0]["date"],
        &fqapi_core::timeutil::format_unix(today * 86400)[..10]
    );
    let weekly = store.traffic(7, Some(A)).await.unwrap();
    assert_eq!(weekly["total_bytes"], 300);
    assert_eq!(weekly["dates"][0]["bytes"], 100);
    assert_eq!(weekly["dates"][1]["bytes"], 0);
    let monthly = store.traffic(30, None).await.unwrap();
    assert_eq!(monthly["total_bytes"], 500 + 52 * 53 / 2);
    assert_eq!(monthly["instances"].as_array().unwrap().len(), 50);
    assert_eq!(monthly["instances"][0]["key"], A);
    assert_eq!(monthly["instances"][1]["bytes"], 52);
    let counts = store
        .run(Flush::None, |db| {
            db.query_row(
                "SELECT (SELECT count(*) FROM traffic),(SELECT count(*) FROM alert_events)",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(counts, (57, 0));
}

#[tokio::test]
async fn transient_errors_retry_diagnostics_without_double_counting() {
    let dir = Temp::new();
    let store = dir.open();
    let db = Connection::open(dir.0.join("admin.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_traffic BEFORE INSERT ON traffic
        BEGIN SELECT RAISE(ABORT,'test'); END;
        CREATE TRIGGER fail_alerts BEFORE INSERT ON alert_events
        BEGIN SELECT RAISE(ABORT,'test'); END;",
    )
    .unwrap();
    store.record(Some(A), false, 15);
    store.traffic_add(Some(A), "media", 6);
    let event = AlertEvent {
        time: unix_now_secs(),
        kind: "数据库写入",
        message: "测试",
        state: "firing",
        duration_secs: None,
    };
    assert!(store.save_alerts(vec![event]).await.is_err());
    assert!(store.flush().await.is_err());
    assert_eq!(
        db.query_row("SELECT requests FROM instances WHERE key=?1", [A], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("DROP TRIGGER fail_traffic; DROP TRIGGER fail_alerts;")
        .unwrap();
    store.traffic_add(Some(A), "media", 4);
    store.flush().await.unwrap();
    store.flush().await.unwrap();
    assert_eq!(store.traffic(7, None).await.unwrap()["total_bytes"], 10);
    let items = store.alert_history().await.unwrap()["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["state"], "firing");
    assert!(items[0]["duration_secs"].is_null());
}

#[tokio::test]
async fn policy_stats_and_audit_survive_reopen_without_note_in_audit() {
    let dir = Temp::new();
    let store = dir.open();
    assert!(store.save_policy(policy()).await.is_err());
    assert_eq!(store.settings().await.unwrap(), None);
    store.record(None, true, 10);
    store.record(Some(A), false, 20);
    store.media(A, 150);
    store.save_policy(policy()).await.unwrap();
    assert!(store.policy(A).unwrap().banned);
    store.record(Some(A), true, 15);
    store.record(Some(B), false, 25);
    store.media(A, 100);
    store.save_settings(json!({"timeout":30})).await.unwrap();
    store.audit("登录", "成功").await.unwrap();
    store.flush().await.unwrap();
    drop(store);

    let store = dir.open();
    assert_eq!(store.policy(A).unwrap().rps, Some(3));
    assert!(store.policy(B).is_none());
    let rows = store.instances("_uid%", true, 1).await.unwrap();
    assert_eq!(rows["total"], 1);
    let row = &rows["items"][0];
    assert_eq!(row["note"], policy().note);
    assert_eq!(row["requests"], 2);
    assert_eq!(row["media_bytes"], 250);
    assert_eq!(row["errors"], 1);
    assert_eq!(store.instances("%", false, 1).await.unwrap()["total"], 1);
    assert_eq!(store.instances(B, false, 1).await.unwrap()["total"], 1);
    let unloaded = store
        .instances_excluding("", false, 1, vec![A.into()])
        .await
        .unwrap();
    assert_eq!(unloaded["total"], 1);
    assert_eq!(unloaded["items"][0]["key"], B);
    assert_eq!(
        store
            .instances_excluding("_uid%", true, 1, vec![A.into()])
            .await
            .unwrap()["total"],
        0
    );
    assert_eq!(store.settings().await.unwrap(), Some(json!({"timeout":30})));
    let events = store.audits().await.unwrap();
    assert_eq!(events.as_array().unwrap().len(), 3);
    assert_eq!(events[0]["action"], "登录");
    assert!(!events.to_string().contains("中文测试"));
    let all = store.history(None, 1).await.unwrap();
    assert_eq!(all["series"].as_array().unwrap().len(), 24);
    assert_eq!(total(&all, "requests"), 4);
    assert_eq!(total(&all, "errors"), 2);
    assert_eq!(total(&all, "media_bytes"), 250);
    let a = store.history(Some(A), 7).await.unwrap();
    assert_eq!(a["series"].as_array().unwrap().len(), 168);
    assert_eq!(total(&a, "requests"), 2);
    assert_eq!(total(&a, "errors"), 1);
    assert_eq!(total(&a, "media_bytes"), 250);
    assert!(store.history(None, 2).await.is_err());
    assert!(store.history(Some("invalid"), 1).await.is_err());
    store
        .save_policy(Policy {
            note: String::new(),
            banned: false,
            rps: None,
            burst: None,
            ..policy()
        })
        .await
        .unwrap();
    assert!(store.policy(A).is_none());
    assert_eq!(store.instances("", true, 1).await.unwrap()["total"], 0);
}

#[tokio::test]
async fn restoring_defaults_removes_the_override_even_after_restart() {
    let dir = Temp::new();
    let store = dir.open();
    store.save_settings(json!({"timeout":20})).await.unwrap();
    store.save_settings(Value::Null).await.unwrap();
    assert_eq!(store.settings().await.unwrap(), None);
    drop(store);
    let store = dir.open();
    assert_eq!(store.settings().await.unwrap(), None);
    assert_eq!(
        store.audits().await.unwrap()[0]["detail"],
        "已恢复环境默认配置"
    );
}

#[tokio::test]
async fn failed_batch_retries_once_and_failed_admin_writes_roll_back() {
    let dir = Temp::new();
    let store = dir.open();
    store.record(Some(A), false, 9);
    let db = Connection::open(dir.0.join("admin.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON instances
        BEGIN SELECT RAISE(ABORT,'test failure'); END;",
    )
    .unwrap();
    assert!(store.flush().await.is_err());
    store.record(Some(A), true, 7);
    db.execute_batch("DROP TRIGGER fail_insert").unwrap();
    store.flush().await.unwrap();
    store.flush().await.unwrap();
    assert_eq!(total(&store.history(None, 1).await.unwrap(), "requests"), 2);
    assert_eq!(
        store.instances("", false, 1).await.unwrap()["items"][0]["requests"],
        2
    );
    db.execute_batch(
        "CREATE TRIGGER fail_audit BEFORE INSERT ON audit
        BEGIN SELECT RAISE(ABORT,'test failure'); END;",
    )
    .unwrap();
    assert!(store.save_policy(policy()).await.is_err());
    assert!(store.save_settings(json!({"timeout":20})).await.is_err());
    assert!(store.policy(A).is_none());
    assert_eq!(store.instances("", true, 1).await.unwrap()["total"], 0);
    assert_eq!(store.settings().await.unwrap(), None);
}

#[tokio::test]
async fn business_metrics_continue_while_sqlite_is_busy() {
    let dir = Temp::new();
    let store = Arc::new(dir.open());
    let busy = store.writer.lock().await;
    let worker = store.clone();
    let job = tokio::task::spawn_blocking(move || {
        for _ in 0..1000 {
            worker.record(Some(A), false, 12);
            worker.media(A, 64);
        }
    });
    let finished = tokio::time::timeout(Duration::from_secs(5), job).await;
    drop(busy);
    finished.unwrap().unwrap();
    let history = store.history(Some(A), 1).await.unwrap();
    assert_eq!(total(&history, "requests"), 1000);
    assert_eq!(total(&history, "media_bytes"), 64000);
    for row in history["series"].as_array().unwrap() {
        if row["requests"] != 0 {
            assert_eq!(row["avg_ms"], 12.0);
        }
    }
}

#[tokio::test]
async fn bounded_list_and_retention_keep_lifetime_counts() {
    let dir = Temp::new();
    let store = dir.open();
    for i in 0..52 {
        store.record(Some(&format!("{i:032x}")), false, 1);
    }
    let expired = unix_now_secs() - 31 * 24 * stats::HOUR;
    store
        .pending
        .lock()
        .unwrap()
        .add(expired, A, true, false, 1, 0);
    let first = store.instances("", false, 1).await.unwrap();
    assert_eq!(first["total"], 53);
    assert_eq!(first["items"].as_array().unwrap().len(), 50);
    assert_eq!(
        store.instances("", false, 2).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    store
        .run(Flush::None, move |db| {
            db.execute(
                "INSERT INTO audit (time,action,detail) VALUES (?1,'old','')",
                [expired],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    let store = dir.open();
    assert_eq!(store.audits().await.unwrap(), json!([]));
    let history = store.history(Some(A), 30).await.unwrap();
    assert_eq!(history["series"].as_array().unwrap().len(), 720);
    assert_eq!(total(&history, "requests"), 0);
    let rows = store.instances(A, false, 1).await.unwrap();
    assert_eq!(rows["items"][0]["requests"], 1);
    assert_eq!(rows["items"][0]["first_seen"], expired);
    assert_eq!(
        store
            .writer
            .lock()
            .await
            .db
            .query_row("SELECT COUNT(*) FROM hourly WHERE key=?1", [A], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn rankings_flush_uncommitted_counters_and_exclude_global_totals() {
    let dir = Temp::new();
    let store = dir.open();
    store.record(Some(A), false, 12);
    store.record(Some(A), true, 6);
    store.record(Some(B), false, 21);
    store.record(None, true, 9999);
    store.media(B, 100);
    let data = store.rankings(1).await.unwrap();
    assert_eq!(
        data["requests"],
        json!([{"key":A,"value":2},{"key":B,"value":1}])
    );
    assert_eq!(
        data["elapsed_ms"],
        json!([{"key":B,"value":21},{"key":A,"value":18}])
    );
    assert_eq!(data["media_bytes"], json!([{"key":B,"value":100}]));
    drop(store);
    assert_eq!(dir.open().rankings(30).await.unwrap(), data);
}
