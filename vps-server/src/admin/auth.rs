mod login_guard;
#[cfg(test)]
mod tests;
mod vault;

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Read};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{rejection::JsonRejection, ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use totp_rs::{Algorithm, Secret, TOTP};
use zeroize::{Zeroize, Zeroizing};

use super::{error, AdminState};
use crate::auth::unix_now_secs;
pub(super) use login_guard::unban;
use vault::Vault;

const SESSION_TTL: Duration = Duration::from_secs(8 * 3600);
const ENROLL_TTL: Duration = Duration::from_secs(300);
const MAX_SESSIONS: usize = 16;
const MAX_ATTEMPTS: usize = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);

fn make_hash(password: &str) -> Result<Zeroizing<String>, String> {
    if !(12..=256).contains(&password.len()) {
        return Err("password must be 12..256 UTF-8 bytes".into());
    }
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|_| "failed to hash password")?;
    Ok(Zeroizing::new(hash.to_string()))
}

pub fn hash_stdin() -> Result<(), String> {
    let mut input = Zeroizing::new(String::new());
    io::stdin()
        .lock()
        .take(259)
        .read_line(&mut input)
        .map_err(|_| "unable to read UTF-8 password")?;
    let hash = make_hash(input.trim_end_matches(['\r', '\n']))?;
    println!("{}", hash.as_str());
    Ok(())
}

pub(super) fn validate_hash(hash: &str) -> Result<(), String> {
    if PasswordHash::new(hash).is_ok_and(|p| {
        p.algorithm.as_str() == "argon2id"
            && p.hash.is_some()
            && p.salt.is_some()
            && argon2::Params::try_from(&p).is_ok()
    }) {
        Ok(())
    } else {
        Err("invalid NOVEL_CORE_ADMIN_PASSWORD_HASH; use --hash-password".into())
    }
}

struct Session {
    // The random public handle used for revocation is unrelated to the cookie.
    id: String,
    digest: [u8; 32],
    started: Instant,
    created_at: i64,
    last_seen: i64,
}

#[derive(Default)]
struct Sessions {
    attempts: VecDeque<Instant>,
    edits: VecDeque<Instant>,
    active: VecDeque<Session>,
    bans: HashMap<IpAddr, i64>,
}

impl Sessions {
    fn prune(&mut self, now: Instant) {
        self.active
            .retain(|s| now.saturating_duration_since(s.started) < SESSION_TTL);
    }

    fn revoke(&mut self, current: &str, target: &str) -> bool {
        let before = self.active.len();
        if target == "others" {
            self.active.retain(|s| s.id == current);
            true
        } else {
            self.active.retain(|s| s.id != target);
            before != self.active.len()
        }
    }
}

struct Enrollment {
    id: String,
    secret: Zeroizing<Vec<u8>>,
    started: Instant,
}

#[derive(Clone)]
pub(super) struct Auth {
    secure: bool,
    trust_real_ip: bool,
    sessions: Arc<Mutex<Sessions>>,
    vault: Arc<tokio::sync::Mutex<Vault>>,
}

