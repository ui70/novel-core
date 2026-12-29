//! The automatic schedule and the manual cooldown survive process restarts.
use super::{availability, pools, write_audit, Flush, Store};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

const DAY: i64 = 86_400;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    // The panel retains only 100 starts and 30 runs per backup job type.
    // Fold evicted rows into UTC counters in the same transaction as deletion.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS report_evictions (
            day INTEGER NOT NULL, kind TEXT NOT NULL, total INTEGER NOT NULL,
            succeeded INTEGER NOT NULL, PRIMARY KEY(day,kind)
        ) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS report_evicted_start AFTER DELETE ON service_runs
        BEGIN
            INSERT INTO report_evictions VALUES (OLD.started_at/86400,'start',1,0)
            ON CONFLICT(day,kind) DO UPDATE SET total=total+1;
        END;
        CREATE TRIGGER IF NOT EXISTS report_evicted_job AFTER DELETE ON maintenance_runs
        WHEN OLD.kind IN ('backup','verify') AND OLD.finished_at IS NOT NULL
        BEGIN
            INSERT INTO report_evictions VALUES (OLD.finished_at/86400,OLD.kind,1,OLD.status='ok')
            ON CONFLICT(day,kind) DO UPDATE SET total=total+1,succeeded=succeeded+excluded.succeeded;
        END;
        CREATE TABLE IF NOT EXISTS daily_report (
            id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL DEFAULT 0,
            minute INTEGER NOT NULL DEFAULT 5 CHECK(minute BETWEEN 0 AND 1439),
            revision INTEGER NOT NULL DEFAULT 1, active_from INTEGER NOT NULL DEFAULT 0,
            last_day INTEGER, last_status TEXT, last_manual INTEGER
        );
        INSERT OR IGNORE INTO daily_report(id) VALUES(1);
        UPDATE daily_report SET last_status='interrupted' WHERE last_status IN ('queued','retrying');",
    )
}

pub(crate) fn yesterday(now: i64) -> i64 {
    now.div_euclid(DAY) * DAY - DAY
}

#[derive(Serialize)]
struct Schedule {
    enabled: bool,
    minute: u16,
    revision: i64,
    active_from: i64,
    last_day: Option<i64>,
    last_status: Option<String>,
    last_manual: Option<i64>,
}

impl Schedule {
    fn read(db: &Connection) -> rusqlite::Result<Self> {
        db.query_row(
            "SELECT enabled,minute,revision,active_from,last_day,last_status,last_manual FROM daily_report",
            [], |r| Ok(Self {
                enabled: r.get(0)?, minute: r.get(1)?, revision: r.get(2)?,
                active_from: r.get(3)?, last_day: r.get(4)?, last_status: r.get(5)?,
                last_manual: r.get(6)?,
            }),
        )
    }

    fn next_at(&self, now: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let today = yesterday(now) + DAY;
        // Catch up only for today's scheduled run. A newly enabled schedule
        // never sends a report whose scheduled time has already passed.
        let first = today.max(self.last_day.map_or(today, |day| day + 2 * DAY));
        let slot = first + i64::from(self.minute) * 60;
        Some(if slot < self.active_from {
            slot + DAY
        } else {
            slot
        })
    }

    fn due(&self, now: i64) -> bool {
        self.next_at(now).is_some_and(|slot| slot <= now)
    }
}

pub(crate) struct DailyReport {
    pub text: String,
    pub automatic_day: Option<i64>,
}

impl Store {
    pub(crate) async fn daily_preview(&self, now: i64) -> Result<Value, String> {
        self.run(Flush::All, move |db| {
            let schedule = Schedule::read(db)?;
            let day = yesterday(now);
            Ok(json!({"schedule":schedule,"next_at":schedule.next_at(now),
                "day":day,"text":render(db,day)?}))
        })
        .await
    }

    pub(crate) async fn configure_daily_report(
        &self,
        enabled: bool,
        minute: u16,
        expected: i64,
        now: i64,
    ) -> Result<bool, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            if tx.execute(
                "UPDATE daily_report SET active_from=CASE WHEN enabled=?1 AND minute=?2 THEN active_from ELSE ?3 END,
                 enabled=?1,minute=?2,revision=revision+1 WHERE revision=?4",
                params![enabled,minute,now,expected],
            )? == 0 {
                return Ok(false);
            }
            let action = if enabled { "启用" } else { "停用" };
            write_audit(&tx, "Telegram 日报", &format!("{action} · 每日 {:02}:{:02} UTC",minute/60,minute%60))?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    pub(crate) async fn daily_report_due(&self, now: i64) -> Result<bool, String> {
        self.run(Flush::None, move |db| Ok(Schedule::read(db)?.due(now)))
            .await
    }

