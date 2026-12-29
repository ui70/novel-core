//! Local admission availability. Persist transitions and extend the last span
//! with each sample. A restart can only prove liveness up to the last write.
use super::{unix_now_secs, Flush, Store};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const DAY: i64 = 86400;
pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS availability(
        id INTEGER PRIMARY KEY, start INTEGER NOT NULL, end INTEGER NOT NULL,
        state TEXT NOT NULL CHECK(state IN ('up','down','maintenance'))
    ); CREATE INDEX IF NOT EXISTS availability_end ON availability(end);",
    )
}

fn record(db: &mut Connection, now: i64, state: &str, restarted: bool) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let last = tx
        .query_row(
            "SELECT id,end,state FROM availability ORDER BY id DESC LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let mut insert = true;
    if let Some((id, end, old)) = last {
        // Never count overlapping time after the wall clock moves backwards.
        if now < end {
            return Ok(());
        }
        if restarted && old == "up" && now > end {
            tx.execute(
                "INSERT INTO availability(start,end,state) VALUES (?1,?2,'down')",
                [end, now],
            )?;
            insert = state != "down";
        } else if restarted || now - end <= 30 {
            tx.execute("UPDATE availability SET end=?1 WHERE id=?2", [now, id])?;
            insert = old != state;
        }
        // An unexpectedly long gap within a live process is unobserved.
    }
    if insert {
        tx.execute(
            "INSERT INTO availability(start,end,state) VALUES (?1,?1,?2)",
            params![now, state],
        )?;
    }
    tx.execute("DELETE FROM availability WHERE end<=?1", [now - 30 * DAY])?;
    tx.commit()
}

#[derive(Default, Clone)]
struct Durations {
    up: i64,
    down: i64,
    maintenance: i64,
}

impl Durations {
    fn add(&mut self, state: &str, seconds: i64) {
        match state {
            "up" => self.up += seconds,
            "down" => self.down += seconds,
            "maintenance" => self.maintenance += seconds,
            _ => (),
        }
    }

    fn report(&self, seconds: i64) -> Value {
        let observed = self.up + self.down;
        let percent = (observed > 0).then(|| 100.0 * self.up as f64 / observed as f64);
        json!({"up_secs":self.up,"down_secs":self.down,"maintenance_secs":self.maintenance,
               "percent":percent,"unobserved_secs":seconds-observed-self.maintenance})
    }
}

pub(super) fn summary(db: &Connection, now: i64, days: u32) -> rusqlite::Result<Value> {
    let from = now - i64::from(days) * DAY;
    // The total uses a rolling window. The calendar shows UTC dates through today.
    let first = from.div_euclid(DAY) * DAY + DAY;
    let mut calendar = vec![Durations::default(); days as usize];
    let mut stmt=db.prepare("SELECT state, max(start,?1), min(end,?2) FROM availability WHERE end>?1 AND start<?2 AND end>start ORDER BY id")?;
    let mut rows = stmt.query([from, now])?;
    let mut total = Durations::default();
    let mut incidents = 0u32;
    while let Some(row) = rows.next()? {
        let state: String = row.get(0)?;
        let start: i64 = row.get(1)?;
        let end: i64 = row.get(2)?;
        total.add(&state, end - start);
        incidents += u32::from(state == "down");
        let mut at = start.max(first);
        while at < end {
            let index = (at - first) / DAY;
            let until = end.min(first + (index + 1) * DAY);
            calendar[index as usize].add(&state, until - at);
            at = until;
        }
    }
    let mut result = total.report(now - from);
    result["incidents"] = json!(incidents);
    result["calendar"] = Value::Array(
        calendar
            .iter()
            .enumerate()
            .map(|(i, day)| {
                let midnight = first + i as i64 * DAY;
                let mut entry = day.report((now - midnight).min(DAY));
                entry["start"] = json!(midnight);
                entry
            })
            .collect(),
    );
    Ok(result)
}

impl Store {
    pub(crate) async fn record_availability(
        &self,
        state: &'static str,
        restarted: bool,
    ) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            record(db, unix_now_secs(), state, restarted)
        })
        .await
    }
    pub(crate) async fn availability(&self, days: u32) -> Result<Value, String> {
        self.run(Flush::None, move |db| summary(db, unix_now_secs(), days))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_splits_spans_at_utc_midnight_without_counting_future_time() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        record(&mut db, DAY - 10, "up", true).unwrap();
        record(&mut db, DAY + 5, "maintenance", false).unwrap();
        record(&mut db, DAY + 10, "down", false).unwrap();
        record(&mut db, DAY + 15, "up", false).unwrap();
        let report = summary(&db, DAY + 20, 3).unwrap();
        let days = report["calendar"].as_array().unwrap();
        assert_eq!(days.len(), 3);
        assert_eq!(days[0]["percent"], Value::Null);
        assert_eq!(days[1]["up_secs"], 10);
        assert_eq!(days[1]["unobserved_secs"], DAY - 10);
        assert_eq!(days[2]["start"], DAY);
        assert_eq!(days[2]["up_secs"], 5);
        assert_eq!(days[2]["down_secs"], 5);
        assert_eq!(days[2]["maintenance_secs"], 5);
        assert_eq!(days[2]["unobserved_secs"], 5);
        assert_eq!(days[2]["percent"], 50.0);
    }
    #[test]
    fn windows_clip_at_boundary_and_exclude_unobserved_and_maintenance() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        assert_eq!(summary(&db, DAY, 1).unwrap()["percent"], Value::Null);
        for (time, state, restart) in [
            (0, "up", true),
            (20, "maintenance", false),
            (DAY, "up", true),
            (DAY + 10, "up", true),
            (DAY + 20, "down", false),
            (DAY + 30, "up", false),
        ] {
            record(&mut db, time, state, restart).unwrap();
        }
        let v = summary(&db, DAY + 30, 1).unwrap();
        assert_eq!(v["up_secs"], 10);
        assert_eq!(v["maintenance_secs"], DAY - 30);
        assert_eq!(v["down_secs"], 20);
        assert_eq!(v["incidents"], 2);
        assert_eq!(v["unobserved_secs"], 0);
        let all = summary(&db, DAY + 30, 7).unwrap();
        assert_eq!(all["percent"], 60.0);
        record(&mut db, DAY + 100, "up", false).unwrap();
        record(&mut db, DAY + 90, "down", false).unwrap();
        assert_eq!(summary(&db, DAY + 100, 1).unwrap()["unobserved_secs"], 70);
    }
}
