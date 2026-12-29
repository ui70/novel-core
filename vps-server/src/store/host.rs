//! Persist one host sample per 30 seconds. A stopped process leaves gaps,
//! and unavailable counters never contribute zeros to an average.
use super::{unix_now_secs, Flush, Store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

const PERIOD: i64 = 30;
const WEEK: i64 = 7 * 24 * 3600;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS host_samples (
            time INTEGER PRIMARY KEY,
            cpu REAL, memory REAL, disk REAL, rx REAL, tx REAL
         )",
    )
}

fn percent(used: u64, total: u64) -> Option<f64> {
    (total > 0 && used <= total).then(|| 100.0 * used as f64 / total as f64)
}

fn save(db: &mut Connection, time: i64, data: &Value) -> rusqlite::Result<()> {
    let memory = data["memory_total"]
        .as_u64()
        .and_then(|total| percent(data["memory_used"].as_u64()?, total));
    let disk = data["disk_total"]
        .as_u64()
        .and_then(|total| percent(total.checked_sub(data["disk_free"].as_u64()?)?, total));
    let tx = db.transaction()?;
    // Preserve valid counters if the service restarts inside the same slot.
    tx.execute(
        "INSERT INTO host_samples(time,cpu,memory,disk,rx,tx)
         VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(time) DO UPDATE SET
            cpu=coalesce(excluded.cpu,cpu), memory=coalesce(excluded.memory,memory),
            disk=coalesce(excluded.disk,disk), rx=coalesce(excluded.rx,rx),
            tx=coalesce(excluded.tx,tx)",
        params![
            time,
            data["cpu_percent"].as_f64(),
            memory,
            disk,
            data["rx_bps"].as_f64(),
            data["tx_bps"].as_f64()
        ],
    )?;
    tx.execute("DELETE FROM host_samples WHERE time<=?1", [time - WEEK])?;
    tx.commit()
}

fn history(db: &Connection, now: i64, hours: u32, step: i64) -> rusqlite::Result<Value> {
    let end = now / step * step;
    let start = end + step - i64::from(hours) * 3600;
    range(db, start, now, step)
}

fn range(db: &Connection, start: i64, now: i64, step: i64) -> rusqlite::Result<Value> {
    let mut series: Vec<_> = (start..=now)
        .step_by(step as usize)
        .map(|time| {
            json!({
                "time":time, "cpu_percent":null, "memory_percent":null,
                "disk_percent":null, "rx_bps":null, "tx_bps":null
            })
        })
        .collect();
    let mut stmt = db.prepare_cached(
        "SELECT (time-?1)/?3, avg(cpu), avg(memory), avg(disk), avg(rx), avg(tx)
         FROM host_samples WHERE time BETWEEN ?1 AND ?2 GROUP BY 1",
    )?;
    let mut rows = stmt.query(params![start, now, step])?;
    while let Some(row) = rows.next()? {
        let index: usize = row.get(0)?;
        let point = &mut series[index];
        point["cpu_percent"] = json!(row.get::<_, Option<f64>>(1)?);
        point["memory_percent"] = json!(row.get::<_, Option<f64>>(2)?);
        point["disk_percent"] = json!(row.get::<_, Option<f64>>(3)?);
        point["rx_bps"] = json!(row.get::<_, Option<f64>>(4)?);
        point["tx_bps"] = json!(row.get::<_, Option<f64>>(5)?);
    }
    Ok(json!({"step_secs":step,"series":series}))
}

