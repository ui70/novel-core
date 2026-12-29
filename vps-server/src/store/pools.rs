//! Minute snapshots and bounded operational events. Only the anonymous instance
//! key is stored with an event. The daily counters never contain instance keys.
use super::{is_valid_instance_id, unix_now_secs, Flush, Store};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const DAY: i64 = 86_400;
const WEEK: i64 = 7 * DAY;
const MAX_EVENTS: i64 = 10_000;
const PAGE_SIZE: i64 = 30;

#[derive(Debug, Clone)]
pub(crate) struct PoolEvent {
    pub time: i64,
    pub key: String,
    pub kind: &'static str,
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PoolSample {
    pub time: i64,
    pub loaded: usize,
    pub devices: usize,
    pub low: usize,
    pub abnormal: usize,
    pub refilling: usize,
}

pub(crate) fn valid_kind(kind: &str) -> bool {
    matches!(
        kind,
        "loaded"
            | "unloaded"
            | "capacity"
            | "refill_start"
            | "refill_end"
            | "refill_failed"
            | "save_failed"
            | "load_failed"
            | "removed"
            | "low"
            | "empty"
            | "recovered"
    )
}

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pool_samples (
            time INTEGER PRIMARY KEY, loaded INTEGER NOT NULL, devices INTEGER NOT NULL,
            low INTEGER NOT NULL, abnormal INTEGER NOT NULL, refilling INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pool_events (
            id INTEGER PRIMARY KEY, time INTEGER NOT NULL,
            key TEXT NOT NULL CHECK(length(key)=32), kind TEXT NOT NULL, count INTEGER
        );
        CREATE INDEX IF NOT EXISTS pool_events_time ON pool_events(time);
        CREATE TABLE IF NOT EXISTS pool_daily (
            day INTEGER NOT NULL, kind TEXT NOT NULL, total INTEGER NOT NULL,
            PRIMARY KEY(day,kind)
        ) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS pool_event_totals AFTER INSERT ON pool_events
        BEGIN
            INSERT INTO pool_daily(day,kind,total) VALUES(NEW.time/86400,NEW.kind,1)
            ON CONFLICT(day,kind) DO UPDATE SET total=total+1;
        END;",
    )
}

fn save(db: &mut Connection, sample: PoolSample, events: &[PoolEvent]) -> rusqlite::Result<()> {
    let minute = sample.time.div_euclid(60) * 60;
    let tx = db.transaction()?;
    // Retain the last observation of each minute without rewriting unchanged rows.
    tx.execute(
        "INSERT INTO pool_samples(time,loaded,devices,low,abnormal,refilling)
         VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(time) DO UPDATE SET
            loaded=excluded.loaded, devices=excluded.devices, low=excluded.low,
            abnormal=excluded.abnormal, refilling=excluded.refilling
         WHERE (loaded,devices,low,abnormal,refilling) != (?2,?3,?4,?5,?6)",
        params![
            minute,
            sample.loaded,
            sample.devices,
            sample.low,
            sample.abnormal,
            sample.refilling
        ],
    )?;
    tx.execute("DELETE FROM pool_samples WHERE time<=?1", [minute - WEEK])?;
    if !events.is_empty() {
        let mut insert =
            tx.prepare_cached("INSERT INTO pool_events(time,key,kind,count) VALUES(?1,?2,?3,?4)")?;
        for e in events {
            insert.execute(params![e.time, e.key, e.kind, e.count])?;
        }
        tx.execute(
            "DELETE FROM pool_events WHERE (time,id) < (
                SELECT time,id FROM pool_events ORDER BY time DESC,id DESC LIMIT 1 OFFSET ?1
            )",
            [MAX_EVENTS - 1],
        )?;
    }
    tx.execute(
        "DELETE FROM pool_events WHERE time<=?1",
        [sample.time - WEEK],
    )?;
    tx.execute(
        "DELETE FROM pool_daily WHERE day<?1",
        [(sample.time - WEEK).div_euclid(DAY)],
    )?;
    tx.commit()
}

