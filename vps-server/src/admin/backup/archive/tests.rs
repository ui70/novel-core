use super::*;
use crate::admin::backup::tests::Temp;
use crate::store::Policy;
use rusqlite::Connection;

const KEY: &str = "123456789abcdef0123456789abcdef0";
const PHRASE: &str = "test-only-migration-phrase";

async fn snapshot(app: &AppState) -> String {
    let control = app.control.as_ref().unwrap();
    control.store.record(Some(KEY), false, 14);
    control.store.traffic_add(Some(KEY), "media", 50);
    control
        .store
        .save_policy(Policy {
            key: KEY.into(),
            note: "private-instance-note".into(),
            banned: true,
            rps: None,
            burst: None,
        })
        .await
        .unwrap();
    control.audit("仅源机器", "private-audit-entry").await;
    control.backups.run(app, true).await.unwrap()["items"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn encrypted_round_trip_projects_rows_and_requires_separate_live_restore() {
    let from = Temp::new();
    let app = from.app().await;
    let control = app.control.as_ref().unwrap();
    let mut cfg = (*control.settings()).clone();
    cfg.request_timeout_secs = 39;
    control.store.save_settings(json!(cfg)).await.unwrap();
    control.apply(&app, cfg).await;
    fs::create_dir(from.0.join("config")).unwrap();
    fs::write(
        &app.config.config_path,
        br#"{"upstream":{"user_agent":"private-config-value"}}"#,
    )
    .unwrap();
    let name = snapshot(&app).await;
    let db = from.0.join("backups").join(&name).join(DATABASE);
    Connection::open(db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE private_table(value TEXT);
         INSERT INTO private_table VALUES('private-extra-table');",
        )
        .unwrap();
    let defaults = Settings::from(app.config.as_ref());
    let bytes = pack(&from.0, &name, &defaults, PHRASE).unwrap();
    assert!(!bytes.windows(KEY.len()).any(|b| b == KEY.as_bytes()));
    assert!(!bytes.windows(name.len()).any(|b| b == name.as_bytes()));
    check(&bytes, &name, PHRASE).unwrap();
    let (_, portable) = open(&bytes, Some(&name), PHRASE).unwrap();
    assert!(portable.windows(KEY.len()).any(|b| b == KEY.as_bytes()));
    let to = Temp::new();
    let app = to.app().await;
    let c = app.control.as_ref().unwrap();
    c.audit("本机", "保留").await;
    let imported = unpack(&to.0, &bytes, Some(&name), &defaults, PHRASE).unwrap();
    assert!(imported.contains("-imported-"));
    assert_ne!(name, imported);
    let path = to.0.join("backups").join(&imported);
    assert_eq!(fs::read_dir(&path).unwrap().count(), 3);
    assert!(!path.join(CONFIG).exists());
    let raw = fs::read(path.join(DATABASE)).unwrap();
    for omitted in [
        "private-audit-entry",
        "private-config-value",
        "private-extra-table",
    ] {
        assert!(!portable
            .windows(omitted.len())
            .any(|b| b == omitted.as_bytes()));
        assert!(!raw.windows(omitted.len()).any(|b| b == omitted.as_bytes()));
    }
    let db = Connection::open(path.join(DATABASE)).unwrap();
    let tables: String = db
        .query_row(
            "SELECT group_concat(name) FROM (
            SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name
         )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, "hourly,instances,settings,traffic");
    drop(db);
    assert!(c.store.policy(KEY).is_none());
    assert_eq!(
        c.settings().request_timeout_secs,
        defaults.request_timeout_secs
    );
    let preview = c
        .backups
        .preview_restore(&app, imported.clone())
        .await
        .unwrap();
    assert_eq!(preview["traffic"], 1);
    assert_eq!(preview["instances"], 1);
    assert_eq!(preview["hours"], 2);
    assert_eq!(preview["has_config"], false);
    let restored = c
        .backups
        .restore(&app, imported, preview["token"].as_str().unwrap().into())
        .await
        .unwrap();
    assert!(restored["backup"].is_string());
    assert_eq!(c.settings().request_timeout_secs, 39);
    assert!(c.store.policy(KEY).unwrap().banned);
    assert_eq!(c.store.traffic(30, None).await.unwrap()["total_bytes"], 50);
    assert_eq!(c.store.audits().await.unwrap()[1]["action"], "本机");
}

#[tokio::test]
async fn wrong_secret_corruption_name_and_invalid_rows_never_publish() {
    let from = Temp::new();
    let app = from.app().await;
    let name = snapshot(&app).await;
    let defaults = Settings::from(app.config.as_ref());
    assert!(pack(&from.0, "../admin.sqlite3", &defaults, PHRASE).is_err());
    assert!(pack(&from.0, &name, &defaults, "short").is_err());
    let bytes = pack(&from.0, &name, &defaults, PHRASE).unwrap();
    let to = Temp::new();
    assert!(unpack(&to.0, &bytes, None, &defaults, "different-test-phrase").is_err());
    assert!(check(&bytes, "some-other-name", PHRASE).is_err());
    assert!(unpack(&to.0, &bytes[..HEADER], None, &defaults, PHRASE).is_err());
    let mut corrupt = bytes.clone();
    corrupt[HEADER + 4] ^= 1;
    assert!(unpack(&to.0, &corrupt, None, &defaults, PHRASE).is_err());
    assert!(!to.0.join("backups").exists());

    let (manifest, _) = open(&bytes, None, PHRASE).unwrap();
    let mut invalid = vec![0; HEADER];
    let info = serde_json::to_vec(&manifest).unwrap();
    invalid.extend_from_slice(&(info.len() as u32).to_be_bytes());
    invalid.extend_from_slice(&info);
    invalid.extend_from_slice(b"SQLite format 3\0invalid");
    let tag = seal(&mut invalid, PHRASE).unwrap();
    invalid.extend_from_slice(tag.as_ref());
    assert!(unpack(&to.0, &invalid, None, &defaults, PHRASE).is_err());
    assert_eq!(fs::read_dir(to.0.join("backups")).unwrap().count(), 0);
}

#[tokio::test]
async fn legacy_snapshot_migration_never_overwrites_same_machine() {
    let dir = Temp::new();
    let app = dir.app().await;
    let name = snapshot(&app).await;
    let path = dir.0.join("backups").join(&name).join(DATABASE);
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE traffic")
        .unwrap();
    let original = fs::read(&path).unwrap();
    let defaults = Settings::from(app.config.as_ref());
    let bytes = pack(&dir.0, &name, &defaults, PHRASE).unwrap();
    let imported = unpack(&dir.0, &bytes, None, &defaults, PHRASE).unwrap();
    assert_ne!(name, imported);
    assert_eq!(fs::read(path).unwrap(), original);
    let s = restore::load(&dir.0, &imported, &defaults, &defaults).unwrap();
    assert!(s.source.settings.is_none());
    assert_eq!(s.source.counts, [1, 2, 0]);
    assert_eq!(snapshots(&dir.0).unwrap().len(), 2);
}
