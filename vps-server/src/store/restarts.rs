//! A stale running row is closed at its last durable heartbeat, never at
//! the next launch (the intervening downtime is unknown).
use super::{unix_now_secs, Flush, Store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS service_runs(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        started_at INTEGER NOT NULL,
        last_seen INTEGER NOT NULL,
        status TEXT NOT NULL CHECK(status IN ('running','interrupted','clean','failed')),
        version TEXT NOT NULL
    )",
    )
}

impl Store {
    pub(crate) async fn begin_run(&self, version: &'static str) -> Result<i64, String> {
        self.run(Flush::None,move |db|{
            let tx=db.transaction()?;
            tx.execute("UPDATE service_runs SET status='interrupted' WHERE status='running'",[])?;
            tx.execute("INSERT INTO service_runs(started_at,last_seen,status,version) VALUES (?1,?1,'running',?2)",
                params![unix_now_secs(),version])?;
            let id=tx.last_insert_rowid();
            tx.execute("DELETE FROM service_runs WHERE id<=?1",[id-100])?;
            tx.commit()?;
            Ok(id)
        }).await
    }

    pub(crate) async fn heartbeat(&self, id: i64) -> Result<(), String> {
        self.run(Flush::None,move |db|{
            db.execute("UPDATE service_runs SET last_seen=max(last_seen,?1) WHERE id=?2 AND status='running'",
                params![unix_now_secs(),id])?;
            Ok(())
        }).await
    }

    pub async fn end_run(&self, id: i64, success: bool) -> Result<(), String> {
        self.run(Flush::None,move |db|{
            let tx=db.transaction()?;
            let now=unix_now_secs();
            let status=if success{"clean"}else{"failed"};
            let ended=tx.execute("UPDATE service_runs SET status=?1,last_seen=max(last_seen,?2) WHERE id=?3 AND status='running'",
                params![status,now,id])?;
            if ended>0 {
                tx.execute("UPDATE availability SET end=?1 WHERE id=(SELECT max(id) FROM availability) AND end BETWEEN ?1-30 AND ?1",[now])?;
            }
            tx.commit()
        }).await
    }

    pub(crate) async fn restarts(&self) -> Result<Value, String> {
        self.run(Flush::None,|db|{
            let now=unix_now_secs();
            let mut stmt=db.prepare("SELECT id,started_at,last_seen,status,version FROM service_runs ORDER BY id DESC LIMIT 100")?;
            let items=stmt.query_map([],|r|{
                let started:i64=r.get(1)?;
                let seen:i64=r.get(2)?;
                let status:String=r.get(3)?;
                let ended=(status!="running").then_some(seen);
                Ok(json!({"id":r.get::<_,i64>(0)?,"started_at":started,"ended_at":ended,
                    "status":status,"version":r.get::<_,String>(4)?,
                    "duration_secs":ended.unwrap_or(now).saturating_sub(started).max(0)}))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"items":items}))
        }).await
    }
}