fn history(db: &Connection, now: i64, hours: u32, step: i64) -> rusqlite::Result<Value> {
    let start = now.div_euclid(step) * step + step - i64::from(hours) * 3600;
    let mut series: Vec<_> = (start..=now)
        .step_by(step as usize)
        .map(|time| json!({
            "time":time, "loaded":null, "devices":null, "low":null, "abnormal":null, "refilling":null
        }))
        .collect();
    // Use a single observation per bucket. Mixing maxima could report more
    // abnormal pools than were actually loaded at the selected instant.
    let mut stmt = db.prepare_cached(
        "SELECT time,loaded,devices,low,abnormal,refilling FROM pool_samples
         WHERE time IN (SELECT max(time) FROM pool_samples
                        WHERE time BETWEEN ?1 AND ?2 GROUP BY time/?3)",
    )?;
    let mut rows = stmt.query([start, now, step])?;
    while let Some(row) = rows.next()? {
        let index = (row.get::<_, i64>(0)? - start) / step;
        let point = &mut series[index as usize];
        for (i, name) in ["loaded", "devices", "low", "abnormal", "refilling"]
            .iter()
            .enumerate()
        {
            point[*name] = json!(row.get::<_, usize>(i + 1)?);
        }
    }
    Ok(json!({"step_secs":step,"series":series}))
}

