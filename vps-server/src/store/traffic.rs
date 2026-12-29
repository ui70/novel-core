//! Actual outbound HTTP body bytes, grouped by UTC day and normalized route.
//! This is independent of the media-only hourly counters.
use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::{is_valid_instance_id, unix_now_secs, Flush, Store};

const DAY: i64 = 86_400;
const MAX_GROUPS: usize = 16_384;
type Group = (i64, Option<[u8; 32]>, &'static str);

#[derive(Default)]
struct Batch {
    // Store hashes inline so repeated media frames never allocate a String.
    rows: HashMap<Group, u64>,
    dropped: u64,
}

impl Batch {
    fn add(&mut self, day: i64, key: Option<&str>, route: &'static str, bytes: u64) {
        let hash = key
            .filter(|k| is_valid_instance_id(k))
            .and_then(|s| s.as_bytes().try_into().ok());
        let id = (day, hash, route);
        if self.rows.len() >= MAX_GROUPS && !self.rows.contains_key(&id) {
            self.dropped = self.dropped.saturating_add(bytes);
            return;
        }
        *self.rows.entry(id).or_default() += bytes;
    }

    fn commit(&mut self, db: &mut Connection) -> rusqlite::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let tx = db.transaction()?;
        let mut stmt = tx.prepare_cached(
            "INSERT INTO traffic (day,key,route,bytes) VALUES (?1,?2,?3,?4)
             ON CONFLICT(day,key,route) DO UPDATE SET bytes=bytes+excluded.bytes",
        )?;
        let oldest = unix_now_secs().div_euclid(DAY) - 29;
        for ((day, hash, route), bytes) in &self.rows {
            if *day < oldest {
                continue;
            }
            let key = hash
                .as_ref()
                .and_then(|k| std::str::from_utf8(k).ok())
                .unwrap_or("");
            stmt.execute(params![day, key, route, bytes])?;
        }
        drop(stmt);
        tx.commit()?;
        if self.dropped > 0 {
            log::warn!("traffic batch full, {} bytes unrecorded", self.dropped);
        }
        *self = Self::default();
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Traffic {
    pending: Mutex<Batch>,
    retry: Mutex<Batch>,
}

impl Traffic {
    pub(super) fn flush(&self, db: &mut Connection) -> rusqlite::Result<()> {
        let mut retry = self.retry.lock().unwrap_or_else(|e| e.into_inner());
        retry.commit(db)?;
        // The business path only takes pending. No I/O under this lock.
        *retry = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        retry.commit(db)
    }
}

impl Store {
    pub fn traffic_add(&self, key: Option<&str>, route: &'static str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.traffic
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(unix_now_secs().div_euclid(DAY), key, route, bytes);
    }

    pub async fn traffic(&self, days: u32, key: Option<&str>) -> Result<Value, String> {
        if !matches!(days, 1 | 7 | 30) || key.is_some_and(|k| !is_valid_instance_id(k)) {
            return Err("时间范围或实例标识无效".into());
        }
        let key = key.map(str::to_owned);
        let traffic = self.traffic.clone();
        self.run(Flush::None, move |db| {
            traffic.flush(db)?;
            report(db, days, key.as_deref(), unix_now_secs().div_euclid(DAY))
        })
        .await
    }
}

fn report(db: &Connection, days: u32, key: Option<&str>, today: i64) -> rusqlite::Result<Value> {
    let first = today + 1 - i64::from(days);
    // Keep the single-instance query indexable without scanning the global
    // date range. Both predicates have three parameters.
    let predicate = if key.is_some() {
        "day BETWEEN ?1 AND ?2 AND key=?3"
    } else {
        "day BETWEEN ?1 AND ?2 AND ?3 IS NULL"
    };
    let mut amounts = vec![0u64; days as usize];
    let mut daily = db.prepare_cached(&format!(
        "SELECT day,sum(bytes) FROM traffic WHERE {predicate} GROUP BY day"
    ))?;
    let mut rows = daily.query(params![first, today, key])?;
    while let Some(row) = rows.next()? {
        let day: i64 = row.get(0)?;
        amounts[(day - first) as usize] = row.get(1)?;
    }
    let total_bytes = amounts.iter().sum::<u64>();
    let dates: Vec<_> = amounts
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| {
            let label = fqapi_core::timeutil::format_unix((first + i as i64) * DAY);
            json!({"date":&label[..10],"bytes":bytes})
        })
        .collect();
    let mut by_route = db.prepare_cached(&format!(
        "SELECT route,sum(bytes) AS n FROM traffic WHERE {predicate}
         GROUP BY route ORDER BY n DESC,route"
    ))?;
    let routes = by_route
        .query_map(params![first, today, key], |r| {
            Ok(json!({"route":r.get::<_,String>(0)?,"bytes":r.get::<_,u64>(1)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut by_key = db.prepare_cached(&format!(
        "SELECT nullif(key,''),sum(bytes) AS n FROM traffic WHERE {predicate}
         GROUP BY key ORDER BY n DESC,key LIMIT 50"
    ))?;
    let instances = by_key
        .query_map(params![first, today, key], |r| {
            Ok(json!({"key":r.get::<_,Option<String>>(0)?,"bytes":r.get::<_,u64>(1)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(
        json!({"days":days,"total_bytes":total_bytes,"dates":dates,"routes":routes,"instances":instances}),
    )
}
