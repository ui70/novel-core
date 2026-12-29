//! The setting, its revision and the audit row share one transaction.
use super::{unix_now_secs, write_audit, Flush, Store};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings_versions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        time INTEGER NOT NULL,
        action TEXT NOT NULL,
        settings TEXT NOT NULL,
        override_enabled INTEGER NOT NULL CHECK(override_enabled IN (0,1))
    )",
    )
}

pub(crate) fn record(
    tx: &Transaction<'_>,
    settings: &Value,
    override_enabled: bool,
    action: &str,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO settings_versions(time,action,settings,override_enabled) VALUES (?1,?2,?3,?4)",
        params![
            unix_now_secs(),
            action,
            settings.to_string(),
            override_enabled
        ],
    )?;
    tx.execute("DELETE FROM settings_versions WHERE id <= (SELECT id FROM settings_versions ORDER BY id DESC LIMIT 1 OFFSET 100)",[])?;
    Ok(tx.last_insert_rowid())
}

impl Store {
    // Import pre-versioning installations and record changes to the effective
    // environment on restart, without creating a revision for every boot.
    pub(crate) async fn ensure_baseline(
        &self,
        settings: Value,
        enabled: bool,
    ) -> Result<i64, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            let previous: Option<(i64, String, bool)> = tx.query_row(
                "SELECT id,settings,override_enabled FROM settings_versions ORDER BY id DESC LIMIT 1",
                [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let id = match previous {
                Some((id, value, flag)) if flag == enabled &&
                    serde_json::from_str::<Value>(&value).ok().as_ref() == Some(&settings) => id,
                Some(_) => record(&tx, &settings, enabled, "启动配置变化")?,
                None => record(&tx, &settings, enabled, "初始配置")?,
            };
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn versions(&self) -> Result<Value, String> {
        let rows=self.run(Flush::None,|db|{
            let mut stmt=db.prepare("SELECT id,time,action,settings,override_enabled FROM settings_versions ORDER BY id DESC LIMIT 100")?;
            let rows=stmt.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,bool>(4)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        }).await?;
        let mut items = Vec::with_capacity(rows.len());
        for (id, time, action, raw, enabled) in rows {
            let settings: Value = serde_json::from_str(&raw).map_err(|_| "历史配置格式错误")?;
            items.push(json!({"id":id,"time":time,"action":action,"settings":settings,"override_enabled":enabled}));
        }
        Ok(json!({"items":items}))
    }

    pub(crate) async fn version(&self, id: i64) -> Result<Option<(Value, bool)>, String> {
        let row: Option<(String, bool)> = self
            .run(Flush::None, move |db| {
                db.query_row(
                    "SELECT settings,override_enabled FROM settings_versions WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
            })
            .await?;
        row.map(|(raw, enabled)| {
            serde_json::from_str(&raw)
                .map(|settings| (settings, enabled))
                .map_err(|_| "历史配置格式错误".to_string())
        })
        .transpose()
    }

    // A stale comparison never overwrites a revision saved by another tab.
    pub(crate) async fn write_version(
        &self,
        settings: Value,
        enabled: bool,
        source: Option<i64>,
        expected: Option<i64>,
    ) -> Result<Option<i64>, String> {
        self.run(Flush::None, move |db| {
            let tx = db.transaction()?;
            if let Some(expected) = expected {
                let latest: Option<i64> =
                    tx.query_row("SELECT max(id) FROM settings_versions", [], |r| r.get(0))?;
                if latest != Some(expected) {
                    return Ok(None);
                }
            }
            if enabled {
                tx.execute(
                    "INSERT INTO settings (id,value) VALUES (1,?1)
                     ON CONFLICT(id) DO UPDATE SET value=excluded.value",
                    [settings.to_string()],
                )?;
            } else {
                tx.execute("DELETE FROM settings WHERE id=1", [])?;
            }
            let action = match source {
                Some(id) => format!("回滚到版本 #{id}"),
                None if enabled => "已更新运行配置".into(),
                None => "已恢复环境默认配置".into(),
            };
            let id = record(&tx, &settings, enabled, &action)?;
            write_audit(&tx, "服务配置", &action)?;
            tx.commit()?;
            Ok(Some(id))
        })
        .await
    }
}
