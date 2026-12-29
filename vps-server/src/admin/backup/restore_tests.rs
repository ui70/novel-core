use super::tests::Temp;
use super::*;
use crate::store::Policy;
use rusqlite::Connection;

const KEY: &str = "123456789abcdef0123456789abcdef0";

async fn snapshot(app: &AppState) -> String {
    app.control
        .as_ref()
        .unwrap()
        .backups
        .run(app, true)
        .await
        .unwrap()["items"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn token(app: &AppState, name: &str) -> String {
    app.control
        .as_ref()
        .unwrap()
        .backups
        .preview_restore(app, name.into())
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn change_settings(app: &AppState) {
    let c = app.control.as_ref().unwrap();
    let mut next = c.settings().as_ref().clone();
    next.rate_limit_rps += 1;
    c.store.save_settings(json!(next)).await.unwrap();
    c.apply(app, next).await;
}

#[tokio::test]
async fn preview_uses_the_same_current_settings_as_confirmation() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let target = c.settings();
    let name = snapshot(&app).await;
    change_settings(&app).await;
    let preview = c.backups.preview_restore(&app, name.clone()).await.unwrap();
    assert_eq!(preview["current"], json!(c.settings().as_ref()));
    assert_eq!(preview["settings"], json!(target.as_ref()));
    assert_ne!(preview["current"], preview["settings"]);
    change_settings(&app).await;
    let token = preview["token"].as_str().unwrap().to_owned();
    assert!(c.backups.restore(&app, name, token).await.is_err());
    assert_eq!(snapshots(&dir.0).unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_business_keys_fail_preview_verification_and_daily_selection() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    c.store.record(Some(KEY), false, 10);
    c.store.traffic_add(Some(KEY), "media", 12);
    for table in ["instances", "hourly", "traffic"] {
        let name = snapshot(&app).await;
        let path = dir.0.join("backups").join(&name).join(DATABASE);
        let db = Connection::open(path).unwrap();
        // Reproduce a legacy table without the destination's primary key.
        db.execute_batch(&format!(
            "ALTER TABLE {table} RENAME TO old_rows;
             CREATE TABLE {table} AS SELECT * FROM old_rows;
             INSERT INTO {table} SELECT * FROM old_rows;
             DROP TABLE old_rows;"
        ))
        .unwrap();
        let check: String = db
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        drop(db);
        assert!(
            c.backups.preview_restore(&app, name.clone()).await.is_err(),
            "{table}"
        );
        assert!(c
            .backups
            .verify(&app, true)
            .await
            .unwrap_err()
            .contains(&name));
    }
    c.backups.run(&app, false).await.unwrap();
    let items = snapshots(&dir.0).unwrap();
    assert_eq!(items.len(), 4);
    assert!(items[0].name.contains("-auto-"));
    token(&app, &items[0].name).await;
}

#[tokio::test]
async fn oversized_startup_defaults_are_previewed_and_restored_with_target_defaults() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let defaults = c.settings();
    c.store.record(Some(KEY), false, 10);
    let name = snapshot(&app).await;
    let path = dir.0.join("backups").join(&name);
    let mut source = (*defaults).clone();
    source.request_timeout_secs = 900;
    fs::write(path.join(SETTINGS), serde_json::to_vec(&source).unwrap()).unwrap();
    change_settings(&app).await;
    let b = &c.backups;
    let preview = b.preview_restore(&app, name.clone()).await.unwrap();
    assert_eq!(preview["use_defaults"], true);
    assert_eq!(preview["settings"], json!(&*defaults));
    b.restore(
        &app,
        name.clone(),
        preview["token"].as_str().unwrap().into(),
    )
    .await
    .unwrap();
    assert_eq!(c.settings(), defaults);
    assert!(c.store.settings().await.unwrap().is_none());
    assert_eq!(c.store.instances("", false, 1).await.unwrap()["total"], 1);

    // The fallback never accepts an invalid override, nor zero startup values.
    let db = Connection::open(path.join(DATABASE)).unwrap();
    db.execute(
        "INSERT INTO settings VALUES(1,?1)",
        [json!(source).to_string()],
    )
    .unwrap();
    assert!(b.preview_restore(&app, name.clone()).await.is_err());
    db.execute("DELETE FROM settings", []).unwrap();
    drop(db);
    source.request_timeout_secs = 0;
    fs::write(path.join(SETTINGS), serde_json::to_vec(&source).unwrap()).unwrap();
    assert!(b.preview_restore(&app, name).await.is_err());
}

#[tokio::test]
async fn offline_projection_keeps_existing_policies_and_accepts_new_instances() {
    let from = Temp::new();
    let app = from.app().await;
    let c = app.control.as_ref().unwrap();
    c.store.record(Some(KEY), false, 10);
    let name = snapshot(&app).await;
    let source =
        crate::store::restore::Source::open(&from.0.join("backups").join(name).join(DATABASE))
            .unwrap();
    let to = Temp::new();
    let target = to.0.join(DATABASE);
    File::create(&target).unwrap();
    source.project(&target, "{}", archive::MAX_BYTES).unwrap();
    let db = Connection::open(&target).unwrap();
    db.execute("UPDATE instances SET note='saved',banned=1", [])
        .unwrap();
    drop(db);
    let restored = to.app().await;
    let control = restored.control.as_ref().unwrap();
    control
        .store
        .record(Some("00000000000000000000000000000001"), false, 4);
    let rows = control.store.instances("", false, 1).await.unwrap();
    assert_eq!(rows["total"], 2);
    assert!(control.store.policy(KEY).unwrap().banned);
    assert_eq!(control.store.policy(KEY).unwrap().note, "saved");
    token(&restored, &snapshot(&restored).await).await;
}

#[tokio::test]
async fn legacy_offline_projection_repairs_null_counters_and_handles_future_writes() {
    let dir = Temp::new();
    let db = Connection::open(dir.0.join(DATABASE)).unwrap();
    db.execute_batch(
        "CREATE TABLE instances (
        key TEXT PRIMARY KEY, note TEXT, banned INTEGER, rps INTEGER, burst INTEGER,
        first_seen INTEGER, last_seen INTEGER, requests INTEGER, errors INTEGER, media_bytes INTEGER
    ) WITHOUT ROWID;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO instances VALUES(?1,NULL,NULL,NULL,NULL,1,1,1,0,0)",
        [KEY],
    )
    .unwrap();
    drop(db);
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    c.store
        .record(Some("00000000000000000000000000000002"), false, 4);
    let rows = c.store.instances("", false, 1).await.unwrap();
    assert_eq!(rows["total"], 2);
    for item in rows["items"].as_array().unwrap() {
        assert_eq!(item["banned"], false);
        assert_eq!(item["note"], "");
    }
    token(&app, &snapshot(&app).await).await;
}

#[tokio::test]
async fn restore_and_undo_preserve_audit_security_and_source() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let initial = c.settings();
    let b = &c.backups;
    c.store.record(Some(KEY), false, 10);
    c.store.traffic_add(Some(KEY), "media", 20);
    c.store
        .save_policy(Policy {
            key: KEY.to_owned(),
            note: "old".into(),
            banned: true,
            rps: None,
            burst: None,
        })
        .await
        .unwrap();
    let name = snapshot(&app).await;
    c.store
        .save_policy(Policy {
            key: KEY.to_owned(),
            note: "new".into(),
            banned: false,
            rps: Some(1),
            burst: Some(2),
        })
        .await
        .unwrap();
    change_settings(&app).await;
    let newer = c.settings();
    for _ in 1..KEEP {
        snapshot(&app).await;
    }
    c.store.audit("保留", "此条不能被回滚").await.unwrap();
    c.store.record(Some(KEY), true, 8);
    c.store.traffic_add(Some(KEY), "media", 7);
    fs::write(dir.0.join("security.sqlite3"), b"unchanged").unwrap();
    let preview = b.preview_restore(&app, name.clone()).await.unwrap();
    assert_eq!(preview["instances"], 1);
    assert_eq!(preview["hours"], 2);
    assert_eq!(preview["traffic"], 1);
    assert_eq!(preview["settings"], json!(&*initial));
    let outcome = b
        .restore(
            &app,
            name.clone(),
            preview["token"].as_str().unwrap().into(),
        )
        .await
        .unwrap();
    let safety = outcome["backup"].as_str().unwrap();
    assert!(dir.0.join("backups").join(name).exists());
    assert_eq!(fs::read_dir(dir.0.join("backups")).unwrap().count(), KEEP);
    assert_eq!(
        fs::read(dir.0.join("security.sqlite3")).unwrap(),
        b"unchanged"
    );
    assert_eq!(
        c.store.instances("", false, 1).await.unwrap()["items"][0]["requests"],
        1
    );
    assert!(c.store.policy(KEY).unwrap().banned);
    assert_eq!(c.store.traffic(30, None).await.unwrap()["total_bytes"], 20);
    assert_eq!(c.settings(), initial);
    assert!(c.store.settings().await.unwrap().is_none());
    let audit = c.store.audits().await.unwrap();
    assert_eq!(audit[0]["action"], "备份恢复");
    assert_eq!(audit[1]["action"], "保留");
    let versions = c.store.versions().await.unwrap();
    assert_eq!(versions["items"][0]["action"], "备份恢复");
    assert_eq!(versions["items"][1]["settings"], json!(&*newer));

    b.restore(&app, safety.into(), token(&app, safety).await)
        .await
        .unwrap();
    assert_eq!(c.settings(), newer);
    assert_eq!(c.store.settings().await.unwrap(), Some(json!(&*newer)));
    assert_eq!(c.store.policy(KEY).unwrap().note, "new");
    assert_eq!(
        c.store.instances("", false, 1).await.unwrap()["items"][0]["requests"],
        2
    );
    assert_eq!(c.store.traffic(30, None).await.unwrap()["total_bytes"], 27);
}

