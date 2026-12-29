//! Locally managed peers. Restoring a snapshot never replaces the hub's pairing records.
use super::{write_audit, Flush, Store};
use crate::auth::unix_now_secs;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS fleet (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL UNIQUE, url TEXT NOT NULL, token_hash TEXT NOT NULL UNIQUE,
        revision INTEGER NOT NULL DEFAULT 1, seen INTEGER, sample TEXT,
        pending TEXT, expires INTEGER, result TEXT,
        group_name TEXT NOT NULL DEFAULT ''
    );",
    )?;
    let grouped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('fleet') WHERE name='group_name')",
        [],
        |r| r.get(0),
    )?;
    if !grouped {
        db.execute(
            "ALTER TABLE fleet ADD COLUMN group_name TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(())
}

pub(crate) const ONLINE: i64 = 60;
pub(crate) const MAX_NODES: usize = 64;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sample {
    pub boot: String,
    pub version: String,
    pub revision: i64,
    pub control: bool,
    pub disabled: bool,
    pub draining: bool,
    pub overloaded: bool,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub disk_free: Option<u64>,
    pub active: u32,
    pub queued: u32,
    pub requests: u64,
    pub errors: u64,
    pub warnings: u32,
    pub fingerprint: Option<String>,
    pub p95_ms: Option<u64>,
    pub rx_bps: Option<u64>,
    pub tx_bps: Option<u64>,
    pub staged: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    Drain(bool),
    Sync(Value),
    Upgrade(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Task {
    pub id: String,
    pub boot: String,
    pub expected: i64,
    pub change: Change,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub id: String,
    pub success: bool,
}

pub(crate) enum Edit {
    Add(String, String, String, String),
    Rename(String, String, Option<String>),
    Group(String),
    Remove,
    Rotate(String),
    Queue(Task),
}

fn decode<T: serde::de::DeserializeOwned>(raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn online(seen: Option<i64>, now: i64) -> bool {
    seen.is_some_and(|t| (0..ONLINE).contains(&(now - t)))
}

impl Store {
    /// The hot routing cache needs the latest typed samples, without panel presentation data.
    pub(crate) async fn routing_samples(
        &self,
    ) -> Result<std::collections::HashMap<i64, (i64, Sample)>, String> {
        self.run(Flush::None, |db| {
            let now=unix_now_secs();
            let mut stmt=db.prepare("SELECT id,seen,sample FROM fleet WHERE seen>?1 AND seen<=?2 AND sample IS NOT NULL")?;
            let rows=stmt.query_map(params![now-ONLINE,now], |r| {
                Ok((r.get(0)?,(r.get(1)?,decode(r.get(2)?)?)))
            })?;
            rows.collect()
        }).await
    }

    pub(crate) async fn nodes(&self, fingerprint: String) -> Result<Value, String> {
        self.run(Flush::None, move |db| list(db, &fingerprint))
            .await
    }

    /// Queue every target and its audit record in one transaction. Nothing is
    /// visible to members if even the final node fails its preconditions.
    pub(crate) async fn edit_nodes(&self, changes: Vec<(i64, i64, Edit)>) -> Result<i64, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            let now = unix_now_secs();
            let mut last = 0;
            for (id, revision, edit) in changes {
                last = edit_node(&tx, id, revision, edit, now)?;
                if last == 0 {
                    return Ok(0);
                }
            }
            tx.commit()?;
            Ok(last)
        })
        .await
    }

    pub(crate) async fn node_heartbeat(
        &self,
        hash: String,
        sample: Sample,
        ack: Option<Receipt>,
    ) -> Result<Option<Value>, String> {
        self.run(Flush::None, move |db| heartbeat(db, hash, sample, ack))
            .await
    }
}

fn list(db: &Connection, fingerprint: &str) -> rusqlite::Result<Value> {
    let now = unix_now_secs();
    let mut stmt = db.prepare(
        "SELECT id,name,url,revision,seen,sample,expires,result,group_name FROM fleet ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let seen: Option<i64> = r.get(4)?;
            let sample = r
                .get::<_, Option<String>>(5)?
                .map(decode::<Sample>)
                .transpose()?;
            let expiry: Option<i64> = r.get(6)?;
            let pending = expiry.is_some_and(|t| t > now);
            let result: Option<String> = if expiry.is_some() && !pending {
                Some("已过期，请核对节点状态".into())
            } else {
                r.get(7)?
            };
            let consistent = sample
                .as_ref()
                .and_then(|s| s.fingerprint.as_deref())
                .map(|v| v == fingerprint);
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?,
                "group": r.get::<_, String>(8)?, "consistent": consistent,
                "url": r.get::<_, String>(2)?, "revision": r.get::<_, i64>(3)?,
                "seen": seen, "online": online(seen, now), "sample": sample,
                "pending": pending, "result": result
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"items":rows,"limit":MAX_NODES}))
}

