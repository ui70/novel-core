//! Local safeguards for pool files. Restoring administrative counters does
//! not roll back the files, so it must not roll back their protection either.
use super::{is_valid_instance_id, write_audit, Flush, Store};
use rusqlite::{params, Connection};
use std::collections::HashMap;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct InstanceInfo {
    pub note: String,
    pub last_seen: i64,
    pub protected: bool,
    pub known: bool,
}

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    // Restores replace the entire instances table contents. Capture local
    // activity before each deletion in the same transaction. A later restore
    // may be even older, so only advance the saved timestamp.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pool_safeguards (
            key TEXT PRIMARY KEY CHECK(length(key)=32),
            protected INTEGER NOT NULL DEFAULT 0,
            last_seen INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS pool_keep_activity AFTER DELETE ON instances
        BEGIN
            INSERT INTO pool_safeguards(key,last_seen) VALUES(OLD.key,OLD.last_seen)
            ON CONFLICT(key) DO UPDATE SET last_seen=max(last_seen,excluded.last_seen);
        END;",
    )
}

impl Store {
    pub(crate) async fn pool_instance_info(
        &self,
        keys: Vec<String>,
    ) -> Result<HashMap<String, InstanceInfo>, String> {
        if keys.iter().any(|key| !is_valid_instance_id(key)) {
            return Err("实例标识无效".into());
        }
        self.run(Flush::Counters, move |db| {
            // Start from the file inventory so orphan directories can be
            // protected without creating an instance or fabricating activity.
            let mut query = db.prepare_cached(
                "SELECT k.value,coalesce(i.note,''),
                        max(coalesce(i.last_seen,0),coalesce(s.last_seen,0)),
                        coalesce(s.protected,0),i.key IS NOT NULL
                 FROM json_each(?1) k
                 LEFT JOIN instances i ON i.key=k.value
                 LEFT JOIN pool_safeguards s ON s.key=k.value",
            )?;
            let rows = query.query_map([serde_json::json!(keys).to_string()], |row| {
                Ok((
                    row.get(0)?,
                    InstanceInfo {
                        note: row.get(1)?,
                        last_seen: row.get(2)?,
                        protected: row.get(3)?,
                        known: row.get(4)?,
                    },
                ))
            })?;
            rows.collect()
        })
        .await
    }

    pub(crate) async fn protect_pool(&self, key: String, protected: bool) -> Result<(), String> {
        if !is_valid_instance_id(&key) {
            return Err("实例标识无效".into());
        }
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT INTO pool_safeguards(key,protected) VALUES(?1,?2)
                 ON CONFLICT(key) DO UPDATE SET protected=excluded.protected",
                params![key, protected],
            )?;
            let status = if protected { "开启" } else { "关闭" };
            write_audit(&tx, "设备池保护", &format!("{key} · {status}"))?;
            tx.commit()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{restore::Source, Policy};
    use std::fs;

    const KEY: &str = "11111111111111111111111111111111";
    const ORPHAN: &str = "22222222222222222222222222222222";

    fn test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pool-storage-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn orphan_protection_is_persistent_and_atomic_with_audit() {
        let dir = test_dir();
        let store = Store::open(&dir).unwrap();
        assert!(store.protect_pool("invalid".into(), true).await.is_err());
        assert_eq!(
            store.pool_instance_info(vec![ORPHAN.into()]).await.unwrap()[ORPHAN],
            InstanceInfo::default()
        );
        store.protect_pool(ORPHAN.into(), true).await.unwrap();
        drop(store);

        let store = Store::open(&dir).unwrap();
        let protected = InstanceInfo {
            protected: true,
            ..Default::default()
        };
        assert_eq!(
            store.pool_instance_info(vec![ORPHAN.into()]).await.unwrap()[ORPHAN],
            protected
        );
        assert_eq!(store.instances("", false, 1).await.unwrap()["total"], 0);
        assert_eq!(store.audits().await.unwrap()[0]["action"], "设备池保护");
        store
            .run(Flush::None, |db| {
                db.execute_batch(
                    "CREATE TRIGGER fail_audit BEFORE INSERT ON audit
                     BEGIN SELECT RAISE(ABORT, 'audit failure'); END;",
                )
            })
            .await
            .unwrap();
        assert!(store.protect_pool(ORPHAN.into(), false).await.is_err());
        assert_eq!(
            store.pool_instance_info(vec![ORPHAN.into()]).await.unwrap()[ORPHAN],
            protected
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn pending_activity_and_protection_survive_repeated_restores() {
        let dir = test_dir();
        let store = Store::open(&dir).unwrap();
        store
            .pending
            .lock()
            .unwrap()
            .add(100, KEY, true, false, 1, 0);
        store
            .save_policy(Policy {
                key: KEY.into(),
                note: "备注".into(),
                banned: false,
                rps: None,
                burst: None,
            })
            .await
            .unwrap();
        let path = dir.join("snapshot.sqlite3");
        fs::File::create(&path).unwrap();
        store.backup_to(path.clone()).await.unwrap();
        store.protect_pool(KEY.into(), true).await.unwrap();
        store.media(KEY, 32);
        let rows = store
            .pool_instance_info(vec![KEY.into(), ORPHAN.into()])
            .await
            .unwrap();
        let recent = &rows[KEY];
        assert!(recent.known && recent.protected && recent.last_seen > 100);
        assert_eq!(recent.note, "备注");
        assert_eq!(rows[ORPHAN], InstanceInfo::default());
        for _ in 0..2 {
            store
                .restore_snapshot(
                    "snapshot".into(),
                    Source::open(&path).unwrap(),
                    serde_json::json!({}),
                    false,
                    |_| Ok("safety".into()),
                )
                .await
                .unwrap();
            let counters = store.instances("", false, 1).await.unwrap();
            assert_eq!(counters["items"][0]["last_seen"], 100);
            assert_eq!(
                &store.pool_instance_info(vec![KEY.into()]).await.unwrap()[KEY],
                recent
            );
        }
        store.protect_pool(KEY.into(), false).await.unwrap();
        let rows = store.pool_instance_info(vec![KEY.into()]).await.unwrap();
        assert!(!rows[KEY].protected);
        assert_eq!(rows[KEY].last_seen, recent.last_seen);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
