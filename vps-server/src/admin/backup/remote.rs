//! The endpoint and credentials belong to the deployment. Never accept a URL
//! from an API caller, or use a listing's href as a download/delete target.
mod listing;
mod s3;
#[cfg(test)]
mod tests;

use super::{archive::MAX_BYTES, timestamp};
use reqwest::{header, Client, Method, Response, Url};
use std::time::Duration;
use zeroize::Zeroizing;

const INVALID: &str = "异地备份配置无效，请检查存储类型、HTTPS 地址、前缀和凭据";
const BAD_NAME: &str = "异地备份名称无效";
const BAD_LIST: &str = "异地备份列表无效或不完整，已停止操作";
const TOO_LARGE: &str = "异地备份或列表超出大小限制";
const MAX_XML: usize = 4 * 1024 * 1024;

enum Auth {
    Dav {
        username: Zeroizing<String>,
        password: Zeroizing<String>,
    },
    S3(s3::Credentials),
}

pub(in crate::admin) struct Remote {
    provider: &'static str,
    client: Client,
    // WebDAV collection (with trailing slash), or S3 bucket URL (without).
    endpoint: Url,
    prefix: String,
    auth: Auth,
}

fn segment(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn client() -> Result<Client, String> {
    fqapi_core::upstream::http::ensure_crypto_provider();
    Client::builder()
        .https_only(!cfg!(test))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|_| "无法初始化异地备份客户端".to_owned())
}

impl Remote {
    pub(in crate::admin) fn from_env() -> Result<Option<Self>, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let get = |k: &str| get(&format!("NOVEL_CORE_BACKUP_{k}")).filter(|s| !s.is_empty());
        let provider = match get("PROVIDER").as_deref() {
            None => return Ok(None),
            Some("webdav") => "webdav",
            Some("s3") => "s3",
            Some("r2") => "r2",
            _ => return Err(INVALID.into()),
        };
        let credential = |k| get(k).map(Zeroizing::new).ok_or(INVALID);
        let prefix = get("PREFIX").unwrap_or_else(|| "novel-core".to_owned());
        let mut endpoint = Url::parse(&get("ENDPOINT").ok_or(INVALID)?).map_err(|_| INVALID)?;
        if !segment(&prefix)
            || endpoint.scheme() != "https"
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(INVALID.into());
        }
        let auth = if provider == "webdav" {
            let username = credential("USERNAME")?;
            if username.contains(':') {
                return Err(INVALID.into());
            }
            endpoint
                .path_segments_mut()
                .map_err(|_| INVALID)?
                .pop_if_empty()
                .push(&prefix)
                .push("");
            Auth::Dav {
                username,
                password: credential("PASSWORD")?,
            }
        } else {
            let bucket = get("BUCKET").ok_or(INVALID)?;
            let region = get("REGION").unwrap_or_else(|| {
                if provider == "r2" {
                    "auto"
                } else {
                    "us-east-1"
                }
                .to_owned()
            });
            let key = credential("ACCESS_KEY")?;
            if endpoint.path() != "/"
                || !segment(&region)
                || !segment(&key)
                || !(3..=63).contains(&bucket.len())
                || !bucket.split('.').all(segment)
            {
                return Err(INVALID.into());
            }
            endpoint.set_path(&bucket);
            Auth::S3(s3::Credentials {
                key,
                secret: credential("SECRET_KEY")?,
                region,
            })
        };
        Ok(Some(Self {
            provider,
            client: client()?,
            endpoint,
            prefix: format!("{prefix}/"),
            auth,
        }))
    }

    #[cfg(test)]
    pub(in crate::admin) fn test_webdav(endpoint: &str) -> Self {
        let mut remote = Self::from_lookup(|k| {
            Some(
                match k {
                    "NOVEL_CORE_BACKUP_PROVIDER" => "webdav",
                    "NOVEL_CORE_BACKUP_USERNAME" => "fixture",
                    "NOVEL_CORE_BACKUP_PASSWORD" => "fixture-password",
                    "NOVEL_CORE_BACKUP_ENDPOINT" => "https://example.invalid",
                    _ => return None,
                }
                .to_owned(),
            )
        })
        .unwrap()
        .unwrap();
        remote.endpoint =
            Url::parse(&format!("{}/novel-core/", endpoint.trim_end_matches('/'))).unwrap();
        assert_eq!(remote.endpoint.host_str(), Some("127.0.0.1"));
        remote
    }

    pub(in crate::admin) fn provider(&self) -> &'static str {
        self.provider
    }

    pub(in crate::admin) fn scope(&self) -> String {
        crate::auth::sha256_hex(
            format!("{}\n{}\n{}", self.endpoint, self.prefix, self.provider).as_bytes(),
        )
    }

    fn object(&self, name: &str) -> Result<Url, String> {
        if timestamp(name).is_none() {
            return Err(BAD_NAME.into());
        }
        let mut url = self.endpoint.clone();
        match self.auth {
            Auth::Dav { .. } => url
                .path_segments_mut()
                .map_err(|_| BAD_NAME)?
                .pop_if_empty()
                .push(&format!("{name}.ncb")),
            Auth::S3(_) => url
                .path_segments_mut()
                .map_err(|_| BAD_NAME)?
                .push(self.prefix.trim_end_matches('/'))
                .push(&format!("{name}.ncb")),
        };
        Ok(url)
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        body: Vec<u8>,
        etag: Option<&str>,
    ) -> Result<Response, String> {
        let mut req = self.client.request(method.clone(), url.clone());
        if let Some(value) = etag {
            req = req.header(header::IF_MATCH, strong_etag(value)?);
        }
        let upload = method == Method::PUT;
        if upload {
            req = req
                .header(header::IF_NONE_MATCH, "*")
                .header(header::CONTENT_TYPE, "application/octet-stream");
        }
        match &self.auth {
            Auth::Dav { username, password } => {
                req = req.basic_auth(username.as_str(), Some(password.as_str()));
                if method.as_str() == "PROPFIND" {
                    req = req
                        .header("depth", "1")
                        .header(header::CONTENT_TYPE, "application/xml");
                }
            }
            Auth::S3(credentials) => {
                let (body, digest) = if upload {
                    tokio::task::spawn_blocking(move || {
                        let hash = crate::auth::sha256_hex(&body);
                        (body, hash)
                    })
                    .await
                    .map_err(|_| "无法计算备份摘要")?
                } else {
                    (body, crate::auth::sha256_hex(&[]))
                };
                req =
                    credentials.sign(req, &method, &url, &digest, crate::auth::unix_now_secs())?;
                return execute(req, &method, body).await;
            }
        }
        execute(req, &method, body).await
    }

    pub(in crate::admin) async fn put(&self, name: &str, body: Vec<u8>) -> Result<(), String> {
        if body.is_empty() || body.len() > MAX_BYTES {
            return Err("异地备份为空或超出大小限制".into());
        }
        self.send(Method::PUT, self.object(name)?, body, None)
            .await?;
        Ok(())
    }

    pub(in crate::admin) async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        let response = self
            .send(Method::GET, self.object(name)?, vec![], None)
            .await?;
        read_limited(response, MAX_BYTES).await
    }

    pub(in crate::admin) async fn get_tagged(
        &self,
        name: &str,
    ) -> Result<(Vec<u8>, String), String> {
        let response = self
            .send(Method::GET, self.object(name)?, vec![], None)
            .await?;
        let mut tags = response.headers().get_all(header::ETAG).iter();
        let etag = tags
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|_| tags.next().is_none())
            .ok_or(NO_ETAG)?;
        let etag = strong_etag(etag)?.to_owned();
        Ok((read_limited(response, MAX_BYTES).await?, etag))
    }

    pub(in crate::admin) async fn delete(&self, name: &str, etag: &str) -> Result<(), String> {
        self.send(Method::DELETE, self.object(name)?, vec![], Some(etag))
            .await?;
        Ok(())
    }
}

