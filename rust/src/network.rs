//! Explicit proxies override default routing without a direct fallback.
//! Linux defaults retain OS/environment routing; Windows defaults force direct.
//! Clients rotate on core initialization and live server proxy changes.
use std::sync::{Mutex, RwLock};

use crate::config::NetworkProxy;

#[derive(Clone, Default)]
pub(crate) struct Policy {
    pub(crate) generation: u64,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    proxy: Option<reqwest::Proxy>,
}
static POLICY: RwLock<Policy> = RwLock::new(Policy {
    generation: 0,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    proxy: None,
});

#[cfg(any(target_os = "windows", target_os = "linux", test))]
impl NetworkProxy {
    pub(crate) fn validate(&self) -> Result<Option<reqwest::Proxy>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let invalid = || {
            "network_proxy.url must be http/https/socks5/socks5h://host:port without credentials, path, query or fragment".to_string()
        };
        let url = url::Url::parse(&self.url).map_err(|_| invalid())?;
        let authority = self
            .url
            .split_once("://")
            .ok_or_else(invalid)?
            .1
            .split(['/', '?', '#'])
            .next()
            .ok_or_else(invalid)?;
        let port = authority
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok());
        if self.url.chars().any(char::is_whitespace)
            || !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
            || url.host_str().is_none()
            || !port.is_some_and(|port| port != 0)
            || authority.contains('@')
            || authority.contains('%')
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        reqwest::Proxy::all(url.as_str())
            .map(Some)
            .map_err(|_| invalid())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) fn apply(_config: &NetworkProxy) -> Result<(), String> {
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) fn apply(config: &NetworkProxy) -> Result<(), String> {
    set_server_proxy(config.validate()?)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) fn set_server_proxy(proxy: Option<reqwest::Proxy>) -> Result<(), String> {
    if proxy.is_some() {
        return Err("server proxy requires Linux or Windows".into());
    }
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) fn set_server_proxy(proxy: Option<reqwest::Proxy>) -> Result<(), String> {
    let mut policy = POLICY.write().map_err(|_| "network policy lock poisoned")?;
    policy.generation = policy.generation.wrapping_add(1);
    policy.proxy = proxy;
    Ok(())
}

pub(crate) fn policy() -> Policy {
    POLICY.read().expect("network policy lock").clone()
}

impl Policy {
    pub(crate) fn uses_explicit_proxy(&self) -> bool {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            self.proxy.is_some()
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            false
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    pub(crate) fn configure(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        builder
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(crate) fn configure(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        match &self.proxy {
            Some(proxy) => builder.no_proxy().proxy(proxy.clone()),
            None => {
                #[cfg(target_os = "windows")]
                let builder = builder.no_proxy();
                builder
            }
        }
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(crate) fn configure_blocking(
        &self,
        builder: reqwest::blocking::ClientBuilder,
    ) -> reqwest::blocking::ClientBuilder {
        match &self.proxy {
            Some(proxy) => builder.no_proxy().proxy(proxy.clone()),
            None => {
                #[cfg(target_os = "windows")]
                let builder = builder.no_proxy();
                builder
            }
        }
    }

    /// iOS and macOS build the same desktop media path but apply no proxy policy
    /// (the shared `configure` is a no-op there too), so the blocking client
    /// is passed through untouched.
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    pub(crate) fn configure_blocking(
        &self,
        builder: reqwest::blocking::ClientBuilder,
    ) -> reqwest::blocking::ClientBuilder {
        builder
    }
}

pub(crate) struct ClientCache<T>(Mutex<Option<(u64, T)>>);
impl<T: Clone> ClientCache<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }
    pub(crate) fn seeded(policy: &Policy, client: T) -> Self {
        Self(Mutex::new(Some((policy.generation, client))))
    }
    pub(crate) fn get(
        &self,
        build: impl FnOnce(&Policy) -> Result<T, String>,
    ) -> Result<T, String> {
        // Keep publication and cache construction ordered across policy changes.
        let policy = POLICY.read().map_err(|_| "network policy lock poisoned")?;
        let mut cache = self
            .0
            .lock()
            .map_err(|_| "network client cache lock poisoned")?;
        if let Some((generation, client)) = cache.as_ref() {
            if *generation == policy.generation {
                return Ok(client.clone());
            }
        }
        let client = build(&policy)?;
        *cache = Some((policy.generation, client.clone()));
        Ok(client)
    }
}
