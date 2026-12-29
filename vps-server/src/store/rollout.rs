//! One hub-wide plan. Heartbeat updates, command issuance and audit events
//! commit together. No worker can advance the index without a new, healthy boot.
use super::{
    fleet::{Change, Receipt, Sample, Task},
    write_audit, Flush, Store,
};
use crate::auth::unix_now_secs;
use rusqlite::{params, Connection, OptionalExtension, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

const PHASE_TIMEOUT: i64 = 300;
const HEALTHY_FOR: i64 = 15;

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS fleet_rollout (
        id INTEGER PRIMARY KEY CHECK(id=1), plan TEXT NOT NULL
    );",
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    id: i64,
    revision: i64,
    boot: String,
    expected: i64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Draining,
    Installing,
    Verifying,
    Failed,
    Cancelled,
    Completed,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    id: String,
    version: String,
    targets: Vec<Target>,
    names: Vec<String>,
    completed: usize,
    state: Stage,
    updated: i64,
    message: String,
    command: Option<String>,
    verified_boot: Option<String>,
}

fn token() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

pub(crate) fn newer(version: &str, running: &str) -> bool {
    if version.len() > 64 {
        return false;
    }
    match (Version::parse(version), Version::parse(running)) {
        (Ok(next), Ok(prev)) => {
            next.pre.is_empty() && next.build.is_empty() && next.cmp_precedence(&prev).is_gt()
        }
        _ => false,
    }
}

fn load(db: &Connection) -> Result<Option<Plan>> {
    let data: Option<String> = db
        .query_row("SELECT plan FROM fleet_rollout WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    data.map(|s| {
        let plan: Plan = serde_json::from_str(&s).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if plan.names.len() != plan.targets.len()
            || (plan.active() && plan.completed >= plan.targets.len())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(plan)
    })
    .transpose()
}

fn healthy(s: &Sample) -> bool {
    s.control && !s.disabled && !s.overloaded
}

impl Plan {
    fn active(&self) -> bool {
        matches!(
            self.state,
            Stage::Draining | Stage::Installing | Stage::Verifying
        )
    }

    fn summary(&self) -> Value {
        let ids: Vec<_> = self.targets.iter().map(|p| p.id).collect();
        json!({"id":self.id, "version":self.version, "state":self.state,
            "completed":self.completed, "total":ids.len(), "ids":ids,
            "current":self.names.get(self.completed).map_or("", String::as_str),
            "message":self.message, "updated":self.updated})
    }

    fn save(&mut self, db: &Connection, now: i64, state: Stage, message: &str) -> Result<()> {
        self.state = state;
        self.updated = now;
        self.message = message.to_owned();
        db.execute(
            "INSERT OR REPLACE INTO fleet_rollout(id,plan) VALUES(1,?1)",
            [json!(self).to_string()],
        )?;
        let node = self
            .targets
            .get(self.completed)
            .map_or(String::new(), |p| format!(" · 节点 #{}", p.id));
        write_audit(
            db,
            "滚动升级",
            &format!(
                "{} · {}/{}{} · {message}",
                self.version,
                self.completed,
                self.targets.len(),
                node
            ),
        )
    }

    fn stop(&mut self, db: &Connection, now: i64, message: &str) -> Result<Option<Task>> {
        self.save(db, now, Stage::Failed, message)?;
        Ok(None)
    }

    fn expired(&self, now: i64) -> bool {
        !(0..PHASE_TIMEOUT).contains(&(now - self.updated))
    }

    // Recheck the entire selection before taking another node out of rotation.
    fn preflight(&mut self, db: &Connection, now: i64) -> Result<bool> {
        let mut names = Vec::new();
        for (i, target) in self.targets.iter().enumerate() {
            let record=db.query_row(
                "SELECT name,sample FROM fleet WHERE id=?1 AND revision=?2 AND seen>?3 AND seen<=?4
                 AND (expires IS NULL OR expires<=?4) AND sample IS NOT NULL",
                params![target.id,target.revision,now-60,now],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))
            ).optional()?;
            let Some((name, raw)) = record else {
                return Ok(false);
            };
            let s: Sample =
                serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            if !healthy(&s) || s.draining {
                return Ok(false);
            }
            if i < self.completed {
                if s.version != self.version || s.boot == target.boot {
                    return Ok(false);
                }
            } else if !self.ready(target, &s) {
                return Ok(false);
            }
            names.push(name);
        }
        self.names = names;
        Ok(true)
    }

    fn ready(&self, target: &Target, s: &Sample) -> bool {
        s.boot == target.boot
            && s.revision == target.expected
            && s.staged.as_deref() == Some(self.version.as_str())
            && newer(&self.version, &s.version)
    }

    fn issue(&mut self, db: &Connection, now: i64, change: Change) -> Result<Option<Task>> {
        let key = token();
        self.command = Some(key.clone());
        match change {
            Change::Drain(_) => {
                self.save(db, now, Stage::Draining, "已请求排空，等待在途请求结束")?
            }
            Change::Upgrade(_) => {
                self.save(db, now, Stage::Installing, "已请求切换预置版本，等待重启")?
            }
            _ => return Err(rusqlite::Error::InvalidQuery),
        }
        let target = &self.targets[self.completed];
        Ok(Some(Task {
            id: key,
            boot: target.boot.clone(),
            expected: target.expected,
            change,
        }))
    }
}

