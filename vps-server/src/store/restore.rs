//! A snapshot only supplies rows. Never execute its schema on the live database.
use std::path::{Path, PathBuf};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Result, Row};
use serde_json::Value;

use super::{integrity, is_valid_instance_id, read_policies, versions, write_audit, Flush, Store};

fn require(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(rusqlite::Error::InvalidQuery)
    }
}

pub(crate) fn copy_database(db: &Connection, path: PathBuf) -> Result<()> {
    let mut target = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    {
        let backup = Backup::new(db, &mut target)?;
        if !matches!(backup.step(-1)?, StepResult::Done) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("SQLite backup incomplete".into()),
            ));
        }
    }
    let mode: String = target.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    if mode != "delete" {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("SQLite backup requires a WAL".into()),
        ));
    }
    integrity(&target)?;
    target.close().map_err(|(_, e)| e)
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    let valid: Option<bool> = db
        .query_row(
            "SELECT type='table' AND rootpage>0 FROM sqlite_schema WHERE name=?1 COLLATE NOCASE",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    require(valid != Some(false))?;
    Ok(valid.is_some())
}

fn instances(row: &Row<'_>) -> Result<()> {
    let note: String = row.get(1)?;
    require(
        is_valid_instance_id(&row.get::<_, String>(0)?)
            && note.chars().count() <= 128
            && !note.chars().any(char::is_control)
            && row.get::<_, u64>(2)? <= 1
            && matches!(
                (row.get::<_, Option<u32>>(3)?, row.get::<_, Option<u32>>(4)?),
                (None, None) | (Some(1..=1_000_000), Some(1..=1_000_000))
            )
            && row.get::<_, u64>(5)? <= row.get::<_, u64>(6)?
            && row.get::<_, u64>(7)? >= row.get::<_, u64>(8)?,
    )?;
    row.get::<_, u64>(9)?;
    Ok(())
}

fn hourly(row: &Row<'_>) -> Result<()> {
    let key: String = row.get(0)?;
    require(
        (key.is_empty() || is_valid_instance_id(&key))
            && row.get::<_, u64>(1)?.is_multiple_of(3600)
            && row.get::<_, u64>(2)? >= row.get::<_, u64>(3)?,
    )?;
    row.get::<_, u64>(4)?;
    row.get::<_, u64>(5)?;
    Ok(())
}

fn traffic(row: &Row<'_>) -> Result<()> {
    row.get::<_, u64>(0)?;
    let key: String = row.get(1)?;
    let route: String = row.get(2)?;
    require(
        (key.is_empty() || is_valid_instance_id(&key))
            && (1..=256).contains(&route.len())
            && !route.chars().any(char::is_control),
    )?;
    row.get::<_, u64>(3)?;
    Ok(())
}

// Both preview and restore stream the same fixed projections with bounded memory.
struct Projection {
    table: &'static str,
    columns: &'static str,
    primary_key: &'static str,
    validate: fn(&Row<'_>) -> Result<()>,
}

const TABLES: [Projection; 3] = [
    Projection {
        table: "instances",
        columns: "key,note,banned,rps,burst,first_seen,last_seen,requests,errors,media_bytes",
        primary_key: "key COLLATE BINARY",
        validate: instances,
    },
    Projection {
        table: "hourly",
        columns: "key,hour,requests,errors,elapsed_ms,media_bytes",
        primary_key: "key COLLATE BINARY,hour",
        validate: hourly,
    },
    Projection {
        table: "traffic",
        columns: "day,key,route,bytes",
        primary_key: "day,key COLLATE BINARY,route COLLATE BINARY",
        validate: traffic,
    },
];

impl Projection {
    // quick_check only checks the source schema. Legacy tables may lack the
    // target's unique constraint. Use the target's key and text collation so
    // previews and rotation cannot count a snapshot that would fail on insert.
    fn preflight(&self, db: &Connection) -> Result<u64> {
        let count = self.scan(db, None)?;
        if count > 1 {
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM {} NOT INDEXED GROUP BY {} HAVING count(*) > 1)",
                self.table, self.primary_key
            );
            let duplicate: bool = db.query_row(&sql, [], |row| row.get(0))?;
            require(!duplicate)?;
        }
        Ok(count)
    }

    fn scan(&self, db: &Connection, target: Option<&Connection>) -> Result<u64> {
        let table = self.table;
        let columns = self.columns;
        let mut select = db.prepare(&format!("SELECT {columns} FROM {table}"))?;
        let count = select.column_count();
        let mut insert = target
            .map(|db| {
                let params = std::iter::repeat_n("?", count)
                    .collect::<Vec<_>>()
                    .join(",");
                db.prepare(&format!(
                    "INSERT INTO {table} ({columns}) VALUES ({params})"
                ))
            })
            .transpose()?;
        let mut rows = select.query([])?;
        let mut total = 0;
        while let Some(row) = rows.next()? {
            (self.validate)(row)?;
            if let Some(stmt) = &mut insert {
                for i in 0..count {
                    stmt.raw_bind_parameter(i + 1, ToSqlOutput::Borrowed(row.get_ref(i)?))?;
                }
                require(stmt.raw_execute()? == 1)?;
            }
            total += 1;
        }
        Ok(total)
    }
}