    pub(crate) async fn claim_daily_report(
        &self,
        now: i64,
        manual: bool,
    ) -> Result<Option<DailyReport>, String> {
        self.run(Flush::All, move |db| {
            let day = yesterday(now);
            let tx = db.transaction()?;
            let cfg = Schedule::read(&tx)?;
            if manual {
                if cfg.last_manual.is_some_and(|time| now - time < 60) {
                    return Ok(None);
                }
                tx.execute("UPDATE daily_report SET last_manual=?1", [now])?;
                write_audit(&tx, "Telegram 日报", "手动发送上一 UTC 日报告")?;
            } else {
                if !cfg.due(now) {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE daily_report SET last_day=?1,last_status='queued'",
                    [day],
                )?;
            }
            let text = render(&tx, day)?;
            tx.commit()?;
            Ok(Some(DailyReport {
                text,
                automatic_day: (!manual).then_some(day),
            }))
        })
        .await
    }

    pub(crate) async fn record_report_status(
        &self,
        day: i64,
        status: &'static str,
    ) -> Result<(), String> {
        self.run(Flush::None, move |db| {
            db.execute(
                "UPDATE daily_report SET last_status=?1 WHERE last_day=?2",
                params![status, day],
            )?;
            Ok(())
        })
        .await
    }
}

fn percentage(value: Option<f64>) -> String {
    value.map_or_else(|| "无采样".to_owned(), |v| format!("{v:.2}%"))
}