fn edit_node(
    tx: &Transaction<'_>,
    id: i64,
    revision: i64,
    edit: Edit,
    now: i64,
) -> rusqlite::Result<i64> {
    let (id, action) = match edit {
        Edit::Add(name, url, hash, group) => {
            if tx.execute(
                "INSERT OR IGNORE INTO fleet(name,url,token_hash,group_name)
                        SELECT ?1,?2,?3,?4 WHERE (SELECT count(*) FROM fleet)<?5",
                params![name, url, hash, group, MAX_NODES],
            )? == 0
            {
                return Ok(0);
            }
            (tx.last_insert_rowid(), "添加")
        }
        edit => {
            if !matches!(edit, Edit::Remove | Edit::Rotate(_)) && super::rollout::reserved(tx, id)?
            {
                return Ok(0);
            }
            let Some((seen, raw, expiry)) = tx
                .query_row(
                    "SELECT seen,sample,expires FROM fleet WHERE id=?1 AND revision=?2",
                    params![id, revision],
                    |r| {
                        Ok((
                            r.get::<_, Option<i64>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(0);
            };
            let action = match edit {
                Edit::Remove => {
                    tx.execute("DELETE FROM fleet WHERE id=?1", [id])?;
                    "移除"
                }
                Edit::Rotate(hash) => {
                    tx.execute("UPDATE fleet SET token_hash=?1,seen=NULL,sample=NULL,pending=NULL,expires=NULL,result=NULL WHERE id=?2",params![hash,id])?;
                    "重新配对"
                }
                Edit::Rename(name, url, group) => {
                    if tx.execute(
                        "UPDATE OR IGNORE fleet SET name=?1,url=?2,group_name=COALESCE(?3,group_name) WHERE id=?4",
                        params![name, url, group, id],
                    )? == 0
                    {
                        return Ok(0);
                    }
                    "编辑"
                }
                Edit::Group(group) => {
                    tx.execute(
                        "UPDATE fleet SET group_name=?1 WHERE id=?2",
                        params![group, id],
                    )?;
                    "调整分组"
                }
                Edit::Queue(task) => {
                    let Some(sample) = raw.map(decode::<Sample>).transpose()? else {
                        return Ok(0);
                    };
                    if !sample.control
                        || sample.boot != task.boot
                        || sample.revision != task.expected
                        || expiry.is_some_and(|t| t > now)
                        || !online(seen, now)
                    {
                        return Ok(0);
                    }
                    let action = match &task.change {
                        Change::Drain(d) if *d == sample.draining => return Ok(0),
                        Change::Drain(true) => "开始排空",
                        Change::Drain(false) => "结束排空",
                        Change::Sync(_) => "同步运行配置",
                        Change::Upgrade(_) => return Ok(0),
                    };
                    tx.execute(
                        "UPDATE fleet SET pending=?1,expires=?2,result=?3 WHERE id=?4",
                        params![json!(task).to_string(), now + ONLINE, action, id],
                    )?;
                    action
                }
                Edit::Add(..) => unreachable!(),
            };
            tx.execute("UPDATE fleet SET revision=revision+1 WHERE id=?1", [id])?;
            (id, action)
        }
    };
    write_audit(tx, "服务器管理", &format!("节点 #{id} · {action}"))?;
    Ok(id)
}

fn heartbeat(
    db: &mut Connection,
    hash: String,
    sample: Sample,
    ack: Option<Receipt>,
) -> rusqlite::Result<Option<Value>> {
    let tx = db.transaction()?;
    let Some((id, raw, expiry)) = tx
        .query_row(
            "SELECT id,pending,expires FROM fleet WHERE token_hash=?1",
            [hash],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let now = unix_now_secs();
    tx.execute(
        "UPDATE fleet SET seen=?1,sample=?2 WHERE id=?3",
        params![now, json!(sample).to_string(), id],
    )?;
    let mut pending = raw.map(decode::<Task>).transpose()?;
    if let Some(task) = &pending {
        let result = if let Some(receipt) = ack.as_ref().filter(|a| a.id == task.id) {
            Some(if receipt.success {
                "节点已确认"
            } else {
                "执行失败，请核对节点配置"
            })
        } else if !sample.control || sample.boot != task.boot || sample.revision != task.expected {
            Some("节点状态已变化，操作取消")
        } else if expiry.is_none_or(|t| t <= now) {
            Some("已过期，请核对节点状态")
        } else {
            None
        };
        if let Some(result) = result {
            tx.execute("UPDATE fleet SET pending=NULL,expires=NULL,result=?1,revision=revision+1 WHERE id=?2",params![result,id])?;
            write_audit(&tx, "服务器管理", &format!("节点 #{id} · {result}"))?;
            pending = None;
        }
    }
    if pending.is_none() {
        pending = super::rollout::heartbeat(&tx, id, &sample, ack.as_ref(), now)?;
    }
    tx.commit()?;
    Ok(Some(json!({"task":pending})))
}
