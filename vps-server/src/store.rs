//! Durable administrative state. Keys passed to this module are the same
//! anonymous directory hashes used by InstanceRegistry, never raw install IDs.
mod alert;
mod availability;
mod delivery;
mod host;
mod jobs;
mod offsite;
pub(crate) mod pool_storage;
pub(crate) mod pools;
pub(crate) mod reports;
mod restarts;
pub(crate) mod restore;
mod stats;
mod traffic;
pub(crate) mod versions;

pub(crate) use alert::AlertEvent;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::{is_valid_instance_id, unix_now_secs};
use stats::{Pending, Writer};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub key: String,
    pub note: String,
    pub banned: bool,
    pub rps: Option<u32>,
    pub burst: Option<u32>,
}

impl Policy {
    fn custom(&self) -> bool {
        self.banned || self.rps.is_some() || !self.note.is_empty()
    }
}

pub struct Store {
    writer: Arc<tokio::sync::Mutex<Writer>>,
    pending: Arc<Mutex<Pending>>,
    policies: Arc<RwLock<HashMap<String, Policy>>>,
    traffic: Arc<traffic::Traffic>,
    alerts: Arc<alert::Events>,
    host_marker: AtomicI64,
}

#[derive(Clone, Copy, PartialEq)]
enum Flush {
    None,
    Counters,
    All,
}

fn init_instances(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS instances (
            key TEXT PRIMARY KEY CHECK(length(key)=32),
            note TEXT NOT NULL DEFAULT '',
            banned INTEGER NOT NULL DEFAULT 0,
            rps INTEGER,
            burst INTEGER,
            first_seen INTEGER NOT NULL,
            last_seen INTEGER NOT NULL,
            requests INTEGER NOT NULL,
            errors INTEGER NOT NULL,
            media_bytes INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )
}

fn init(db: &mut Connection) -> rusqlite::Result<()> {
    db.busy_timeout(Duration::from_secs(3))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    let tx = db.transaction()?;
    init_instances(&tx)?;
    // Old imported snapshots copied offline had no instance defaults.
    // Only new counters written by that schema can have both fields NULL.
    tx.execute(
        "UPDATE instances SET note='',banned=0 WHERE note IS NULL AND banned IS NULL",
        [],
    )?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS instances_recent ON instances(last_seen DESC,key);
         CREATE INDEX IF NOT EXISTS instances_banned ON instances(last_seen DESC,key) WHERE banned=1;
         CREATE INDEX IF NOT EXISTS instances_custom ON instances(key)
            WHERE banned=1 OR rps IS NOT NULL OR note<>'';
         CREATE TABLE IF NOT EXISTS hourly (
            key TEXT NOT NULL,
            hour INTEGER NOT NULL,
            requests INTEGER NOT NULL,
            errors INTEGER NOT NULL,
            elapsed_ms INTEGER NOT NULL,
            media_bytes INTEGER NOT NULL,
            PRIMARY KEY(key,hour)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS hourly_retention ON hourly(hour);
         CREATE TABLE IF NOT EXISTS audit (
            id INTEGER PRIMARY KEY,
            time INTEGER NOT NULL,
            action TEXT NOT NULL,
            detail TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS audit_retention ON audit(time);
         CREATE TABLE IF NOT EXISTS traffic (
            day INTEGER NOT NULL,
            key TEXT NOT NULL CHECK(length(key) IN (0,32)),
            route TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            PRIMARY KEY(day,key,route)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS traffic_instance ON traffic(key,day);
         CREATE TABLE IF NOT EXISTS alert_events (
            id INTEGER PRIMARY KEY,
            time INTEGER NOT NULL,
            kind TEXT NOT NULL,
            message TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('firing','resolved','disabled')),
            duration_secs INTEGER
         );
         CREATE INDEX IF NOT EXISTS alert_retention ON alert_events(time);
         CREATE INDEX IF NOT EXISTS alert_latest ON alert_events(kind,id);
         CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK(id=1), value TEXT NOT NULL);",
    )?;
    versions::init(&tx)?;
    restarts::init(&tx)?;
    availability::init(&tx)?;
    delivery::init(&tx)?;
    host::init(&tx)?;
    jobs::init(&tx)?;
    offsite::init(&tx)?;
    pool_storage::init(&tx)?;
    pools::init(&tx)?;
    reports::init(&tx)?;
    tx.commit()
}

fn read_policies(db: &Connection) -> rusqlite::Result<HashMap<String, Policy>> {
    let mut stmt = db.prepare(
        "SELECT key,note,banned,rps,burst FROM instances
         WHERE banned=1 OR rps IS NOT NULL OR note<>''",
    )?;
    let rows = stmt.query_map([], |row| {
        let policy = Policy {
            key: row.get(0)?,
            note: row.get(1)?,
            banned: row.get(2)?,
            rps: row.get(3)?,
            burst: row.get(4)?,
        };
        Ok((policy.key.clone(), policy))
    })?;
    rows.collect()
}

fn write_audit(db: &Connection, action: &str, detail: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO audit (time,action,detail) VALUES (?1,?2,?3)",
        params![unix_now_secs(), action, detail],
    )?;
    Ok(())
}