// Only fixed labels and numeric aggregates leave the service. In particular,
// never include a key, instance note, diagnostic, path or Telegram reply.
fn render(db: &Connection, day: i64) -> rusqlite::Result<String> {
    let window = [day, day + DAY];
    let (requests, errors, elapsed): (i64, i64, i64) = db.query_row(
        "SELECT coalesce(sum(requests),0),coalesce(sum(errors),0),coalesce(sum(elapsed_ms),0)
         FROM hourly WHERE key='' AND hour>=?1 AND hour<?2",
        window,
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let latency = if requests == 0 {
        "无请求".to_owned()
    } else {
        format!("{:.1} ms", elapsed as f64 / requests as f64)
    };
    let count = |sql: &str| db.query_row(sql, window, |r| r.get::<_, i64>(0));
    let active = count("SELECT count(DISTINCT key) FROM hourly WHERE key<>'' AND requests>0 AND hour>=?1 AND hour<?2")?;
    let alerts =
        count("SELECT count(*) FROM alert_events WHERE state='firing' AND time>=?1 AND time<?2")?;
    let evicted = |kind: &str| -> rusqlite::Result<(i64, i64)> {
        db.query_row(
            "SELECT coalesce(sum(total),0),coalesce(sum(succeeded),0) FROM report_evictions WHERE day=?1 AND kind=?2",
            params![day / DAY, kind],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    };
    let starts = count("SELECT count(*) FROM service_runs WHERE started_at>=?1 AND started_at<?2")?
        + evicted("start")?.0;
    let bytes: i64 = db.query_row(
        "SELECT coalesce(sum(bytes),0) FROM traffic WHERE day=?1",
        [day / DAY],
        |r| r.get(0),
    )?;
    let avail = availability::summary(db, day + DAY, 1)?;
    let (cpu, memory, disk) = db.query_row(
        "SELECT max(cpu),max(memory),max(disk) FROM host_samples WHERE time>=?1 AND time<?2",
        window,
        |r| {
            Ok((
                percentage(r.get(0)?),
                percentage(r.get(1)?),
                percentage(r.get(2)?),
            ))
        },
    )?;
    let jobs = |kind: &str| {
        let (older, successful) = evicted(kind)?;
        db.query_row(
            "SELECT count(*),count(*) FILTER (WHERE status='ok') FROM maintenance_runs
         WHERE kind=?1 AND finished_at>=?2 AND finished_at<?3",
            params![kind, day, day + DAY],
            |r| {
                let total = r.get::<_, i64>(0)? + older;
                let ok = r.get::<_, i64>(1)? + successful;
                Ok(if total == 0 {
                    "无完成记录".to_owned()
                } else {
                    format!("{ok}/{total} 成功")
                })
            },
        )
    };
    let date = fqapi_core::timeutil::format_unix(day);
    Ok(format!(
        "Novel Core 每日运行报告 · {} UTC\n\
         请求 {requests} · 错误 {errors} · 平均耗时 {latency}\n\
         活跃实例 {active} · 出口流量 {:.2} MiB\n\
         可用率 {} · 不可用 {} 秒\n\
         维护 {} 秒 · 未观测 {} 秒\n\
         峰值 CPU {cpu} · 内存 {memory} · 磁盘 {disk}\n\
         新增告警 {alerts} · 服务启动 {starts} 次\n\
         备份 {} · 校验 {}\n{}",
        &date[..10],
        bytes as f64 / 1_048_576.0,
        percentage(avail["percent"].as_f64()),
        avail["down_secs"],
        avail["maintenance_secs"],
        avail["unobserved_secs"],
        jobs("backup")?,
        jobs("verify")?,
        pools::daily_summary(db, day)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_report_uses_previous_utc_day_and_only_anonymous_aggregates() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::init(&mut db).unwrap();
        let empty = render(&db, DAY).unwrap();
        assert!(empty.contains("可用率 无采样"));
        assert!(empty.contains("备份 无完成记录"));
        assert!(empty.contains("设备池 无采样"));
        assert!(empty.contains("未观测 86400 秒"));
        db.execute_batch(
            "INSERT INTO hourly VALUES
              ('',82800,10,2,100,0),('',86400,2,1,15,0),('',169200,3,0,20,0),
              ('private',86400,2,1,15,0),('private',169200,3,0,20,0),('',172800,10,0,50,0);
             INSERT INTO traffic VALUES (1,'','private',1048576),(2,'','private',100000);
             INSERT INTO host_samples(time,cpu,memory) VALUES (86400,56.5,71),(172800,95,98);
             INSERT INTO availability(start,end,state) VALUES (86200,86410,'up'),(86410,86420,'down');
             INSERT INTO alert_events(time,kind,message,state) VALUES
                (86400,'private','private','firing'),(86401,'private','private','resolved');
             INSERT INTO maintenance_runs(kind,manual,started_at,finished_at,status,detail) VALUES
                ('backup',0,86300,86400,'ok','private'),('backup',0,86400,86410,'failed','private'),
                ('verify',0,172799,172800,'ok','private');"
        ).unwrap();
        let text = render(&db, yesterday(DAY * 2)).unwrap();
        for part in [
            "1970-01-02 UTC",
            "请求 5 · 错误 1 · 平均耗时 7.0 ms",
            "活跃实例 1 · 出口流量 1.00 MiB",
            "可用率 50.00% · 不可用 10 秒",
            "CPU 56.50% · 内存 71.00% · 磁盘 无采样",
            "新增告警 1",
            "备份 1/2 成功 · 校验 无完成记录",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!text.contains("private"));
    }

    #[tokio::test]
    async fn daily_report_counts_runs_after_panel_history_rolls_over() {
        let dir = std::env::temp_dir().join(format!("report-rollover-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        let now = crate::auth::unix_now_secs();
        let day = yesterday(now);
        store
            .run(Flush::None, move |db| {
                db.execute_batch(&format!(
                    "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<100)
                 INSERT INTO service_runs(started_at,last_seen,status,version)
                   SELECT {day},{day},'clean','test' FROM seq;
                 WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<30)
                 INSERT INTO maintenance_runs(kind,manual,started_at,finished_at,status,detail)
                   SELECT 'backup',0,{day},{day},iif(n=1,'ok','failed'),'' FROM seq;"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        store.begin_run("test").await.unwrap();
        store.begin_job("backup", false, now).await.unwrap();
        drop(store);
        let store = Store::open(&dir).unwrap();
        let preview = store.daily_preview(now).await.unwrap();
        let text = preview["text"].as_str().unwrap();
        assert!(text.contains("服务启动 100 次"), "{text}");
        assert!(text.contains("备份 1/30 成功"), "{text}");
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn daily_report_schedule_versions_and_interrupted_claims_survive_restart() {
        let dir = std::env::temp_dir().join(format!("daily-report-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        let today = DAY * 10;
        let slot = today + DAY + 300;
        assert!(!store.daily_report_due(today + 301).await.unwrap());
        assert!(store
            .configure_daily_report(true, 5, 1, today + 301)
            .await
            .unwrap());
        assert!(!store
            .configure_daily_report(false, 5, 1, today + 302)
            .await
            .unwrap());
        assert_eq!(
            store.daily_preview(today + 303).await.unwrap()["next_at"],
            slot
        );
        assert!(!store.daily_report_due(slot - 1).await.unwrap());
        assert!(store.daily_report_due(slot).await.unwrap());
        let (a, b) = tokio::join!(
            store.claim_daily_report(slot, false),
            store.claim_daily_report(slot, false)
        );
        assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
        drop(store);
        let store = Store::open(&dir).unwrap();
        let preview = store.daily_preview(slot + 1).await.unwrap();
        assert_eq!(preview["schedule"]["last_status"], "interrupted");
        assert_eq!(preview["next_at"], slot + DAY);
        assert!(!store.daily_report_due(slot + 1).await.unwrap());
        assert!(store.daily_report_due(slot + DAY + 1000).await.unwrap());
        assert!(store
            .configure_daily_report(false, 5, 2, slot + DAY + 1000)
            .await
            .unwrap());
        assert!(store
            .claim_daily_report(slot + DAY + 1001, false)
            .await
            .unwrap()
            .is_none());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
