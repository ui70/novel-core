//! Login failures and bans belong to the local security vault. Successful
//! sign-ins, history retention and operational restores must not mix sources.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{params, Connection, Transaction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{error, invalid_session, unix_now_secs, AdminState, Auth};

const THRESHOLD: u32 = 5;
const WINDOW: i64 = 10 * 60;
const BAN: i64 = 15 * 60;

// The optional extension is absent for in-process Router::oneshot requests.
// Only the local reverse proxy may supply the single overwritten address.
pub(super) fn source(peer: Option<IpAddr>, headers: &HeaderMap, trusted: bool) -> IpAddr {
    let Some(peer) = peer.map(|ip| ip.to_canonical()) else {
        return Ipv4Addr::LOCALHOST.into();
    };
    if trusted && peer.is_loopback() {
        let mut fields = headers.get_all("x-real-ip").iter();
        if let (Some(value), None) = (fields.next(), fields.next()) {
            if let Some(ip) = value.to_str().ok().and_then(|s| s.parse::<IpAddr>().ok()) {
                return ip.to_canonical();
            }
        }
    }
    peer
}

pub(super) fn init(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let has_ip: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('logins') WHERE name='ip')",
        [],
        |r| r.get(0),
    )?;
    if !has_ip {
        tx.execute("ALTER TABLE logins ADD COLUMN ip TEXT", [])?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS login_failures (ip TEXT NOT NULL, time INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS login_bans (ip TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);",
    )
}

pub(super) fn load(db: &Connection, now: i64) -> rusqlite::Result<HashMap<IpAddr, i64>> {
    let mut query = db.prepare("SELECT ip,expires_at FROM login_bans WHERE expires_at>?1")?;
    let rows = query.query_map([now], |r| {
        let ip = r
            .get::<_, String>(0)?
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        Ok((ip, r.get(1)?))
    })?;
    rows.collect()
}

// Called only for a completed login decision. A TOTP prompt, malformed body,
// or a request rejected by the global budget is not a failed verification.
pub(super) fn record(
    tx: &Transaction<'_>,
    ip: IpAddr,
    now: i64,
    success: bool,
) -> rusqlite::Result<Option<i64>> {
    let ip = ip.to_string();
    tx.execute(
        "INSERT INTO logins(time,success,ip) VALUES (?1,?2,?3)",
        params![now, success, ip],
    )?;
    tx.execute(
        "DELETE FROM logins WHERE id <= (SELECT max(id)-50 FROM logins)",
        [],
    )?;
    tx.execute("DELETE FROM login_bans WHERE expires_at<=?1", [now])?;
    tx.execute("DELETE FROM login_failures WHERE time<=?1", [now - WINDOW])?;
    if !success {
        tx.execute(
            "INSERT INTO login_failures(ip,time) VALUES(?1,?2)",
            params![ip, now],
        )?;
        let failures: u32 = tx.query_row(
            "SELECT count(*) FROM login_failures WHERE ip=?1",
            [&ip],
            |r| r.get(0),
        )?;
        if failures < THRESHOLD {
            return Ok(None);
        }
    }
    tx.execute("DELETE FROM login_failures WHERE ip=?1", [&ip])?;
    if success {
        return Ok(None);
    }
    let expires = now + BAN;
    tx.execute(
        "INSERT INTO login_bans(ip,expires_at) VALUES (?1,?2)",
        params![ip, expires],
    )?;
    Ok(Some(expires))
}

pub(super) fn denied(seconds: i64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds.to_string())],
        Json(json!({"error":format!("登录失败次数过多，当前 IP 已临时封禁，请在 {seconds} 秒后重试")})),
    ).into_response()
}

impl Auth {
    pub(super) fn blocked(&self, ip: IpAddr) -> Option<Response> {
        let expires_at = self.sessions().bans.get(&ip).copied()?;
        let now = unix_now_secs();
        (now < expires_at).then(|| denied(expires_at - now))
    }