fn db_error(e: rusqlite::Error) -> String {
    if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
        return "未找到该实例".into();
    }
    log::error!("admin SQLite error: {e}");
    "管理数据库读写失败，请检查服务日志".into()
}

fn integrity(db: &Connection) -> rusqlite::Result<()> {
    let result: String = db.query_row("PRAGMA main.quick_check(1)", [], |row| row.get(0))?;
    if result != "ok" {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("SQLite quick_check failed".into()),
        ));
    }
    Ok(())
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let mut db = Connection::open(data_dir.join("admin.sqlite3")).map_err(db_error)?;
        init(&mut db).map_err(db_error)?;
        let policies = read_policies(&db).map_err(db_error)?;
        let mut writer = Writer::new(db);
        let pending = Arc::new(Mutex::new(Pending::default()));
        writer.flush(&pending).map_err(db_error)?;
        let alerts = alert::Events::open(&writer.db).map_err(db_error)?;
        Ok(Self {
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            pending,
            policies: Arc::new(RwLock::new(policies)),
            traffic: Arc::default(),
            alerts: Arc::new(alerts),
            host_marker: AtomicI64::new(-1),
        })
    }

    pub fn policy(&self, key: &str) -> Option<Policy> {
        self.policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    pub fn record(&self, key: Option<&str>, failed: bool, elapsed_ms: u64) {
        self.observe(key, true, failed, elapsed_ms, 0);
    }

    // Update last_seen without counting a request until a response is created.
    pub(crate) fn touch_instance(&self, key: &str) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).add(
            unix_now_secs(),
            key,
            false,
            false,
            0,
            0,
        );
    }

    pub fn media(&self, key: &str, bytes: u64) {
        self.observe(Some(key), false, false, 0, bytes);
    }

    fn observe(&self, key: Option<&str>, request: bool, failed: bool, elapsed_ms: u64, bytes: u64) {
        let time = unix_now_secs();
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.add(time, "", request, failed, elapsed_ms, bytes);
        if let Some(key) = key.filter(|k| is_valid_instance_id(k)) {
            pending.add(time, key, request, failed, elapsed_ms, bytes);
        }
    }

    // Wait asynchronously for the single connection before occupying a
    // blocking worker. Keep the lock until a write and its cache update finish
    // even if the HTTP client disconnects while waiting.
    async fn run<T: Send + 'static>(
        &self,
        flush: Flush,
        operation: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let mut writer = self.writer.clone().lock_owned().await;
        let pending = self.pending.clone();
        let traffic = self.traffic.clone();
        let alerts = self.alerts.clone();
        tokio::task::spawn_blocking(move || {
            if flush == Flush::All {
                // Attempt all three transactions, even when one fails. A
                // diagnostics failure never rolls back the main counters.
                let counters = writer.flush(&pending);
                let outgoing = traffic.flush(&mut writer.db);
                let events = alerts.flush(&mut writer.db, Vec::new());
                counters.and(outgoing).and(events)?;
            } else if flush == Flush::Counters {
                writer.flush(&pending)?;
            }
            operation(&mut writer.db)
        })
        .await
        .map_err(|e| {
            log::error!("admin database worker failed: {e}");
            "管理数据库任务失败".to_owned()
        })?
        .map_err(db_error)
    }

    pub async fn flush(&self) -> Result<(), String> {
        self.run(Flush::All, |_| Ok(())).await
    }

    pub async fn quick_check(&self) -> Result<(), String> {
        self.run(Flush::None, |db| integrity(db)).await
    }

    pub async fn settings(&self) -> Result<Option<Value>, String> {
        let raw: Option<String> = self
            .run(Flush::None, |db| {
                db.query_row("SELECT value FROM settings WHERE id=1", [], |r| r.get(0))
                    .optional()
            })
            .await?;
        raw.map(|s| serde_json::from_str(&s).map_err(|_| "管理配置格式错误".to_owned()))
            .transpose()
    }

    /// Convenience for callers without an environment baseline.
    pub async fn save_settings(&self, value: Value) -> Result<(), String> {
        let enabled = !value.is_null();
        self.write_version(value, enabled, None, None)
            .await
            .map(|_| ())
    }

    pub async fn save_policy(&self, policy: Policy) -> Result<(), String> {
        self.write_policy(policy, None).await.map(|_| ())
    }

    pub(crate) async fn write_policy(
        &self,
        policy: Policy,
        expected: Option<Policy>,
    ) -> Result<bool, String> {
        if !is_valid_instance_id(&policy.key)
            || policy.note.chars().count() > 128
            || policy.note.chars().any(char::is_control)
            || !matches!(
                (policy.rps, policy.burst),
                (None, None) | (Some(1..), Some(1..))
            )
        {
            return Err("实例标识、备注或限流配置无效".into());
        }
        let cache = self.policies.clone();
        self.run(Flush::Counters, move |db| {
            let tx = db.transaction()?;
            // Compare only editable fields. Request counters and timestamps can
            // advance while the form is open. IS also compares nullable limits.
            if let Some(old) = expected {
                let unchanged: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM instances WHERE key=?1 AND note=?2
                     AND banned=?3 AND rps IS ?4 AND burst IS ?5)",
                    params![old.key, old.note, old.banned, old.rps, old.burst],
                    |row| row.get(0),
                )?;
                if old.key != policy.key || !unchanged {
                    return Ok(false);
                }
            }
            if tx.execute(
                "UPDATE instances SET note=?1,banned=?2,rps=?3,burst=?4 WHERE key=?5",
                params![
                    policy.note,
                    policy.banned,
                    policy.rps,
                    policy.burst,
                    policy.key
                ],
            )? == 0
            {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let status = if policy.banned { "封禁" } else { "允许" };
            let limits = match (policy.rps, policy.burst) {
                (Some(rps), Some(burst)) => format!("每秒 {rps} 次，突发 {burst}"),
                _ => "默认限流".into(),
            };
            write_audit(
                &tx,
                "实例策略",
                &format!("{} · {status} · {limits}", policy.key),
            )?;
            tx.commit()?;
            let mut policies = cache.write().unwrap_or_else(|e| e.into_inner());
            if policy.custom() {
                policies.insert(policy.key.clone(), policy);
            } else {
                policies.remove(&policy.key);
            }
            Ok(true)
        })
        .await
    }

    pub async fn audit(&self, action: &str, detail: &str) -> Result<(), String> {
        let action = action.to_owned();
        let detail = detail.to_owned();
        self.run(Flush::None, move |db| write_audit(db, &action, &detail))
            .await
    }

    pub async fn audits(&self) -> Result<Value, String> {
        self.run(Flush::None, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT time,action,detail FROM audit ORDER BY id DESC LIMIT 200",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(json!({
                    "time":r.get::<_,i64>(0)?,
                    "action":r.get::<_,String>(1)?,
                    "detail":r.get::<_,String>(2)?,
                }))
            })?;
            Ok(Value::Array(rows.collect::<rusqlite::Result<_>>()?))
        })
        .await
    }

    pub async fn instances(
        &self,
        query: &str,
        banned_only: bool,
        page: usize,
    ) -> Result<Value, String> {
        self.instances_excluding(query, banned_only, page, Vec::new())
            .await
    }

    pub(crate) async fn instances_excluding(
        &self,
        query: &str,
        banned_only: bool,
        page: usize,
        loaded: Vec<String>,
    ) -> Result<Value, String> {
        if query.chars().count() > 128 || page == 0 || page > i32::MAX as usize {
            return Err("搜索条件或页码超出范围".into());
        }
        let query = query.trim().to_owned();
        self.run(Flush::Counters, move |db| {
            let mut filters = Vec::new();
            if banned_only {
                filters.push("banned=1");
            }
            if !query.is_empty() {
                filters.push("(instr(key,lower(?1))>0 OR instr(lower(note),lower(?1))>0)");
            }
            if !loaded.is_empty() {
                // Pass the set as one bound parameter, so pagination and total use
                // the same filter even with thousands of live instances.
                filters.push("key NOT IN (SELECT value FROM json_each(?))");
            }
            // Only fixed predicates are assembled here. The query itself is
            // bound, including literal percent signs and underscores.
            let where_sql = if filters.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", filters.join(" AND "))
            };
            let mut args: Vec<rusqlite::types::Value> = if query.is_empty() {
                vec![]
            } else {
                vec![query.into()]
            };
            if !loaded.is_empty() {
                args.push(json!(loaded).to_string().into());
            }
            let total: i64 = db.query_row(
                &format!("SELECT count(*) FROM instances{where_sql}"),
                rusqlite::params_from_iter(&args),
                |row| row.get(0),
            )?;
            let mut stmt = db.prepare_cached(&format!(
                "SELECT key,note,banned,rps,burst,first_seen,last_seen,requests,errors,media_bytes
                 FROM instances{where_sql} ORDER BY last_seen DESC,key LIMIT 50 OFFSET ?"
            ))?;
            args.push(((page as i64 - 1) * 50).into());
            let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
                Ok(json!({
                    "key":r.get::<_,String>(0)?,
                    "note":r.get::<_,String>(1)?,
                    "banned":r.get::<_,bool>(2)?,
                    "rps":r.get::<_,Option<u32>>(3)?,
                    "burst":r.get::<_,Option<u32>>(4)?,
                    "first_seen":r.get::<_,i64>(5)?,
                    "last_seen":r.get::<_,i64>(6)?,
                    "requests":r.get::<_,u64>(7)?,
                    "errors":r.get::<_,u64>(8)?,
                    "media_bytes":r.get::<_,u64>(9)?,
                }))
            })?;
            let items: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
            Ok(json!({"total":total,"items":items}))
        })
        .await
    }

    pub async fn history(&self, key: Option<&str>, days: u32) -> Result<Value, String> {
        if !matches!(days, 1 | 7 | 30) || key.is_some_and(|k| !is_valid_instance_id(k)) {
            return Err("时间范围或实例标识无效".into());
        }
        let key = key.unwrap_or_default().to_owned();
        self.run(Flush::Counters, move |db| stats::history(db, &key, days))
            .await
    }
}

#[cfg(test)]
mod tests;