impl Auth {
    pub(super) fn open(
        dir: &Path,
        hash: Zeroizing<String>,
        secure: bool,
        trust_real_ip: bool,
    ) -> Result<Self, String> {
        let vault = Vault::open(dir, &hash)?;
        let bans = login_guard::load(&vault.db, unix_now_secs())
            .map_err(|_| "cannot load login protection state")?;
        Ok(Self {
            secure,
            trust_real_ip,
            sessions: Arc::new(Mutex::new(Sessions {
                bans,
                ..Default::default()
            })),
            vault: Arc::new(tokio::sync::Mutex::new(vault)),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.prune(Instant::now());
        sessions
    }

    fn cookie_name(&self) -> &'static str {
        if self.secure {
            "__Host-novel-admin"
        } else {
            "novel-admin"
        }
    }

    fn cookie_response(&self, token: &str) -> Response {
        let age = if token.is_empty() {
            0
        } else {
            SESSION_TTL.as_secs()
        };
        let secure = if self.secure { "; Secure" } else { "" };
        let cookie = format!(
            "{}={token}; HttpOnly; Path=/; SameSite=Strict; Max-Age={age}{secure}",
            self.cookie_name()
        );
        (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
    }

    fn allow_attempt(&self, login: bool) -> bool {
        let mut sessions = self.sessions();
        let attempts = if login {
            &mut sessions.attempts
        } else {
            &mut sessions.edits
        };
        attempts.retain(|time| time.elapsed() < LOGIN_WINDOW);
        if attempts.len() >= MAX_ATTEMPTS {
            return false;
        }
        attempts.push_back(Instant::now());
        true
    }

    fn issue(&self) -> Response {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = Zeroizing::new(hex::encode(bytes));
        let mut sessions = self.sessions();
        if sessions.active.len() >= MAX_SESSIONS {
            sessions.active.pop_front();
        }
        let now = unix_now_secs();
        sessions.active.push_back(Session {
            digest: Sha256::digest(token.as_bytes()).into(),
            id: hex::encode(rand::random::<[u8; 16]>()),
            started: Instant::now(),
            created_at: now,
            last_seen: now,
        });
        self.cookie_response(&token)
    }

    pub(super) fn current(&self, headers: &HeaderMap, revoke: bool) -> Option<String> {
        let token = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|s| s.split(';'))
            .filter_map(|c| c.trim().split_once('='))
            .find_map(|(name, value)| (name == self.cookie_name()).then_some(value))?;
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut sessions = self.sessions();
        let i = sessions.active.iter().position(|s| s.digest == digest)?;
        if revoke {
            return sessions.active.remove(i).map(|s| s.id);
        }
        sessions.active[i].last_seen = unix_now_secs();
        Some(sessions.active[i].id.clone())
    }

    pub(super) fn authorize(&self, headers: &HeaderMap, revoke: bool) -> bool {
        self.current(headers, revoke).is_some()
    }

    pub(super) fn is_active(&self, id: &str) -> bool {
        self.sessions().active.iter().any(|s| s.id == id)
    }

    // Serialize verification, one-time-code consumption and session changes.
    // A disconnected request never drops the worker's permit in the middle.
    async fn run(
        &self,
        work: impl FnOnce(&Auth, &mut Vault) -> rusqlite::Result<Response> + Send + 'static,
    ) -> Response {
        let auth = self.clone();
        let mut vault = auth.vault.clone().lock_owned().await;
        vault.pending.take_if(|p| p.started.elapsed() >= ENROLL_TTL);
        let result = tokio::task::spawn_blocking(move || work(&auth, &mut vault)).await;
        match result {
            Ok(Ok(response)) => response,
            _ => {
                log::error!("admin security operation failed");
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "安全设置不可用，请检查服务状态",
                )
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Credentials {
    password: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    new_password: String,
}

impl Credentials {
    pub(super) fn reuses_password(&self, phrase: &str) -> bool {
        self.password == phrase
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        self.password.zeroize();
        self.new_password.zeroize();
        self.code.zeroize();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Login(IpAddr),
    Restore,
    Start,
    Enable,
    Disable,
    Password,
}

#[derive(Clone)]
struct NewLoginBan;

// Match an exact step via totp-rs. Save the highest accepted counter rather
// than a six-digit value, so replays remain invalid across process restarts.
fn verify_code(secret: &[u8], code: &str, last_step: u64, now: i64) -> Option<u64> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let totp = TOTP::new(Algorithm::SHA1, 6, 0, 30, secret.to_vec()).ok()?;
    let current = u64::try_from(now).ok()? / 30;
    (current.saturating_sub(1)..=current + 1)
        .rev()
        .find(|step| *step > last_step && totp.check(code, step * 30))
}

fn invalid_session() -> Response {
    error(StatusCode::UNAUTHORIZED, "会话已失效，请重新登录")
}

fn challenge() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":"请输入动态验证码","totp_required":true})),
    )
        .into_response()
}

impl Auth {
    fn execute(
        &self,
        vault: &mut Vault,
        headers: &HeaderMap,
        body: Credentials,
        action: Action,
    ) -> rusqlite::Result<Response> {
        // Requests admitted concurrently still serialize at the vault. Recheck
        // before hashing if an earlier request has just triggered a ban.
        if let Action::Login(ip) = action {
            if let Some(response) = self.blocked(ip) {
                return Ok(response);
            }
        }
        let tx = vault
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let profile = Vault::profile(&tx)?;
        let password_ok = body.password.len() <= 256
            && PasswordHash::new(&profile.hash).is_ok_and(|hash| {
                Argon2::default()
                    .verify_password(body.password.as_bytes(), &hash)
                    .is_ok()
            });
        let now = unix_now_secs();
        if let Action::Login(ip) = action {
            if password_ok && profile.secret.is_some() && body.code.is_empty() {
                return Ok(challenge());
            }
            let mut verified = password_ok;
            if let Some(secret) = profile.secret.filter(|_| password_ok) {
                if let Some(step) = verify_code(&secret, &body.code, profile.last_step, now) {
                    tx.execute("UPDATE administrator SET last_step=?1 WHERE id=1", [step])?;
                } else {
                    verified = false;
                }
            }
            let banned = login_guard::record(&tx, ip, now, verified)?;
            tx.commit()?;
            if let Some(until) = banned {
                let mut sessions = self.sessions();
                sessions.bans.retain(|_, expires| *expires > now);
                sessions.bans.insert(ip, until);
                let mut response = login_guard::denied(until - now);
                response.extensions_mut().insert(NewLoginBan);
                return Ok(response);
            }
            return Ok(if verified {
                self.issue()
            } else {
                error(
                    StatusCode::UNAUTHORIZED,
                    "密码或验证码不正确，已使用的验证码不能再次使用",
                )
            });
        }

        let Some(id) = self.current(headers, false) else {
            return Ok(invalid_session());
        };
        if !password_ok {
            return Ok(error(StatusCode::FORBIDDEN, "当前密码不正确"));
        }
        if matches!(action, Action::Start | Action::Enable) && profile.secret.is_some() {
            return Ok(error(StatusCode::CONFLICT, "已启用两步验证"));
        }
        let step = if let Some(secret) = &profile.secret {
            let Some(step) = verify_code(secret, &body.code, profile.last_step, now) else {
                return Ok(error(StatusCode::FORBIDDEN, "动态验证码无效或已使用"));
            };
            step
        } else {
            0
        };
        match action {
            Action::Restore => {
                if profile.secret.is_some() {
                    tx.execute("UPDATE administrator SET last_step=?1 WHERE id=1", [step])?;
                }
                tx.commit()?;
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Action::Start => {
                let mut secret = vec![0u8; 20];
                OsRng.fill_bytes(&mut secret);
                let encoded = Secret::Raw(secret.clone()).to_encoded();
                let Secret::Encoded(value) = &encoded else {
                    unreachable!()
                };
                vault.pending = Some(Enrollment {
                    id,
                    secret: Zeroizing::new(secret),
                    started: Instant::now(),
                });
                return Ok(Json(
                    json!({"secret":value,"expires_at":now+ENROLL_TTL.as_secs() as i64}),
                )
                .into_response());
            }
            Action::Enable => {
                let Some(pending) = vault
                    .pending
                    .as_ref()
                    .filter(|p| p.id == id && p.started.elapsed() < ENROLL_TTL)
                else {
                    return Ok(error(StatusCode::CONFLICT, "绑定请求已过期，请重新开始"));
                };
                let Some(step) = verify_code(&pending.secret, &body.code, 0, now) else {
                    return Ok(error(StatusCode::FORBIDDEN, "动态验证码不正确"));
                };
                tx.execute(
                    "UPDATE administrator SET secret=?1,last_step=?2 WHERE id=1",
                    params![pending.secret.as_slice(), step],
                )?;
            }
            Action::Disable => {
                if profile.secret.is_none() {
                    return Ok(error(StatusCode::CONFLICT, "尚未启用两步验证"));
                }
                tx.execute(
                    "UPDATE administrator SET secret=NULL,last_step=0 WHERE id=1",
                    [],
                )?;
            }
            Action::Password => {
                if body.password == body.new_password
                    || !(12..=256).contains(&body.new_password.len())
                {
                    return Ok(error(
                        StatusCode::BAD_REQUEST,
                        "新密码须与当前密码不同，长度 12 至 256 个 UTF-8 字节",
                    ));
                }
                let Ok(hash) = make_hash(&body.new_password) else {
                    return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "无法更新密码"));
                };
                tx.execute(
                    "UPDATE administrator SET password_hash=?1,last_step=?2 WHERE id=1",
                    params![hash.as_str(), step],
                )?;
            }
            Action::Login(_) => unreachable!(),
        }
        tx.commit()?;
        vault.pending = None;
        self.sessions().active.clear();
        Ok(self.cookie_response(""))
    }
}

type Input = Result<Json<Credentials>, JsonRejection>;

async fn credentials(
    state: Arc<AdminState>,
    headers: HeaderMap,
    input: Input,
    action: Action,
) -> Response {
    let Ok(Json(body)) = input else {
        return error(StatusCode::BAD_REQUEST, "请检查输入格式");
    };
    // Already blocked clients do not consume the global verification budget.
    if let Action::Login(ip) = action {
        if let Some(response) = state.auth.blocked(ip) {
            return response;
        }
    }
    if !state.auth.allow_attempt(matches!(action, Action::Login(_))) {
        return error(StatusCode::TOO_MANY_REQUESTS, "操作过于频繁，请稍后再试");
    }
    let response = state
        .auth
        .run(move |auth, vault| auth.execute(vault, &headers, body, action))
        .await;
    if matches!(action, Action::Login(_)) && response.status() == StatusCode::BAD_REQUEST {
        return response;
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        if response.extensions().get::<NewLoginBan>().is_some() {
            state
                .control
                .audit("登录保护", "登录失败达到阈值，已临时封禁来源 IP")
                .await;
        }
        return response;
    }
    let (event, detail) = match action {
        Action::Login(_) => ("管理登录", "登录成功"),
        Action::Restore => ("数据操作授权", "已验证管理员身份"),
        Action::Password => ("安全设置", "已修改密码并撤销所有会话"),
        Action::Start => ("安全设置", "开始绑定两步验证"),
        Action::Enable => ("安全设置", "已启用两步验证并撤销所有会话"),
        Action::Disable => ("安全设置", "已解除两步验证并撤销所有会话"),
    };
    state
        .control
        .audit(
            event,
            if response.status().is_success() {
                detail
            } else {
                "验证失败"
            },
        )
        .await;
    response
}

pub(super) async fn login(
    State(state): State<Arc<AdminState>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    input: Input,
) -> Response {
    let ip = login_guard::source(
        peer.map(|Extension(ConnectInfo(addr))| addr.ip()),
        &headers,
        state.auth.trust_real_ip,
    );
    credentials(state, headers, input, Action::Login(ip)).await
}

pub(super) async fn verify_restore(
    state: Arc<AdminState>,
    headers: HeaderMap,
    input: Credentials,
) -> Response {
    credentials(state, headers, Ok(Json(input)), Action::Restore).await
}

pub(super) async fn password(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    input: Input,
) -> Response {
    credentials(state, headers, input, Action::Password).await
}

pub(super) async fn start_totp(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    input: Input,
) -> Response {
    credentials(state, headers, input, Action::Start).await
}

pub(super) async fn enable_totp(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    input: Input,
) -> Response {
    credentials(state, headers, input, Action::Enable).await
}

pub(super) async fn disable_totp(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    input: Input,
) -> Response {
    credentials(state, headers, input, Action::Disable).await
}

pub(super) async fn logout(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    let logged_out = {
        let mut vault = state.auth.vault.lock().await;
        state.auth.current(&headers, true).is_some_and(|id| {
            vault.pending.take_if(|p| p.id == id);
            true
        })
    };
    if logged_out {
        state.control.audit("管理登录", "退出登录").await;
    }
    state.auth.cookie_response("")
}

pub(super) async fn security(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    state
        .auth
        .run(move |auth, vault| {
            let Some(id) = auth.current(&headers, false) else {
                return Ok(invalid_session());
            };
            let rows = auth
                .sessions()
                .active
                .iter()
                .rev()
                .map(|session| {
                    json!({
                        "id":session.id,
                        "current":session.id==id,
                        "created_at":session.created_at,
                        "last_seen":session.last_seen,
                        "expires_at":session.created_at+SESSION_TTL.as_secs() as i64
                    })
                })
                .collect();
            let mut data = vault.overview(Value::Array(rows))?;
            data["login_protection"] = auth.protection();
            Ok(Json(data).into_response())
        })
        .await
}

#[derive(Deserialize)]
pub(super) struct Revoke {
    id: String,
}

pub(super) async fn revoke(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(request): Json<Revoke>,
) -> Response {
    let other = request.id == "others";
    let response = state
        .auth
        .run(move |auth, vault| {
            let Some(current) = auth.current(&headers, false) else {
                return Ok(invalid_session());
            };
            let mut sessions = auth.sessions();
            if !sessions.revoke(&current, &request.id) {
                return Ok(error(StatusCode::NOT_FOUND, "该会话已失效"));
            }
            vault
                .pending
                .take_if(|p| !sessions.active.iter().any(|s| s.id == p.id));
            Ok(if request.id == current {
                auth.cookie_response("")
            } else {
                StatusCode::NO_CONTENT.into_response()
            })
        })
        .await;
    if response.status().is_success() {
        state
            .control
            .audit(
                "会话管理",
                if other {
                    "已撤销其他会话"
                } else {
                    "已撤销指定会话"
                },
            )
            .await;
    }
    response
}
