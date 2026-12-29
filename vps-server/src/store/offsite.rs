//! Destination credentials and package passphrases never enter SQLite.
use super::{unix_now_secs, write_audit, Flush, Store};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS backup_policy(id INTEGER PRIMARY KEY CHECK(id=1),value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS backup_receipts(
            scope TEXT NOT NULL,name TEXT NOT NULL,digest TEXT NOT NULL,verified INTEGER NOT NULL,
            PRIMARY KEY(scope,name)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS backup_transfer(id INTEGER PRIMARY KEY CHECK(id=1),time INTEGER NOT NULL,ok INTEGER NOT NULL,message TEXT NOT NULL);")
}
impl Store {
    pub(crate) async fn backup_policy(&self) -> Result<Option<String>, String> {
        self.run(Flush::None, |db| {
            db.query_row("SELECT value FROM backup_policy WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()
        })
        .await
    }
    pub(crate) async fn save_backup_policy(&self, value: String) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO backup_policy VALUES(1,?1)",
                [&value],
            )?;
            write_audit(&tx, "备份保留策略", &value)?;
            tx.commit()
        })
        .await
    }
    pub(crate) async fn backup_receipts(
        &self,
        scope: String,
        verified_only: bool,
    ) -> Result<HashMap<String, String>, String> {
        self.run(Flush::None, move |db| {
            let mut s = db.prepare(
                "SELECT name,digest FROM backup_receipts WHERE scope=?1 AND (verified=1 OR ?2=0)",
            )?;
            let rows = s.query_map(params![scope, verified_only], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            rows.collect()
        })
        .await
    }
    pub(crate) async fn record_receipt(
        &self,
        scope: String,
        name: String,
        digest: Option<String>,
    ) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            if let Some(digest) = digest {
                tx.execute(
                    "INSERT OR REPLACE INTO backup_receipts(scope,name,digest,verified) VALUES(?1,?2,?3,0)",
                    params![scope,name,digest],
                )?;
                // Losing a receipt can only prevent a deletion.
                tx.execute(
                    "DELETE FROM backup_receipts WHERE scope=?1 AND name IN
                     (SELECT name FROM backup_receipts WHERE scope=?1 ORDER BY name DESC LIMIT -1 OFFSET 2048)",
                    [scope],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM backup_receipts WHERE scope=?1 AND name=?2",
                    params![scope,name],
                )?;
            }
            tx.commit()
        }).await
    }

    pub(crate) async fn confirm_receipt(&self, scope: String, name: String) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            db.execute(
                "UPDATE backup_receipts SET verified=1 WHERE scope=?1 AND name=?2",
                params![scope, name],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn transfer_status(&self) -> Result<Option<serde_json::Value>, String> {
        self.run(Flush::None, |db| {
            db.query_row(
                "SELECT time,ok,message FROM backup_transfer WHERE id=1",
                [],
                |r| {
                    Ok(serde_json::json!({
                        "time":r.get::<_,i64>(0)?,
                        "ok":r.get::<_,bool>(1)?,
                        "message":r.get::<_,String>(2)?
                    }))
                },
            )
            .optional()
        })
        .await
    }
    pub(crate) async fn save_transfer(
        &self,
        action: &'static str,
        ok: bool,
        message: String,
    ) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO backup_transfer VALUES (1,?1,?2,?3)",
                params![unix_now_secs(), ok, message],
            )?;
            write_audit(&tx, action, &message)?;
            tx.commit()
        })
        .await
    }
}