#[tokio::test]
async fn failed_safety_backup_or_late_sql_error_leaves_live_state_intact() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let b = &c.backups;
    let name = snapshot(&app).await;
    change_settings(&app).await;
    c.store.record(Some(KEY), true, 9);
    c.store.traffic_add(Some(KEY), "media", 7);
    let current = c.settings();
    let versions = c.store.versions().await.unwrap();
    fs::create_dir(dir.0.join("config")).unwrap();
    fs::write(&app.config.config_path, b"broken").unwrap();
    assert!(b
        .restore(&app, name.clone(), token(&app, &name).await)
        .await
        .is_err());
    assert_eq!(snapshots(&dir.0).unwrap().len(), 1);
    assert_eq!(c.settings(), current);
    fs::remove_file(&app.config.config_path).unwrap();
    Connection::open(dir.0.join(DATABASE))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_restore BEFORE INSERT ON audit WHEN NEW.action='备份恢复'
         BEGIN SELECT RAISE(ABORT,'forced audit error'); END;",
        )
        .unwrap();
    assert!(b
        .restore(&app, name.clone(), token(&app, &name).await)
        .await
        .is_err());
    assert_eq!(snapshots(&dir.0).unwrap().len(), 2);
    assert_eq!(c.store.instances("", false, 1).await.unwrap()["total"], 1);
    assert_eq!(c.store.traffic(30, None).await.unwrap()["total_bytes"], 7);
    assert_eq!(c.settings(), current);
    assert_eq!(c.store.settings().await.unwrap(), Some(json!(&*current)));
    assert_eq!(c.store.versions().await.unwrap(), versions);
    c.store.quick_check().await.unwrap();
}

