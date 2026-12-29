use super::*;
use crate::store::fleet::Edit;

fn sample(boot: &str) -> Sample {
    serde_json::from_value(json!({
        "boot":boot,"version":"1.0.0","staged":"1.1.0","revision":1,"control":true,
        "disabled":false,"draining":false,"overloaded":false,
        "active":0,"queued":0,"requests":0,"errors":0,"warnings":0
    }))
    .unwrap()
}

fn targets() -> Vec<Target> {
    (1..=2)
        .map(|id| Target {
            id,
            revision: 1,
            boot: id.to_string(),
            expected: 1,
        })
        .collect()
}

async fn setup() -> (std::path::PathBuf, Store) {
    let path = std::env::temp_dir().join(format!("rollout-{}", token()));
    std::fs::create_dir(&path).unwrap();
    let store = Store::open(&path).unwrap();
    for t in targets() {
        store
            .edit_nodes(vec![(
                0,
                0,
                Edit::Add(t.boot.clone(), String::new(), t.boot.clone(), String::new()),
            )])
            .await
            .unwrap();
        store
            .node_heartbeat(t.boot.clone(), sample(&t.boot), None)
            .await
            .unwrap();
    }
    (path, store)
}

async fn beat(store: &Store, id: i64, s: Sample, ack: Option<Receipt>) -> Value {
    store
        .node_heartbeat(id.to_string(), s, ack)
        .await
        .unwrap()
        .unwrap()["task"]
        .clone()
}

async fn tick(store: &Store, elapsed: i64) {
    store
        .run(Flush::None, move |db| {
            let mut p = load(db)?.unwrap();
            p.updated = unix_now_secs() - elapsed;
            db.execute("UPDATE fleet_rollout SET plan=?1", [json!(p).to_string()])?;
            Ok(())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn rollout_serializes_across_restart_and_requires_new_healthy_boot() {
    let (dir, store) = setup().await;
    assert!(store
        .start_rollout("1.1.0".into(), targets())
        .await
        .unwrap());
    assert_eq!(
        store
            .edit_nodes(vec![(1, 1, Edit::Group("busy".into()))])
            .await
            .unwrap(),
        0
    );
    assert!(beat(&store, 2, sample("2"), None).await.is_null());
    for id in [1, 2] {
        let boot = id.to_string();
        let drain = beat(&store, id, sample(&boot), None).await;
        assert_eq!(drain["change"]["drain"], true);
        let mut busy = sample(&boot);
        busy.draining = true;
        busy.active = 1;
        assert!(beat(&store, id, busy, None).await.is_null());
        let mut idle = sample(&boot);
        idle.draining = true;
        assert_eq!(
            beat(&store, id, idle, None).await["change"]["upgrade"],
            "1.1.0"
        );
        let ready = || {
            let mut s = sample(&format!("new-{boot}"));
            s.staged = None;
            s.version = "1.1.0".into();
            s
        };
        assert!(beat(&store, id, ready(), None).await.is_null());
        tick(&store, HEALTHY_FOR + 1).await;
        assert!(beat(&store, id, ready(), None).await.is_null());
        assert_eq!(
            store.rollout_status().await.unwrap()["plan"]["completed"],
            id
        );
    }
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.rollout_status().await.unwrap()["plan"]["state"],
        "completed"
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap()
}

#[tokio::test]
async fn rollout_rejects_stale_candidates_stops_on_failure_and_allows_cancellation() {
    let (dir, store) = setup().await;
    let start = || store.start_rollout("1.1.0".into(), targets());
    let mut old = targets();
    old[1].revision = 8;
    assert!(!store.start_rollout("1.1.0".into(), old).await.unwrap());
    assert!(!store
        .start_rollout("2.0.0".into(), targets())
        .await
        .unwrap());
    assert!(start().await.unwrap());
    assert!(!start().await.unwrap());
    let plan = store.rollout_status().await.unwrap();
    let key = plan["plan"]["id"].as_str().unwrap();
    assert!(!store.cancel_rollout("stale".into()).await.unwrap());
    assert!(store.cancel_rollout(key.into()).await.unwrap());
    assert!(beat(&store, 1, sample("1"), None).await.is_null());
    assert!(start().await.unwrap());
    let drain = beat(&store, 1, sample("1"), None).await;
    let ack = Receipt {
        id: drain["id"].as_str().unwrap().to_owned(),
        success: false,
    };
    assert!(beat(&store, 1, sample("1"), Some(ack)).await.is_null());
    assert_eq!(
        store.rollout_status().await.unwrap()["plan"]["state"],
        "failed"
    );
    assert!(beat(&store, 2, sample("2"), None).await.is_null());
    assert!(start().await.unwrap());
    tick(&store, PHASE_TIMEOUT).await;
    drop(store);
    let store = Store::open(&dir).unwrap();
    store.rollout_watchdog().await.unwrap();
    assert_eq!(
        store.rollout_status().await.unwrap()["plan"]["state"],
        "failed"
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap()
}

#[test]
fn rollout_only_stable_upgrades() {
    assert!(newer("1.2.3", "1.2.2"));
    for bad in [
        "1.2.2",
        "1.2.1",
        "1.2.4-rc.1",
        "1.2.3+build",
        "../1.2.3",
        "v1.2.3",
    ] {
        assert!(!newer(bad, "1.2.2"));
    }
}
