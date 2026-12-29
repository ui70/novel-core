use super::*;
use argon2::{Params, Version};
use axum::body::to_bytes;
use std::fs;
use std::path::PathBuf;

const INITIAL: &str = "admin test password";
const CHANGED: &str = "changed test password";
const LOGIN: Action = Action::Login(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("security-test-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn open(&self) -> Result<Auth, String> {
        let hash = Argon2::new(
            argon2::Algorithm::Argon2id,
            Version::V0x13,
            Params::new(32, 1, 1, None).unwrap(),
        )
        .hash_password(INITIAL.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
        Auth::open(&self.0, Zeroizing::new(hash), true, false)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn request(
    auth: &Auth,
    headers: &HeaderMap,
    action: Action,
    password: &str,
    code: &str,
) -> Response {
    let mut vault = auth.vault.try_lock().unwrap();
    auth.execute(
        &mut vault,
        headers,
        Credentials {
            password: password.into(),
            code: code.into(),
            new_password: CHANGED.into(),
        },
        action,
    )
    .unwrap()
}

fn session(auth: &Auth) -> HeaderMap {
    let response = request(auth, &HeaderMap::new(), LOGIN, INITIAL, "");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let mut headers = HeaderMap::new();
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    headers.insert(header::COOKIE, cookie.parse().unwrap());
    headers
}

#[test]
fn password_change_survives_restart_and_missing_database_fails_closed() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let one = session(&auth);
    let two = session(&auth);
    assert_eq!(
        request(&auth, &one, Action::Password, "wrong", "").status(),
        StatusCode::FORBIDDEN
    );
    assert!(auth.authorize(&one, false));
    assert_eq!(
        request(&auth, &one, Action::Password, INITIAL, "").status(),
        StatusCode::NO_CONTENT
    );
    assert!(!auth.authorize(&one, false));
    assert!(!auth.authorize(&two, false));
    drop(auth);
    let auth = dir.open().unwrap();
    let h = HeaderMap::new();
    assert_eq!(
        request(&auth, &h, LOGIN, INITIAL, "").status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&auth, &h, LOGIN, CHANGED, "").status(),
        StatusCode::NO_CONTENT
    );
    let data = auth.vault.try_lock().unwrap().overview(json!([])).unwrap();
    assert_eq!(data["logins"][0]["success"], true);
    assert_eq!(data["logins"][1]["success"], false);
    assert!(!data.to_string().contains(CHANGED));
    drop(auth);
    let path = dir.0.join("admin-security.sqlite3");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    fs::remove_file(path).unwrap();
    assert!(dir.open().is_err());
}

#[tokio::test]
async fn enrollment_is_session_bound_and_used_counter_is_durable() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let one = session(&auth);
    let two = session(&auth);
    let response = request(&auth, &one, Action::Start, INITIAL, "");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let enrollment: Value = serde_json::from_slice(&bytes).unwrap();
    let base32 = enrollment["secret"].as_str().unwrap();
    let raw = Secret::Encoded(base32.into()).to_bytes().unwrap();
    let totp = TOTP::new(Algorithm::SHA1, 6, 0, 30, raw).unwrap();
    let code = totp.generate(unix_now_secs() as u64);
    assert_eq!(
        request(&auth, &two, Action::Enable, INITIAL, &code).status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&auth, &one, Action::Enable, INITIAL, "bad").status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&auth, &one, Action::Enable, INITIAL, &code).status(),
        StatusCode::NO_CONTENT
    );
    assert!(!auth.authorize(&one, false));
    assert!(!auth.authorize(&two, false));
    drop(auth);
    let auth = dir.open().unwrap();
    let data = auth.vault.try_lock().unwrap().overview(json!([])).unwrap();
    assert_eq!(data["totp_enabled"], true);
    assert!(!data.to_string().contains(base32));
    let h = HeaderMap::new();
    assert_eq!(
        request(&auth, &h, LOGIN, INITIAL, "").status(),
        StatusCode::BAD_REQUEST
    );
    let failures: u32 = auth
        .vault
        .try_lock()
        .unwrap()
        .db
        .query_row("SELECT count(*) FROM login_failures", [], |r| r.get(0))
        .unwrap();
    assert_eq!(failures, 0, "a TOTP prompt is not a failed verification");
    assert_eq!(
        request(&auth, &h, LOGIN, INITIAL, &code).status(),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn recovery_confirmation_consumes_a_fresh_code_and_preserves_session() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let one = session(&auth);
    let raw = [4u8; 20];
    auth.vault
        .try_lock()
        .unwrap()
        .db
        .execute(
            "UPDATE administrator SET secret=?1,last_step=1 WHERE id=1",
            [raw.as_slice()],
        )
        .unwrap();
    let code = TOTP::new(Algorithm::SHA1, 6, 0, 30, raw.to_vec())
        .unwrap()
        .generate(unix_now_secs() as u64);
    assert_eq!(
        request(&auth, &one, Action::Restore, INITIAL, "").status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&auth, &one, Action::Restore, INITIAL, &code).status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&auth, &one, Action::Restore, INITIAL, &code).status(),
        StatusCode::FORBIDDEN
    );
    assert!(auth.authorize(&one, false));
}

