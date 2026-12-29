use super::{unix_now_secs, Flush, Store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

const KEEP_SECS: i64 = 30 * 86_400;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS alert_deliveries (
            id INTEGER PRIMARY KEY,
            time INTEGER NOT NULL,
            kind TEXT NOT NULL,
            message TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('sent','failed','muted','retrying')),
            attempt INTEGER NOT NULL,
            detail TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS deliveries_retention ON alert_deliveries(time);
        CREATE INDEX IF NOT EXISTS deliveries_latest ON alert_deliveries(kind,id);",
    )?;
    prune(db)
}

fn prune(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM alert_deliveries WHERE time < ?1",
        [unix_now_secs() - KEEP_SECS],
    )?;
    Ok(())
}

impl Store {
    // Accept only fixed messages. Neither the bot URL nor any part of a
    // Telegram response (which can include chat metadata) belongs in SQLite.
    pub(crate) async fn record_delivery(
        &self,
        kind: &'static str,
        message: &'static str,
        status: &'static str,
        attempt: u8,
        detail: &'static str,
    ) -> Result<(), String> {
        let time = unix_now_secs();
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            prune(&tx)?;
            tx.execute(
                "INSERT INTO alert_deliveries(time,kind,message,status,attempt,detail)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![time, kind, message, status, attempt, detail],
            )?;
            tx.commit()
        })
        .await
    }

    /// Only a confirmed send starts a cooldown across restarts. A later
    /// muted reminder must not erase an earlier send in the same incident.
    pub(crate) async fn alert_delivery(
        &self,
        kind: &'static str,
        message: &'static str,
        since: i64,
    ) -> Result<(Option<i64>, bool), String> {
        self.run(Flush::None, move |db| {
            db.query_row(
                "SELECT
                    (SELECT time FROM alert_deliveries
                     WHERE kind=?1 AND message=?2 AND time>=?3 AND status='sent'
                     ORDER BY id DESC LIMIT 1),
                    coalesce((SELECT status='muted' FROM alert_deliveries
                     WHERE kind=?1 AND message=?2 AND time>=?3
                     ORDER BY id DESC LIMIT 1),0)",
                params![kind, message, since],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .await
    }

    pub async fn delivery_history(&self) -> Result<Value, String> {
        self.run(Flush::None, |db| {
            prune(db)?;
            let mut stmt = db.prepare_cached(
                "SELECT time,kind,message,status,attempt,detail FROM alert_deliveries
                 ORDER BY id DESC LIMIT 100",
            )?;
            let items = stmt
                .query_map([], |row| {
                    Ok(json!({
                        "time":row.get::<_,i64>(0)?,
                        "kind":row.get::<_,String>(1)?,
                        "message":row.get::<_,String>(2)?,
                        "status":row.get::<_,String>(3)?,
                        "attempt":row.get::<_,u8>(4)?,
                        "detail":row.get::<_,String>(5)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"items":items}))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_attempts_are_not_receipts_and_muted_reminders_preserve_receipts() {
        let dir = std::env::temp_dir().join(format!("receipts-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        for status in ["retrying", "failed", "muted"] {
            store
                .record_delivery("磁盘空间", "告警", status, 1, "测试")
                .await
                .unwrap();
            assert_eq!(
                store.alert_delivery("磁盘空间", "告警", 0).await.unwrap(),
                (None, status == "muted")
            );
        }
        store
            .record_delivery("磁盘空间", "告警", "sent", 1, "测试")
            .await
            .unwrap();
        let (sent, muted) = store.alert_delivery("磁盘空间", "告警", 0).await.unwrap();
        assert!(sent.is_some() && !muted);
        store
            .record_delivery("磁盘空间", "告警", "muted", 0, "测试")
            .await
            .unwrap();
        assert_eq!(
            store.alert_delivery("磁盘空间", "告警", 0).await.unwrap(),
            (sent, true)
        );
        assert_eq!(
            store
                .alert_delivery("磁盘空间", "告警", unix_now_secs() + 1)
                .await
                .unwrap(),
            (None, false)
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn history_prunes_after_thirty_days_and_returns_latest_hundred() {
        let dir = std::env::temp_dir().join(format!("deliveries-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        store
            .run(Flush::None, |db| {
                let now = unix_now_secs();
                let tx = db.transaction()?;
                for n in 0..=100 {
                    tx.execute(
                        "INSERT INTO alert_deliveries(time,kind,message,status,attempt,detail)
                     VALUES(?1,'通知',?2,'sent',1,'成功')",
                        params![now, n.to_string()],
                    )?;
                }
                tx.execute(
                    "INSERT INTO alert_deliveries(time,kind,message,status,attempt,detail)
                 VALUES(?1,'通知','过期','failed',1,'超时')",
                    [now - KEEP_SECS - 1],
                )?;
                tx.commit()
            })
            .await
            .unwrap();
        let result = store.delivery_history().await.unwrap();
        let rows = result["items"].as_array().unwrap();
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0]["message"], "100");
        assert_eq!(rows[99]["message"], "1");
        let count = store
            .run(Flush::None, |db| {
                db.query_row("SELECT COUNT(*) FROM alert_deliveries", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .unwrap();
        assert_eq!(count, 101);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