pub(super) fn reserved(db: &Connection, id: i64) -> Result<bool> {
    Ok(load(db)?.is_some_and(|p| p.active() && p.targets.iter().any(|t| t.id == id)))
}

pub(super) fn heartbeat(
    db: &Connection,
    id: i64,
    s: &Sample,
    ack: Option<&Receipt>,
    now: i64,
) -> Result<Option<Task>> {
    let Some(mut p) = load(db)?.filter(Plan::active) else {
        return Ok(None);
    };
    if p.expired(now) {
        return p.stop(db, now, "阶段超时，已停止派发，请检查节点和排空状态");
    }
    let target = &p.targets[p.completed];
    if id != target.id {
        return Ok(None);
    }
    if !healthy(s) || !registered(db, target)? {
        return p.stop(db, now, "节点权限、注册信息或运行状态发生变化");
    }
    if ack.is_some_and(|a| Some(&a.id) == p.command.as_ref() && !a.success) {
        return p.stop(db, now, "节点拒绝了操作，请检查本机升级服务和排空状态");
    }
    match p.state {
        Stage::Draining => {
            if !p.ready(target, s) {
                return p.stop(db, now, "节点已重启、配置或预置版本发生变化");
            }
            if p.command.is_none() {
                if !p.preflight(db, now)? {
                    return p.stop(db, now, "节点状态发生变化，已停止排空");
                }
                return p.issue(db, now, Change::Drain(true));
            }
            if !s.draining {
                return p.stop(db, now, "节点未进入排空状态，已停止升级");
            }
            if s.active == 0 && s.queued == 0 {
                return p.issue(db, now, Change::Upgrade(p.version.clone()));
            }
        }
        Stage::Installing if s.boot == target.boot => {
            if !s.draining || s.revision != target.expected {
                return p.stop(db, now, "升级期间节点已退出排空或配置发生变化");
            }
        }
        Stage::Installing | Stage::Verifying => {
            if s.version != p.version || s.draining || s.boot == target.boot {
                return p.stop(db, now, "重启后版本或健康状态不符，请检查节点是否回滚");
            }
            if p.state == Stage::Installing {
                p.verified_boot = Some(s.boot.clone());
                p.save(db, now, Stage::Verifying, "目标版本已启动，等待健康复核")?;
            } else if p.verified_boot.as_ref() != Some(&s.boot) {
                return p.stop(db, now, "健康复核期间节点再次重启");
            } else if now - p.updated >= HEALTHY_FOR
                && s.staged.as_deref() != Some(p.version.as_str())
            {
                p.completed += 1;
                p.command = None;
                p.verified_boot = None;
                if p.completed == p.targets.len() {
                    p.save(db, now, Stage::Completed, "全部节点升级并通过健康复核")?;
                } else {
                    p.save(
                        db,
                        now,
                        Stage::Draining,
                        "上一个节点已通过复核，等待下一台心跳",
                    )?;
                }
            }
        }
        _ => (),
    }
    Ok(None)
}

fn registered(db: &Connection, target: &Target) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM fleet WHERE id=?1 AND revision=?2)",
        params![target.id, target.revision],
        |r| r.get(0),
    )
}

impl Store {
    pub(crate) async fn start_rollout(
        &self,
        version: String,
        targets: Vec<Target>,
    ) -> std::result::Result<bool, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            if load(&tx)?.is_some_and(|p| p.active())
                || targets.is_empty()
                || targets.len() > 64
                || targets
                    .iter()
                    .enumerate()
                    .any(|(i, t)| targets[..i].iter().any(|other| other.id == t.id))
            {
                return Ok(false);
            }
            let now = unix_now_secs();
            let mut plan = Plan {
                id: token(),
                version,
                targets,
                names: Vec::new(),
                completed: 0,
                state: Stage::Draining,
                updated: now,
                message: String::new(),
                command: None,
                verified_boot: None,
            };
            if !plan.preflight(&tx, now)? {
                return Ok(false);
            }
            plan.save(&tx, now, Stage::Draining, "已创建计划，等待首台节点心跳")?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn cancel_rollout(&self, id: String) -> std::result::Result<bool, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            let Some(mut p) = load(&tx)?.filter(|p| p.active() && p.id == id) else {
                return Ok(false);
            };
            p.save(
                &tx,
                unix_now_secs(),
                Stage::Cancelled,
                "已停止派发，请核对已下发操作和排空状态",
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn rollout_status(&self) -> std::result::Result<Value, String> {
        self.run(Flush::None, |db| {
            Ok(json!({"plan":load(db)?.map(|p|p.summary())}))
        })
        .await
    }

    pub(crate) async fn rollout_watchdog(&self) -> std::result::Result<(), String> {
        self.run(Flush::None, |db| {
            let Some(mut p) = load(db)?.filter(Plan::active) else {
                return Ok(());
            };
            let now = unix_now_secs();
            let message = if p.expired(now) {
                "阶段超时，已停止派发，请检查节点和排空状态"
            } else if !registered(db, &p.targets[p.completed])? {
                "节点已被移除或重新配对"
            } else {
                return Ok(());
            };
            let tx = db.transaction()?;
            p.stop(&tx, now, message)?;
            tx.commit()
        })
        .await
    }
}