impl Store {
    pub(crate) async fn record_host(&self, data: &Value) -> Result<(), String> {
        let time = unix_now_secs() / PERIOD * PERIOD;
        // The first sample after startup has no CPU or rate deltas. Allow
        // the first warmed sample to fill in the same slot immediately.
        let warm = data["cpu_percent"].is_number() || data["rx_bps"].is_number();
        let marker = time + i64::from(warm);
        if self.host_marker.load(Ordering::Relaxed) == marker {
            return Ok(());
        }
        let data = data.clone();
        self.run(Flush::None, move |db| save(db, time, &data))
            .await?;
        self.host_marker.store(marker, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) async fn host_history(&self, hours: u32) -> Result<Value, String> {
        let step = match hours {
            1 => 60,
            24 => 600,
            168 => 3600,
            _ => return Err("资源历史时间范围无效".into()),
        };
        self.run(Flush::None, move |db| {
            history(db, unix_now_secs(), hours, step)
        })
        .await
    }

    pub(crate) async fn host_history_range(&self, start: i64, end: i64) -> Result<Value, String> {
        let span = end
            .checked_sub(start)
            .filter(|s| (1..=WEEK + 59).contains(s))
            .ok_or("资源历史时间范围无效")?;
        let step = [30, 60, 300, 600, 1800, 3600]
            .into_iter()
            .find(|step| span / step < 180)
            .unwrap_or(3600);
        self.run(Flush::None, move |db| range(db, start, end, step))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_range_excludes_samples_outside_requested_bounds() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        for time in [90, 120, 150, 240, 270] {
            save(&mut db, time, &json!({"rx_bps":time})).unwrap();
        }
        let report = range(&db, 120, 240, 60).unwrap();
        let series = report["series"].as_array().unwrap();
        assert_eq!(series.len(), 3);
        assert_eq!(series[0]["rx_bps"], 135.0);
        assert_eq!(series[1]["rx_bps"], Value::Null);
        assert_eq!(series[2]["rx_bps"], 240.0);
    }

    #[tokio::test]
    async fn live_disk_sample_and_warmed_rates_survive_reopen() {
        let dir = std::env::temp_dir().join(format!("novel-host-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        let mut data = crate::monitor::Monitor::default().sample(&dir);
        store.record_host(&data).await.unwrap();
        let first = store.host_history(1).await.unwrap();
        assert!(first["series"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["disk_percent"].is_number() && p["rx_bps"].is_null()));
        data["rx_bps"] = json!(42);
        store.record_host(&data).await.unwrap();
        drop(store);
        let store = Store::open(&dir).unwrap();
        for (hours, step, count) in [(1, 60, 60), (24, 600, 144), (168, 3600, 168)] {
            let report = store.host_history(hours).await.unwrap();
            let series = report["series"].as_array().unwrap();
            assert_eq!(report["step_secs"], step);
            assert_eq!(series.len(), count);
            assert!(series.iter().any(|p| p["rx_bps"] == 42.0));
        }
        assert!(store.host_history(7).await.is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn counters_average_independently_and_gaps_stay_null() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let now = 2 * WEEK;
        save(&mut db, now - 3600, &json!({"cpu_percent":95})).unwrap();
        save(&mut db, now - 3540, &json!({"cpu_percent":30})).unwrap();
        save(
            &mut db,
            now - 120,
            &json!({
                "cpu_percent":10,"memory_total":8,"memory_used":4,
                "disk_total":100,"disk_free":25,"rx_bps":0
            }),
        )
        .unwrap();
        save(
            &mut db,
            now - 90,
            &json!({
                "cpu_percent":20,"memory_total":0,"memory_used":0,
                "disk_total":1,"disk_free":2,"rx_bps":50,"tx_bps":100
            }),
        )
        .unwrap();
        save(&mut db, now, &json!({"cpu_percent":55})).unwrap();
        let report = history(&db, now, 1, 60).unwrap();
        let rows = report["series"].as_array().unwrap();
        assert_eq!(rows.len(), 60);
        assert_eq!(rows[0]["cpu_percent"], 30.0);
        assert_eq!(
            rows[57],
            json!({
                "time":now-120,"cpu_percent":15.0,"memory_percent":50.0,
                "disk_percent":75.0,"rx_bps":25.0,"tx_bps":100.0
            })
        );
        assert_eq!(
            rows[58],
            json!({
                "time":now-60,"cpu_percent":null,"memory_percent":null,
                "disk_percent":null,"rx_bps":null,"tx_bps":null
            })
        );
        assert_eq!(rows[59]["cpu_percent"], 55.0);
        let report = history(&db, now, 24, 600).unwrap();
        assert_eq!(report["series"][142]["cpu_percent"], 15.0);
        let report = history(&db, now, 168, 3600).unwrap();
        assert_eq!(report["series"][166]["cpu_percent"], 38.75);
    }

    #[test]
    fn same_slot_survives_warmup_and_expires_after_a_week() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let slot = WEEK;
        save(&mut db, slot, &json!({"cpu_percent":80})).unwrap();
        save(&mut db, slot, &json!({"cpu_percent":null,"rx_bps":0})).unwrap();
        save(&mut db, slot + WEEK - PERIOD, &json!({})).unwrap();
        let cpu: f64 = db
            .query_row(
                "SELECT cpu FROM host_samples WHERE time=?1",
                [slot],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cpu, 80.0);
        save(&mut db, slot + WEEK, &json!({})).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM host_samples WHERE time=?1",
                [slot],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