const NO_ETAG: &str = "异地存储未提供有效的强 ETag，已保留备份";

// Only one quoted opaque strong tag may be reflected into If-Match.
// A weak tag, wildcard or list must never authorize deletion.
fn strong_etag(value: &str) -> Result<&str, String> {
    let tag = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or(NO_ETAG)?;
    if !(1..=512).contains(&tag.len()) || !tag.bytes().all(|b| b.is_ascii_graphic() && b != b'"') {
        return Err(NO_ETAG.into());
    }
    Ok(value)
}

async fn execute(
    req: reqwest::RequestBuilder,
    method: &Method,
    body: Vec<u8>,
) -> Result<Response, String> {
    let req = if body.is_empty() { req } else { req.body(body) };
    let response = req.send().await.map_err(|e| {
        if e.is_timeout() {
            "异地存储请求超时"
        } else {
            "无法连接异地存储，请检查 HTTPS 地址和网络"
        }
    })?;
    match (method.as_str(), response.status().as_u16()) {
        ("PROPFIND", 207) | ("GET", 200) | ("PUT", 200 | 201 | 204) | ("DELETE", 200 | 204) => {
            Ok(response)
        }
        (_, 401 | 403) => Err("异地存储拒绝访问，请检查凭据和权限".into()),
        (_, 404) => Err("异地存储目录或备份不存在".into()),
        (_, 409 | 412) => Err("异地存储冲突，请确认目录和同名备份".into()),
        (_, 429) => Err("异地存储请求受限，请稍后重试".into()),
        (_, status) => Err(format!("异地存储返回异常状态 HTTP {status}")),
    }
}

async fn read_limited(mut response: Response, limit: usize) -> Result<Vec<u8>, String> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(TOO_LARGE.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "无法完整读取异地存储响应")?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(TOO_LARGE.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