    pub(super) fn protection(&self) -> Value {
        let now = unix_now_secs();
        let mut bans: Vec<_> = self
            .sessions()
            .bans
            .iter()
            .filter(|(_, expires)| **expires > now)
            .map(|(&ip, &expires)| (expires, ip))
            .collect();
        bans.sort_unstable();
        let bans: Vec<_> = bans
            .into_iter()
            .map(|(expires_at, ip)| json!({"ip":ip,"expires_at":expires_at}))
            .collect();
        json!({"threshold":THRESHOLD,"window_seconds":WINDOW,"ban_seconds":BAN,
               "trust_real_ip":self.trust_real_ip,"bans":bans})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::admin) struct Unban {
    ip: IpAddr,
    expires_at: i64,
}

pub(in crate::admin) async fn unban(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(request): Json<Unban>,
) -> Response {
    let response = state
        .auth
        .run(move |auth, vault| {
            if !auth.authorize(&headers, false) {
                return Ok(invalid_session());
            }
            // A stale confirmation must never remove a newer ban for the same IP.
            let removed = vault.db.execute(
                "DELETE FROM login_bans WHERE ip=?1 AND expires_at=?2 AND expires_at>?3",
                params![request.ip.to_string(), request.expires_at, unix_now_secs()],
            )?;
            if removed == 0 {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "封禁已到期或发生变化，请刷新后重试",
                ));
            }
            auth.sessions().bans.remove(&request.ip);
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await;
    if response.status().is_success() {
        state.control.audit("登录保护", "已手动解除 IP 封禁").await;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_address_requires_explicit_local_trust_and_one_valid_value() {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let remote: IpAddr = "192.0.2.1".parse().unwrap();
        let reported: IpAddr = "192.0.2.2".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "::ffff:192.0.2.2".parse().unwrap());
        assert_eq!(source(Some(local), &headers, true), reported);
        assert_eq!(source(Some(local), &headers, false), local);
        assert_eq!(source(Some(remote), &headers, true), remote);
        assert_eq!(source(None, &headers, true), local);
        headers.append("x-real-ip", "192.0.2.3".parse().unwrap());
        assert_eq!(source(Some(local), &headers, true), local);
        headers.insert("x-real-ip", "invalid".parse().unwrap());
        assert_eq!(source(Some(local), &headers, true), local);
    }

    #[test]
    fn legacy_history_survives_and_failures_expire_or_reset_per_address() {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch(
            "CREATE TABLE logins(id INTEGER PRIMARY KEY, time INTEGER NOT NULL, success INTEGER NOT NULL);
             INSERT INTO logins(time,success) VALUES (1,1);",
        ).unwrap();
        init(&tx).unwrap();
        init(&tx).unwrap();
        let legacy: Option<String> = tx
            .query_row("SELECT ip FROM logins WHERE id=1", [], |row| row.get(0))
            .unwrap();
        assert!(legacy.is_none());
        let a = "192.0.2.1".parse().unwrap();
        let b = "2001:db8::1".parse().unwrap();
        assert_eq!(record(&tx, a, 100, false).unwrap(), None);
        let now = 100 + WINDOW;
        for _ in 1..THRESHOLD {
            assert_eq!(record(&tx, a, now, false).unwrap(), None);
            assert_eq!(record(&tx, b, now, false).unwrap(), None);
        }
        assert_eq!(record(&tx, b, now, true).unwrap(), None);
        assert_eq!(record(&tx, b, now, false).unwrap(), None);
        assert_eq!(record(&tx, a, now, false).unwrap(), Some(now + BAN));
        tx.commit().unwrap();
        assert_eq!(
            load(&db, now + BAN - 1).unwrap(),
            HashMap::from([(a, now + BAN)])
        );
        assert!(load(&db, now + BAN).unwrap().is_empty());
        let tx = db.transaction().unwrap();
        assert_eq!(record(&tx, a, now + BAN, false).unwrap(), None);
    }
}
