use super::{error, AdminState};
use crate::auth::unix_now_secs;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use semver::Version;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use zeroize::Zeroizing;

pub(super) struct UpdateCheck {
    repo: Option<String>,
    token: Option<Zeroizing<String>>,
    running: tokio::sync::Mutex<()>,
}

pub(super) fn current_version() -> &'static str {
    option_env!("NOVEL_CORE_RELEASE_TAG")
        .and_then(|t| t.strip_prefix("vps-v"))
        .filter(|v| Version::parse(v).is_ok())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<String>,
    body: Option<String>,
}

impl Release {
    fn stable(&self) -> Option<Version> {
        if self.draft || self.prerelease {
            return None;
        }
        let v = Version::parse(self.tag_name.strip_prefix("vps-v")?).ok()?;
        v.pre.is_empty().then_some(v)
    }
}

fn report(repo: &str, current: &str, releases: Vec<Release>) -> Value {
    let latest = releases
        .into_iter()
        .filter_map(|r| Some((r.stable()?, r)))
        .max_by(|a, b| a.0.cmp_precedence(&b.0));
    let newer = latest
        .as_ref()
        .is_some_and(|(v, _)| Version::parse(current).is_ok_and(|c| v.cmp_precedence(&c).is_gt()));
    let mut notes = latest
        .as_ref()
        .and_then(|(_, r)| r.body.as_deref())
        .unwrap_or("")
        .chars();
    let mut text: String = notes.by_ref().take(8000).collect();
    if notes.next().is_some() {
        text.push('…');
    }
    json!({"time":unix_now_secs(),"current":current,"newer":newer,"notes":text,
        "latest":latest.as_ref().map(|(v,_)|v.to_string()),
        "published_at":latest.as_ref().and_then(|(_,r)|r.published_at.as_deref()),
        "url":latest.as_ref().map(|(_,r)|format!("https://github.com/{repo}/releases/tag/{}",r.tag_name))})
}

impl UpdateCheck {
    pub(super) fn from_env() -> Self {
        let get = |k| std::env::var(k).ok().filter(|s| !s.is_empty());
        Self {
            repo: get("NOVEL_CORE_REPO"),
            token: get("NOVEL_CORE_UPDATE_TOKEN").map(Zeroizing::new),
            running: tokio::sync::Mutex::new(()),
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.repo.is_some()
    }

    async fn fetch(&self, repo: &str) -> Result<Value, &'static str> {
        fqapi_core::upstream::http::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("novel-core-server")
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| "无法初始化 GitHub 客户端")?;
        let mut releases = Vec::new();
        let mut remaining = 6 * 1024 * 1024;
        for page in 1..=3 {
            let mut request = client.get(format!(
                "https://api.github.com/repos/{repo}/releases?per_page=100&page={page}"
            ));
            if let Some(token) = &self.token {
                request = request.bearer_auth(token.as_str());
            }
            let mut response = request
                .send()
                .await
                .map_err(|_| "无法访问 GitHub 发布记录")?;
            match response.status().as_u16() {
                200 => (),
                401 | 403 | 404 | 429 => {
                    return Err("请检查仓库名、只读令牌权限及 GitHub API 配额")
                }
                _ => return Err("GitHub 发布记录请求失败"),
            }
            let mut data = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| "读取发布记录失败")?
            {
                if chunk.len() > remaining {
                    return Err("发布记录过大，请前往 GitHub 查看");
                }
                remaining -= chunk.len();
                data.extend_from_slice(&chunk);
            }
            let batch: Vec<Release> =
                serde_json::from_slice(&data).map_err(|_| "GitHub 发布记录格式异常")?;
            let last = batch.len() < 100;
            releases.extend(batch);
            if last {
                break;
            }
        }
        Ok(report(repo, current_version(), releases))
    }
}

pub(super) async fn check(State(state): State<Arc<AdminState>>) -> Response {
    let checker = &state.update_check;
    let Some(repo) = checker.repo.as_deref().filter(|r| valid_repo(r)) else {
        return error(
            StatusCode::BAD_REQUEST,
            "请将 NOVEL_CORE_REPO 设置为 owner/repo",
        );
    };
    let Ok(_guard) = checker.running.try_lock() else {
        return error(StatusCode::CONFLICT, "正在检查更新");
    };
    let result = tokio::time::timeout(Duration::from_secs(12), checker.fetch(repo))
        .await
        .unwrap_or(Err("检查更新超时"));
    state
        .control
        .audit(
            "检查更新",
            if result.is_ok() {
                "查询完成"
            } else {
                "查询失败"
            },
        )
        .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repo_is_two_path_components() {
        assert!(valid_repo("org-1/.repo_a"));
        for invalid in [
            "org/..",
            "./repo",
            "user/repo/x",
            "org/repo?a",
            "org/%2e",
            "user/",
            "a:b/repo",
        ] {
            assert!(!valid_repo(invalid));
        }
    }

    #[test]
    fn only_stable_server_tags_are_compared() {
        let releases = || {
            [
                "vps-v0.10.0",
                "vps-v0.9.1",
                "vps-v1.0.0-alpha",
                "v8.0.0",
                "vps-v2.0.0",
                "vps-v3.0.0",
                "vps-v1.0.0/other",
            ]
            .into_iter()
            .map(|tag| Release {
                tag_name: tag.into(),
                draft: tag == "vps-v2.0.0",
                prerelease: tag == "vps-v3.0.0",
                body: Some("更新".repeat(5000)),
                published_at: None,
            })
            .collect()
        };
        let v = report("org/repo", "0.9.9", releases());
        assert_eq!(v["latest"], "0.10.0");
        assert_eq!(v["newer"], true);
        assert_eq!(
            v["url"],
            "https://github.com/org/repo/releases/tag/vps-v0.10.0"
        );
        assert_eq!(v["notes"].as_str().unwrap().chars().count(), 8001);
        assert_eq!(report("org/repo", "0.10.0", releases())["newer"], false);
        assert!(report("org/repo", "0.10.0", vec![])["latest"].is_null());
    }
}