#[test]
fn disabling_totp_requires_password_and_a_fresh_code() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let one = session(&auth);
    let raw = [8u8; 20];
    auth.vault
        .try_lock()
        .unwrap()
        .db
        .execute(
            "UPDATE administrator SET secret=?1,last_step=1 WHERE id=1",
            [raw.as_slice()],
        )
        .unwrap();
    let code = TOTP::new(Algorithm::SHA1, 6, 0, 30, raw.to_vec())
        .unwrap()
        .generate(unix_now_secs() as u64);
    assert_eq!(
        request(&auth, &one, Action::Disable, "wrong", &code).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&auth, &one, Action::Disable, INITIAL, "").status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&auth, &one, Action::Disable, INITIAL, &code).status(),
        StatusCode::NO_CONTENT
    );
    assert!(!auth.authorize(&one, false));
    drop(auth);
    let auth = dir.open().unwrap();
    assert!(auth.authorize(&session(&auth), false));
}

#[test]
fn public_handles_are_not_credentials_and_session_expiry_is_enforced() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let first = session(&auth);
    let handle = auth.current(&first, false).unwrap();
    let mut fake = HeaderMap::new();
    fake.insert(
        header::COOKIE,
        format!("{}={handle}", auth.cookie_name()).parse().unwrap(),
    );
    assert!(!auth.authorize(&fake, false));
    let second = session(&auth);
    let third = session(&auth);
    let other_id = auth.current(&second, false).unwrap();
    assert!(auth.sessions().revoke(&handle, &other_id));
    assert!(!auth.authorize(&second, false));
    assert!(auth.authorize(&third, false));
    assert!(auth.sessions().revoke(&handle, "others"));
    assert!(!auth.authorize(&third, false));
    assert!(auth.authorize(&first, false));
    auth.sessions().prune(Instant::now() + SESSION_TTL);
    assert!(!auth.authorize(&first, false));
}

#[tokio::test]
async fn persisted_ban_is_visible_and_requires_current_authorized_confirmation() {
    use crate::admin::tests::{admin, login, post_request, value};
    use crate::admin::{router, Control};
    use crate::app::AppState;
    use crate::config::ServerConfig;
    use crate::instances::InstanceRegistry;
    use axum::body::Body;
    use axum::extract::Request;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    let dir = Fixture::new();
    let mut cfg = admin();
    cfg.trust_real_ip = true;
    let ip: IpAddr = "192.0.2.17".parse().unwrap();
    let expires_at = {
        let mut vault = Vault::open(&dir.0, &cfg.hash).unwrap();
        let tx = vault.db.transaction().unwrap();
        let now = unix_now_secs();
        for _ in 0..4 {
            assert_eq!(login_guard::record(&tx, ip, now, false).unwrap(), None);
        }
        let expires = login_guard::record(&tx, ip, now, false).unwrap().unwrap();
        tx.commit().unwrap();
        expires
    };
    let mut config = ServerConfig::for_test("security-test-secret");
    config.data_dir = dir.0.clone();
    let registry = InstanceRegistry::for_test(dir.0.clone(), 1, None);
    let mut state = AppState::new(Arc::new(registry), config, CancellationToken::new());
    state.control = Some(Control::open(&state).await.unwrap());
    let panel = router(state, cfg).unwrap();
    let from_banned_ip = || {
        let mut request = post_request("/api/login", r#"{"password":"password for tests"}"#, "");
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
        ));
        request
            .headers_mut()
            .insert("x-real-ip", ip.to_string().parse().unwrap());
        panel.clone().oneshot(request)
    };
    let blocked = from_banned_ip().await.unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.headers().contains_key(header::RETRY_AFTER));
    let cookie = login(&panel).await;
    let security = || {
        panel.clone().oneshot(
            Request::get("/api/security")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let data = value(security().await.unwrap()).await;
    assert_eq!(
        data["login_protection"]["bans"],
        json!([{"ip":ip,"expires_at":expires_at}])
    );
    assert_eq!(data["logins"][1]["ip"], ip.to_string());
    let unban = |expiry: i64, session: &str| {
        let body = json!({"ip":ip,"expires_at":expiry});
        panel.clone().oneshot(post_request(
            "/api/security/unban",
            &body.to_string(),
            session,
        ))
    };
    assert_eq!(
        unban(expires_at, "").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        unban(expires_at - 1, &cookie).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        unban(expires_at, &cookie).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        value(security().await.unwrap()).await["login_protection"]["bans"],
        json!([])
    );
    assert_eq!(
        from_banned_ip().await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    drop(panel);
    let auth = dir.open().unwrap();
    assert!(auth.blocked(ip).is_none());
}

#[test]
fn threshold_decision_publishes_one_ban_and_preserves_existing_sessions() {
    let dir = Fixture::new();
    let auth = dir.open().unwrap();
    let existing = session(&auth);
    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    {
        let mut vault = auth.vault.try_lock().unwrap();
        let tx = vault.db.transaction().unwrap();
        for _ in 0..4 {
            login_guard::record(&tx, ip, unix_now_secs(), false).unwrap();
        }
        tx.commit().unwrap();
    }
    let decision = request(&auth, &HeaderMap::new(), LOGIN, "wrong", "");
    assert_eq!(decision.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(decision.extensions().get::<NewLoginBan>().is_some());
    let queued = request(&auth, &HeaderMap::new(), LOGIN, INITIAL, "");
    assert_eq!(queued.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(queued.extensions().get::<NewLoginBan>().is_none());
    assert!(auth.authorize(&existing, false));
}
