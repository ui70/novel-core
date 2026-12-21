use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request as HttpRequest, StatusCode};
use base64::Engine;
use fqapi_core::config::Config;
use fqapi_core::device::DevicePool;
use fqapi_core::endpoints::{Ctx, Server};
use fqapi_core::filter::FilterManager;
use fqapi_core::sign::Manager;
use fqapi_core::upstream::UpstreamClient;
use http_body_util::BodyExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use vps_server::app::build_router;
use vps_server::auth::{compute_hmac_hex, signed_src_message, unix_now_secs};
use vps_server::config::ServerConfig;

const FIXTURE_JSON: &str = include_str!("../../rust/testdata/cenc_sample_fixture.json");
const TEST_SECRET: &str = "cenc-test-hmac-secret-32-bytes!!";

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = DIR_SEQ.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("vps-cenc-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn b64(v: &Value, key: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(v[key].as_str().expect(key))
        .expect("base64 decode")
}

fn plain_samples(v: &Value, key: &str) -> Vec<Vec<u8>> {
    v[key]
        .as_array()
        .expect(key)
        .iter()
        .map(|item| {
            base64::engine::general_purpose::STANDARD
                .decode(item.as_str().expect("sample str"))
                .expect("base64 sample")
        })
        .collect()
}

async fn build_cenc_server(dir: &TempDir) -> Arc<Server> {
    let src_dir = dir.0.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let pool_path = dir.0.join("config/device_pool.json");
    std::fs::create_dir_all(pool_path.parent().unwrap()).unwrap();
    std::fs::write(&pool_path, r#"{"android":[],"last_update":""}"#).unwrap();

    let pool = DevicePool::new(&pool_path).await.unwrap();
    let up = Arc::new(UpstreamClient::new(pool.clone(), Manager::new()).unwrap());
    let filters = Arc::new(FilterManager::default());
    Arc::new(Server::new(Arc::new(Ctx {
        up,
        pool,
        cfg: Arc::new(Config::default()),
        src_dir: src_dir.to_string_lossy().into_owned(),
        filters,
    })))
}

#[tokio::test]
async fn cenc_streaming_decryption_matches_fixture_full_and_arbitrary_ranges() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("fixture json");
    let c = &fixture["cenc"];
    let key_hex = c["key_hex"].as_str().expect("key_hex");

    let dir = TempDir::new("fixture");
    let src_dir = dir.0.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    let cases = [
        (
            "full.mp4",
            "full_sample_b64",
            "full_sample_plain_b64",
            "full_mdat_offset",
        ),
        (
            "sub.mp4",
            "subsample_b64",
            "subsample_plain_b64",
            "subsample_mdat_offset",
        ),
    ];

    for (filename, enc_key, _, _) in &cases {
        let encrypted = b64(c, enc_key);
        std::fs::write(src_dir.join(filename), &encrypted).unwrap();
        std::fs::write(src_dir.join(format!("{filename}.key")), key_hex).unwrap();
    }

    let server = build_cenc_server(&dir).await;
    let mut cfg = ServerConfig::for_test(TEST_SECRET);
    cfg.rate_limit_burst = 1000;
    cfg.global_rate_limit_burst = 1000;
    let app = build_router(server, cfg, CancellationToken::new());

    let now = unix_now_secs();
    let exp_str = (now + 1800).to_string();
    let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str));
    let peer: SocketAddr = "127.0.0.1:44444".parse().unwrap();

    for (filename, enc_key, plain_key, mdat_key) in &cases {
        let encrypted = b64(c, enc_key);
        let expected_samples = plain_samples(c, plain_key);
        let mdat_off = c[mdat_key].as_u64().unwrap() as usize;

        // 1. Full signed GET through vps-server streams decrypted MP4.
        let uri = format!("/_signed/{exp_str}/{sig}/src/{filename}");
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "full GET {filename}");
        let full_decrypted = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();

        assert_eq!(full_decrypted.len(), encrypted.len());
        assert_ne!(full_decrypted, encrypted, "{filename} must be decrypted");

        // Header rewrite check: encv must have been patched out.
        assert!(
            !full_decrypted.windows(4).any(|w| w == b"encv"),
            "{filename} encv box should be rewritten"
        );

        // Plaintext sample payloads in mdat must match fixture byte-for-byte.
        let mut cursor = mdat_off;
        for (idx, want) in expected_samples.iter().enumerate() {
            let got = &full_decrypted[cursor..cursor + want.len()];
            assert_eq!(got, want.as_slice(), "{filename} sample {idx}");
            cursor += want.len();
        }
        assert_eq!(cursor, full_decrypted.len(), "{filename} all samples");

        // 2. Arbitrary unaligned Range requests straddling 16-byte AES blocks and
        //    header patch boundaries must match the full decrypted view byte-for-byte.
        let mut ranges: Vec<(usize, usize)> =
            vec![(0, 27), (mdat_off.saturating_sub(5), mdat_off + 23)];
        let mut off = 0usize;
        while off < full_decrypted.len() {
            let end = (off + 37).min(full_decrypted.len() - 1);
            ranges.push((off, end));
            off += 38;
        }

        for (start, end) in ranges {
            let mut req = HttpRequest::builder()
                .method(Method::GET)
                .uri(&uri)
                .header(header::RANGE, format!("bytes={start}-{end}"))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::PARTIAL_CONTENT,
                "{filename} range {start}-{end}"
            );
            let slice = resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec();
            assert_eq!(
                slice,
                &full_decrypted[start..=end],
                "{filename} range {start}-{end} mismatch"
            );
        }

        // 3. The .mp4.key sidecar MUST NEVER be downloadable even with valid signed prefix.
        let key_uri = format!("/_signed/{exp_str}/{sig}/src/{filename}.key");
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri(&key_uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
}
