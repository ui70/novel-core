//! Requests only touch the bounded pending batch. SQLite work is serialized
//! on the blocking pool, never under the pending-batch lock.
use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::{params, Connection, Transaction};
use serde_json::{json, Value};

use crate::auth::unix_now_secs;

pub(super) const HOUR: i64 = 3600;
const RETENTION: i64 = 30 * 24 * HOUR;
const MAX_PENDING: usize = 16384;

#[derive(Default)]
struct Counts {
    first: i64,
    last: i64,
    requests: u64,
    errors: u64,
    elapsed: u64,
    bytes: u64,
}

#[derive(Default)]
pub(super) struct Pending {
    hours: HashMap<i64, HashMap<String, Counts>>,
    len: usize,
    dropped: u64,
}

impl Pending {
    // The empty key is the global series. Instance keys are always hashed.
    pub(super) fn add(
        &mut self,
        time: i64,
        key: &str,
        request: bool,
        failed: bool,
        elapsed: u64,
        bytes: u64,
    ) {
        let hour = time / HOUR * HOUR;
        if self.len >= MAX_PENDING
            && !self
                .hours
                .get(&hour)
                .is_some_and(|rows| rows.contains_key(key))
        {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let rows = self.hours.entry(hour).or_default();
        let row = match rows.get_mut(key) {
            Some(row) => row,
            None => {
                self.len += 1;
                rows.entry(key.to_owned()).or_insert_with(|| Counts {
                    first: time,
                    last: time,
                    ..Counts::default()
                })
            }
        };
        row.first = row.first.min(time);
        row.last = row.last.max(time);
        row.requests += u64::from(request);
        row.errors += u64::from(failed);
        row.elapsed += elapsed;
        row.bytes += bytes;
    }

    fn persist(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let mut hourly = tx.prepare_cached(
            "INSERT INTO hourly (key,hour,requests,errors,elapsed_ms,media_bytes)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(key,hour) DO UPDATE SET
                requests=requests+excluded.requests,
                errors=errors+excluded.errors,
                elapsed_ms=elapsed_ms+excluded.elapsed_ms,
                media_bytes=media_bytes+excluded.media_bytes",
        )?;
        let mut lifetime = tx.prepare_cached(
            "INSERT INTO instances (key,first_seen,last_seen,requests,errors,media_bytes,note,banned)
             VALUES (?1,?2,?3,?4,?5,?6,'',0)
             ON CONFLICT(key) DO UPDATE SET
                first_seen=min(first_seen,excluded.first_seen),
                last_seen=max(last_seen,excluded.last_seen),
                requests=requests+excluded.requests,
                errors=errors+excluded.errors,
                media_bytes=media_bytes+excluded.media_bytes",
        )?;
        for (hour, rows) in &self.hours {
            for (key, c) in rows {
                hourly.execute(params![key, hour, c.requests, c.errors, c.elapsed, c.bytes])?;
                if !key.is_empty() {
                    lifetime
                        .execute(params![key, c.first, c.last, c.requests, c.errors, c.bytes])?;
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Writer {
    pub(super) db: Connection,
    // Retain one failed transaction separately from new traffic. Retry it
    // before taking the next batch, keeping memory bounded during disk errors.
    retry: Pending,
    last_cleanup: i64,
}

impl Writer {
    pub(super) fn new(db: Connection) -> Self {
        Self {
            db,
            retry: Pending::default(),
            last_cleanup: -1,
        }
    }

    pub(super) fn flush(&mut self, pending: &Mutex<Pending>) -> rusqlite::Result<()> {
        if self.retry.len != 0 {
            self.commit()?;
        }
        self.retry = std::mem::take(&mut *pending.lock().unwrap_or_else(|e| e.into_inner()));
        self.commit()
    }

    fn commit(&mut self) -> rusqlite::Result<()> {
        let now = unix_now_secs();
        let hour = now / HOUR * HOUR;
        let cleanup = hour != self.last_cleanup;
        if self.retry.len == 0 && !cleanup {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        if self.retry.len != 0 {
            self.retry.persist(&tx)?;
        }
        if cleanup {
            tx.execute(
                "DELETE FROM hourly WHERE hour < ?1",
                [hour + HOUR - RETENTION],
            )?;
            tx.execute("DELETE FROM audit WHERE time < ?1", [now - RETENTION])?;
            tx.execute(
                "DELETE FROM alert_events WHERE time < ?1",
                [now - RETENTION],
            )?;
            tx.execute(
                "DELETE FROM alert_deliveries WHERE time < ?1",
                [now - RETENTION],
            )?;
            tx.execute(
                "DELETE FROM traffic WHERE day < ?1",
                [now.div_euclid(86400) - 29],
            )?;
            tx.execute(
                "DELETE FROM report_evictions WHERE day < ?1",
                [now.div_euclid(86400) - 1],
            )?;
        }
        tx.commit()?;
        if self.retry.dropped != 0 {
            log::warn!(
                "discarded {} statistics updates while batch full",
                self.retry.dropped
            );
        }
        self.last_cleanup = hour;
        self.retry = Pending::default();
        Ok(())
    }
}

pub(super) fn history(db: &Connection, key: &str, days: u32) -> rusqlite::Result<Value> {
    let end = unix_now_secs() / HOUR * HOUR;
    let start = end - (i64::from(days) * 24 - 1) * HOUR;
    let mut series: Vec<_> = (start..=end)
        .step_by(HOUR as usize)
        .map(|time| json!({"time":time,"requests":0,"errors":0,"avg_ms":0,"media_bytes":0}))
        .collect();
    let mut stmt = db.prepare_cached(
        "SELECT hour,requests,errors,elapsed_ms,media_bytes FROM hourly
         WHERE key=?1 AND hour BETWEEN ?2 AND ?3",
    )?;
    let mut rows = stmt.query(params![key, start, end])?;
    while let Some(row) = rows.next()? {
        let time: i64 = row.get(0)?;
        let requests: u64 = row.get(1)?;
        let elapsed: u64 = row.get(3)?;
        series[((time - start) / HOUR) as usize] = json!({
            "time":time,
            "requests":requests,
            "errors":row.get::<_,u64>(2)?,
            "avg_ms": elapsed as f64 / requests.max(1) as f64,
            "media_bytes":row.get::<_,u64>(4)?,
        });
    }
    Ok(json!({"series":series}))
}

impl super::Store {
    pub(crate) async fn rankings(&self, days: u32) -> Result<Value, String> {
        self.run(super::Flush::Counters,move|db|{
            let end=unix_now_secs()/HOUR*HOUR;
            let start=end-(i64::from(days)*24-1)*HOUR;
            let mut result=json!({});
            for metric in ["requests","elapsed_ms","media_bytes"] {
                let mut stmt=db.prepare_cached(&format!(
                    "SELECT key,sum({metric}) AS total FROM hourly WHERE key<>'' AND hour BETWEEN ?1 AND ?2
                     GROUP BY key HAVING total>0 ORDER BY total DESC,key ASC LIMIT 10"
                ))?;
                let rows=stmt.query_map([start,end],|r|Ok(json!({"key":r.get::<_,String>(0)?,"value":r.get::<_,u64>(1)?})))?;
                result[metric]=Value::Array(rows.collect::<rusqlite::Result<Vec<_>>>()?);
            }
            Ok(result)
        }).await
    }
}
