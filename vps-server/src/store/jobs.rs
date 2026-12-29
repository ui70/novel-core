//! A busy minute scheduler must not push the daily backup checks out of view.
use super::{unix_now_secs, Flush, Store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS maintenance_runs(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK(kind IN ('cache','backup','verify')),
            manual INTEGER NOT NULL,
            started_at INTEGER NOT NULL,
            finished_at INTEGER,
            status TEXT NOT NULL CHECK(status IN ('running','interrupted','ok','failed')),
            detail TEXT NOT NULL
        )",
    )
}

impl Store {
    pub(crate) async fn begin_job(
        &self,
        kind: &'static str,
        manual: bool,
        started_at: i64,
    ) -> Result<i64, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            // The scheduler holds an exclusive permit. Only a crash or a lost
            // completion write can leave an earlier job without a result.
            tx.execute(
                "UPDATE maintenance_runs SET status='interrupted', detail='未记录结束结果'
                 WHERE status='running'",
                [],
            )?;
            tx.execute(
                "INSERT INTO maintenance_runs(kind,manual,started_at,status,detail)
                 VALUES (?1,?2,?3,'running','')",
                params![kind, manual, started_at],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "DELETE FROM maintenance_runs WHERE id IN (
                    SELECT id FROM maintenance_runs WHERE kind=?1 ORDER BY id DESC LIMIT -1 OFFSET ?2
                )",
                params![kind, if kind == "cache" { 40 } else { 30 }],
            )?;
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn finish_job(
        &self,
        id: i64,
        result: &Result<String, String>,
    ) -> Result<(), String> {
        let (status, detail) = match result {
            Ok(s) => ("ok", s.clone()),
            Err(s) => ("failed", s.clone()),
        };
        self.run(Flush::None, move |db| {
            db.execute(
                "UPDATE maintenance_runs SET status=?1,detail=?2,finished_at=max(?3,started_at)
                 WHERE id=?4 AND status='running'",
                params![status, detail, unix_now_secs(), id],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn jobs(&self) -> Result<Value, String> {
        self.run(Flush::None, |db| {
            let mut stmt = db.prepare(
                "SELECT id,kind,manual,started_at,finished_at,status,detail
                 FROM maintenance_runs ORDER BY id DESC LIMIT 100",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(json!({
                        "id":r.get::<_,i64>(0)?, "kind":r.get::<_,String>(1)?,
                        "manual":r.get::<_,bool>(2)?, "started_at":r.get::<_,i64>(3)?,
                        "finished_at":r.get::<_,Option<i64>>(4)?, "status":r.get::<_,String>(5)?,
                        "detail":r.get::<_,String>(6)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let running = rows
                .first()
                .filter(|r| r["status"] == "running")
                .map(|r| &r["kind"]);
            Ok(json!({"running":running,"items":rows}))
        })
        .await
    }
}