pub(super) fn daily_summary(db: &Connection, day: i64) -> rusqlite::Result<String> {
    let snapshot = db
        .query_row(
            "SELECT loaded,devices,low,abnormal,refilling FROM pool_samples
         WHERE time>=?1 AND time<?2 ORDER BY time DESC LIMIT 1",
            [day, day + DAY],
            |row| {
                Ok(format!(
                    "设备池末次采样 · 已加载 {} · 设备 {} 台 · 偏低 {} · 异常 {} · 补充中 {}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?
        .unwrap_or_else(|| "设备池 无采样".to_owned());
    let mut stmt = db.prepare_cached("SELECT total FROM pool_daily WHERE day=?1 AND kind=?2")?;
    let mut total = |kind: &str| -> rusqlite::Result<i64> {
        Ok(stmt
            .query_row(params![day / DAY, kind], |r| r.get(0))
            .optional()?
            .unwrap_or(0))
    };
    Ok(format!(
        "{snapshot}\n设备池事件 · 偏低 {} · 空池 {} · 加载失败 {} · 存储异常 {} · 补充请求异常 {} · 恢复 {}",
        total("low")?, total("empty")?, total("load_failed")?, total("save_failed")?,
        total("refill_failed")?, total("recovered")?,
    ))
}

impl Store {
    pub(crate) async fn record_pools(
        &self,
        sample: PoolSample,
        events: Vec<PoolEvent>,
    ) -> Result<(), String> {
        if events
            .iter()
            .any(|e| !is_valid_instance_id(&e.key) || !valid_kind(e.kind))
        {
            return Err("设备池事件无效".into());
        }
        self.run(Flush::None, move |db| save(db, sample, &events))
            .await
    }

    pub(crate) async fn pool_history(&self, hours: u32) -> Result<Value, String> {
        let step = match hours {
            1 => 60,
            24 => 300,
            168 => 1800,
            _ => return Err("设备池历史时间范围无效".into()),
        };
        self.run(Flush::None, move |db| {
            history(db, unix_now_secs(), hours, step)
        })
        .await
    }

    pub(crate) async fn pool_events(
        &self,
        key: String,
        kind: String,
        hours: u32,
        page: u32,
    ) -> Result<Value, String> {
        if (!key.is_empty() && !is_valid_instance_id(&key))
            || (!kind.is_empty() && !valid_kind(&kind))
            || !matches!(hours, 1 | 24 | 168)
            || page == 0
        {
            return Err("设备池事件筛选条件无效".into());
        }
        self.run(Flush::None, move |db| {
            let now = unix_now_secs();
            let from = now - i64::from(hours) * 3600;
            let offset = (i64::from(page) - 1) * PAGE_SIZE;
            let filter = "WHERE time>?1 AND time<=?2 AND (?3='' OR key=?3) AND (?4='' OR kind=?4)";
            let total: i64 = db.query_row(
                &format!("SELECT count(*) FROM pool_events {filter}"),
                params![from, now, key, kind],
                |row| row.get(0),
            )?;
            let mut stmt = db.prepare_cached(&format!(
                "SELECT time,key,kind,count FROM pool_events {filter}
                 ORDER BY time DESC,id DESC LIMIT ?5 OFFSET ?6"
            ))?;
            let items = stmt
                .query_map(params![from, now, key, kind, PAGE_SIZE, offset], |r| {
                    Ok(json!({
                        "time":r.get::<_,i64>(0)?, "key":r.get::<_,String>(1)?,
                        "kind":r.get::<_,String>(2)?, "count":r.get::<_,Option<usize>>(3)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"total":total,"items":items}))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn sample(time: i64, devices: usize) -> PoolSample {
        PoolSample {
            time,
            loaded: 1,
            devices,
            low: usize::from(devices < 5),
            ..PoolSample::default()
        }
    }

    fn event(time: i64, key: &str, kind: &'static str, count: Option<usize>) -> PoolEvent {
        PoolEvent {
            time,
            key: key.to_owned(),
            kind,
            count,
        }
    }

    #[test]
    fn minute_snapshots_select_last_observation_and_leave_gaps() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let now = 2 * WEEK;
        for (offset, count) in [(0, 1), (55, 3), (120, 5)] {
            save(&mut db, sample(now + offset, count), &[]).unwrap();
        }
        let hourly = history(&db, now + 120, 1, 60).unwrap();
        let series = hourly["series"].as_array().unwrap();
        assert_eq!(series.len(), 60);
        assert_eq!(series[57]["devices"], 3);
        assert_eq!(series[57]["low"], 1);
        assert_eq!(series[58]["devices"], Value::Null);
        assert_eq!(series[59]["low"], 0);
        let daily = history(&db, now + 120, 24, 300).unwrap();
        assert_eq!(daily["series"][287]["devices"], 5);
        save(&mut db, sample(now + WEEK, 6), &[]).unwrap();
        let first: i64 = db
            .query_row("SELECT min(time) FROM pool_samples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(first, now + 120);
    }

    #[test]
    fn daily_summary_survives_event_cap_and_excludes_the_next_utc_day() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let day = 2 * WEEK;
        let next = day + DAY;
        save(&mut db, sample(day, 3), &[event(day, KEY, "low", Some(3))]).unwrap();
        save(
            &mut db,
            sample(next - 1, 6),
            &[event(next - 1, KEY, "recovered", Some(6))],
        )
        .unwrap();
        let batch = vec![event(next, OTHER, "empty", Some(0)); MAX_EVENTS as usize];
        save(&mut db, sample(next, 0), &batch).unwrap();
        let retained: i64 = db
            .query_row("SELECT count(*) FROM pool_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(retained, MAX_EVENTS);
        let text = daily_summary(&db, day).unwrap();
        assert!(text.contains("设备 6 台"), "{text}");
        assert!(text.contains("事件 · 偏低 1 · 空池 0"), "{text}");
        assert!(text.contains("恢复 1"), "{text}");
        assert!(!text.contains(KEY));
        assert!(daily_summary(&db, next).unwrap().contains("空池 10000"));
        save(&mut db, sample(next + WEEK, 0), &[]).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM pool_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn pool_filters_and_pagination_survive_restart() {
        let dir = std::env::temp_dir().join(format!("pool-history-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        let now = unix_now_secs();
        let mut events: Vec<_> = (0..31)
            .map(|i| event(now, KEY, "capacity", Some(i)))
            .collect();
        events.extend([
            event(now, OTHER, "capacity", Some(8)),
            event(now, KEY, "save_failed", None),
            event(now - 5000, KEY, "capacity", Some(8)),
        ]);
        store.record_pools(sample(now, 5), events).await.unwrap();
        drop(store);
        let store = Store::open(&dir).unwrap();
        for (hours, points) in [(1, 60), (24, 288), (168, 336)] {
            let data = store.pool_history(hours).await.unwrap();
            assert_eq!(data["series"].as_array().unwrap().len(), points);
        }
        assert!(store.pool_history(7).await.is_err());
        let page = store
            .pool_events(KEY.into(), "capacity".into(), 1, 1)
            .await
            .unwrap();
        assert_eq!(page["total"], 31);
        assert_eq!(page["items"].as_array().unwrap().len(), 30);
        assert_eq!(page["items"][0]["count"], 30);
        let last = store
            .pool_events(KEY.into(), "capacity".into(), 1, 2)
            .await
            .unwrap();
        assert_eq!(last["items"][0]["count"], 0);
        let all = store
            .pool_events(String::new(), String::new(), 24, 1)
            .await
            .unwrap();
        assert_eq!(all["total"], 34);
        assert_eq!(all["items"][0]["count"], Value::Null);
        assert!(store
            .record_pools(sample(now, 3), vec![event(now, KEY, "unknown", None)])
            .await
            .is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
