use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::{unix_now_secs, Flush, Store};

const KEEP_SECS: i64 = 30 * 86_400;
const MAX_PENDING: usize = 1024;

pub(crate) struct AlertEvent {
    pub time: i64,
    pub kind: &'static str,
    pub message: &'static str,
    pub state: &'static str,
    pub duration_secs: Option<u64>,
}

pub(super) struct Events {
    open_at_start: HashMap<String, i64>,
    pending: Mutex<VecDeque<AlertEvent>>,
}

impl Events {
    pub(super) fn open(db: &Connection) -> rusqlite::Result<Self> {
        let mut stmt = db.prepare(
            "SELECT kind,time FROM alert_events
             WHERE id IN (SELECT max(id) FROM alert_events GROUP BY kind) AND state='firing'",
        )?;
        let open_at_start = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            open_at_start,
            pending: Mutex::default(),
        })
    }

    // Only called under the connection's writer lock. A failed transaction
    // leaves all events queued for the next flush, in their original order.
    pub(super) fn flush(&self, db: &mut Connection, new: Vec<AlertEvent>) -> rusqlite::Result<()> {
        let mut queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        queue.extend(new);
        if queue.len() > MAX_PENDING {
            let dropped = queue.len() - MAX_PENDING;
            queue.drain(..dropped);
            log::warn!("alert history queue full, discarded {dropped} oldest events");
        }
        if queue.is_empty() {
            return Ok(());
        }
        let tx = db.transaction()?;
        let mut stmt = tx.prepare_cached(
            "INSERT INTO alert_events(time,kind,message,state,duration_secs)
             VALUES (?1,?2,?3,?4,?5)",
        )?;
        let oldest = unix_now_secs() - KEEP_SECS;
        for event in queue.iter().filter(|e| e.time >= oldest) {
            stmt.execute(params![
                event.time,
                event.kind,
                event.message,
                event.state,
                event.duration_secs
            ])?;
        }
        drop(stmt);
        tx.commit()?;
        queue.clear();
        Ok(())
    }
}

impl Store {
    pub(crate) fn firing_at_start(&self, kind: &str) -> Option<i64> {
        self.alerts.open_at_start.get(kind).copied()
    }

    pub(crate) async fn save_alerts(&self, events: Vec<AlertEvent>) -> Result<(), String> {
        let alerts = self.alerts.clone();
        self.run(Flush::None, move |db| alerts.flush(db, events))
            .await
    }

    pub async fn alert_history(&self) -> Result<Value, String> {
        let alerts = self.alerts.clone();
        self.run(Flush::None, move |db| {
            alerts.flush(db, Vec::new())?;
            let mut stmt = db.prepare_cached(
                "SELECT time,kind,message,state,duration_secs FROM alert_events
                 WHERE time>=?1 ORDER BY id DESC LIMIT 200",
            )?;
            let items = stmt
                .query_map([unix_now_secs() - KEEP_SECS], |r| {
                    Ok(json!({
                        "time":r.get::<_,i64>(0)?,
                        "kind":r.get::<_,String>(1)?,
                        "message":r.get::<_,String>(2)?,
                        "state":r.get::<_,String>(3)?,
                        "duration_secs":r.get::<_,Option<u64>>(4)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"items":items}))
        })
        .await
    }
}