#[tokio::test]
async fn restore_rechecks_files_and_runtime_settings_and_accepts_legacy_traffic() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let b = &c.backups;
    assert!(b
        .preview_restore(&app, "../admin.sqlite3".into())
        .await
        .is_err());
    c.store.record(Some(KEY), false, 10);
    let name = snapshot(&app).await;
    let path = dir.0.join("backups").join(&name);
    let first = token(&app, &name).await;
    change_settings(&app).await;
    assert!(b.restore(&app, name.clone(), first).await.is_err());
    let second = token(&app, &name).await;
    Connection::open(path.join(DATABASE))
        .unwrap()
        .execute_batch("DROP TABLE traffic")
        .unwrap();
    assert!(b.restore(&app, name.clone(), second).await.is_err());
    assert_eq!(snapshots(&dir.0).unwrap().len(), 1);
    let mut previous = c.settings().as_ref().clone();
    previous.rate_limit_rps += 1;
    fs::write(path.join(SETTINGS), serde_json::to_vec(&previous).unwrap()).unwrap();
    c.store.traffic_add(Some(KEY), "media", 17);
    b.restore(&app, name.clone(), token(&app, &name).await)
        .await
        .unwrap();
    assert_eq!(c.store.traffic(30, None).await.unwrap()["total_bytes"], 0);
    assert_eq!(c.settings().as_ref(), &previous);
    assert_eq!(c.store.settings().await.unwrap(), Some(json!(previous)));
    Connection::open(path.join(DATABASE))
        .unwrap()
        .execute_batch("UPDATE instances SET banned=2")
        .unwrap();
    assert!(b.preview_restore(&app, name).await.is_err());
}