pub(crate) struct Source {
    db: Connection,
    pub(crate) counts: [u64; 3],
    pub(crate) settings: Option<String>,
}

impl Source {
    /// Build a fresh, bounded portable database. Copying a complete database
    /// and dropping tables could also export private data in freed pages.
    /// The target is an empty private file created by the snapshot worker.
    pub(crate) fn project(&self, path: &Path, settings: &str, limit: usize) -> Result<()> {
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.pragma_update(None, "page_size", 4096)?;
        db.pragma_update(None, "max_page_count", limit / 4096)?;
        let tx = db.transaction()?;
        super::init_instances(&tx)?;
        tx.execute_batch(
            "CREATE TABLE hourly (
                key TEXT, hour INTEGER, requests INTEGER, errors INTEGER,
                elapsed_ms INTEGER, media_bytes INTEGER, PRIMARY KEY(key,hour)
             ) WITHOUT ROWID;
             CREATE TABLE traffic (
                day INTEGER, key TEXT, route TEXT, bytes INTEGER, PRIMARY KEY(day,key,route)
             ) WITHOUT ROWID;
             CREATE TABLE settings (id INTEGER PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        if self.settings.is_some() {
            tx.execute("INSERT INTO settings VALUES(1,?1)", [settings])?;
        }
        for (projection, count) in TABLES.iter().zip(self.counts) {
            if count > 0 {
                require(projection.scan(&self.db, Some(&tx))? == count)?;
            }
        }
        tx.commit()?;
        integrity(&db)?;
        db.close().map_err(|(_, e)| e)
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")?;
        integrity(&db)?;
        require(table(&db, "settings")?)?;
        let settings = {
            let mut query = db.prepare("SELECT id,value FROM settings")?;
            let mut rows = query.query([])?;
            if let Some(row) = rows.next()? {
                require(row.get::<_, i64>(0)? == 1)?;
                let value: String = row.get(1)?;
                require(rows.next()?.is_none())?;
                Some(value)
            } else {
                None
            }
        };
        let mut counts = [0; 3];
        for (i, projection) in TABLES.iter().enumerate() {
            if table(&db, projection.table)? {
                counts[i] = projection.preflight(&db)?;
            } else {
                // Legacy snapshots predate the traffic table.
                require(projection.table == "traffic")?;
            }
        }
        Ok(Self {
            db,
            counts,
            settings,
        })
    }
}

impl Store {
    pub(crate) async fn backup_to(&self, path: PathBuf) -> std::result::Result<(), String> {
        self.run(Flush::All, move |db| copy_database(db, path))
            .await
    }

    pub(crate) async fn restore_snapshot(
        &self,
        name: String,
        source: Source,
        settings: Value,
        enabled: bool,
        safety: impl FnOnce(&Connection) -> Result<String> + Send + 'static,
    ) -> std::result::Result<(String, i64), String> {
        let policies = self.policies.clone();
        // Hold the single writer across flush, safety backup and commit.
        // Incoming observations stay in the pending batch for the next flush.
        self.run(Flush::All, move |db| {
            let backup = safety(db)?;
            let tx = db.transaction()?;
            tx.execute_batch(
                "DELETE FROM instances;
                 DELETE FROM hourly;
                 DELETE FROM traffic;
                 DELETE FROM settings",
            )?;
            for (projection, count) in TABLES.iter().zip(source.counts) {
                if count > 0 {
                    require(projection.scan(&source.db, Some(&tx))? == count)?;
                }
                let inserted: u64 = tx.query_row(
                    &format!("SELECT count(*) FROM {}", projection.table),
                    [],
                    |r| r.get(0),
                )?;
                require(inserted == count)?;
            }
            if enabled {
                let inserted = tx.execute(
                    "INSERT INTO settings(id,value) VALUES(1,?1)",
                    [settings.to_string()],
                )?;
                require(inserted == 1)?;
            }
            let version = versions::record(&tx, &settings, enabled, "备份恢复")?;
            write_audit(&tx, "备份恢复", &format!("{name} · 恢复前备份 {backup}"))?;
            integrity(&tx)?;
            let updated = read_policies(&tx)?;
            tx.commit()?;
            *policies.write().unwrap_or_else(|e| e.into_inner()) = updated;
            Ok((backup, version))
        })
        .await
    }
}
