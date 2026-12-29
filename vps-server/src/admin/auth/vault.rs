//! Kept out of the operational database and its backups. Only the first
//! successful initialization imports the environment password hash.
use std::fs::OpenOptions;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::{validate_hash, Enrollment};

pub(super) struct Vault {
    pub db: Connection,
    pub pending: Option<Enrollment>,
}

pub(super) struct Profile {
    pub hash: Zeroizing<String>,
    pub secret: Option<Zeroizing<Vec<u8>>>,
    pub last_step: u64,
}

fn check_or_create(path: &Path) -> Result<bool, String> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(file) => {
            file.sync_all()
                .map_err(|_| "cannot persist admin security file")?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = path
                .symlink_metadata()
                .map_err(|_| "cannot inspect admin security file")?;
            if !meta.is_file() {
                return Err("expected a regular admin security file".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.nlink() != 1 {
                    return Err("admin security file has multiple links".into());
                }
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|_| "cannot secure admin security file")?;
            }
            Ok(false)
        }
        Err(_) => Err("cannot create admin security file".into()),
    }
}

impl Vault {
    pub fn open(dir: &Path, bootstrap: &str) -> Result<Self, String> {
        let path = dir.join("admin-security.sqlite3");
        let marker = dir.join("admin-security.initialized");
        if marker
            .try_exists()
            .map_err(|_| "cannot inspect admin security marker")?
            && !path
                .try_exists()
                .map_err(|_| "cannot inspect admin security database")?
        {
            return Err("admin security database missing; recover it before starting".into());
        }
        let new = check_or_create(&path)?;
        let mut db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| "cannot open admin security database")?;
        init(&mut db, new.then_some(bootstrap))
            .map_err(|_| "cannot initialize admin security database")?;
        let profile = Self::profile(&db).map_err(|_| "invalid admin security database")?;
        validate_hash(&profile.hash).map_err(|_| "invalid stored administrator password hash")?;
        if profile
            .secret
            .as_ref()
            .is_some_and(|s| s.len() != 20 || profile.last_step == 0)
        {
            return Err("invalid stored administrator TOTP state".into());
        }
        check_or_create(&marker)?;
        Ok(Self { db, pending: None })
    }

    pub fn profile(db: &Connection) -> rusqlite::Result<Profile> {
        db.query_row(
            "SELECT password_hash,secret,last_step FROM administrator WHERE id=1",
            [],
            |r| {
                Ok(Profile {
                    hash: Zeroizing::new(r.get(0)?),
                    secret: r.get::<_, Option<Vec<u8>>>(1)?.map(Zeroizing::new),
                    last_step: r.get(2)?,
                })
            },
        )
    }

    pub fn record(db: &Connection, now: i64, success: bool) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO logins(time,success) VALUES (?1,?2)",
            params![now, success],
        )?;
        db.execute(
            "DELETE FROM logins WHERE id <= (SELECT max(id)-50 FROM logins)",
            [],
        )?;
        Ok(())
    }

    pub fn overview(&self, sessions: Value) -> rusqlite::Result<Value> {
        let enabled: bool = self.db.query_row(
            "SELECT secret IS NOT NULL FROM administrator WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        let mut stmt = self
            .db
            .prepare("SELECT time,success FROM logins ORDER BY id DESC LIMIT 50")?;
        let logins = stmt
            .query_map([], |r| {
                Ok(json!({"time":r.get::<_,i64>(0)?, "success":r.get::<_,bool>(1)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"totp_enabled":enabled, "sessions":sessions, "logins":logins}))
    }
}

fn init(db: &mut Connection, bootstrap: Option<&str>) -> rusqlite::Result<()> {
    db.busy_timeout(Duration::from_secs(3))?;
    db.pragma_update(None, "trusted_schema", "OFF")?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "secure_delete", "ON")?;
    if let Some(hash) = bootstrap {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE administrator (
                id INTEGER PRIMARY KEY CHECK(id=1), password_hash TEXT NOT NULL,
                secret BLOB, last_step INTEGER NOT NULL DEFAULT 0,
                CHECK((secret IS NULL AND last_step=0)
                   OR (secret IS NOT NULL AND length(secret)=20 AND last_step>0))
             );
             CREATE TABLE logins (
                id INTEGER PRIMARY KEY, time INTEGER NOT NULL, success INTEGER NOT NULL
             );",
        )?;
        tx.execute(
            "INSERT INTO administrator(id,password_hash) VALUES (1,?1)",
            [hash],
        )?;
        tx.commit()?;
    }
    Ok(())
}
