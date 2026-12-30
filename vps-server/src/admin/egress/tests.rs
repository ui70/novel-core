use super::*;
use crate::admin::tests::{login, panel, post_request};
use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::header,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tower::ServiceExt;

#[test]
fn addresses_are_hosts_only() {
    for (raw, expected) in [
        ("Proxy.Example", "proxy.example"),
        ("[::1]", "::1"),
        ("127.0.0.1", "127.0.0.1"),
    ] {
        assert_eq!(normalize(raw).as_deref(), Some(expected));
    }
    for invalid in [
        "",
        "http://proxy",
        "a:80",
        "x@y",
        "a/b",
        "a%2fb",
        "a\\b",
        "p?q",
        "p#q",
        "127.1",
        "0x7f000001",
        "a..b",
        "a b",
        "[example.org]",
    ] {
        assert!(normalize(invalid).is_none());
    }
}

#[tokio::test]
async fn saves_require_reverification_and_never_export_credentials() {
    let dir = std::env::temp_dir().join(format!("egress-test-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let router = panel(&dir, false).await;
    let get = |cookie: &str| {
        router.clone().oneshot(
            Request::get("/api/egress")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(get("").await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let cookie = login(&router).await;
    let post = |body: &Value| {
        router
            .clone()
            .oneshot(post_request("/api/egress", &body.to_string(), &cookie))
    };
    let mut form = json!({"expected":0,"enabled":false,"scheme":"http","host":"localhost","port":3128,
        "auth_mode":"replace","username":"hidden-user","proxy_password":"hidden-P%40ss","password":"wrong password"});
    assert_eq!(post(&form).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert!(!has_config(&dir).unwrap());
    form["password"] = json!("password for tests");
    let response = post(&form).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let expected = json!({"version":1,"enabled":false,"scheme":"http","host":"localhost","port":3128,"authenticated":true});
    for r in [response, get(&cookie).await.unwrap()] {
        assert_eq!(
            serde_json::from_slice::<Value>(&to_bytes(r.into_body(), 4096).await.unwrap()).unwrap(),
            expected
        );
    }
    assert_eq!(post(&form).await.unwrap().status(), StatusCode::CONFLICT);
    let file = dir.join("egress.bin");
    let bytes = std::fs::read(&file).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("hidden-"));
    let loaded = storage::load(&dir).unwrap();
    assert_eq!(loaded.public(), expected);
    assert_eq!(loaded.login.unwrap().proxy_password, "hidden-P%40ss");
    let mut keep = json!({"expected":1,"enabled":false,"scheme":"http","host":"another.host","port":3128,
        "auth_mode":"keep","password":"password for tests"});
    assert_eq!(post(&keep).await.unwrap().status(), StatusCode::BAD_REQUEST);
    keep["host"] = json!("localhost");
    assert_eq!(post(&keep).await.unwrap().status(), StatusCode::OK);
    assert_eq!(storage::load(&dir).unwrap().version, 2);
    keep["expected"] = json!(2);
    keep["auth_mode"] = json!("none");
    assert_eq!(post(&keep).await.unwrap().status(), StatusCode::OK);
    assert!(storage::load(&dir).unwrap().login.is_none());
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[12] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    assert!(Egress::open(&dir).is_err());
    std::fs::remove_file(file).unwrap();
    assert!(Egress::open(&dir).is_err());
    drop(router);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn http_and_socks_auth_reach_local_proxy_verbatim() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    for scheme in ["http", "socks5h", "socks5"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            version: 1,
            enabled: true,
            endpoint: Endpoint {
                scheme: scheme.into(),
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            },
            login: Some(Login {
                username: "name@abc".into(),
                proxy_password: "test:%40/?#".into(),
            }),
        };
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            if scheme == "http" {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") && head.len() < 4096 {
                    head.push(socket.read_u8().await.unwrap());
                }
                let encoded = STANDARD.encode("name@abc:test:%40/?#");
                let head = String::from_utf8(head).unwrap();
                assert!(head.starts_with("CONNECT 127.0.0.1:443 "));
                assert!(head.contains(&format!("Basic {encoded}\r\n")));
            } else {
                assert_eq!(socket.read_u8().await.unwrap(), 5);
                let mut methods = vec![0; socket.read_u8().await.unwrap() as usize];
                socket.read_exact(&mut methods).await.unwrap();
                assert!(methods.contains(&2));
                socket.write_all(&[5, 2]).await.unwrap();
                assert_eq!(socket.read_u8().await.unwrap(), 1);
                for expected in ["name@abc", "test:%40/?#"] {
                    let mut field = vec![0; socket.read_u8().await.unwrap() as usize];
                    socket.read_exact(&mut field).await.unwrap();
                    assert_eq!(field, expected.as_bytes());
                }
            }
        };
        ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .proxy(config.proxy().unwrap().unwrap())
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap();
        let (result, observed) = tokio::join!(
            client.get("https://127.0.0.1").send(),
            tokio::time::timeout(Duration::from_secs(5), server)
        );
        observed.unwrap();
        assert!(result.is_err());
    }
}
